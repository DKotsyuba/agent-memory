//! Private daily consolidation ledger for trusted, sanitized archive snapshots.
//!
//! Each scoped cycle stores its day, scheduling position, and completion receipt.
//! Membership rows pin immutable archive IDs in request order and also record
//! coverage. A scope can have one unfinished cycle, which is replayed even after
//! the day changes. Unselected IDs remain eligible regardless of source time.
//! Completed previews are pending review only and keep their exact proposals
//! for the private audit. The ledger does not update notes.
//! The caller owns authorization, archive snapshot freshness, and deletion
//! serialization. Purge the scope's ledger when removing its archive evidence.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use agent_memory_core::redact::{Redactor, safe_identifier};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Event, Scope, briefing, promotion, proposals};

fn init(db: &Connection) -> Result<()> {
    db.pragma_update(None, "secure_delete", "ON")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_cycles (
             sequence INTEGER PRIMARY KEY,
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             id TEXT NOT NULL,
             day TEXT NOT NULL,
             owner_streak INTEGER NOT NULL,
             preview TEXT,
             citations TEXT,
             proposal_digest BLOB,
             audit TEXT,
             UNIQUE (workspace, principal, id),
             UNIQUE (workspace, principal, day)
         );
         CREATE UNIQUE INDEX IF NOT EXISTS consolidation_cycle_active
             ON consolidation_cycles (workspace, principal) WHERE preview IS NULL;
         CREATE TABLE IF NOT EXISTS consolidation_cycle_members (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             event_id TEXT NOT NULL,
             cycle_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             PRIMARY KEY (workspace, principal, event_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS consolidation_cycle_order
             ON consolidation_cycle_members (workspace, principal, cycle_id, ordinal);",
    )?;
    Ok(())
}

fn index_events(events: &[Event]) -> Result<HashMap<&str, &Event>> {
    let mut indexed = HashMap::with_capacity(events.len());
    for event in events {
        if let Some(previous) = indexed.insert(event.id.as_str(), event) {
            ensure!(previous == event, "ambiguous archive event ID");
        }
    }
    Ok(indexed)
}

fn frozen<'a>(
    db: &Connection,
    scope: &Scope,
    id: &str,
    events: &HashMap<&str, &'a Event>,
) -> Result<Vec<&'a Event>> {
    let mut statement = db.prepare(
        "SELECT member.event_id, member.ordinal
         FROM consolidation_cycles AS cycle
         LEFT JOIN consolidation_cycle_members AS member
           ON member.workspace = cycle.workspace AND member.principal = cycle.principal
             AND member.cycle_id = cycle.id
         WHERE cycle.workspace = ?1 AND cycle.principal = ?2 AND cycle.id = ?3
         ORDER BY member.ordinal",
    )?;
    let mut rows = statement.query(params![scope.workspace, scope.principal, id])?;
    let mut batch = Vec::new();
    while let Some(row) = rows.next()? {
        let event_id = row
            .get::<_, Option<String>>(0)?
            .context("cycle has no frozen evidence")?;
        ensure!(
            row.get::<_, i64>(1)? == i64::try_from(batch.len())?,
            "incomplete frozen cycle membership"
        );
        batch.push(
            *events
                .get(event_id.as_str())
                .context("frozen evidence is missing from the archive snapshot")?,
        );
    }
    ensure!(!batch.is_empty(), "unknown scoped consolidation cycle");
    Ok(batch)
}

/// Whether any cycle in this scope, active or completed, froze one of these events.
pub(super) fn has_member(db: &Connection, scope: &Scope, ids: &HashSet<String>) -> Result<bool> {
    if ids.is_empty() || !has_table(db, "consolidation_cycle_members")? {
        return Ok(false);
    }
    let mut statement = db.prepare(
        "SELECT event_id FROM consolidation_cycle_members WHERE workspace = ?1 AND principal = ?2",
    )?;
    let mut rows = statement.query(params![scope.workspace, scope.principal])?;
    while let Some(row) = rows.next()? {
        if ids.contains(&row.get::<_, String>(0)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Read one scoped frozen request from the current visible archive snapshot.
///
/// Both active and completed cycles retain their original membership and order.
/// This lookup never schedules work and requires every member to remain visible.
pub(crate) fn exact(db: &Connection, scope: &Scope, events: &[Event], id: &str) -> Result<Value> {
    let batch = frozen(db, scope, id, &index_events(events)?)?;
    let overhead = serde_json::to_vec(&json!({"id": id, "events": []}))?.len();
    let batch = batch
        .into_iter()
        .map(|event| wire_event(event, overhead).map(|(value, _)| value))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"id": id, "events": batch}))
}

/// Keep the same frozen archive ID when a source cannot fit even an empty cycle.
/// Only the narrow wire view is shortened; completion still checks the original.
fn wire_event(event: &Event, overhead: usize) -> Result<(Value, usize)> {
    let mut value = serde_json::to_value(event)?;
    let mut size = serde_json::to_vec(&value)?.len();
    if size > briefing::MAX_CYCLE_BYTES.saturating_sub(overhead) {
        let end = event.text.floor_char_boundary(briefing::MAX_EXCERPT_BYTES);
        value["text"] = Value::String(event.text[..end].to_owned());
        value["source_truncated"] = Value::Bool(true);
        size = serde_json::to_vec(&value)?.len();
    }
    Ok((value, size))
}

/// Freeze one request that fits the byte limit and the production briefing.
///
/// Unfinished work is replayed unchanged. Only the selected, briefing-ready
/// prefix gains coverage and affects the owner streak.
pub(crate) fn prepare(
    db: &mut Connection,
    scope: &Scope,
    events: &[Event],
    day: &str,
    max_bytes: usize,
) -> Result<Value> {
    init(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active: Option<String> = tx
        .query_row(
            "SELECT id FROM consolidation_cycles
             WHERE workspace = ?1 AND principal = ?2 AND preview IS NULL",
            params![scope.workspace, scope.principal],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = active {
        let request = exact(&tx, scope, events, &id)?;
        ensure!(
            serde_json::to_vec(&request)?.len() <= max_bytes,
            "frozen cycle exceeds the current byte limit"
        );
        return Ok(request);
    }

    let redactor = Redactor::with_key(None)?;
    ensure!(super::valid(&redactor, day), "invalid cycle day");
    let completed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM consolidation_cycles
         WHERE workspace = ?1 AND principal = ?2 AND day = ?3)",
        params![scope.workspace, scope.principal, day],
        |row| row.get(0),
    )?;
    if completed || events.is_empty() {
        return Ok(Value::Null);
    }

    let id: String = tx.query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))?;
    let overhead = serde_json::to_vec(&json!({"id": id, "events": []}))?.len();
    let mut bytes = overhead;
    let mut uncovered = index_events(events)?;
    {
        let mut statement = tx.prepare(
            "SELECT event_id FROM consolidation_cycle_members
             WHERE workspace = ?1 AND principal = ?2",
        )?;
        let ids = statement.query_map(params![scope.workspace, scope.principal], |row| {
            row.get::<_, String>(0)
        })?;
        for event_id in ids {
            uncovered.remove(event_id?.as_str());
        }
    }

    let mut candidates: Vec<_> = uncovered.into_values().collect();
    candidates.sort_unstable_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    let mut owners = VecDeque::new();
    let mut others = VecDeque::new();
    for event in candidates {
        let (value, size) = wire_event(event, overhead)?;
        if size <= max_bytes.saturating_sub(bytes) {
            let queue = if event.actor == "owner" && event.origin == "primary" {
                &mut owners
            } else {
                &mut others
            };
            queue.push_back((value, size));
        }
    }

    let mut owner_streak: i64 = tx
        .query_row(
            "SELECT owner_streak FROM consolidation_cycles
             WHERE workspace = ?1 AND principal = ?2 ORDER BY sequence DESC LIMIT 1",
            params![scope.workspace, scope.principal],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    // A large initial import must not keep recent conversations behind the
    // entire backlog. Preserve the owner/source rotation independently.
    let mix = owners
        .iter()
        .chain(&others)
        .map(|(_, size)| size + 1)
        .sum::<usize>()
        > max_bytes.saturating_sub(overhead);
    let mut batch = Vec::new();
    let mut streaks = Vec::new();
    loop {
        // Reserve every third opportunity for other sources, across day boundaries.
        let prefer_owner = owner_streak < 2;
        let separator = if batch.is_empty() { 0 } else { 1 };
        let remaining = max_bytes.saturating_sub(bytes).saturating_sub(separator);
        let mut take = |owner| {
            let queue = if owner { &mut owners } else { &mut others };
            if mix
                && batch.len() % 3 == 1
                && queue.back().is_some_and(|(_, size)| *size <= remaining)
            {
                return queue.pop_back();
            }
            queue.front().filter(|(_, size)| *size <= remaining)?;
            queue.pop_front()
        };
        let (owner, (value, size)) = if let Some(item) = take(prefer_owner) {
            (prefer_owner, item)
        } else if let Some(item) = take(!prefer_owner) {
            (!prefer_owner, item)
        } else {
            break;
        };
        bytes += separator + size;
        owner_streak = if owner { (owner_streak + 1).min(2) } else { 0 };
        batch.push(value);
        streaks.push(owner_streak);
    }
    if batch.is_empty() {
        return Ok(Value::Null);
    }

    // Trim in selection order, then freeze the chronological presentation.
    // Rebuild after sorting because ordinal substitutions affect the byte count.
    let request = loop {
        let mut ordered = batch.clone();
        if mix {
            ordered.sort_by(|a, b| {
                a["at"]
                    .as_i64()
                    .cmp(&b["at"].as_i64())
                    .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
            });
        }
        let request = json!({"id": id, "events": ordered});
        match briefing::build(&request) {
            Ok(_) => break request,
            Err(error) if batch.len() == 1 => {
                return Err(error).context("cannot brief the first eligible consolidation event");
            }
            Err(_) => {
                batch.pop();
                streaks.pop();
            }
        }
    };
    let owner_streak = streaks.last().context("missing cycle owner streak")?;
    tx.execute(
        "INSERT INTO consolidation_cycles (workspace, principal, id, day, owner_streak)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![scope.workspace, scope.principal, id, day, owner_streak],
    )?;
    {
        let mut statement = tx.prepare(
            "INSERT INTO consolidation_cycle_members
             (workspace, principal, event_id, cycle_id, ordinal) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let batch = request["events"]
            .as_array()
            .context("missing cycle events")?;
        for (ordinal, event) in batch.iter().enumerate() {
            let event_id = event["id"].as_str().context("missing archive event ID")?;
            statement.execute(params![
                scope.workspace,
                scope.principal,
                event_id,
                id,
                i64::try_from(ordinal)?
            ])?;
        }
    }
    tx.commit()?;
    Ok(request)
}

/// Add the receipt fingerprint to an existing ledger under the completion write lock.
///
/// Legacy previews cannot establish their proposals: they keep a NULL
/// fingerprint and audit record.
fn migrate_completion(tx: &Transaction<'_>) -> Result<()> {
    for column in ["proposal_digest BLOB", "audit TEXT"] {
        let name = column
            .split_once(' ')
            .context("missing column definition")?
            .0;
        let has: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('consolidation_cycles')
             WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if !has {
            tx.execute(
                &format!("ALTER TABLE consolidation_cycles ADD COLUMN {column}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Validate against frozen evidence and atomically save a private review receipt.
///
/// Replay requires the original proposal payload and a still-visible frozen batch.
pub(crate) fn complete(
    db: &mut Connection,
    scope: &Scope,
    id: &str,
    events: &[Event],
    proposals: &Value,
) -> Result<String> {
    init(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    migrate_completion(&tx)?;
    let (previous, previous_digest): (Option<String>, Option<Vec<u8>>) = tx
        .query_row(
            "SELECT preview, proposal_digest FROM consolidation_cycles
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
            params![scope.workspace, scope.principal, id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .context("unknown scoped consolidation cycle")?;
    let batch = frozen(&tx, scope, id, &index_events(events)?)?;
    if let Some(preview) = previous {
        let digest = previous_digest.context("legacy completion has no proposal fingerprint")?;
        ensure!(
            digest.as_slice() == proposal_digest(proposals)?,
            "conflicting consolidation completion replay"
        );
        return Ok(preview);
    }

    let batch: Vec<_> = batch.into_iter().cloned().collect();
    let preview = proposals::validate(&batch, proposals)?;
    let rows = proposals
        .as_array()
        .context("expected validated proposals")?;
    let redactor = Redactor::with_key(None)?;
    let mut citations = BTreeSet::new();
    for row in rows {
        let target = row["target"].as_str().context("missing validated target")?;
        ensure!(safe_identifier(&redactor, target), "unsafe proposal target");
        for reference in row["evidence"]
            .as_array()
            .context("missing validated evidence")?
        {
            let event_id = reference["id"]
                .as_str()
                .context("missing validated reference")?;
            citations.insert(event_id);
        }
    }
    let citations = if citations.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&citations)?)
    };
    let digest = proposal_digest(proposals)?;
    let audit = serde_json::to_string(&promotion::audit(id, &batch, proposals)?)?;
    tx.execute(
        "UPDATE consolidation_cycles SET preview = ?4, citations = ?5, proposal_digest = ?6,
             audit = ?7
         WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
        params![
            scope.workspace,
            scope.principal,
            id,
            preview,
            citations,
            digest.as_slice(),
            audit
        ],
    )?;
    tx.commit()?;
    Ok(preview)
}

/// Read the compact audit labels stored with a completion.
///
/// A legacy preview has no record and yields `None`; nothing is inferred from
/// its preview text. Inspection writes nothing, not even a schema migration.
pub(super) fn stored_audit(db: &Connection, scope: &Scope, id: &str) -> Result<Option<Value>> {
    let has: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('consolidation_cycles')
         WHERE name = 'audit')",
        [],
        |row| row.get(0),
    )?;
    if !has {
        return Ok(None);
    }
    let stored: Option<Option<String>> = db
        .query_row(
            "SELECT audit FROM consolidation_cycles
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
            params![scope.workspace, scope.principal, id],
            |row| row.get(0),
        )
        .optional()?;
    stored
        .flatten()
        .map(|text| serde_json::from_str(&text).context("invalid stored consolidation audit"))
        .transpose()
}

/// Fingerprint the submitted JSON, including array order and duplicate proposals.
fn proposal_digest(proposals: &Value) -> Result<[u8; 32]> {
    let mut canonical = proposals.clone();
    canonical.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(&canonical)?).into())
}

/// Whether a table exists in this archive's schema.
pub(super) fn has_table(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1 AND type = 'table')",
        [table],
        |row| row.get(0),
    )?)
}

/// Whether a value is a cycle ID as this ledger issues it.
pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Resolve a calendar day within one archive scope without opening any other preview.
pub(super) fn id_for_day(db: &Connection, scope: &Scope, day: &str) -> Result<Option<String>> {
    if !has_table(db, "consolidation_cycles")? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT id FROM consolidation_cycles WHERE workspace = ?1 AND principal = ?2 AND day = ?3",
            params![scope.workspace, scope.principal, day],
            |row| row.get(0),
        )
        .optional()?)
}

/// Every frozen member must still be visible, including those the preview never cites.
pub(super) fn validate_pending(
    db: &Connection,
    scope: &Scope,
    events: &[Event],
    items: &[Value],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let indexed = index_events(events)?;
    for item in items {
        let id = item["id"]
            .as_str()
            .context("missing consolidation cycle ID")?;
        let batch = frozen(db, scope, id, &indexed)?;
        let members: BTreeSet<_> = batch.iter().map(|event| event.id.as_str()).collect();
        let evidence = item["evidence"]
            .as_array()
            .context("missing preview citations")?;
        ensure!(
            !evidence.is_empty()
                && evidence
                    .iter()
                    .all(|citation| { citation.as_str().is_some_and(|id| members.contains(id)) }),
            "invalid frozen cycle citations"
        );
    }
    Ok(())
}

/// Return private batches with pending proposals, in creation order.
///
/// A read never creates schema: an archive without the ledger is empty. An
/// exact cycle `id` filters in SQL before any preview text is read.
pub(crate) fn pending(db: &Connection, scope: &Scope, id: Option<&str>) -> Result<Value> {
    if !has_table(db, "consolidation_cycles")? {
        return Ok(Value::Array(Vec::new()));
    }
    let selector = if id.is_some() {
        "id = ?3"
    } else {
        "?3 IS NULL"
    };
    let mut statement = db.prepare(&format!(
        "SELECT id, day, preview, citations FROM consolidation_cycles
         WHERE workspace = ?1 AND principal = ?2 AND citations IS NOT NULL
           AND {selector}
         ORDER BY sequence"
    ))?;
    let mut rows = statement.query(params![scope.workspace, scope.principal, id])?;
    let mut pending = Vec::new();
    while let Some(row) = rows.next()? {
        let evidence: Vec<String> = serde_json::from_str(&row.get::<_, String>(3)?)?;
        pending.push(json!({
            "id": row.get::<_, String>(0)?,
            "day": row.get::<_, String>(1)?,
            "status": "pending_review",
            "preview": row.get::<_, String>(2)?,
            "evidence": evidence
        }));
    }
    Ok(Value::Array(pending))
}

/// Clear all receipts, coverage, and unfinished work in the deleted session's scope.
#[cfg(test)]
pub(crate) fn purge(db: &Connection, scope: &Scope) -> Result<()> {
    init(db)?;
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM consolidation_cycle_members WHERE workspace = ?1 AND principal = ?2",
        params![scope.workspace, scope.principal],
    )?;
    tx.execute(
        "DELETE FROM consolidation_cycles WHERE workspace = ?1 AND principal = ?2",
        params![scope.workspace, scope.principal],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    fn event(id: &str, at: i64, owner: bool) -> Event {
        let (origin, actor) = if owner {
            ("primary", "owner")
        } else {
            ("run", "agent")
        };
        Event {
            id: id.into(),
            session: "session".into(),
            origin: origin.into(),
            actor: actor.into(),
            kind: "message".into(),
            at,
            text: "Sanitized fixture evidence".into(),
        }
    }

    fn request_id(request: &Value) -> Result<&str> {
        request["id"].as_str().context("missing cycle ID")
    }

    fn candidate(event: &Event) -> Value {
        json!([{
            "kind": "fact",
            "target": "Fixture report",
            "evidence": [{"id": event.id, "quote": event.text}]
        }])
    }

    #[test]
    fn reopens_frozen_work_and_receipts_after_restart() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let scope = scope("project", "owner");
        let first = event("first", 20, true);
        let second = event("second", 30, true);
        let late = event("late", 10, true);
        let day = "2026-12-11";
        let tomorrow = "2026-12-12";
        let mut db = Connection::open(file.path())?;
        let request = prepare(&mut db, &scope, &[second.clone(), first.clone()], day, 4096)?;
        let id = request_id(&request)?;
        assert_eq!(request["events"], json!([first, second]));
        drop(db);

        let mut db = Connection::open(file.path())?;
        let events = [late.clone(), second.clone(), first.clone()];
        assert_eq!(exact(&db, &scope, &events, id)?, request);
        assert!(exact(&db, &scope, &events[1..], "unknown-id").is_err());
        assert!(exact(&db, &scope, &events[2..], id).is_err());
        assert_eq!(prepare(&mut db, &scope, &events, tomorrow, 4096)?, request);
        assert!(prepare(&mut db, &scope, &events[..1], tomorrow, 4096).is_err());
        assert!(prepare(&mut db, &scope, &events, day, 1).is_err());
        assert!(complete(&mut db, &scope, id, &events, &candidate(&late)).is_err());
        assert_eq!(pending(&db, &scope, None)?, json!([]));

        let proposals = candidate(&first);
        let preview = complete(&mut db, &scope, id, &events, &proposals)?;
        drop(db);
        let mut db = Connection::open(file.path())?;
        assert_eq!(exact(&db, &scope, &events, id)?, request);
        assert!(exact(&db, &scope, &events[2..], id).is_err());
        assert_eq!(
            complete(&mut db, &scope, id, &events[1..], &proposals)?,
            preview
        );
        assert!(complete(&mut db, &scope, id, &events[2..], &proposals).is_err());
        assert!(complete(&mut db, &scope, id, &events, &json!([])).is_err());
        let changed = json!([proposals[0], proposals[0]]);
        assert_eq!(proposals::validate(&events, &changed)?, preview);
        assert!(complete(&mut db, &scope, id, &events, &changed).is_err());
        assert_eq!(
            pending(&db, &scope, None)?,
            json!([{
                "id": id, "day": day, "status": "pending_review",
                "preview": preview, "evidence": ["first"]
            }])
        );
        assert!(prepare(&mut db, &scope, &events, day, 4096)?.is_null());
        let next = prepare(&mut db, &scope, &events, tomorrow, 4096)?;
        assert_eq!(next["events"], json!([late]));
        assert_ne!(request_id(&next)?, id);
        assert_eq!(exact(&db, &scope, &events, id)?, request);
        assert_eq!(exact(&db, &scope, &events, request_id(&next)?)?, next);
        Ok(())
    }

    #[test]
    fn legacy_migration_preserves_previews_and_accepts_new_completions() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events = [event("original", 1, true), event("new", 2, true)];
        let original = prepare(&mut db, &scope, &events[..1], "2026-12-11", 4096)?;
        let id = request_id(&original)?;
        let proposals = candidate(&events[0]);
        let preview = complete(&mut db, &scope, id, &events, &proposals)?;
        let pending_before = pending(&db, &scope, None)?;
        db.execute(
            "ALTER TABLE consolidation_cycles DROP COLUMN proposal_digest",
            [],
        )?;

        assert_eq!(exact(&db, &scope, &events, id)?, original);
        assert!(complete(&mut db, &scope, id, &events, &proposals).is_err());
        let open = prepare(&mut db, &scope, &events, "2026-12-12", 4096)?;
        let next_id = request_id(&open)?;
        assert_eq!(open["events"], json!([events[1]]));
        let no_proposals = json!([]);
        let next_preview = complete(&mut db, &scope, next_id, &events, &no_proposals)?;
        assert_eq!(
            complete(&mut db, &scope, next_id, &events, &no_proposals)?,
            next_preview
        );
        assert!(complete(&mut db, &scope, id, &events, &proposals).is_err());
        assert_eq!(pending(&db, &scope, None)?, pending_before);
        assert_eq!(pending_before[0]["preview"], preview);
        Ok(())
    }

    #[test]
    fn briefing_limit_defers_uncovered_events_to_the_next_cycle() -> Result<()> {
        const BUDGET: usize = 24 * 1024;
        let file = tempfile::NamedTempFile::new()?;
        let mut db = Connection::open(file.path())?;
        let scope = scope("project", "owner");
        // Briefing replaces the private session token with a longer placeholder,
        // so the briefing can overflow even when the serialized request fits.
        let events: Vec<_> = (0..33)
            .map(|index| Event {
                session: "a".into(),
                text: "a ".repeat(128),
                ..event(&format!("event-{index:02}"), index, index % 3 != 2)
            })
            .collect();
        let full = json!({"id": "0".repeat(32), "events": events});
        assert!(serde_json::to_vec(&full)?.len() <= BUDGET);
        assert!(briefing::build(&full).is_err());

        let first = prepare(&mut db, &scope, &events, "2026-12-11", BUDGET)?;
        let prompt = briefing::build(&first)?;
        // At most one briefing excerpt was trimmed to fit, so nothing else
        // is blocked by the fixed task text.
        let slack = BUDGET - prompt.len();
        let sized = |count| {
            briefing::build(&json!({"id": "0".repeat(32), "events": &events[..count]}))
                .map(|prompt| prompt.len())
        };
        let excerpt = sized(2)? - sized(1)?;
        assert!(
            slack < excerpt,
            "{slack} bytes of slack for {excerpt}-byte excerpts"
        );
        // The frozen near-limit batch replays unchanged across a restart.
        drop(db);
        let mut db = Connection::open(file.path())?;
        assert_eq!(
            prepare(&mut db, &scope, &events, "2026-12-12", BUDGET)?,
            first
        );
        briefing::build(&exact(&db, &scope, &events, request_id(&first)?)?)?;
        let picked = first["events"]
            .as_array()
            .context("missing cycle events")?
            .len();
        assert!((1..events.len()).contains(&picked));
        assert_eq!(first["events"], json!(events[..picked]));
        let id = request_id(&first)?;
        assert_eq!(exact(&db, &scope, &events, id)?, first);
        complete(&mut db, &scope, id, &events, &json!([]))?;

        let second = prepare(&mut db, &scope, &events, "2026-12-12", BUDGET)?;
        briefing::build(&second)?;
        assert_eq!(second["events"], json!(events[picked..]));
        complete(&mut db, &scope, request_id(&second)?, &events, &json!([]))?;
        assert!(prepare(&mut db, &scope, &events, "2026-12-13", BUDGET)?.is_null());
        Ok(())
    }

    #[test]
    fn oversized_event_can_make_progress_without_granting_owner_authority() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let text = format!("Fixture report\n{}", "界".repeat(12_000));
        let long = Event {
            text,
            ..event("long-event", 1, true)
        };
        let events = std::slice::from_ref(&long);
        let request = prepare(
            &mut db,
            &scope,
            events,
            "2026-12-11",
            briefing::MAX_CYCLE_BYTES,
        )?;
        let id = request_id(&request)?;
        assert_eq!(request["events"][0]["id"], long.id);
        assert_eq!(request["events"][0]["source_truncated"], true);
        assert_eq!(exact(&db, &scope, events, id)?, request);
        let task = briefing::build(&request)?;
        assert!(!task.contains(&long.id));
        assert!(task.contains("Fixture report"));

        let summary = |kind| {
            json!({"cycle": id, "proposals": [{
                "kind": kind, "target": "Fixture report", "evidence": [{"id": "e1"}]
            }]})
            .to_string()
        };
        assert!(briefing::parse(&summary("backlog"), &request).is_err());
        let proposals = briefing::parse(&summary("fact"), &request)?;
        assert_eq!(proposals[0]["evidence"][0]["quote"], "Fixture report");
        complete(&mut db, &scope, id, events, &proposals)?;
        assert!(
            prepare(
                &mut db,
                &scope,
                events,
                "2026-12-12",
                briefing::MAX_CYCLE_BYTES,
            )?
            .is_null()
        );
        Ok(())
    }

    #[test]
    fn large_import_advances_old_history_and_includes_recent_messages() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events: Vec<_> = (0..8)
            .map(|i| event(&format!("row-{i}"), i, false))
            .collect();
        let budget = serde_json::to_vec(&json!({"id":"0".repeat(32),"events":&events[..3]}))?.len();
        let first = prepare(&mut db, &scope, &events, "2026-12-11", budget)?;
        assert_eq!(first["events"], json!([events[0], events[1], events[7]]));
        let id = request_id(&first)?;
        assert_eq!(first, exact(&db, &scope, &events, id)?);
        complete(&mut db, &scope, id, &events, &json!([]))?;
        let second = prepare(&mut db, &scope, &events, "2026-12-12", budget)?;
        assert_eq!(second["events"], json!([events[2], events[3], events[6]]));
        Ok(())
    }

    #[test]
    fn byte_budget_defers_work_and_reserves_capacity_for_other_sources() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let others = event("other", 0, false);
        let owners = [
            event("own-a", 1, true),
            event("own-b", 2, true),
            event("own-c", 3, true),
        ];
        let budget = [&owners[0], &others]
            .into_iter()
            .map(|event| serde_json::to_vec(&json!({"id": "0".repeat(32), "events": [event]})))
            .collect::<serde_json::Result<Vec<_>>>()?
            .iter()
            .map(Vec::len)
            .max()
            .context("missing fixtures")?;
        let mut events = vec![others];
        events.extend(owners);
        assert!(prepare(&mut db, &scope, &events, "2026-12-11", 1)?.is_null());
        for (day, expected) in [(11, "own-a"), (12, "own-b"), (13, "other"), (14, "own-c")] {
            let request = prepare(&mut db, &scope, &events, &format!("2026-12-{day}"), budget)?;
            assert_eq!(request["events"].as_array().map(Vec::len), Some(1));
            assert_eq!(request["events"][0]["id"], expected);
            assert!(serde_json::to_vec(&request)?.len() <= budget);
            complete(&mut db, &scope, request_id(&request)?, &events, &json!([]))?;
        }
        assert_eq!(pending(&db, &scope, None)?, json!([]));
        assert!(prepare(&mut db, &scope, &events, "2026-12-15", budget)?.is_null());
        Ok(())
    }

    #[test]
    fn both_scope_dimensions_isolate_review_and_purge() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scopes = [
            scope("project", "alice"),
            scope("project", "bob"),
            scope("other", "alice"),
        ];
        let event = event("shared-id", 1, false);
        let events = std::slice::from_ref(&event);
        let day = "2026-12-11";
        let first = prepare(&mut db, &scopes[0], events, day, 4096)?;
        let id = request_id(&first)?;
        for other in &scopes[1..] {
            assert!(exact(&db, other, events, id).is_err());
            assert!(complete(&mut db, other, id, events, &candidate(&event)).is_err());
            let request = prepare(&mut db, other, events, day, 4096)?;
            complete(
                &mut db,
                other,
                request_id(&request)?,
                events,
                &candidate(&event),
            )?;
        }
        complete(&mut db, &scopes[0], id, events, &candidate(&event))?;
        let next_day = "2026-12-12";
        let new_event = Event {
            id: "new-id".into(),
            ..event.clone()
        };
        let new_events = std::slice::from_ref(&new_event);
        let open = prepare(&mut db, &scopes[0], new_events, next_day, 4096)?;
        purge(&db, &scopes[0])?;
        assert_eq!(pending(&db, &scopes[0], None)?, json!([]));
        assert!(exact(&db, &scopes[0], events, id).is_err());
        assert!(exact(&db, &scopes[0], new_events, request_id(&open)?).is_err());
        assert!(complete(&mut db, &scopes[0], id, events, &candidate(&event)).is_err());
        assert!(
            complete(
                &mut db,
                &scopes[0],
                request_id(&open)?,
                new_events,
                &json!([])
            )
            .is_err()
        );
        assert!(prepare(&mut db, &scopes[0], &[], next_day, 4096)?.is_null());
        for other in &scopes[1..] {
            assert_eq!(pending(&db, other, None)?.as_array().map(Vec::len), Some(1));
            assert!(prepare(&mut db, other, events, next_day, 4096)?.is_null());
        }
        Ok(())
    }
}
