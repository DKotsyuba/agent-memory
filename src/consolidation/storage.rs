//! Private SQLite storage for the consolidation archive and session tombstones.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{Scope, archive, archive_tiers};

const DATABASE: &str = "sessions.sqlite";
const SIDECARS: [&str; 3] = [
    "sessions.sqlite-journal",
    "sessions.sqlite-wal",
    "sessions.sqlite-shm",
];
const APPLICATION_ID: i64 = 0x414d5353; // AMSS
const SCHEMA_VERSION: i64 = 1;
const TIERED_SCHEMA_VERSION: i64 = 2;

fn validate_file(path: &Path, uid: u32) -> Result<bool> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("inspect archive file"),
    };
    ensure!(
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.mode() & 0o7777 == 0o600
            && metadata.nlink() == 1,
        "archive database and sidecars must be owner-only regular files with one link"
    );
    Ok(true)
}

/// Open a legacy or migrated archive under stable, private ancestors. New archives use v1.
pub(crate) fn open(dir: &Path) -> Result<Connection> {
    ensure!(dir.is_absolute(), "archive directory must be absolute");
    ensure!(
        dir.canonicalize()?.as_os_str() == dir.as_os_str(),
        "archive directory must be canonical and symlink-free"
    );
    let uid = rustix::process::geteuid().as_raw();
    let metadata = dir.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o7777 == 0o700,
        "archive directory must be owned by the service with mode 0700"
    );

    let path = dir.join(DATABASE);
    let exists = validate_file(&path, uid)?;
    let mut has_sidecars = false;
    for name in SIDECARS {
        has_sidecars |= validate_file(&dir.join(name), uid)?;
    }
    if !exists {
        ensure!(
            !has_sidecars,
            "archive sidecars exist without their database"
        );
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file.set_permissions(fs::Permissions::from_mode(0o600))?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                ensure!(validate_file(&path, uid)?, "archive database disappeared");
            }
            Err(error) => return Err(error).context("create private archive database"),
        }
    }

    let mut db = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    db.pragma_update(None, "trusted_schema", "OFF")?;

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let application: i64 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if (application, version) == (0, 0) {
        ensure!(
            path.metadata()?.len() == 0,
            "refusing to initialize an unmarked SQLite database"
        );
        let empty: bool = tx.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
            [],
            |row| row.get(0),
        )?;
        ensure!(empty, "refusing to initialize a foreign SQLite database");
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else {
        ensure!(
            application == APPLICATION_ID,
            "foreign archive application ID"
        );
        ensure!(
            matches!(version, SCHEMA_VERSION | TIERED_SCHEMA_VERSION),
            "unsupported archive schema version"
        );
    }
    if version == TIERED_SCHEMA_VERSION {
        tx.prepare(
            "SELECT session, original_hash, original_len, tier
             FROM main.consolidation_events LIMIT 0",
        )
        .context("invalid tiered archive schema")?;
        archive_tiers::register(&tx)?;
    }
    archive::init(&tx)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_tombstones (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             session TEXT NOT NULL,
             PRIMARY KEY (workspace, principal, session)
         ) WITHOUT ROWID;",
    )?;
    tx.commit()?;

    let journal_mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    ensure!(
        journal_mode.eq_ignore_ascii_case("wal"),
        "archive requires WAL mode"
    );
    for name in SIDECARS {
        validate_file(&dir.join(name), uid)?;
    }
    Ok(db)
}

/// Whether this connection uses the migrated archive metadata columns.
pub(super) fn has_tiers(db: &Connection) -> Result<bool> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(version == TIERED_SCHEMA_VERSION)
}

fn table_exists(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

/// Do not select destructive targets from an unchecked secondary session index.
pub(super) fn verify_sessions(db: &Connection, scope: &Scope) -> Result<()> {
    if !has_tiers(db)? {
        return Ok(());
    }
    let mut statement = db.prepare(&format!(
        "SELECT {} FROM consolidation_events e WHERE workspace=? AND principal=?",
        archive::body_columns(true)
    ))?;
    let mut rows = statement.query(params![scope.workspace, scope.principal])?;
    while let Some(row) = rows.next()? {
        archive::read_body(row, true)?;
    }
    Ok(())
}

/// Atomically tombstone a scoped session and return the number of events removed.
/// Delete vectors for those events and invalidate every cycle that used them.
/// Release affected coverage so surviving evidence can be scheduled again.
/// The caller checkpoints the WAL after this commit.
pub(crate) fn forget(db: &mut Connection, scope: &Scope, session: &str) -> Result<usize> {
    db.pragma_update(None, "secure_delete", "ON")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let target = params![scope.workspace, scope.principal, session];
    verify_sessions(&tx, scope)?;
    let session_column = if has_tiers(&tx)? {
        "session"
    } else {
        "json_extract(CAST(body AS TEXT), '$.session')"
    };
    let session_events = format!(
        "SELECT id FROM consolidation_events
         WHERE workspace = ?1 AND principal = ?2 AND {session_column} = ?3"
    );
    tx.execute(
        "INSERT INTO consolidation_tombstones (workspace, principal, session)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (workspace, principal, session) DO NOTHING",
        target,
    )?;
    // Resolve derived rows while the archive still maps event IDs to sessions.
    if table_exists(&tx, "consolidation_vectors")? {
        tx.execute(
            &format!(
                "DELETE FROM consolidation_vectors
                 WHERE workspace = ?1 AND principal = ?2 AND event_id IN ({session_events})"
            ),
            target,
        )?;
    }
    if table_exists(&tx, "consolidation_cycle_members")? {
        let mut affected = tx.prepare(&format!(
            "SELECT DISTINCT cycle_id FROM consolidation_cycle_members
             WHERE workspace = ?1 AND principal = ?2 AND event_id IN ({session_events})"
        ))?;
        let cycles = affected
            .query_map(target, |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut uncover = tx.prepare(
            "DELETE FROM consolidation_cycle_members
             WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3",
        )?;
        let mut remove_cycle = table_exists(&tx, "consolidation_cycles")?
            .then(|| {
                tx.prepare(
                    "DELETE FROM consolidation_cycles
                     WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
                )
            })
            .transpose()?;
        for id in cycles {
            let cycle = params![scope.workspace, scope.principal, id];
            uncover.execute(cycle)?;
            // The review ledger's delete trigger removes the matching decision.
            if let Some(remove_cycle) = &mut remove_cycle {
                remove_cycle.execute(cycle)?;
            }
        }
    }
    let removed = tx.execute(
        &format!(
            "DELETE FROM consolidation_events
             WHERE workspace = ?1 AND principal = ?2 AND {session_column} = ?3"
        ),
        target,
    )?;
    tx.commit()?;
    Ok(removed)
}

/// Check whether this exact scope and session have a durable tombstone.
pub(crate) fn forgotten(db: &Connection, scope: &Scope, session: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM consolidation_tombstones
             WHERE workspace = ?1 AND principal = ?2 AND session = ?3
         )",
        params![scope.workspace, scope.principal, session],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::{Value, json};

    use super::*;
    use crate::consolidation::{Event, cycle, review, semantic};

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    fn event(id: &str, session: &str, body: &str) -> Event {
        Event {
            id: id.into(),
            session: session.into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 1,
            text: body.into(),
        }
    }

    fn private_dir() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    fn reviewed_cycle(
        db: &mut Connection,
        scope: &Scope,
        day: &str,
        events: &[Event],
        evidence: &Event,
    ) -> Result<Value> {
        let batch = cycle::prepare(db, scope, events, day, 4096)?;
        let id = batch["id"].as_str().context("missing fixture cycle ID")?;
        cycle::complete(
            db,
            scope,
            id,
            events,
            &json!([{
                "kind": "fact",
                "target": "Fixture report",
                "evidence": [{"id": evidence.id, "quote": evidence.text}]
            }]),
        )?;
        review::decide(db, scope, id, "accept", "verified")
    }

    #[test]
    fn purge_removes_only_matching_events_and_survives_reopen() -> Result<()> {
        const CANARY: &str = "synthetic-body-to-remove-from-archive";
        let dir = private_dir()?;
        let path = dir.path().canonicalize()?;
        let mut db = open(&path)?;
        let owner = scope("project", "owner");
        let other_principal = scope("project", "other");
        let other_workspace = scope("elsewhere", "owner");
        let keep = event("keep", "session-old", "keep this event");
        let peer = event("overlap", "session", "keep this scoped peer");
        archive::ingest(
            &mut db,
            &owner,
            "stream",
            0,
            1,
            &[event("overlap", "session", CANARY), keep.clone()],
        )?;
        for other in [&other_principal, &other_workspace] {
            archive::ingest(&mut db, other, "stream", 0, 1, std::slice::from_ref(&peer))?;
        }
        let busy: i64 = db.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| row.get(0))?;
        assert_eq!(busy, 0);
        assert!(
            fs::read(path.join(DATABASE))?
                .windows(CANARY.len())
                .any(|part| part == CANARY.as_bytes())
        );

        assert_eq!(forget(&mut db, &owner, "session")?, 1);
        assert_eq!(forget(&mut db, &owner, "session")?, 0);
        assert_eq!(archive::checkpoint(&db, &owner, "stream")?, 1);
        assert_eq!(archive::read(&db, &owner)?, [keep]);
        for other in [&other_principal, &other_workspace] {
            assert_eq!(archive::read(&db, other)?, std::slice::from_ref(&peer));
            assert!(!forgotten(&db, other, "session")?);
        }
        let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        assert_eq!(busy, 0);
        assert_eq!(fs::metadata(path.join("sessions.sqlite-wal"))?.len(), 0);
        let bytes = fs::read(path.join(DATABASE))?;
        assert!(
            !bytes
                .windows(CANARY.len())
                .any(|part| part == CANARY.as_bytes())
        );
        drop(db);

        let db = open(&path)?;
        assert!(forgotten(&db, &owner, "session")?);
        assert!(!forgotten(&db, &owner, "session-old")?);
        Ok(())
    }

    /// Remove affected reviews and requeue surviving evidence from both kinds of cycle.
    #[test]
    fn forget_selectively_purges_vectors_and_cycles() -> Result<()> {
        let dir = private_dir()?;
        let path = dir.path().canonicalize()?;
        let mut db = open(&path)?;
        let owner = scope("project", "owner");
        let peers = [scope("project", "other"), scope("elsewhere", "owner")];
        let keep = event("keep", "keep-session", "Independent fixture evidence");
        let forgotten_completed = event("drop-completed", "session", "Shared fixture text");
        let survivor = event("survivor", "keep-session", "Shared fixture text");
        let forgotten_unfinished = event("drop-unfinished", "session", "Unfinished fixture text");
        let restart = event("restart", "keep-session", "Surviving unfinished evidence");
        let events = [
            keep.clone(),
            forgotten_completed.clone(),
            survivor.clone(),
            forgotten_unfinished,
            restart.clone(),
        ];
        let day = "2026-12-13";
        archive::ingest(&mut db, &owner, "stream", 0, 1, &events)?;
        let keep_review = reviewed_cycle(&mut db, &owner, "2026-12-11", &events[..1], &keep)?;
        reviewed_cycle(&mut db, &owner, "2026-12-12", &events[1..3], &survivor)?;
        let interrupted = cycle::prepare(&mut db, &owner, &events[3..], day, 4096)?;
        let interrupted_id = interrupted["id"]
            .as_str()
            .context("missing interrupted cycle ID")?;
        for fingerprint in ["first", "second"] {
            semantic::index(&mut db, &owner, &events, fingerprint, |texts| {
                Ok(vec![vec![1.0]; texts.len()])
            })?;
        }
        let mut peer_reviews = Vec::new();
        for peer in &peers {
            let events = std::slice::from_ref(&forgotten_completed);
            archive::ingest(&mut db, peer, "stream", 0, 1, events)?;
            peer_reviews.push(reviewed_cycle(
                &mut db,
                peer,
                day,
                events,
                &forgotten_completed,
            )?);
            semantic::index(&mut db, peer, events, "first", |texts| {
                Ok(vec![vec![1.0]; texts.len()])
            })?;
        }

        assert_eq!(forget(&mut db, &owner, "session")?, 2);
        drop(db);
        let mut db = open(&path)?;
        assert_eq!(forget(&mut db, &owner, "session")?, 0);
        assert!(forgotten(&db, &owner, "session")?);
        assert_eq!(review::list(&db, &owner)?, json!([keep_review]));
        let reviews: i64 = db.query_row(
            "SELECT count(*) FROM consolidation_reviews WHERE workspace = ?1 AND principal = ?2",
            params![owner.workspace, owner.principal],
            |row| row.get(0),
        )?;
        assert_eq!(reviews, 1);
        for fingerprint in ["first", "second"] {
            assert_eq!(
                semantic::search(&db, &owner, fingerprint, &[1.0], 10)?,
                ["keep", "restart", "survivor"],
            );
        }
        for (peer, receipt) in peers.iter().zip(peer_reviews) {
            assert_eq!(review::list(&db, peer)?, json!([receipt]));
            assert_eq!(
                semantic::search(&db, peer, "first", &[1.0], 10)?,
                ["drop-completed"],
            );
        }
        let events = archive::read(&db, &owner)?;
        assert_eq!(events, [keep, restart.clone(), survivor.clone()]);
        assert!(cycle::complete(&mut db, &owner, interrupted_id, &events, &json!([])).is_err());
        let next = cycle::prepare(&mut db, &owner, &events, day, 4096)?;
        assert_eq!(next["events"], json!([restart, survivor]));
        Ok(())
    }

    /// A failed archive deletion restores derived data and rolls back the tombstone.
    #[test]
    fn deletion_failure_rolls_back_tombstone_and_derived_deletions() -> Result<()> {
        let dir = private_dir()?;
        let mut db = open(&dir.path().canonicalize()?)?;
        let owner = scope("project", "owner");
        let stored = event("id", "session", "synthetic text");
        let events = std::slice::from_ref(&stored);
        archive::ingest(&mut db, &owner, "stream", 0, 1, events)?;
        let receipt = reviewed_cycle(&mut db, &owner, "2026-12-11", events, &stored)?;
        semantic::index(&mut db, &owner, events, "first", |texts| {
            Ok(vec![vec![1.0]; texts.len()])
        })?;
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON consolidation_events
             BEGIN SELECT RAISE(ABORT, 'delete failed'); END;",
        )?;
        assert!(forget(&mut db, &owner, "session").is_err());
        assert!(!forgotten(&db, &owner, "session")?);
        assert_eq!(archive::read(&db, &owner)?, events);
        assert_eq!(review::list(&db, &owner)?, json!([receipt]));
        assert_eq!(semantic::search(&db, &owner, "first", &[1.0], 10)?, ["id"],);
        assert!(cycle::prepare(&mut db, &owner, events, "2026-12-12", 4096)?.is_null());
        Ok(())
    }

    #[test]
    fn rejects_symlinks_and_insecure_files() -> Result<()> {
        let dir = private_dir()?;
        let path = dir.path().canonicalize()?;
        let alias = path.join("alias");
        symlink(&path, &alias)?;
        assert!(open(&alias).is_err());
        assert!(
            open(
                &path
                    .join("..")
                    .join(path.file_name().context("missing directory name")?)
            )
            .is_err()
        );

        let database = path.join(DATABASE);
        fs::write(&database, [])?;
        fs::set_permissions(&database, fs::Permissions::from_mode(0o644))?;
        assert!(open(&path).is_err());
        fs::remove_file(&database)?;
        drop(open(&path)?);
        assert_eq!(fs::metadata(&database)?.mode() & 0o7777, 0o600);

        symlink(&database, path.join("sessions.sqlite-wal"))?;
        assert!(open(&path).is_err());
        Ok(())
    }

    #[test]
    fn rejects_foreign_and_future_schemas() -> Result<()> {
        let dir = private_dir()?;
        let path = dir.path().canonicalize()?;
        let db = open(&path)?;
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            SCHEMA_VERSION
        );
        db.pragma_update(None, "user_version", TIERED_SCHEMA_VERSION + 1)?;
        drop(db);
        assert!(open(&path).is_err());

        let dir = private_dir()?;
        let path = dir.path().canonicalize()?;
        let db = Connection::open(path.join(DATABASE))?;
        db.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")?;
        drop(db);
        fs::set_permissions(path.join(DATABASE), fs::Permissions::from_mode(0o600))?;
        assert!(open(&path).is_err());
        Ok(())
    }
}
