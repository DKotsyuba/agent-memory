//! Scoped event storage and atomic stream checkpoints for sanitized input.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use super::{Event, Scope, archive_codec, storage};

// Bound the scoped snapshot before applying visibility rules. Include native
// rows as well as pinned Run and Pool rows, which have a separate policy cap.
const READ_EVENT_LIMIT: usize = 20_000;
pub(super) const READ_BYTE_LIMIT: usize = 32 * 1024 * 1024;

/// Decode a stored body and verify its original SHA-256 and length when present.
pub(super) fn decode_body(body: &[u8], original: Option<(&[u8], i64)>) -> Result<Vec<u8>> {
    let decoded = archive_codec::decode_checked(body, original.map(|(_, len)| len))
        .context("decode stored event body")?;
    if let Some((hash, bytes)) = original {
        ensure!(
            usize::try_from(bytes)? == decoded.len(),
            "stored event original length mismatch"
        );
        let actual: [u8; 32] = Sha256::digest(&decoded).into();
        ensure!(
            actual.as_slice() == hash,
            "stored event original hash mismatch"
        );
    }
    Ok(decoded)
}

/// First four SELECT columns for reading a body from an event table aliased as `e`.
pub(super) fn body_columns(tiered: bool) -> &'static str {
    if tiered {
        "CASE WHEN length(e.body) BETWEEN 1 AND e.original_len AND e.original_len <= 33554432 THEN e.body END, e.original_hash, e.original_len, e.session"
    } else {
        "e.body, NULL, NULL, NULL"
    }
}

/// Decode the leading columns from `body_columns`, requiring metadata in v2.
pub(super) fn read_body(row: &Row<'_>, tiered: bool) -> Result<Vec<u8>> {
    let body = row
        .get_ref(0)?
        .as_blob()
        .context("invalid stored event body length")?;
    let original = if tiered {
        Some((
            row.get_ref(1)?
                .as_blob()
                .context("invalid stored event original hash")?,
            row.get(2).context("invalid stored event original length")?,
        ))
    } else {
        None
    };
    let raw = decode_body(body, original)?;
    if tiered {
        #[derive(serde::Deserialize)]
        struct Binding {
            session: String,
        }
        let binding: Binding = serde_json::from_slice(&raw)?;
        ensure!(
            binding.session == row.get_ref(3)?.as_str()?,
            "archive session mismatch"
        );
    }
    Ok(raw)
}

/// Create archive tables, enable secure deletion and index already migrated
/// stores without changing the schema version of a legacy archive.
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
    if storage::has_tiers(db)? {
        super::archive_tiers::index_history(db)?;
    }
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
/// An overlapping ID must match the exact decoded event bytes.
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

    let tiered = storage::has_tiers(&tx)?;
    let mut inserted = 0;
    for (event, body) in events.iter().zip(bodies) {
        let changed = tx.execute(
            "INSERT INTO consolidation_events (workspace, principal, id, at, body)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (workspace, principal, id) DO NOTHING",
            params![scope.workspace, scope.principal, event.id, event.at, body],
        )?;
        if changed == 0 {
            let mut query = tx.prepare_cached(&format!(
                "SELECT {} FROM consolidation_events e
                 WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
                body_columns(tiered)
            ))?;
            let mut rows = query.query(params![scope.workspace, scope.principal, event.id])?;
            let row = rows.next()?.context("archive event body missing")?;
            ensure!(
                read_body(row, tiered)? == body,
                "conflicting archive event ID"
            );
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
    read_bounded(db, scope, None)
}

/// Read only the requested session at or before the timestamp, under the same aggregate safety limits.
pub(crate) fn read_session(
    db: &Connection,
    scope: &Scope,
    session: &str,
    as_of: i64,
) -> Result<Vec<Event>> {
    read_bounded(
        db,
        scope,
        Some(super::archive_scan::SessionWindow { session, as_of }),
    )
}

/// Collect a complete bounded read without charging other sessions to a scoped request.
fn read_bounded(
    db: &Connection,
    scope: &Scope,
    window: Option<super::archive_scan::SessionWindow<'_>>,
) -> Result<Vec<Event>> {
    use super::archive_scan::{self, Direction, PageLimits};

    let mut events = Vec::new();
    let mut remaining = READ_BYTE_LIMIT;
    let limits = PageLimits {
        events: 256,
        bytes: READ_BYTE_LIMIT,
    };
    let collect = |event, size| {
        ensure!(
            events.len() < READ_EVENT_LIMIT,
            "archive read exceeds event limit"
        );
        ensure!(size <= remaining, "archive read exceeds byte limit");
        remaining -= size;
        events.push(event);
        Ok(())
    };
    archive_scan::visit_window(db, scope, Direction::Ascending, limits, window, collect)?;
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

/// Put an already indexed v2 fixture event in compressed form.
#[cfg(test)]
pub(super) fn compress_fixture_event(db: &Connection, scope: &Scope, event: &Event) -> Result<()> {
    let raw = serde_json::to_vec(event)?;
    let stored = archive_codec::encode(&raw, 1)?;
    assert!(stored.len() < raw.len());
    assert_eq!(
        db.execute(
            "UPDATE consolidation_events SET body = ?1, tier = 1
             WHERE workspace = ?2 AND principal = ?3 AND id = ?4",
            params![stored, scope.workspace, scope.principal, event.id],
        )?,
        1
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::{archive_scan, archive_stats, archive_tiers};
    use super::*;
    use serde_json::json;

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

    /// Mixed v2 rows use their decoded payload for scans, volume and exact proof replays.
    #[test]
    fn tiered_archive_reads_and_replays_decoded_events() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        init(&db)?;
        db.pragma_update(None, "user_version", 1)?;
        archive_tiers::register(&db)?;
        let scope = scope("project", "owner");
        let compressed = event("a", 10, &"Repeated synthetic evidence. ".repeat(512));
        let proofs = HashMap::from([(compressed.id.clone(), "synthetic-proof".into())]);
        let original = std::slice::from_ref(&compressed);
        assert_eq!(
            ingest_proven(
                &mut db,
                &scope,
                "stream",
                (0, 1),
                original,
                ("", 0),
                &proofs
            )?,
            1
        );
        archive_tiers::migrate(&mut db, 20)?;
        compress_fixture_event(&db, &scope, &compressed)?;

        assert_eq!(
            ingest_proven(
                &mut db,
                &scope,
                "stream",
                (0, 1),
                original,
                ("", 0),
                &proofs
            )?,
            0
        );
        assert_eq!(
            ingest_proven(
                &mut db,
                &scope,
                "stream",
                (1, 2),
                original,
                ("", 0),
                &proofs
            )?,
            0
        );
        let changed_proof = HashMap::from([(compressed.id.clone(), "changed-proof".into())]);
        let error = ingest_proven(
            &mut db,
            &scope,
            "stream",
            (2, 3),
            original,
            ("", 0),
            &changed_proof,
        )
        .err()
        .context("an overlapping event cannot replace its proof")?;
        assert_eq!(error.to_string(), "conflicting projection proof");
        assert_eq!(checkpoint(&db, &scope, "stream")?, 2);

        let recent = event("b", 20, "Raw synthetic evidence");
        assert_eq!(
            ingest(
                &mut db,
                &scope,
                "stream",
                2,
                3,
                std::slice::from_ref(&recent)
            )?,
            1
        );
        let decoded_len = serde_json::to_vec(&compressed)?.len();
        let recent_len = serde_json::to_vec(&recent)?.len();
        assert_eq!(read(&db, &scope)?, [compressed, recent]);
        assert_eq!(
            archive_stats::read(&db, &scope, 30)?["scope"]["total"],
            json!({"events": 2, "body_bytes": decoded_len + recent_len})
        );
        let error = archive_scan::visit(
            &db,
            &scope,
            archive_scan::Direction::Ascending,
            archive_scan::PageLimits {
                events: 2,
                bytes: decoded_len - 1,
            },
            |_, _| panic!("the first compressed row exceeds the decoded page limit"),
        )
        .err()
        .context("the page cap applies to decoded bytes")?;
        assert_eq!(error.to_string(), "archive event exceeds page byte limit");
        Ok(())
    }

    /// Stored original metadata must agree with the decoded representation.
    #[test]
    fn tiered_decode_rejects_mismatched_hash_and_length() -> Result<()> {
        let raw = serde_json::to_vec(&event("a", 10, &"Synthetic text. ".repeat(512)))?;
        let stored = archive_codec::encode(&raw, 1)?;
        assert!(stored.len() < raw.len());
        let hash: [u8; 32] = Sha256::digest(&raw).into();
        let bytes = i64::try_from(raw.len())?;
        assert_eq!(decode_body(&stored, Some((&hash, bytes)))?, raw);
        assert!(decode_body(&stored, Some((&[0; 32], bytes))).is_err());
        assert!(decode_body(&stored, Some((&hash, bytes + 1))).is_err());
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
