//! Note reads: per-category lists, `show note-N`, the journal, the status line and the
//! search fresh lane.

use std::{collections::BTreeSet, fmt::Write as _};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    CATEGORIES, NoteError, State, category, category_names, dependencies, experiment,
    project::{NoteMeta, render},
    write::snapshot,
};

/// Filters of `memory_note_list`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ListQuery {
    /// One category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// `active` (default), `unverified`, `stale`, `superseded`, `forgotten` or `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Status field of decisions, todos and tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task assignee (exact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Parent task (`note-N`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// One label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Author id, kind or model substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Member repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Notes anchored inside a file or span: `repo@rev:path[:A-B]`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Full-text query within notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Tracker id, matched exactly (ASCII case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Changed on or after `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// `updated` (default), `created` or `stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Structured experiment selection and local comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<experiment::Filter>,
    /// Page size, 1 through 20 (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One listed note.
#[derive(Debug, Clone, Serialize)]
pub struct ListItem {
    /// `note-N`.
    pub id: String,
    /// Category.
    pub category: String,
    /// State.
    pub state: String,
    /// Title.
    pub title: String,
    /// Last change date.
    pub updated: String,
    /// Author display.
    pub author: String,
    /// Labels.
    pub labels: Vec<String>,
    /// Status field, when the category has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Tracker id such as `AB-225`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Current unresolved dependency warnings, independent of lifecycle state.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<dependencies::Warning>,
    /// Evidence for the metric selected by the experiment filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric: Option<experiment::SelectedMetric>,
    /// Local review against the requested reference experiment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<experiment::Comparison>,
    /// Disagreements found among related live experiments on a list page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub experiment_conflicts: Vec<experiment::Comparison>,
    /// Stale reason, when a refresh flagged the note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

/// One list page. Presentation text is rendered by the front end from these fields.
#[derive(Debug, Clone, Serialize)]
pub struct ListPage {
    /// Workspace name.
    #[serde(skip)]
    pub workspace: String,
    /// The category filter, when one was given.
    #[serde(skip)]
    pub category: Option<String>,
    /// The state filter in effect (`active` by default).
    #[serde(skip)]
    pub state: String,
    /// Zero-based position of the first item.
    #[serde(skip)]
    pub offset: usize,
    /// Structured experiment selection used on this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment: Option<experiment::Filter>,
    /// Items on this page.
    pub items: Vec<ListItem>,
    /// Matching notes in total.
    pub total: usize,
    /// Cursor for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// List one page of notes. `cursor` is the offset from an earlier page.
/// An experiment list without a comparison reference includes up to two discovered
/// disagreements per listed run.
pub fn list(
    conn: &Connection,
    query: &ListQuery,
    cursor: Option<&str>,
    workspace: &str,
) -> Result<ListPage> {
    let category_name = query
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    // Keep comparison snapshots, applicable filters, counts and page items in one read view.
    let consistent = ((query.experiment.is_some() || category_name == Some(experiment::CATEGORY))
        && conn.is_autocommit())
    .then(|| conn.unchecked_transaction())
    .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    let comparison = if let Some(filter) = &query.experiment {
        if category_name.is_some_and(|name| name != experiment::CATEGORY) {
            return Err(NoteError::invalid(
                "experiment",
                "this filter selects the experiment category",
            )
            .into());
        }
        filter
            .compare_id()?
            .map(|id| experiment::comparison_origin(conn, workspace, id))
            .transpose()?
    } else {
        None
    };
    let category_name = category_name.or(query.experiment.as_ref().map(|_| experiment::CATEGORY));
    if let Some(name) = category_name {
        let spec = category(name).ok_or_else(|| {
            NoteError::invalid("category", format!("use one of {}", category_names()))
        })?;
        clauses.push(format!("n.category={}", bind(spec.name.to_owned().into())));
    }
    let state = query.state.as_deref().unwrap_or("active").trim();
    match state {
        "all" => {}
        "stale" => clauses.push("n.stale_since IS NOT NULL".into()),
        "needs_recheck" => {
            clauses.push(format!("n.workspace={}", bind(workspace.to_owned().into())));
            clauses.push("n.state IN ('active','unverified')".into());
            clauses.push(dependencies::affected_clause());
        }
        other if State::parse(other).is_some() => {
            clauses.push(format!("n.state={}", bind(other.to_owned().into())));
        }
        _ => {
            return Err(NoteError::invalid(
                "state",
                "use active, unverified, stale, needs_recheck, superseded, forgotten or all",
            )
            .into());
        }
    }
    if category_name == Some(experiment::CATEGORY) {
        clauses.push(format!("n.workspace={}", bind(workspace.to_owned().into())));
        if state == "active" {
            clauses.push("n.stale_since IS NULL".to_owned());
            clauses.push(format!("NOT {}", dependencies::affected_clause()));
        }
        if let Some(filter) = &query.experiment {
            let fields = filter.clauses(comparison.as_ref(), &mut bind);
            if !fields.is_empty() {
                clauses.push(format!(
                    "EXISTS(SELECT 1 FROM note_experiment e WHERE e.note_id=n.id AND {})",
                    fields.join(" AND ")
                ));
            }
        }
    }
    for (field, value) in [("status", &query.status), ("assignee", &query.assignee)] {
        let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        let tables: Vec<String> = CATEGORIES
            .iter()
            .filter(|c| c.field(field).is_some())
            .filter(|c| category_name.is_none_or(|name| name == c.name))
            .map(|c| {
                format!(
                    "EXISTS(SELECT 1 FROM {} e WHERE e.note_id=n.id AND e.\"{field}\"={})",
                    c.table(),
                    bind(value.to_owned().into())
                )
            })
            .collect();
        if tables.is_empty() {
            return Err(NoteError::invalid(field, "this category has no such field").into());
        }
        clauses.push(format!("({})", tables.join(" OR ")));
    }
    if let Some(parent) = query.parent.as_deref() {
        let id = super::note_id(parent)?;
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM note_task e WHERE e.note_id=n.id AND e.parent={})",
            bind(id.into())
        ));
    }
    if let Some(label) = query
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label={})",
            bind(label.to_ascii_lowercase().into())
        ));
    }
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        let at = bind(author.to_owned().into());
        clauses.push(format!(
            "(instr(coalesce(n.author_id,''),{at})>0 OR n.author_kind={at} OR instr(coalesce(n.author_model,''),{at})>0)"
        ));
    }
    if let Some(repo) = query
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        clauses.push(format!("n.repo={}", bind(repo.to_owned().into())));
    }
    if let Some(reference) = query.reference.as_deref() {
        let file = crate::reference::FileRef::parse(reference.trim()).map_err(|_| {
            NoteError::invalid("ref", "expected repo@rev:path or repo@rev:path:A-B")
        })?;
        let mut clause = format!(
            "EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo={} AND k.path={}",
            bind(file.repo.to_owned().into()),
            bind(file.path.to_owned().into())
        );
        if let Some(lines) = file.lines {
            clause.push_str(&format!(
                " AND (k.first_line IS NULL OR (k.first_line<={} AND k.last_line>={}))",
                bind((lines.last as i64).into()),
                bind((lines.first as i64).into())
            ));
        }
        clause.push(')');
        clauses.push(clause);
    }
    if let Some(external_id) = query
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        clauses.push(format!(
            "n.external_id={} COLLATE NOCASE",
            bind(external_id.to_owned().into())
        ));
    }
    if let Some(since) = query.since.as_deref() {
        let at = super::parse_date(since.trim())
            .ok_or_else(|| NoteError::invalid("since", "expected YYYY-MM-DD"))?;
        clauses.push(format!("n.updated_at>={}", bind(at.into())));
    }
    if let Some(text) = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        let expression = super::terms(text)
            .into_iter()
            .take(32)
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        if expression.is_empty() {
            return Err(
                NoteError::invalid("query", "needs a word of three or more characters").into(),
            );
        }
        clauses.push(format!(
            "n.id IN (SELECT rowid FROM notes_fts WHERE notes_fts MATCH {})",
            bind(expression.into())
        ));
    }
    let order = match query.sort.as_deref().unwrap_or("updated") {
        "updated" => "n.updated_at DESC, n.id DESC",
        "created" => "n.created_at DESC, n.id DESC",
        "stale" => "n.stale_since IS NULL, n.stale_since, n.id",
        _ => return Err(NoteError::invalid("sort", "use updated, created or stale").into()),
    };
    let limit = query.limit.unwrap_or(10);
    if !(1..=20).contains(&limit) {
        return Err(NoteError::invalid("limit", "choose 1 through 20").into());
    }
    let offset: usize = match cursor {
        Some(cursor) => cursor
            .strip_prefix('o')
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| NoteError::invalid("cursor", "use the cursor of the previous page"))?,
        None => 0,
    };
    let filter = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM notes n {filter}"),
        rusqlite::params_from_iter(values.iter()),
        |r| r.get(0),
    )?;
    let total = usize::try_from(total)?;
    let ids: Vec<i64> = conn
        .prepare(&format!(
            "SELECT n.id FROM notes n {filter} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
        ))?
        .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let reference_warnings = comparison
        .as_ref()
        .map(|origin| super::dependencies::warning_lines(conn, origin.id))
        .transpose()?
        .unwrap_or_default();
    let mut discovery = experiment::Discovery::default();
    let mut items = Vec::new();
    for id in ids {
        if let Some(snap) = snapshot(conn, id)? {
            let metric = query
                .experiment
                .as_ref()
                .and_then(|filter| filter.metric.as_ref())
                .map(|filter| experiment::SelectedMetric::load(&snap, filter))
                .transpose()?
                .flatten();
            let review = comparison
                .as_ref()
                .map(|origin| {
                    let candidate_warnings = super::dependencies::warning_lines(conn, snap.id)?;
                    experiment::Comparison::between(
                        origin,
                        &reference_warnings,
                        &snap,
                        &candidate_warnings,
                    )
                })
                .transpose()?;
            let conflicts = if category_name == Some(experiment::CATEGORY) && comparison.is_none() {
                discovery.for_run(conn, &snap, 2)?
            } else {
                Vec::new()
            };
            let mut item = item(conn, snap)?;
            item.metric = metric;
            item.comparison = review;
            item.experiment_conflicts = conflicts;
            items.push(item);
        }
    }
    let end = offset + items.len();
    let cursor = (end < total).then(|| format!("o{end}"));
    Ok(ListPage {
        workspace: workspace.to_owned(),
        category: category_name.map(str::to_owned),
        state: state.to_owned(),
        offset,
        experiment: query.experiment.clone(),
        items,
        total,
        cursor,
    })
}

/// The list entry of a note.
fn item(conn: &Connection, snap: super::write::Snapshot) -> Result<ListItem> {
    let field = |name: &str| {
        snap.fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Ok(ListItem {
        dependency_warnings: dependencies::warnings(conn, snap.id, Some(snap.revision))?,
        id: format!("note-{}", snap.id),
        status: field("status"),
        priority: field("priority"),
        external_id: snap.external_id.clone(),
        updated: super::date(snap.updated_at),
        author: snap.author.display(),
        category: snap.category,
        state: snap.state,
        title: snap.title,
        labels: snap.labels,
        metric: None,
        comparison: None,
        experiment_conflicts: Vec::new(),
        stale: snap.stale_reason,
    })
}

/// Live notes of the workspace whose tracker id is exactly `text` (ASCII case-insensitive),
/// for search to name first. Empty unless `text` has the shape of a tracker id.
pub fn by_external_id(conn: &Connection, workspace: &str, text: &str) -> Result<Vec<ListItem>> {
    let text = text.trim();
    if !super::write::valid_external_id(text) {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = conn
        .prepare_cached(
            "SELECT id FROM notes WHERE workspace=?1 AND external_id=?2 COLLATE NOCASE
               AND state IN ('active','unverified') ORDER BY id LIMIT 3",
        )?
        .query_map(params![workspace, text], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(snap) = snapshot(conn, id)? {
            out.push(item(conn, snap)?);
        }
    }
    Ok(out)
}

/// Full detail of one note: fields, links with status, revisions and supersede chain.
pub fn show(
    conn: &Connection,
    id: i64,
    labels: Option<&crate::reference::Labels>,
) -> Result<String> {
    let snap = snapshot(conn, id)?.ok_or_else(|| NoteError::not_found(id))?;
    let mut out = String::new();
    if snap.category == super::document::CATEGORY {
        super::document::show_head(conn, &snap, &mut out)?;
        explicit_links(&snap, labels, &mut out);
        history(conn, &snap, &mut out)?;
        return Ok(out);
    }
    let _ = writeln!(
        out,
        "note-{id} · {} · {} · rev {} · {}",
        snap.category, snap.state, snap.revision, snap.workspace
    );
    let _ = writeln!(out, "title: {}", snap.title);
    dependencies::write_warnings(&mut out, conn, (&snap).into())?;
    let verified = if snap.author.verified {
        "verified"
    } else {
        "unverified attribution"
    };
    let mut by = format!(
        "by {} ({}, {verified}",
        snap.author.display(),
        snap.author.kind
    );
    if let Some(client) = &snap.author.client {
        by.push_str(&format!(", client {client}"));
    }
    let _ = writeln!(
        out,
        "{by}) · created {} · updated {}",
        super::date(snap.created_at),
        super::date(snap.updated_at)
    );
    if let Some(repo) = &snap.repo {
        let _ = writeln!(out, "repo: {repo}");
    }
    if let Some(external_id) = &snap.external_id {
        let _ = writeln!(out, "external_id: {external_id}");
    }
    if let Some(reason) = &snap.unverified_reason {
        let _ = writeln!(out, "unverified: {reason}");
    }
    if let Some(reason) = &snap.stale_reason {
        let since = snap
            .stale_since
            .map(|at| format!(" since {}", super::date(at)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "STALE {reason}{since}; re-anchor with memory_note_update add_links or forget the note"
        );
    }
    for (name, value) in &snap.fields {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(n) if name == "parent" => format!("note-{n}"),
            other => other.to_string(),
        };
        let _ = writeln!(out, "{name}: {text}");
    }
    if !snap.labels.is_empty() {
        let _ = writeln!(out, "labels: {}", snap.labels.join(", "));
    }
    out.push_str(&super::document::backlinks_line(conn, id)?);
    let _ = writeln!(out, "\n{}\n", snap.body.trim_end());
    explicit_links(&snap, labels, &mut out);
    dependencies::write_links(&mut out, conn, (&snap).into())?;
    history(conn, &snap, &mut out)?;
    Ok(out)
}

/// The `Links` block of `memory_show`: every link of a note, or a document's own `about`
/// and `see` links (its body links are summarized by the document head).
fn explicit_links(
    snap: &super::write::Snapshot,
    labels: Option<&crate::reference::Labels>,
    out: &mut String,
) {
    let document = snap.category == super::document::CATEGORY;
    let links: Vec<_> = snap
        .links
        .iter()
        .filter(|link| !(document && super::document::derived(&link.kind)))
        .collect();
    if !links.is_empty() {
        let _ = writeln!(out, "Links");
        for link in links {
            let target = match (labels, &link.repo, &link.rev, &link.path) {
                (Some(labels), Some(repo), Some(rev), Some(path))
                    if matches!(
                        link.target_type,
                        super::TargetType::Code | super::TargetType::File
                    ) =>
                {
                    labels.display(
                        &crate::reference::FileRef {
                            repo,
                            rev,
                            path,
                            lines: link.first_line.zip(link.last_line).map(|(a, b)| {
                                crate::reference::Lines {
                                    first: a as usize,
                                    last: b as usize,
                                }
                            }),
                            part: None,
                        }
                        .to_string(),
                    )
                }
                _ => link.target.clone(),
            };
            let symbol = link
                .symbol_key
                .as_deref()
                .map(|key| format!(" symbol {key}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {} {target} ({}){symbol}", link.kind, link.status);
            if let Some(excerpt) = &link.anchor_excerpt {
                for line in excerpt.lines() {
                    let _ = writeln!(out, "    | {line}");
                }
            }
        }
    }
}

/// Revisions, supersede chain, similar notes and journal lines of `memory_show`.
fn history(conn: &Connection, snap: &super::write::Snapshot, out: &mut String) -> Result<()> {
    let id = snap.id;
    let revisions: Vec<(i64, i64, String)> = conn
        .prepare_cached(
            "SELECT revision,at,actor FROM note_revisions WHERE note_id=? ORDER BY revision DESC LIMIT 8",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !revisions.is_empty() {
        let list: Vec<_> = revisions
            .iter()
            .map(|(rev, at, actor)| format!("r{rev} {} {actor}", super::date(*at)))
            .collect();
        let _ = writeln!(out, "Revisions: {}", list.join(" · "));
    }
    if let Some(next) = snap.superseded_by {
        let _ = writeln!(out, "Superseded by note-{next}");
    }
    let older: Vec<i64> = conn
        .prepare_cached("SELECT id FROM notes WHERE superseded_by=? ORDER BY id")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if !older.is_empty() {
        let list: Vec<_> = older.iter().map(|o| format!("note-{o}")).collect();
        let _ = writeln!(out, "Supersedes {}", list.join(", "));
    }
    let similar: Vec<(i64, f64)> = conn
        .prepare_cached(
            "SELECT CASE WHEN a=?1 THEN b ELSE a END,score FROM note_similar WHERE a=?1 OR b=?1
             ORDER BY score DESC LIMIT 3",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !similar.is_empty() {
        let list: Vec<_> = similar
            .iter()
            .map(|(other, score)| format!("note-{other} {score:.2}"))
            .collect();
        let _ = writeln!(out, "Similar: {}", list.join(" · "));
    }
    let journal: Vec<(i64, String, i64, String)> = conn
        .prepare_cached(
            "SELECT id,op,at,batch_id FROM note_journal WHERE note_id=? ORDER BY id DESC LIMIT 4",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !journal.is_empty() {
        let list: Vec<_> = journal
            .iter()
            .map(|(entry, op, at, batch)| format!("j{entry} {op} {} {batch}", super::date(*at)))
            .collect();
        let _ = writeln!(out, "Journal: {}", list.join(" · "));
    }
    Ok(())
}

/// `id, batch, at, op, note, reason, actor kind, undone by` of one journal entry.
type JournalRow = (
    i64,
    String,
    i64,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Journal entries, newest first, optionally for one batch or note.
pub fn journal(
    conn: &Connection,
    batch: Option<&str>,
    note: Option<i64>,
    limit: usize,
) -> Result<String> {
    let rows: Vec<JournalRow> = conn
        .prepare(
            "SELECT j.id,j.batch_id,j.at,j.op,j.note_id,j.reason,b.actor_kind,b.undone_by
             FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
             WHERE (?1 IS NULL OR j.batch_id=?1) AND (?2 IS NULL OR j.note_id=?2)
             ORDER BY j.id DESC LIMIT ?3",
        )?
        .query_map(params![batch, note, limit as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("No journal entries.\n");
    }
    for (id, batch, at, op, note, reason, actor, undone) in rows {
        let _ = write!(
            out,
            "j{id} {batch} {} {op} note-{note} by {}",
            super::date(at),
            actor.unwrap_or_default()
        );
        if let Some(reason) = reason {
            let _ = write!(out, " · {reason}");
        }
        if let Some(by) = undone {
            let _ = write!(out, " · undone by {by}");
        }
        out.push('\n');
    }
    Ok(out)
}

/// One `memory_status` line.
pub fn status_line(conn: &Connection) -> Result<String> {
    let counts: Vec<(String, i64)> = conn
        .prepare(
            "SELECT category,count(*) FROM notes WHERE state IN ('active','unverified')
             GROUP BY category ORDER BY category",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let live: i64 = counts.iter().map(|(_, n)| n).sum();
    let (unverified, oldest): (i64, Option<i64>) = conn.query_row(
        "SELECT count(*),min(updated_at) FROM notes WHERE state='unverified'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let stale: i64 = conn.query_row(
        "SELECT count(*) FROM notes WHERE stale_since IS NOT NULL AND state IN ('active','unverified')",
        [],
        |r| r.get(0),
    )?;
    let pending: i64 = conn.query_row(
        "SELECT count(*) FROM notes WHERE projected_seq<seq",
        [],
        |r| r.get(0),
    )?;
    let open_tasks: i64 = conn.query_row(
        "SELECT count(*) FROM note_task e JOIN notes n ON n.id=e.note_id
         WHERE n.state IN ('active','unverified') AND e.status IN ('open','in_progress','blocked')",
        [],
        |r| r.get(0),
    )?;
    // Backlog tasks are recorded wishes, not open work; reported apart from `open tasks`.
    let backlog: i64 = conn.query_row(
        "SELECT count(*) FROM note_task e JOIN notes n ON n.id=e.note_id
         WHERE n.state IN ('active','unverified') AND e.status='backlog'",
        [],
        |r| r.get(0),
    )?;
    let per: Vec<_> = counts.iter().map(|(c, n)| format!("{c} {n}")).collect();
    let mut line = format!("Notes: {live} live");
    if !per.is_empty() {
        line.push_str(&format!(" ({})", per.join(", ")));
    }
    line.push_str(&format!(" · {unverified} unverified"));
    if let Some(oldest) = oldest {
        line.push_str(&format!(" (oldest {})", super::date(oldest)));
    }
    line.push_str(&format!(" · {stale} stale · {open_tasks} open tasks"));
    if backlog > 0 {
        line.push_str(&format!(" · {backlog} backlog tasks"));
    }
    if pending > 0 {
        line.push_str(&format!(" · {pending} pending projection"));
    }
    Ok(line)
}

/// One dirty live note matched by the fresh lane.
#[derive(Debug, Clone)]
pub struct FreshNote {
    /// `note-N`.
    pub reference: String,
    /// Chunk title as the projection would store it.
    pub title: String,
    /// Chunk body as the projection would store it.
    pub body: String,
    /// Ranking metadata.
    pub meta: NoteMeta,
    /// Zero-based rank among matched dirty notes.
    pub rank: usize,
}

/// Read-your-writes overlay for search: dirty notes hide their stale projection, and dirty
/// live notes matching the query are fused in lexically.
#[derive(Debug, Clone, Default)]
pub struct Fresh {
    /// Refs whose projected rows are outdated (all dirty notes).
    pub hidden: BTreeSet<String>,
    /// Matching dirty live notes.
    pub hits: Vec<FreshNote>,
}

/// Build the fresh lane for an FTS5 expression (as produced by search).
pub fn fresh(conn: &Connection, expression: &str) -> Result<Fresh> {
    let mut out = Fresh::default();
    let dirty: Vec<i64> = conn
        .prepare_cached("SELECT id FROM notes WHERE projected_seq<seq ORDER BY id LIMIT 200")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if dirty.is_empty() {
        return Ok(out);
    }
    out.hidden = dirty.iter().map(|id| format!("note-{id}")).collect();
    if expression.is_empty() {
        return Ok(out);
    }
    let matched: Vec<(i64, i64)> = conn
        .prepare_cached(
            "SELECT n.id,n.seq FROM notes_fts f JOIN notes n ON n.id=f.rowid
             WHERE notes_fts MATCH ? AND n.projected_seq<n.seq AND n.state IN ('active','unverified')
             ORDER BY bm25(notes_fts),n.id LIMIT 8",
        )?
        .query_map([expression], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (rank, (id, seq)) in matched.into_iter().enumerate() {
        if let Some(snap) = snapshot(conn, id)? {
            let note = render(&snap, seq);
            out.hits.push(FreshNote {
                reference: note.reference(),
                title: note.chunk_title(),
                body: note.body.clone(),
                meta: note.meta,
                rank,
            });
        }
    }
    Ok(out)
}

/// The latest mutation sequence, used to key cached search pages.
pub fn stamp(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row("SELECT value FROM note_counter WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(0))
}

/// Ids of notes, for the given state filter, used by CLI helpers.
pub fn exists(conn: &Connection, id: i64) -> Result<bool> {
    Ok(
        conn.query_row("SELECT EXISTS(SELECT 1 FROM notes WHERE id=?)", [id], |r| {
            r.get(0)
        })?,
    )
}
