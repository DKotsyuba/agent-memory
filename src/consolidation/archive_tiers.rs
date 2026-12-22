//! Explicit archive migration on an isolated copy and transactional age tiering.

use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, functions::FunctionFlags, params,
};
use sha2::{Digest, Sha256};

use super::{Event, Scope, archive_codec};

/// Archive format with tier metadata and mixed raw and encoded event bodies.
pub(super) const SCHEMA_VERSION: i64 = 2;
/// Session ID from the canonical event.
pub(super) const SESSION_COLUMN: &str = "session";
/// Current age tier, from raw L0 through L3.
pub(super) const TIER_COLUMN: &str = "tier";
/// Byte length of the canonical uncompressed event.
pub(super) const ORIGINAL_LEN_COLUMN: &str = "original_len";
/// Binary SHA-256 of the canonical uncompressed event.
pub(super) const ORIGINAL_HASH_COLUMN: &str = "original_hash";
/// Unix milliseconds of receipt, or migration for v1 rows.
pub(super) const RECEIVED_AT_COLUMN: &str = "received_at";
/// Positive archive-wide ingestion sequence, independent of event time.
pub(super) const SEQ_COLUMN: &str = "seq";

const DAY_MS: i64 = 86_400_000;
const MIN_AGES: [i64; 3] = [7 * DAY_MS, 30 * DAY_MS, 90 * DAY_MS];

const CREATE_INSERT_TRIGGER: &str = "
    CREATE TRIGGER main.consolidation_events_v2_insert
    AFTER INSERT ON consolidation_events
    BEGIN
        UPDATE consolidation_event_sequence
        SET last_seq = last_seq + 1
        WHERE singleton = 1 AND last_seq < 9223372036854775807;
        SELECT CASE WHEN changes() <> 1
                    THEN RAISE(ABORT, 'archive event sequence unavailable') END;

        UPDATE consolidation_events
        SET session = json_extract(CAST(NEW.body AS TEXT), '$.session'),
            tier = 0,
            original_len = length(NEW.body),
            original_hash = consolidation_event_sha256(NEW.body),
            received_at = CAST(round(unixepoch('subsec') * 1000) AS INTEGER),
            seq = (SELECT last_seq FROM consolidation_event_sequence WHERE singleton = 1)
        WHERE workspace = NEW.workspace AND principal = NEW.principal AND id = NEW.id;
        SELECT CASE WHEN changes() <> 1
                    THEN RAISE(ABORT, 'archive event metadata unavailable') END;
    END;";

const DUE_EVENTS: &str = "
    SELECT at, id FROM main.consolidation_events
    WHERE workspace = ?1 AND principal = ?2 AND tier = 0 AND at <= ?3
    UNION ALL
    SELECT at, id FROM main.consolidation_events
    WHERE workspace = ?1 AND principal = ?2 AND tier = 1 AND at <= ?4
    UNION ALL
    SELECT at, id FROM main.consolidation_events
    WHERE workspace = ?1 AND principal = ?2 AND tier = 2 AND at <= ?5
    ORDER BY at, id LIMIT ?6";

/// Register the insert trigger's pure digest function on a v2 writer connection.
pub(super) fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function(
        "consolidation_event_sha256",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let raw = ctx
                .get_raw(0)
                .as_blob()
                .map_err(|error| rusqlite::Error::UserFunctionError(error.into()))?;
            Ok(Sha256::digest(raw).to_vec())
        },
    )?;
    Ok(())
}

/// Install the two range scans used by archive v1 reads. Existing tiered
/// stores acquire these indexes in their ordinary authorized open transaction.
pub(super) fn index_history(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS main.consolidation_scope_seq
             ON consolidation_events (workspace, principal, seq);
         CREATE INDEX IF NOT EXISTS main.consolidation_session_seq
             ON consolidation_events (workspace, principal, session, seq);",
    )?;
    Ok(())
}

/// Migrate a caller-provided, isolated v1 copy in one SQLite transaction.
/// Legacy rows receive `now_ms` and sequences in primary key order.
pub(super) fn migrate(db: &mut Connection, now_ms: i64) -> Result<()> {
    db.pragma_update(None, "secure_delete", "ON")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_version(&tx, 1)?;
    register(&tx)?;

    tx.execute_batch(&format!(
        "ALTER TABLE main.consolidation_events ADD COLUMN {SESSION_COLUMN} TEXT NOT NULL DEFAULT '';
         ALTER TABLE main.consolidation_events ADD COLUMN {TIER_COLUMN} INTEGER NOT NULL DEFAULT 0
             CHECK ({TIER_COLUMN} BETWEEN 0 AND 3);
         ALTER TABLE main.consolidation_events ADD COLUMN {ORIGINAL_LEN_COLUMN} INTEGER NOT NULL DEFAULT 0
             CHECK ({ORIGINAL_LEN_COLUMN} >= 0);
         ALTER TABLE main.consolidation_events ADD COLUMN {ORIGINAL_HASH_COLUMN} BLOB NOT NULL DEFAULT X''
             CHECK (length({ORIGINAL_HASH_COLUMN}) IN (0, 32));
         ALTER TABLE main.consolidation_events ADD COLUMN {RECEIVED_AT_COLUMN} INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE main.consolidation_events ADD COLUMN {SEQ_COLUMN} INTEGER NOT NULL DEFAULT 0
             CHECK ({SEQ_COLUMN} >= 0);"
    ))?;
    let last_seq = backfill(&tx, now_ms)?;

    tx.execute_batch(
        "CREATE UNIQUE INDEX main.consolidation_events_seq ON consolidation_events (seq);
         CREATE INDEX main.consolidation_events_tier_order
             ON consolidation_events (workspace, principal, tier, at, id);
         CREATE TABLE main.consolidation_event_sequence (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             last_seq INTEGER NOT NULL CHECK (last_seq >= 0)
         ) STRICT;",
    )?;
    tx.execute(
        "INSERT INTO main.consolidation_event_sequence VALUES (1, ?1)",
        [last_seq],
    )?;
    tx.execute_batch(CREATE_INSERT_TRIGGER)?;
    index_history(&tx)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Backfill one row at a time in primary key order, updating only non-key columns.
fn backfill(db: &Connection, now_ms: i64) -> Result<i64> {
    let cutoffs = age_cutoffs(now_ms);
    let mut next = db.prepare(
        "SELECT workspace, principal, id, at, CASE WHEN length(body) BETWEEN 1 AND 33554432 THEN body END FROM main.consolidation_events
         WHERE (workspace, principal, id) > (?1, ?2, ?3)
         ORDER BY workspace, principal, id LIMIT 1",
    )?;
    let mut write = db.prepare(
        "UPDATE main.consolidation_events
         SET session = ?4, tier = ?5, original_len = ?6, original_hash = ?7,
             received_at = ?8, seq = ?9, body = ?10
         WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
    )?;

    let mut seq = 0_i64;
    let mut pending = db
        .query_row(
            "SELECT workspace, principal, id, at, CASE WHEN length(body) BETWEEN 1 AND 33554432 THEN body END FROM main.consolidation_events
             ORDER BY workspace, principal, id LIMIT 1",
            [],
            legacy_row,
        )
        .optional()?;
    while let Some((workspace, principal, id, at, raw)) = pending {
        let event = checked_event(&raw, &id, at)?;
        let tier = age_tier(cutoffs, at);
        let len = i64::try_from(raw.len())?;
        let hash = Sha256::digest(&raw);
        let body = if tier == 0 {
            raw
        } else {
            encode_verified(&raw, tier)?
        };
        seq = seq
            .checked_add(1)
            .context("archive event sequence exhausted")?;
        ensure!(
            write.execute(params![
                workspace,
                principal,
                id,
                event.session,
                tier,
                len,
                &hash[..],
                now_ms,
                seq,
                body
            ])? == 1,
            "archive migration failed to update event"
        );
        pending = next
            .query_row(params![workspace, principal, id], legacy_row)
            .optional()?;
    }
    Ok(seq)
}

type LegacyRow = (String, String, String, i64, Vec<u8>);

/// Read a v1 event and its SQL identity.
fn legacy_row(row: &Row<'_>) -> rusqlite::Result<LegacyRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

/// Promote up to `limit` events in one scope directly to their current age tier.
/// Oldest eligible events go first. Any failed verification rolls back the batch.
pub(super) fn advance(
    db: &mut Connection,
    scope: &Scope,
    now_ms: i64,
    limit: usize,
) -> Result<usize> {
    let limit = i64::try_from(limit).context("archive tier batch limit is too large")?;
    if limit == 0 {
        return Ok(0);
    }
    db.pragma_update(None, "secure_delete", "ON")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_version(&tx, SCHEMA_VERSION)?;

    let cutoffs = age_cutoffs(now_ms);
    let moved = {
        let mut due = tx.prepare(DUE_EVENTS)?;
        let keys = due
            .query_map(
                params![
                    scope.workspace,
                    scope.principal,
                    cutoffs[0],
                    cutoffs[1],
                    cutoffs[2],
                    limit
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut read = tx.prepare(
            "SELECT CASE WHEN length(body) BETWEEN 1 AND original_len AND original_len <= 33554432 THEN body END, session, original_len, original_hash FROM main.consolidation_events
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
        )?;
        let mut write = tx.prepare(
            "UPDATE main.consolidation_events SET tier = ?4, body = ?5
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
        )?;

        for (at, id) in &keys {
            let (body, session, len, hash) =
                read.query_row(params![scope.workspace, scope.principal, id], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                    ))
                })?;
            let raw = archive_codec::decode_checked(&body, Some(len))?;
            ensure!(
                i64::try_from(raw.len())? == len && &Sha256::digest(&raw)[..] == hash.as_slice(),
                "archive event digest or length mismatch"
            );
            ensure!(
                checked_event(&raw, id, *at)?.session == session,
                "archive event session mismatch"
            );
            let tier = age_tier(cutoffs, *at);
            let body = encode_verified(&raw, tier)?;
            ensure!(
                write.execute(params![scope.workspace, scope.principal, id, tier, body])? == 1,
                "archive tier advance failed to update event"
            );
        }
        keys.len()
    };
    tx.commit()?;
    Ok(moved)
}

/// Require the expected main archive version before writing.
fn require_version(db: &Connection, expected: i64) -> Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == expected,
        "unsupported archive schema version for tier operation"
    );
    Ok(())
}

/// Compute inclusive event-time cutoffs. A cutoff below i64::MIN has no eligible events.
fn age_cutoffs(now_ms: i64) -> [Option<i64>; 3] {
    MIN_AGES.map(|age| now_ms.checked_sub(age))
}

/// Assign the coldest eligible tier. L4 and L5 require an independent backup gate.
fn age_tier(cutoffs: [Option<i64>; 3], at: i64) -> u8 {
    match cutoffs {
        [_, _, Some(cutoff)] if at <= cutoff => 3,
        [_, Some(cutoff), _] if at <= cutoff => 2,
        [Some(cutoff), _, _] if at <= cutoff => 1,
        _ => 0,
    }
}

/// Verify SQL identity and the exact canonical serialization of a stored event.
fn checked_event(raw: &[u8], id: &str, at: i64) -> Result<Event> {
    let event: Event = serde_json::from_slice(raw).context("invalid stored event JSON")?;
    ensure!(
        event.id == id && event.at == at,
        "archive event identity mismatch"
    );
    ensure!(
        serde_json::to_vec(&event)? == raw,
        "noncanonical archive event body"
    );
    Ok(event)
}

/// Encode a cold body and verify that the stored bytes decode exactly.
fn encode_verified(raw: &[u8], tier: u8) -> Result<Vec<u8>> {
    let body = archive_codec::encode(raw, tier)?;
    ensure!(
        archive_codec::decode(&body)? == raw,
        "archive event compression round trip mismatch"
    );
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consolidation::archive;

    const NOW: i64 = 180 * DAY_MS;

    #[derive(Debug, PartialEq, Eq)]
    struct Stored {
        body: Vec<u8>,
        session: String,
        tier: u8,
        original_len: i64,
        original_hash: Vec<u8>,
        received_at: i64,
        seq: i64,
    }

    /// Initialize a synthetic v1 database with the production connection settings.
    fn v1() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.pragma_update(None, "trusted_schema", "OFF")?;
        archive::init(&db)?;
        db.pragma_update(None, "user_version", 1)?;
        Ok(db)
    }

    /// Construct a test archive partition.
    fn scope(principal: &str) -> Scope {
        Scope {
            workspace: "workspace".into(),
            principal: principal.into(),
        }
    }

    /// Construct a canonical event at the given age relative to NOW.
    fn event(id: &str, age_ms: i64) -> Event {
        Event {
            id: id.into(),
            session: "session-étude".into(),
            origin: "primary".into(),
            actor: "unknown".into(),
            kind: "message".into(),
            at: NOW - age_ms,
            text: "A test event with exact bytes. ".repeat(20),
        }
    }

    /// Insert raw JSON using the same column list as production ingest.
    fn insert(db: &Connection, scope: &Scope, event: &Event) -> Result<()> {
        db.execute(
            "INSERT INTO consolidation_events (workspace, principal, id, at, body)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                scope.workspace,
                scope.principal,
                event.id,
                event.at,
                serde_json::to_vec(event)?
            ],
        )?;
        Ok(())
    }

    /// Read all new columns and the body of a stored event.
    fn stored(db: &Connection, scope: &Scope, id: &str) -> Result<Stored> {
        Ok(db.query_row(
            "SELECT body, session, tier, original_len, original_hash, received_at, seq
             FROM consolidation_events WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
            params![scope.workspace, scope.principal, id],
            |row| {
                Ok(Stored {
                    body: row.get(0)?,
                    session: row.get(1)?,
                    tier: row.get(2)?,
                    original_len: row.get(3)?,
                    original_hash: row.get(4)?,
                    received_at: row.get(5)?,
                    seq: row.get(6)?,
                })
            },
        )?)
    }

    /// Verify age boundaries, byte identity, proofs, checkpoints and cascades.
    #[test]
    fn migrates_canonical_rows_and_preserves_archive_relations() -> Result<()> {
        let mut db = v1()?;
        let scope = scope("owner");
        let events = [
            event("a", -1),
            event("b", 7 * DAY_MS - 1),
            event("c", 7 * DAY_MS),
            event("d", 30 * DAY_MS - 1),
            event("e", 30 * DAY_MS),
            event("f", 90 * DAY_MS - 1),
            event("g", 90 * DAY_MS),
        ];
        let count = archive::ingest(&mut db, &scope, "stream", 0, 7, &events)?;
        assert_eq!(count, events.len());
        db.execute(
            "INSERT INTO consolidation_evidence (workspace, principal, id, proof)
             VALUES (?1, ?2, 'g', 'proof')",
            params![scope.workspace, scope.principal],
        )?;

        migrate(&mut db, NOW)?;
        require_version(&db, 2)?;
        assert!(migrate(&mut db, NOW).is_err());
        assert_eq!(archive::checkpoint(&db, &scope, "stream")?, 7);

        for (index, (event, tier)) in events.iter().zip([0, 0, 1, 1, 2, 2, 3]).enumerate() {
            let row = stored(&db, &scope, &event.id)?;
            let raw = serde_json::to_vec(event)?;
            assert_eq!(row.tier, tier);
            assert_eq!(row.session, event.session);
            assert_eq!(row.original_len, i64::try_from(raw.len())?);
            assert_eq!(row.original_hash, Sha256::digest(&raw).to_vec());
            assert_eq!(row.received_at, NOW);
            assert_eq!(row.seq, i64::try_from(index)? + 1);
            assert_eq!(archive_codec::decode(&row.body)?, raw);
            if tier == 0 {
                assert_eq!(row.body, raw);
            } else {
                assert_ne!(row.body, raw);
            }
        }

        let proof: String =
            db.query_row("SELECT proof FROM consolidation_evidence", [], |row| {
                row.get(0)
            })?;
        assert_eq!(proof, "proof");
        db.execute("DELETE FROM consolidation_events WHERE id = 'g'", [])?;
        let remaining: i64 =
            db.query_row("SELECT count(*) FROM consolidation_evidence", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, 0);
        Ok(())
    }

    /// Verify the trigger leaves raw ingestion intact and sequences survive deletion.
    #[test]
    fn new_events_receive_metadata_and_never_reuse_committed_sequences() -> Result<()> {
        let mut db = v1()?;
        let owner = scope("owner");
        insert(&db, &owner, &event("a", 0))?;
        migrate(&mut db, NOW)?;
        db.execute("DELETE FROM consolidation_events", [])?;

        let cold = event("a", 90 * DAY_MS);
        assert_eq!(
            archive::ingest(&mut db, &owner, "stream", 0, 1, std::slice::from_ref(&cold))?,
            1
        );
        let row = stored(&db, &owner, "a")?;
        assert_eq!(row.body, serde_json::to_vec(&cold)?);
        assert_eq!(row.session, cold.session);
        assert_eq!(row.tier, 0);
        assert_eq!(row.original_len, i64::try_from(row.body.len())?);
        assert_eq!(row.original_hash, Sha256::digest(&row.body).to_vec());
        assert!(row.received_at > NOW);
        assert_eq!(row.seq, 2);

        let other = scope("other");
        insert(&db, &other, &cold)?;
        assert_eq!(stored(&db, &other, "a")?.seq, 3);
        Ok(())
    }

    /// Exercise the batch bound and successive age promotions within one scope.
    #[test]
    fn advances_oldest_eligible_rows_within_scope_and_stops_at_l3() -> Result<()> {
        let mut db = v1()?;
        let owner = scope("owner");
        let other = scope("other");
        migrate(&mut db, NOW)?;

        insert(&db, &owner, &event("aged", 90 * DAY_MS))?;
        insert(&db, &owner, &event("next", 7 * DAY_MS))?;
        insert(&db, &owner, &event("future", -1))?;
        insert(&db, &other, &event("aged", 100 * DAY_MS))?;
        assert_eq!(advance(&mut db, &owner, NOW, 0)?, 0);
        assert_eq!(advance(&mut db, &owner, NOW, 1)?, 1);
        assert_eq!(stored(&db, &owner, "aged")?.tier, 3);
        assert_eq!(stored(&db, &owner, "next")?.tier, 0);
        assert_eq!(stored(&db, &owner, "future")?.tier, 0);
        assert_eq!(stored(&db, &other, "aged")?.tier, 0);

        let original = stored(&db, &owner, "next")?;
        for (elapsed_days, tier) in [(0, 1), (23, 2), (83, 3)] {
            assert_eq!(advance(&mut db, &owner, NOW + elapsed_days * DAY_MS, 1)?, 1);
            let mut row = stored(&db, &owner, "next")?;
            assert_eq!(row.tier, tier);
            assert_ne!(row.body, original.body);
            assert_eq!(archive_codec::decode(&row.body)?, original.body);
            row.body = original.body.clone();
            row.tier = 0;
            assert_eq!(row, original);
        }
        assert_eq!(advance(&mut db, &owner, i64::MAX, 10)?, 1);
        assert_eq!(stored(&db, &owner, "future")?.tier, 3);
        assert_eq!(advance(&mut db, &owner, i64::MAX, 10)?, 0);
        assert_eq!(advance(&mut db, &owner, i64::MIN, 10)?, 0);
        Ok(())
    }

    /// Failure after a successful backfill update rolls back metadata, bodies and version.
    #[test]
    fn migration_rolls_back_on_identity_or_serialization_failure() -> Result<()> {
        let owner = scope("owner");
        let first = event("a", 90 * DAY_MS);
        let second = event("z", 0);
        let mut noncanonical = serde_json::to_vec(&second)?;
        noncanonical.push(b' ');
        let wrong_id = serde_json::to_vec(&event("different", 0))?;

        for (invalid, message) in [
            (noncanonical, "noncanonical"),
            (wrong_id, "identity mismatch"),
        ] {
            let mut db = v1()?;
            insert(&db, &owner, &first)?;
            db.execute(
                "INSERT INTO consolidation_events (workspace, principal, id, at, body)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    owner.workspace,
                    owner.principal,
                    second.id,
                    second.at,
                    invalid
                ],
            )?;
            let error = migrate(&mut db, NOW)
                .err()
                .context("migration accepted invalid event")?;
            assert!(error.to_string().contains(message));
            require_version(&db, 1)?;
            let columns: i64 = db.query_row(
                "SELECT count(*) FROM pragma_table_info('consolidation_events')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(columns, 5);
            let body: Vec<u8> = db.query_row(
                "SELECT body FROM consolidation_events WHERE id = 'a'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(body, serde_json::to_vec(&first)?);
        }
        Ok(())
    }

    /// A corrupted later row rolls back promotions already processed in the same batch.
    #[test]
    fn advance_rolls_back_on_original_digest_mismatch() -> Result<()> {
        let mut db = v1()?;
        let owner = scope("owner");
        migrate(&mut db, NOW)?;
        insert(&db, &owner, &event("a", 31 * DAY_MS))?;
        insert(&db, &owner, &event("z", 30 * DAY_MS))?;
        let first = stored(&db, &owner, "a")?;
        let second = stored(&db, &owner, "z")?;
        db.execute(
            "UPDATE consolidation_events SET original_hash = zeroblob(32) WHERE id = 'z'",
            [],
        )?;

        let error = advance(&mut db, &owner, NOW, 2)
            .err()
            .context("advance accepted invalid digest")?;
        assert!(error.to_string().contains("digest or length mismatch"));
        assert_eq!(stored(&db, &owner, "a")?, first);
        assert_eq!(stored(&db, &owner, "z")?.tier, 0);

        db.execute(
            "UPDATE consolidation_events SET original_hash = ?1 WHERE id = 'z'",
            [second.original_hash],
        )?;
        assert_eq!(advance(&mut db, &owner, NOW, 2)?, 2);
        Ok(())
    }
}
