//! Durable source records with transactional retention and explicit removal.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::chunk::{Chunk, Origin, chunks};

/// Durable report or decision payload, already redacted before storage.
#[derive(Clone, Debug)]
pub struct Record {
    /// Source namespace, retained independently by each source.
    pub source: RecordSource,
    /// Stable source execution or decision ID.
    pub id: String,
    /// Logical agent ID, if known.
    pub agent_id: Option<String>,
    /// Source record type.
    pub kind: String,
    /// Digest supplied by the verifier, or a reconstructed payload digest for legacy imports.
    pub digest: String,
    /// Digest provenance and interpretation.
    pub digest_kind: &'static str,
    /// Source completion time in Unix seconds, when supplied.
    pub completed_at: Option<f64>,
    /// Display title.
    pub title: String,
    /// Complete verified redacted payload, or reconstructed prototype chunks.
    pub body: Arc<str>,
    /// Inferred workspace member.
    pub repo: Option<String>,
    /// Source availability or import provenance.
    pub state: RecordState,
}

/// Supported durable source namespaces.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordSource {
    /// Finished Agent Run answer.
    Report,
    /// Agent Pool decision, completion, or chat summary.
    Pool,
}

impl RecordSource {
    /// Identify the archive namespace of an agent-facing record reference.
    pub fn from_reference(reference: &str) -> Self {
        if reference.starts_with("pool-") {
            Self::Pool
        } else {
            Self::Report
        }
    }

    /// SQLite namespace string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Pool => "pool",
        }
    }
}

/// State of the verified archival copy.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub enum RecordState {
    /// Verified from the live source on the latest collection.
    Live,
    /// Source payload is no longer available from the active source.
    Retired,
    /// Reconstructed from the prototype's redacted indexed chunks.
    ImportedPrototype,
}

impl RecordState {
    /// SQLite state string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Retired => "retired",
            Self::ImportedPrototype => "imported-prototype",
        }
    }
}

/// Reconcile one successfully collected source without dropping any unobserved payload.
pub fn refresh(
    tx: &Transaction<'_>,
    source: RecordSource,
    records: &[Record],
    excluded: &BTreeSet<String>,
) -> Result<()> {
    tx.execute(
        "UPDATE source_records SET source_state='retired' WHERE source=? AND source_state='live' AND kind NOT LIKE 'conversation-%'",
        [source.as_str()],
    )?;
    for record in records {
        ensure!(
            record.source == source,
            "source refresh contained a foreign record"
        );
        if !is_excluded(record, excluded) {
            save(tx, record, true)?;
        }
    }
    Ok(())
}

/// Remove newly excluded records even when the external source is disabled.
pub fn exclude(
    tx: &Transaction<'_>,
    source: RecordSource,
    excluded: &BTreeSet<String>,
) -> Result<()> {
    for id in excluded {
        if valid_id(id) {
            remove(tx, source, id)?;
        }
    }
    Ok(())
}

/// Persist a one-time historical import without replacing live or already retained reports.
pub fn import(
    tx: &Transaction<'_>,
    records: &[Record],
    excluded: &BTreeSet<String>,
) -> Result<usize> {
    ensure!(
        crate::store::meta(tx, "prototype_reports_imported")?.is_none(),
        "prototype reports have already been imported in this workspace"
    );
    let mut count = 0;
    for record in records {
        if record.source == RecordSource::Report
            && !is_excluded(record, excluded)
            && save(tx, record, false)?
        {
            count += 1;
        }
    }
    crate::store::set_meta(tx, "prototype_reports_imported", &count.to_string())?;
    Ok(count)
}

/// Record an explicit durable deletion, also blocking later live collection and imports.
pub fn forget(tx: &Transaction<'_>, source: RecordSource, id: &str) -> Result<usize> {
    ensure!(valid_id(id), "invalid source record ID");
    tx.execute(
        "INSERT OR IGNORE INTO forgotten_records(source,external_id) VALUES(?,?)",
        params![source.as_str(), id],
    )?;
    remove(tx, source, id)
}

/// Remove both archive payloads and their indexed representations.
fn remove(tx: &Transaction<'_>, source: RecordSource, id: &str) -> Result<usize> {
    let mut query=tx.prepare_cached("SELECT external_id FROM source_records WHERE source=?1 AND (external_id=?2 OR agent_id=?2)")?;
    let mut ids = query
        .query_map(params![source.as_str(), id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    if !ids.iter().any(|entry| entry == id) {
        ids.push(id.into());
    }
    for ref_id in ids {
        tx.execute(
            "DELETE FROM chunks WHERE source=? AND ref LIKE ? ESCAPE '\\'",
            params![source.as_str(), format!("{}#%", ref_id.replace('_', "\\_"))],
        )?;
        tx.execute(
            "DELETE FROM nodes WHERE ref=? AND kind IN ('agent report','pool record')",
            [ref_id],
        )?;
    }
    Ok(tx.execute(
        "DELETE FROM source_records WHERE source=?1 AND (external_id=?2 OR agent_id=?2)",
        params![source.as_str(), id],
    )?)
}

/// Restrict external identifiers to an unambiguous single reference component.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_excluded(record: &Record, excluded: &BTreeSet<String>) -> bool {
    excluded.contains(&record.id)
        || record
            .agent_id
            .as_ref()
            .is_some_and(|id| excluded.contains(id))
}

/// Insert a record unless an explicit forget permanently suppresses it.
fn save(tx: &Transaction<'_>, record: &Record, update: bool) -> Result<bool> {
    ensure!(valid_id(&record.id), "invalid archived record ID");
    // Suppress repeated agent prose across resumed executions. Operator turns retain
    // their own source position even when their text is identical.
    if record.source == RecordSource::Report && record.kind == "conversation-agent"
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_records WHERE source='report' AND kind='conversation-agent'
              AND agent_id=? AND digest=? AND external_id<>?)",
            params![record.agent_id,record.digest,record.id], |row| row.get::<_,bool>(0),
        )?
    {
        return Ok(false);
    }
    let params = params![
        record.source.as_str(),
        record.id,
        record.agent_id,
        record.kind,
        record.digest,
        record.completed_at,
        record.state.as_str(),
        record.digest_kind,
        record.title,
        record.body.as_ref(),
        record.repo
    ];
    let sql="INSERT INTO source_records(source,external_id,agent_id,kind,digest,completed_at,source_state,digest_kind,title,body,repo)
           SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11
           WHERE NOT EXISTS(SELECT 1 FROM forgotten_records WHERE source=?1 AND (external_id=?2 OR external_id=?3))";
    let tail = if update {
        "ON CONFLICT(source,external_id) DO UPDATE SET agent_id=excluded.agent_id,kind=excluded.kind,
            digest=excluded.digest,completed_at=excluded.completed_at,source_state=excluded.source_state,
            digest_kind=excluded.digest_kind,title=excluded.title,body=excluded.body,repo=excluded.repo"
    } else {
        "ON CONFLICT(source,external_id) DO NOTHING"
    };
    Ok(tx
        .prepare_cached(&format!("{sql} {tail}"))?
        .execute(params)?
        > 0)
}

/// Indexed archival record with its durable database row ID.
pub struct StoredRecord {
    /// Record row referenced by FTS source chunks.
    pub row_id: i64,
    /// Payload and immutable original provenance.
    pub record: Record,
}

/// Read a record by bare external ID or the reference of one of its chunks.
pub fn get(conn: &Connection, source: RecordSource, reference: &str) -> Result<Option<Record>> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 3 {
        return Ok(None);
    }
    let id = reference.split_once('#').map_or(reference, |(id, _)| id);
    Ok(conn.query_row(
        "SELECT id,source,external_id,agent_id,kind,digest,completed_at,source_state,digest_kind,title,body,repo
         FROM source_records WHERE source=? AND external_id=?",
        params![source.as_str(),id],decode,
    ).optional()?.map(|row|row.record))
}

/// Read archived material in stable source and external ID order before a rebuild.
pub fn all(tx: &Transaction<'_>) -> Result<Vec<StoredRecord>> {
    let mut query=tx.prepare_cached(
        "SELECT id,source,external_id,agent_id,kind,digest,completed_at,source_state,digest_kind,title,body,repo
         FROM source_records ORDER BY source,external_id",
    )?;
    Ok(query
        .query_map([], decode)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Decode archive namespaces using the same fallback as full record reads.
fn decode_source(source: &str) -> RecordSource {
    if source == "report" {
        RecordSource::Report
    } else {
        RecordSource::Pool
    }
}

/// Decode persisted availability, including the legacy retired fallback.
fn decode_state(state: &str) -> RecordState {
    match state {
        "live" => RecordState::Live,
        "imported-prototype" => RecordState::ImportedPrototype,
        _ => RecordState::Retired,
    }
}

/// Read an owned archive record at the common projection column offsets.
fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRecord> {
    let source = decode_source(row.get_ref(1)?.as_str()?);
    let state = decode_state(row.get_ref(7)?.as_str()?);
    let digest_kind = match row.get_ref(8)?.as_str()? {
        "answer-sha256" => "answer-sha256",
        "redacted-conversation-sha256" => "redacted-conversation-sha256",
        "pool-record-sha256" => "pool-record-sha256",
        "pool-projection-sha256" => "pool-projection-sha256",
        _ => "reconstructed-sha256",
    };
    Ok(StoredRecord {
        row_id: row.get(0)?,
        record: Record {
            source,
            id: row.get(2)?,
            agent_id: row.get(3)?,
            kind: row.get(4)?,
            digest: row.get(5)?,
            completed_at: row.get(6)?,
            state,
            digest_kind,
            title: row.get(9)?,
            body: Arc::from(row.get_ref(10)?.as_str()?),
            repo: row.get(11)?,
        },
    })
}

/// Counts of durable records reported alongside the published index.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Report records other than conversation excerpts.
    pub reports: usize,
    /// Retired report records other than conversation excerpts.
    pub retired_reports: usize,
    /// Records imported from the prototype index.
    pub imported: usize,
    /// Records in the Pool namespace.
    pub pool: usize,
    /// Retired records in the Pool namespace.
    pub retired_pool: usize,
}

/// Append archive chunks in reference order without retaining a second copy of the archive.
pub fn append_chunks(tx: &Transaction<'_>, output: &mut Vec<Chunk>) -> Result<Counts> {
    let mut query = tx.prepare_cached(
        "SELECT id,source,external_id,kind,source_state,date(completed_at,'unixepoch'),title,body,repo
         FROM source_records ORDER BY source,external_id",
    )?;
    let mut records = query.query([])?;
    let mut counts = Counts::default();
    while let Some(row) = records.next()? {
        let source = decode_source(row.get_ref(1)?.as_str()?);
        let id = row.get_ref(2)?.as_str()?;
        let kind = row.get_ref(3)?.as_str()?;
        let state = decode_state(row.get_ref(4)?.as_str()?);
        match source {
            RecordSource::Report if !kind.starts_with("conversation-") => {
                counts.reports += 1;
                counts.retired_reports += usize::from(state == RecordState::Retired);
            }
            RecordSource::Pool => {
                counts.pool += 1;
                counts.retired_pool += usize::from(state == RecordState::Retired);
            }
            _ => {}
        }
        counts.imported += usize::from(state == RecordState::ImportedPrototype);
        let date: Option<String> = row.get(5)?;
        let repo: Option<String> = row.get(8)?;
        output.extend(record_chunks(
            row.get(0)?,
            source,
            id,
            date.as_deref(),
            row.get_ref(6)?.as_str()?,
            row.get_ref(7)?.as_str()?,
            repo.as_deref(),
        ));
    }
    Ok(counts)
}

/// Read the owner-associated conversation excerpts used by work linking.
/// With no commits, linking only counts messages and chooses anchor IDs.
pub fn work_records(tx: &Transaction<'_>, include_bodies: bool) -> Result<Vec<StoredRecord>> {
    let mut query = tx.prepare_cached(
        "SELECT id,source,external_id,agent_id,kind,digest,completed_at,source_state,digest_kind,
                title,CASE WHEN ?1 THEN body ELSE '' END,repo
         FROM source_records WHERE agent_id IS NOT NULL AND substr(kind,1,13)='conversation-'
         ORDER BY source,external_id",
    )?;
    Ok(query
        .query_map([include_bodies], decode)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Chunk archived reports and associate chunks with the durable source record.
pub fn report_chunks(tx: &Transaction<'_>, records: &[StoredRecord]) -> Result<Vec<Chunk>> {
    let mut format = tx.prepare_cached("SELECT date(?,'unixepoch')")?;
    let mut result = Vec::new();
    for row in records {
        let record = &row.record;
        let date = format.query_row([record.completed_at], |r| r.get::<_, Option<String>>(0))?;
        result.extend(record_chunks(
            row.row_id,
            record.source,
            &record.id,
            date.as_deref(),
            &record.title,
            &record.body,
            record.repo.as_deref(),
        ));
    }
    Ok(result)
}

/// Build the same chunks from either a borrowed SQL row or an owned record.
fn record_chunks(
    row_id: i64,
    source: RecordSource,
    id: &str,
    date: Option<&str>,
    title: &str,
    body: &str,
    repo: Option<&str>,
) -> Vec<Chunk> {
    let origin = match source {
        RecordSource::Report => Origin::Report { id },
        RecordSource::Pool => Origin::Pool { id },
    };
    let mut rows = chunks(origin, date, title, body);
    for chunk in &mut rows {
        chunk.repo = repo.map(str::to_owned);
        chunk.record_id = Some(row_id);
    }
    rows
}

/// Reconstruct archived text from a previous chunk-only index when its source is unavailable.
pub fn preserve_legacy(tx: &Transaction<'_>) -> Result<()> {
    let mut query=tx.prepare(
        "SELECT c.ref,c.title,c.body,unixepoch(c.date),c.repo FROM chunks c WHERE c.source='report' AND c.record_id IS NULL ORDER BY c.id",
    )?;
    let mut rows = query.query([])?;
    let mut legacy = BTreeMap::<String, Reconstruction>::new();
    while let Some(row) = rows.next()? {
        let reference: String = row.get(0)?;
        let Some((id, _)) = reference.split_once('#').filter(|(id, _)| valid_id(id)) else {
            continue;
        };
        let title: String = row.get(1)?;
        legacy.entry(id.to_owned()).or_default().append(
            &title,
            &row.get::<_, String>(2)?,
            row.get(3)?,
            row.get(4)?,
        );
    }
    drop(rows);
    drop(query);
    for (id, value) in legacy {
        save(tx, &value.into_record(id, RecordState::Retired), false)?;
    }
    Ok(())
}

/// Reassemble split prose in index order when only archived chunks survive.
#[derive(Default)]
pub struct Reconstruction {
    title: String,
    section: String,
    body: String,
    date: Option<f64>,
    repo: Option<String>,
}

impl Reconstruction {
    /// Append the next ordered chunk, restoring the section heading at boundaries.
    pub fn append(&mut self, title: &str, body: &str, date: Option<f64>, repo: Option<String>) {
        let (base, section) = title.rsplit_once(" — ").unwrap_or((title, ""));
        if self.title.is_empty() {
            self.title = base.into();
        }
        if section != self.section && !section.is_empty() {
            self.body.push_str("## ");
            self.body.push_str(section);
            self.body.push('\n');
            self.section = section.into();
        }
        self.body.push_str(body.trim_end());
        self.body.push_str("\n\n");
        self.date = self.date.or(date);
        if self.repo.is_none() {
            self.repo = repo;
        }
    }

    /// Keep a reconstruction-specific digest instead of claiming an unavailable answer hash.
    pub fn into_record(self, id: String, state: RecordState) -> Record {
        Record {
            source: RecordSource::Report,
            id,
            agent_id: None,
            kind: "run-answer".into(),
            digest: format!("{:x}", Sha256::digest(self.body.as_bytes())),
            digest_kind: "reconstructed-sha256",
            completed_at: self.date,
            title: self.title,
            body: Arc::from(self.body),
            repo: self.repo,
            state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{graph, source::SourceBatch, store};

    /// Keep a full verified payload and provenance across rebuild and enforce a durable forget.
    #[test]
    fn report_survives_retirement_and_forget() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.sqlite");
        let mut conn = store::writable(&path)?;
        let redactor = crate::redact::Redactor::with_key(None)?;
        let record = Record {
            source: RecordSource::Report,
            id: "ag-example".into(),
            agent_id: Some("ag-logical".into()),
            kind: "run-answer".into(),
            digest: "verified-digest".into(),
            digest_kind: "answer-sha256",
            completed_at: Some(1_791_111_111.125),
            title: "Example".into(),
            body: Arc::from("## Task\nOriginal task\n\n## Final answer\noriginalreport"),
            repo: None,
            state: RecordState::Live,
        };
        for iteration in 0..2 {
            let tx = store::rebuild(&mut conn)?;
            let records = if iteration == 0 {
                std::slice::from_ref(&record)
            } else {
                &[]
            };
            refresh(&tx, RecordSource::Report, records, &BTreeSet::new())?;
            let mut batch = SourceBatch::default();
            let counts = append_chunks(&tx, &mut batch.chunks)?;
            assert_eq!(
                counts,
                Counts {
                    reports: 1,
                    retired_reports: iteration,
                    ..Counts::default()
                }
            );
            let bindings = graph::index(&tx, &mut batch, &[], &redactor)?;
            store::insert(&tx, &batch.chunks, None)?;
            bindings.attach(&tx)?;
            tx.commit()?;
        }
        let archived = get(&conn, RecordSource::Report, &record.id)?
            .ok_or_else(|| anyhow::anyhow!("lost retired report"))?;
        assert_eq!(archived.state, RecordState::Retired);
        assert_eq!(archived.digest, record.digest);
        assert_eq!(archived.completed_at, record.completed_at);
        assert_eq!(archived.body, record.body);
        assert!(!store::lexical(&conn, "originalreport", 3)?.is_empty());
        let tx = conn.transaction()?;
        assert_eq!(forget(&tx, RecordSource::Report, "ag-logical")?, 1);
        refresh(&tx, RecordSource::Report, &[record], &BTreeSet::new())?;
        assert!(all(&tx)?.is_empty());
        assert!(store::lexical(&tx, "originalreport", 3)?.is_empty());
        tx.commit()?;
        Ok(())
    }

    /// Work linkage sees only owned conversation records, with bodies when requested.
    #[test]
    fn work_projection_keeps_eligible_excerpts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut conn = store::writable(&temp.path().join("archive.sqlite"))?;
        let tx = conn.transaction()?;
        for (id, kind, owner) in [
            ("ag-unowned", "conversation-brief", None),
            ("ag-excerpt", "conversation-brief", Some("ag-owner")),
            ("ag-answer", "run-answer", Some("ag-owner")),
        ] {
            let record = Record {
                source: RecordSource::Report,
                id: id.into(),
                agent_id: owner.map(str::to_owned),
                kind: kind.into(),
                digest: "verified-digest".into(),
                digest_kind: "answer-sha256",
                completed_at: None,
                title: "Title".into(),
                body: Arc::from("Body"),
                repo: None,
                state: RecordState::Live,
            };
            save(&tx, &record, false)?;
        }
        let mut output = Vec::new();
        assert_eq!(append_chunks(&tx, &mut output)?.reports, 1);
        assert_eq!(output.len(), 3);
        for include_bodies in [true, false] {
            let records = work_records(&tx, include_bodies)?;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].record.id, "ag-excerpt");
            assert_eq!(
                &*records[0].record.body,
                if include_bodies { "Body" } else { "" }
            );
            assert!(
                output
                    .iter()
                    .any(|chunk| chunk.record_id == Some(records[0].row_id))
            );
        }
        Ok(())
    }

    /// Keep legacy chunks recoverable and accept a one-time reconstructed import.
    #[test]
    fn reconstructed_import_is_one_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut conn = store::writable(&temp.path().join("index.sqlite"))?;
        let tx = conn.transaction()?;
        let mut prose = Reconstruction::default();
        prose.append("Example — Task", "begin", Some(100.0), None);
        prose.append("Example — Final answer", "result", Some(100.0), None);
        let imported = prose.into_record("ag-original".into(), RecordState::ImportedPrototype);
        assert_eq!(import(&tx, &[imported], &BTreeSet::new())?, 1);
        assert!(import(&tx, &[], &BTreeSet::new()).is_err());
        let report = get(&tx, RecordSource::Report, "ag-original")?
            .ok_or_else(|| anyhow::anyhow!("missing import"))?;
        assert!(report.body.contains("## Final answer\nresult"));
        assert_eq!(report.digest_kind, "reconstructed-sha256");
        exclude(
            &tx,
            RecordSource::Report,
            &BTreeSet::from(["ag-original".into()]),
        )?;
        assert!(all(&tx)?.is_empty());
        Ok(())
    }
}
