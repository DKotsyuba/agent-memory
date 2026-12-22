//! Projection of live general notes into the main index: one chunk, one `note:<category>` node and
//! one `note_<kind>` edge per resolved link. Runs inside full refreshes and as a short
//! notes-only fast path after writes.

use std::collections::BTreeSet;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    State, TargetType,
    write::{LinkRow, Snapshot, snapshot},
};
use crate::{
    chunk::{Chunk, Source},
    embedding::{Embedder, Fingerprint},
    reference::{FileRef, Lines},
};

/// Ranking and display metadata stored as JSON in the note node body.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NoteMeta {
    /// Category name.
    pub category: String,
    /// `active` or `unverified`.
    pub state: String,
    /// Owner-confirmed (ranked slightly higher).
    #[serde(default)]
    pub confirmed: bool,
    /// Status field of decisions, todos and tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Convention strength.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength: Option<String>,
    /// Convention path globs as `repo:glob`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub globs: Vec<String>,
    /// Projected mutation sequence.
    pub seq: i64,
    /// Short author display.
    #[serde(default)]
    pub author: String,
    /// Last change date.
    #[serde(default)]
    pub date: String,
    /// Stale reason shown in search (the soft howto age flag is left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

impl NoteMeta {
    /// Decode the JSON node body of a note node.
    pub fn parse(body: Option<&str>) -> Option<Self> {
        serde_json::from_str(body?).ok()
    }

    /// Whether the note is in the unverified state.
    pub fn unverified(&self) -> bool {
        self.state == State::Unverified.as_str()
    }

    /// Whether this todo or task is closed and leaves search unless asked for.
    pub fn closed(&self) -> bool {
        matches!(
            (self.category.as_str(), self.status.as_deref()),
            ("todo", Some("done")) | ("task", Some("done" | "cancelled"))
        )
    }
}

/// One live note ready for the main index.
#[derive(Debug, Clone)]
pub struct Projection {
    /// Note id.
    pub id: i64,
    /// Display and ranking metadata.
    pub meta: NoteMeta,
    /// Stored links.
    pub links: Vec<LinkRow>,
    /// Note title without the category prefix.
    pub title: String,
    /// Searchable chunk body: body, fields, labels and links.
    pub body: String,
    /// Member repository.
    pub repo: Option<String>,
    /// Howto `verified_at`, for the re-verify age check.
    pub verified_at: Option<String>,
    /// Tracker id, for matching commit messages of an open task.
    pub external_id: Option<String>,
    /// Time of the last author change in milliseconds; refreshes do not move it.
    pub updated_at: i64,
    /// Section chunks of a document; empty for other categories.
    pub parts: Vec<super::document::Part>,
}

impl Projection {
    /// `note-<id>`.
    pub fn reference(&self) -> String {
        format!("note-{}", self.id)
    }

    /// `[category] title`.
    pub fn chunk_title(&self) -> String {
        format!("[{}] {}", self.meta.category, self.title)
    }

    /// The single chunk of this note.
    pub fn chunk(&self) -> Chunk {
        let lines = self.body.lines().count().max(1);
        Chunk {
            reference: self.reference(),
            source: Source::Note,
            file_kind: None,
            record_id: None,
            repo: self.repo.clone(),
            rev: None,
            path: None,
            lines: Lines {
                first: 1,
                last: lines,
            },
            role: "note",
            date: Some(self.meta.date.clone()),
            title: self.chunk_title(),
            body: self.body.clone(),
        }
    }

    /// Every chunk of this note: the note chunk, then one per document section part.
    pub fn chunks(&self) -> Vec<Chunk> {
        let mut out = vec![self.chunk()];
        for part in &self.parts {
            out.push(Chunk {
                reference: part.reference.clone(),
                source: Source::Note,
                file_kind: None,
                record_id: None,
                repo: self.repo.clone(),
                rev: None,
                path: None,
                lines: part.lines,
                role: "note",
                date: Some(self.meta.date.clone()),
                title: format!("{} — {}", self.chunk_title(), part.heading),
                body: part.body.clone(),
            });
        }
        out
    }
}

/// Render a snapshot as its main-index projection.
pub fn render(snap: &Snapshot, seq: i64) -> Projection {
    let document = snap.category == super::document::CATEGORY;
    let (mut body, parts) = if document {
        // The note chunk of a document holds its summary, preamble and outline; each
        // section is a chunk of its own.
        let (preamble, parts) = super::document::parts(snap.id, &snap.body);
        let mut body = String::new();
        if !preamble.is_empty() {
            body.push_str(&preamble);
            body.push('\n');
        }
        let titles: Vec<String> = super::document::headings(&snap.body)
            .into_iter()
            .map(|h| h.title)
            .collect();
        if !titles.is_empty() {
            let outline = titles.join(" · ");
            body.push_str(&format!(
                "sections: {}\n",
                crate::chunk::prefix(&outline, 600)
            ));
        }
        (body, parts)
    } else {
        let mut body = snap.body.trim_end().to_owned();
        body.push('\n');
        (body, Vec::new())
    };
    for (name, value) in &snap.fields {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(n) if name == "parent" => format!("note-{n}"),
            other => other.to_string(),
        };
        body.push_str(&format!("{name}: {text}\n"));
    }
    if let Some(external_id) = &snap.external_id {
        body.push_str(&format!("external_id: {external_id}\n"));
    }
    if !snap.labels.is_empty() {
        body.push_str(&format!("labels: {}\n", snap.labels.join(", ")));
    }
    for link in snap
        .links
        .iter()
        .filter(|link| !(document && super::document::derived(&link.kind)))
    {
        // Code and file anchors name the file without revision and lines, so advancing or
        // re-pointing an anchor does not change the embedded text.
        let target = match (link.target_type, &link.repo, &link.path) {
            (TargetType::Code | TargetType::File, Some(repo), Some(path)) => {
                format!("{repo}:{path}")
            }
            _ => link.target.clone(),
        };
        body.push_str(&format!("{} {target}\n", link.kind));
    }
    let field = |name: &str| {
        snap.fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Projection {
        id: snap.id,
        meta: NoteMeta {
            category: snap.category.clone(),
            state: snap.state.clone(),
            confirmed: snap.confirmed_at.is_some(),
            status: field("status"),
            strength: field("strength"),
            globs: snap
                .links
                .iter()
                .filter(|link| link.target_type == TargetType::PathGlob)
                .map(|link| link.target.clone())
                .collect(),
            seq,
            author: snap.author.display(),
            date: super::date(snap.updated_at),
            stale: super::stale::visible(snap.stale_reason.as_deref()),
        },
        links: snap.links.clone(),
        title: snap.title.clone(),
        body,
        repo: snap.repo.clone(),
        verified_at: field("verified_at"),
        external_id: snap.external_id.clone(),
        updated_at: snap.updated_at,
        parts,
    }
}

/// Live notes to project and the `(id, seq)` marks to record once the index commits.
#[derive(Debug, Default)]
pub struct Plan {
    /// Live notes to (re)project.
    pub live: Vec<Projection>,
    /// Every dirty general note, live or not, at the sequence read.
    pub marks: Vec<(i64, i64)>,
}

/// Plan a full or dirty refresh from one snapshot of general notes.
pub fn plan(notes: &Connection, dirty_only: bool) -> Result<Plan> {
    let tx = notes.unchecked_transaction()?;
    let sql = if dirty_only {
        "SELECT id,seq,state,projected_seq<seq FROM notes WHERE space_slot=1 AND projected_seq<seq ORDER BY id"
    } else {
        "SELECT id,seq,state,projected_seq<seq FROM notes
         WHERE space_slot=1 AND (projected_seq<seq OR state IN ('active','unverified')) ORDER BY id"
    };
    let rows: Vec<(i64, i64, String, bool)> = tx
        .prepare(sql)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut plan = Plan::default();
    for (id, seq, state, dirty) in rows {
        if dirty {
            plan.marks.push((id, seq));
        }
        if State::parse(&state).is_some_and(State::live)
            && let Some(snap) = snapshot(&tx, id)?
        {
            plan.live.push(render(&snap, seq));
        }
    }
    tx.finish()?;
    Ok(plan)
}

/// Record projected sequences only for unchanged general notes.
pub fn mark(notes: &Connection, marks: &[(i64, i64)]) -> Result<()> {
    if marks.is_empty() {
        return Ok(());
    }
    let tx = notes.unchecked_transaction()?;
    {
        let mut update = tx.prepare_cached(
            "UPDATE notes SET projected_seq=?2 WHERE id=?1 AND space_slot=1 AND seq=?2 AND projected_seq<?2",
        )?;
        for (id, seq) in marks {
            update.execute(params![id, seq])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn upsert_node(tx: &Connection, staged: bool, note: &Projection) -> Result<i64> {
    let sql = if staged {
        "INSERT INTO nodes(id,ref,kind,repo,title,body)
         VALUES((SELECT id FROM main.nodes WHERE ref=?1),?1,?2,?3,?4,?5)
         ON CONFLICT(ref) DO UPDATE SET kind=excluded.kind,repo=excluded.repo,
           title=excluded.title,body=excluded.body RETURNING id"
    } else {
        "INSERT INTO nodes(ref,kind,repo,title,body) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(ref) DO UPDATE SET kind=excluded.kind,repo=excluded.repo,
           title=excluded.title,body=excluded.body RETURNING id"
    };
    Ok(tx.prepare_cached(sql)?.query_row(
        params![
            note.reference(),
            format!("note:{}", note.meta.category),
            note.repo,
            note.title,
            serde_json::to_string(&note.meta)?
        ],
        |r| r.get(0),
    )?)
}

/// Find the graph node a link points to, preferring the anchored revision.
fn target_node(tx: &Connection, link: &LinkRow) -> Result<Option<i64>> {
    let by_ref = |reference: &str| -> Result<Option<i64>> {
        Ok(tx
            .prepare_cached("SELECT id FROM nodes WHERE ref=?")?
            .query_row([reference], |r| r.get(0))
            .optional()?)
    };
    let file = || -> Result<Option<i64>> {
        Ok(tx
            .prepare_cached(
                "SELECT id FROM nodes WHERE repo=? AND path=? AND kind='file' ORDER BY rev IS NOT ?, id LIMIT 1",
            )?
            .query_row(params![link.repo, link.path, link.rev], |r| r.get(0))
            .optional()?)
    };
    Ok(match link.target_type {
        TargetType::Note | TargetType::Commit | TargetType::Report | TargetType::Pool => {
            by_ref(&link.target)?
        }
        TargetType::Symbol => tx
            .prepare_cached(
                "SELECT id FROM nodes WHERE symbol_key=? ORDER BY rev IS NOT ?, id LIMIT 1",
            )?
            .query_row(params![link.symbol_key, link.rev], |r| r.get(0))
            .optional()?,
        TargetType::Code => {
            let symbol = match &link.symbol_key {
                Some(key) => tx
                    .prepare_cached(
                        "SELECT id FROM nodes WHERE symbol_key=? AND repo=? AND path=?
                         ORDER BY rev IS NOT ?, id LIMIT 1",
                    )?
                    .query_row(params![key, link.repo, link.path, link.rev], |r| r.get(0))
                    .optional()?,
                None => None,
            };
            match symbol {
                Some(id) => Some(id),
                None => file()?,
            }
        }
        TargetType::File => file()?,
        TargetType::PathGlob | TargetType::Url => None,
    })
}

/// Write note nodes and link edges into the (staged or live) graph and return the
/// chunk-to-node bindings.
pub fn stage_graph(tx: &Transaction<'_>, notes: &[Projection]) -> Result<Vec<(String, i64)>> {
    let staged: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE name='graph_sequence')",
        [],
        |r| r.get(0),
    )?;
    let mut nodes = Vec::with_capacity(notes.len());
    let mut bindings = Vec::with_capacity(notes.len());
    for note in notes {
        let id = upsert_node(tx, staged, note)?;
        tx.prepare_cached("DELETE FROM edges WHERE src=? AND type LIKE 'note\\_%' ESCAPE '\\'")?
            .execute([id])?;
        nodes.push(id);
        bindings.push((note.reference(), id));
        for part in &note.parts {
            bindings.push((part.reference.clone(), id));
        }
    }
    for (note, src) in notes.iter().zip(&nodes) {
        for (n, link) in note.links.iter().enumerate() {
            if let Some(dst) = target_node(tx, link)?.filter(|dst| dst != src) {
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO edges(src,dst,type,confidence,evidence) VALUES(?,?,?,1.0,?)",
                )?
                .execute(params![
                    src,
                    dst,
                    format!("note_{}", link.kind),
                    format!("{} link {}", note.reference(), n + 1)
                ])?;
            }
        }
    }
    Ok(bindings)
}

/// Outcome of one fast-path projection.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FastPath {
    /// Live notes (re)projected.
    pub projected: usize,
    /// Notes removed from the index.
    pub removed: usize,
    /// Vectors written.
    pub embedded: usize,
}

/// Project dirty notes in one short `IMMEDIATE` transaction on the main index. Embedding
/// runs before the transaction. Nothing is written and the generation is unchanged when no
/// note is dirty.
pub fn fast_path(
    index: &mut Connection,
    notes: &Connection,
    embedder: Option<&dyn Embedder>,
) -> Result<FastPath> {
    let plan = plan(notes, true)?;
    if plan.marks.is_empty() {
        return Ok(FastPath::default());
    }
    let chunks: Vec<Chunk> = plan.live.iter().flat_map(Projection::chunks).collect();
    // Only chunks whose embedding input changed need a vector; a flag or status change
    // keeps the text.
    let mut previous = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let digest: Option<Option<Vec<u8>>> = index
            .prepare_cached("SELECT input_digest FROM chunks WHERE ref=?")?
            .query_row([&chunk.reference], |r| r.get(0))
            .optional()?;
        let current = crate::refresh::input_digest(chunk);
        let has_vector: bool = index
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM chunks c JOIN embeddings e ON e.chunk_id=c.id WHERE c.ref=?)",
            )?
            .query_row([&chunk.reference], |r| r.get(0))?;
        previous.push(has_vector && digest.flatten().as_deref() == Some(current.as_slice()));
    }
    let pending: Vec<usize> = (0..chunks.len()).filter(|i| !previous[*i]).collect();
    let model = crate::store::meta(index, "embedding_fingerprint")?
        .and_then(|json| serde_json::from_str::<Fingerprint>(&json).ok());
    let vectors = match (embedder, model) {
        (Some(client), Some(model))
            if &model.provider == client.provider() && !pending.is_empty() =>
        {
            let inputs: Vec<String> = pending
                .iter()
                .map(|i| crate::refresh::embedding_input(&chunks[*i]))
                .collect();
            match client.embed(&inputs) {
                Ok(response)
                    if response.vectors.len() == inputs.len()
                        && response
                            .vectors
                            .iter()
                            .all(|v| v.len() == model.provider.dimensions) =>
                {
                    Some((model.model_id()?, response.vectors))
                }
                Ok(_) => {
                    eprintln!(
                        "note embedding returned an unexpected shape; notes stay lexical until the next refresh"
                    );
                    None
                }
                Err(error) => {
                    eprintln!(
                        "note embedding failed; notes stay lexical until the next refresh: {error:#}"
                    );
                    None
                }
            }
        }
        _ => None,
    };
    let tx = index.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let live: BTreeSet<i64> = plan.live.iter().map(|note| note.id).collect();
    let mut report = FastPath::default();
    for (id, _) in &plan.marks {
        let reference = format!("note-{id}");
        // Section chunks `note-N#…` sort between `note-N#` and `note-N$`.
        let sections = (format!("{reference}#"), format!("{reference}$"));
        if !live.contains(id) {
            let removed = tx.execute("DELETE FROM chunks WHERE ref=?", [&reference])?;
            tx.execute(
                "DELETE FROM chunks WHERE ref>=? AND ref<?",
                params![sections.0, sections.1],
            )?;
            tx.execute("DELETE FROM nodes WHERE ref=?", [&reference])?;
            report.removed += removed;
        } else {
            let kept: Vec<&str> = chunks
                .iter()
                .map(|chunk| chunk.reference.as_str())
                .filter(|r| r.starts_with(&sections.0))
                .collect();
            let stored: Vec<String> = tx
                .prepare_cached("SELECT ref FROM chunks WHERE ref>=? AND ref<?")?
                .query_map(params![sections.0, sections.1], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for old in stored.iter().filter(|old| !kept.contains(&old.as_str())) {
                tx.execute("DELETE FROM chunks WHERE ref=?", [old])?;
            }
        }
    }
    let mut ids = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let digest = crate::refresh::input_digest(chunk);
        let previous: Option<Option<Vec<u8>>> = tx
            .prepare_cached("SELECT input_digest FROM chunks WHERE ref=?")?
            .query_row([&chunk.reference], |r| r.get(0))
            .optional()?;
        let id: i64 = tx
            .prepare_cached(
                "INSERT INTO chunks(ref,source,role,repo,first_line,last_line,date,title,body,input_digest)
                 VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(ref) DO UPDATE SET source=excluded.source,
                 role=excluded.role,repo=excluded.repo,first_line=excluded.first_line,last_line=excluded.last_line,
                 date=excluded.date,title=excluded.title,body=excluded.body,input_digest=excluded.input_digest
                 RETURNING id",
            )?
            .query_row(
                params![
                    chunk.reference,
                    chunk.source.as_str(),
                    chunk.role,
                    chunk.repo,
                    chunk.lines.first as i64,
                    chunk.lines.last as i64,
                    chunk.date,
                    chunk.title,
                    chunk.body,
                    digest.as_slice()
                ],
                |r| r.get(0),
            )?;
        if previous.flatten().as_deref() != Some(digest.as_slice()) {
            tx.execute("DELETE FROM embeddings WHERE chunk_id=?", [id])?;
        }
        ids.push(id);
    }
    if let Some((model_id, vectors)) = &vectors {
        crate::refresh::write_vectors(&tx, model_id, pending.iter().map(|i| ids[*i]), vectors)?;
        report.embedded = vectors.len();
    }
    let bindings: std::collections::BTreeMap<String, i64> =
        stage_graph(&tx, &plan.live)?.into_iter().collect();
    for (chunk, id) in chunks.iter().zip(&ids) {
        let (Some(node), chunk) = (bindings.get(&chunk.reference), id) else {
            continue;
        };
        tx.execute("DELETE FROM chunk_nodes WHERE chunk_id=?", [chunk])?;
        tx.execute(
            "INSERT OR IGNORE INTO chunk_nodes(chunk_id,node_id) VALUES(?,?)",
            params![chunk, node],
        )?;
    }
    report.projected = plan.live.len();
    crate::store::mark_generation(&tx)?;
    tx.commit()?;
    mark(notes, &plan.marks)?;
    Ok(report)
}

/// Render the index snapshot's footer. Resident requests must use
/// [`attached_live`] to check for withdrawals since publication.
pub fn attached(
    index: &Connection,
    shown: &[String],
    exclude: &BTreeSet<String>,
) -> Result<Option<String>> {
    attached_if(index, shown, exclude, |_| Ok(true))
}

/// Return at most two active General recommendations on shown code. Missing
/// notes storage disables the footer while leaving code evidence available.
pub fn attached_live(
    index: &Connection,
    notes: Option<&Connection>,
    shown: &[String],
    exclude: &BTreeSet<String>,
) -> Result<Option<String>> {
    let Some(notes) = notes else {
        return Ok(None);
    };
    attached_if(index, shown, exclude, |reference| {
        super::read::recommendable(Some(notes), reference, false)
    })
}

/// Check bounded graph and glob candidates before spending the two footer
/// slots or the 300-byte budget.
fn attached_if(
    index: &Connection,
    shown: &[String],
    exclude: &BTreeSet<String>,
    eligible: impl Fn(&str) -> Result<bool>,
) -> Result<Option<String>> {
    let mut found: Vec<(String, String, NoteMeta)> = Vec::new();
    let mut add = |reference: String, title: String, meta: NoteMeta| {
        if !exclude.contains(&reference)
            && !meta.unverified()
            && !found.iter().any(|(known, _, _)| *known == reference)
        {
            found.push((reference, title, meta));
        }
    };
    let mut stmt = index.prepare_cached(
        "SELECT DISTINCT n.ref,n.title,n.body,e.type FROM nodes t
         JOIN edges e ON e.dst=t.id AND e.type LIKE 'note\\_%' ESCAPE '\\'
         JOIN nodes n ON n.id=e.src
         LEFT JOIN spans s ON s.node_id=t.id
         WHERE t.repo=? AND t.path=? AND n.kind IN ('note:gotcha','note:convention','note:decision')
           AND (t.kind='file' OR ?3 IS NULL OR (s.first_line<=?4 AND s.last_line>=?3))
         ORDER BY n.id DESC LIMIT 8",
    )?;
    let mut paths = Vec::new();
    for reference in shown {
        let Ok(file) = FileRef::parse(reference) else {
            continue;
        };
        paths.push(format!("{}:{}", file.repo, file.path));
        let (first, last) = file.lines.map_or((None, None), |l| {
            (Some(l.first as i64), Some(l.last as i64))
        });
        let rows: Vec<(String, String, Option<String>, String)> = stmt
            .query_map(params![file.repo, file.path, first, last], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (reference, title, body, kind) in rows {
            let Some(meta) = NoteMeta::parse(body.as_deref()) else {
                continue;
            };
            let relevant = match meta.category.as_str() {
                "decision" => kind == "note_affects" && meta.status.as_deref() == Some("accepted"),
                _ => true,
            };
            if relevant {
                add(reference, title, meta);
            }
        }
    }
    if !paths.is_empty() {
        let conventions: Vec<(String, String, Option<String>)> = index
            .prepare_cached(
                "SELECT ref,title,body FROM nodes WHERE kind='note:convention' ORDER BY id DESC LIMIT 200",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (reference, title, body) in conventions {
            let Some(meta) = NoteMeta::parse(body.as_deref()) else {
                continue;
            };
            let matches = meta.globs.iter().any(|scope| {
                let Some((repo, glob)) = scope.split_once(':') else {
                    return false;
                };
                globset::Glob::new(glob).is_ok_and(|glob| {
                    let glob = glob.compile_matcher();
                    paths.iter().any(|path| {
                        path.split_once(':')
                            .is_some_and(|(r, p)| r == repo && glob.is_match(p))
                    })
                })
            });
            if matches {
                add(reference, title, meta);
            }
        }
    }
    if found.is_empty() {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let mut used = "Notes on shown code: ".len();
    for (reference, title, meta) in found {
        if !eligible(&reference)? {
            continue;
        }
        let kind = match (&meta.category[..], &meta.strength) {
            ("convention", Some(strength)) => format!("convention ({strength})"),
            (category, _) => category.to_owned(),
        };
        let head = format!("{reference} {kind} \"");
        let room = 145usize.saturating_sub(head.len() + 1);
        let mut short = crate::chunk::prefix(&title, room).to_owned();
        if short.len() < title.len() {
            short.push('…');
        }
        let title = short;
        let part = format!("{head}{title}\"");
        if used + part.len() + 3 > 300 {
            break;
        }
        used += part.len() + 3;
        parts.push(part);
        if parts.len() == 2 {
            break;
        }
    }
    Ok((!parts.is_empty()).then(|| format!("Notes on shown code: {}\n", parts.join(" · "))))
}
