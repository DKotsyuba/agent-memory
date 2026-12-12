//! Scoped event storage and atomic stream checkpoints for sanitized input.

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use super::{Event, Scope};

// Bound the scoped snapshot before applying visibility rules. Include native
// rows as well as pinned Run and Pool rows, which have a separate policy cap.
const READ_EVENT_LIMIT: usize = 20_000;
const READ_BYTE_LIMIT: usize = 32 * 1024 * 1024;

/// Creates the archive tables and enables SQLite's secure deletion.
pub(crate) fn init(db: &Connection) -> Result<()> {
    db.pragma_update(None, "secure_delete", "ON")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_events (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             id TEXT NOT NULL,
             at INTEGER NOT NULL,
             body BLOB NOT NULL,
             PRIMARY KEY (workspace, principal, id)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS consolidation_evidence(
             workspace TEXT NOT NULL, principal TEXT NOT NULL, id TEXT NOT NULL, proof TEXT NOT NULL,
             PRIMARY KEY (workspace,principal,id),
             FOREIGN KEY (workspace,principal,id) REFERENCES consolidation_events(workspace,principal,id) ON DELETE CASCADE
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS consolidation_events_order
             ON consolidation_events (workspace, principal, at, id);
         CREATE TABLE IF NOT EXISTS consolidation_checkpoints (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             stream TEXT NOT NULL,
             previous INTEGER NOT NULL,
             position INTEGER NOT NULL,
             digest BLOB NOT NULL,
             boundary TEXT NOT NULL DEFAULT '',
             skipped INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (workspace, principal, stream)
         ) WITHOUT ROWID;",
    )?;
    Ok(())
}

/// Commits new events and a checkpoint together. An identical retry of the
/// latest commit returns zero. Identical event IDs may overlap across batches.
pub(crate) fn ingest(
    db: &mut Connection,
    scope: &Scope,
    stream: &str,
    expected: i64,
    next: i64,
    events: &[Event],
) -> Result<usize> {
    ingest_bound(db, scope, stream, (expected, next), events, ("", 0))
}

/// Store the file boundary and omission count in the same commit as the rows.
pub(super) fn ingest_bound(
    db: &mut Connection,
    scope: &Scope,
    stream: &str,
    (expected, next): (i64, i64),
    events: &[Event],
    (boundary, skipped): (&str, i64),
) -> Result<usize> {
    ingest_proven(
        db,
        scope,
        stream,
        (expected, next),
        events,
        (boundary, skipped),
        &std::collections::HashMap::new(),
    )
}

/// Commit trusted source provenance atomically with admitted events.
pub(super) fn ingest_proven(
    db: &mut Connection,
    scope: &Scope,
    stream: &str,
    (expected, next): (i64, i64),
    events: &[Event],
    (boundary, skipped): (&str, i64),
    proofs: &std::collections::HashMap<String, String>,
) -> Result<usize> {
    ensure!(
        expected >= 0 && (next > expected || (next == expected && events.is_empty())),
        "invalid archive checkpoint range"
    );

    let mut hash = Sha256::new();
    hash.update(boundary.as_bytes());
    hash.update(skipped.to_be_bytes());
    let mut bodies = Vec::with_capacity(events.len());
    for event in events {
        let body = serde_json::to_vec(event)?;
        hash.update((body.len() as u64).to_be_bytes());
        hash.update(&body);
        if let Some(proof) = proofs.get(&event.id) {
            hash.update(proof.as_bytes());
        }
        bodies.push(body);
    }
    let digest: [u8; 32] = hash.finalize().into();

    db.pragma_update(None, "secure_delete", "ON")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let saved = tx
        .query_row(
            "SELECT previous, position, digest FROM consolidation_checkpoints
             WHERE workspace = ?1 AND principal = ?2 AND stream = ?3",
            params![scope.workspace, scope.principal, stream],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((previous, position, saved_digest)) = &saved
        && (*previous, *position) == (expected, next)
    {
        ensure!(
            saved_digest.as_slice() == digest,
            "conflicting archive batch replay"
        );
        return Ok(0);
    }
    let position = saved.map_or(0, |(_, position, _)| position);
    ensure!(position == expected, "stale archive checkpoint");
    if next == expected {
        return Ok(0);
    }

    let mut inserted = 0;
    for (event, body) in events.iter().zip(bodies) {
        let changed = tx.execute(
            "INSERT INTO consolidation_events (workspace, principal, id, at, body)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (workspace, principal, id) DO NOTHING",
            params![scope.workspace, scope.principal, event.id, event.at, body],
        )?;
        if changed == 0 {
            let existing: Vec<u8> = tx.query_row(
                "SELECT body FROM consolidation_events
                 WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
                params![scope.workspace, scope.principal, event.id],
                |row| row.get(0),
            )?;
            ensure!(existing == body, "conflicting archive event ID");
        }
        if let Some(proof) = proofs.get(&event.id) {
            let stored=tx.execute("INSERT INTO consolidation_evidence(workspace,principal,id,proof) VALUES(?1,?2,?3,?4)
                ON CONFLICT(workspace,principal,id) DO UPDATE SET proof=excluded.proof WHERE proof=excluded.proof",
                params![scope.workspace,scope.principal,event.id,proof])?;
            ensure!(stored == 1, "conflicting projection proof");
        }
        inserted += changed;
    }

    tx.execute(
        "INSERT INTO consolidation_checkpoints
             (workspace, principal, stream, previous, position, digest,boundary,skipped)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6,?7,?8)
         ON CONFLICT (workspace, principal, stream) DO UPDATE SET
             previous = excluded.previous, position = excluded.position, digest = excluded.digest,
             boundary=excluded.boundary, skipped=skipped+excluded.skipped",
        params![
            scope.workspace,
            scope.principal,
            stream,
            expected,
            next,
            &digest[..],
            boundary,
            skipped
        ],
    )?;
    tx.commit()?;
    Ok(inserted)
}

/// Reads a scope in timestamp and event ID order, or errors if a limit is exceeded.
pub(crate) fn read(db: &Connection, scope: &Scope) -> Result<Vec<Event>> {
    let mut statement = db.prepare(
        "SELECT CASE WHEN length(body) <= ?3 THEN body END FROM consolidation_events
         WHERE workspace = ?1 AND principal = ?2 ORDER BY at, id LIMIT ?4",
    )?;
    let mut rows = statement.query(params![
        scope.workspace,
        scope.principal,
        i64::try_from(READ_BYTE_LIMIT)?,
        i64::try_from(READ_EVENT_LIMIT + 1)?
    ])?;
    let mut events = Vec::new();
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        ensure!(
            events.len() < READ_EVENT_LIMIT,
            "archive read exceeds event limit"
        );
        let body = row.get_ref(0)?.as_blob_or_null()?;
        let Some(body) = body else {
            anyhow::bail!("archive read exceeds byte limit");
        };
        bytes += body.len();
        ensure!(bytes <= READ_BYTE_LIMIT, "archive read exceeds byte limit");
        events.push(serde_json::from_slice(body)?);
    }
    Ok(events)
}

/// Returns the committed position, starting at zero for a new stream.
pub(crate) fn checkpoint(db: &Connection, scope: &Scope, stream: &str) -> Result<i64> {
    Ok(db
        .query_row(
            "SELECT position FROM consolidation_checkpoints
             WHERE workspace = ?1 AND principal = ?2 AND stream = ?3",
            params![scope.workspace, scope.principal, stream],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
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

    fn event(id: &str, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: "session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at,
            text: text.into(),
        }
    }

    #[test]
    fn replay_checks_exact_batch_and_rejects_stale_checkpoints() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        init(&db)?;
        init(&db)?;
        let secure_delete: i64 = db.pragma_query_value(None, "secure_delete", |row| row.get(0))?;
        assert_eq!(secure_delete, 1);

        let scope = scope("project", "owner");
        let batch = [event("b", 20, "later"), event("a", 10, "earlier")];
        assert_eq!(checkpoint(&db, &scope, "stream")?, 0);
        assert_eq!(ingest(&mut db, &scope, "stream", 0, 5, &batch)?, 2);
        assert_eq!(ingest(&mut db, &scope, "stream", 0, 5, &batch)?, 0);
        assert!(ingest(&mut db, &scope, "stream", 0, 5, &batch[..1]).is_err());
        assert_eq!(ingest(&mut db, &scope, "stream", 5, 6, &batch[..1])?, 0);
        assert!(ingest(&mut db, &scope, "stream", 0, 5, &batch).is_err());
        assert_eq!(checkpoint(&db, &scope, "stream")?, 6);
        assert_eq!(read(&db, &scope)?, vec![batch[1].clone(), batch[0].clone()]);
        Ok(())
    }

    #[test]
    fn conflicting_ids_roll_back_events_and_checkpoint() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        init(&db)?;
        let scope = scope("project", "owner");
        let original = event("a", 10, "original");
        let changed = event("a", 10, "changed");
        assert!(
            ingest(
                &mut db,
                &scope,
                "stream",
                0,
                1,
                &[original.clone(), changed.clone()]
            )
            .is_err()
        );
        assert_eq!(checkpoint(&db, &scope, "stream")?, 0);
        assert!(read(&db, &scope)?.is_empty());
        ingest(
            &mut db,
            &scope,
            "stream",
            0,
            1,
            std::slice::from_ref(&original),
        )?;
        let new_event = event("b", 20, "new");
        assert!(ingest(&mut db, &scope, "other", 0, 1, &[new_event, changed]).is_err());
        assert_eq!(checkpoint(&db, &scope, "other")?, 0);
        assert_eq!(read(&db, &scope)?, vec![original]);
        Ok(())
    }

    #[test]
    fn both_scope_dimensions_isolate_events_and_checkpoints() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        init(&db)?;
        for (index, scope) in [
            scope("project", "alice"),
            scope("project", "bob"),
            scope("other", "alice"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(checkpoint(&db, &scope, "stream")?, 0);
            let event = event("a", 0, &index.to_string());
            assert_eq!(
                ingest(
                    &mut db,
                    &scope,
                    "stream",
                    0,
                    1,
                    std::slice::from_ref(&event)
                )?,
                1
            );
            assert_eq!(read(&db, &scope)?, vec![event]);
        }
        Ok(())
    }

    #[test]
    fn read_fails_when_a_scope_exceeds_limits() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        init(&db)?;
        let scope = scope("project", "owner");
        let events: Vec<_> = (0..=READ_EVENT_LIMIT)
            .map(|index| event(&index.to_string(), 0, "body"))
            .collect();
        ingest(&mut db, &scope, "stream", 0, 1, &events[..READ_EVENT_LIMIT])?;
        assert_eq!(read(&db, &scope)?.len(), READ_EVENT_LIMIT);
        ingest(&mut db, &scope, "stream", 1, 2, &events[READ_EVENT_LIMIT..])?;
        assert!(read(&db, &scope).is_err());

        let oversized_scope = Scope {
            principal: "other".into(),
            ..scope
        };
        let large = event("a", 0, &"x".repeat(READ_BYTE_LIMIT / 2));
        ingest(&mut db, &oversized_scope, "stream", 0, 1, &[large])?;
        let mut snapshot = read(&db, &oversized_scope)?;
        let mut additional = snapshot
            .pop()
            .ok_or_else(|| anyhow::anyhow!("missing large event"))?;
        additional.id = "b".into();
        ingest(&mut db, &oversized_scope, "stream", 1, 2, &[additional])?;
        assert!(read(&db, &oversized_scope).is_err());
        Ok(())
    }
}
