//! Keep forget intents in private state outside the archive's restore boundary.
//!
//! Restore only while all archive processes are stopped. Keep the current ledger
//! and its recovery journal in a separate directory across archive restores.
//! Callers serialize reconciliation, forget, ingest and visibility under the
//! archive maintenance lock. Open and reconcile before publishing the archive.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{Redactor, Scope, storage, valid};

const DATABASE: &str = "forget.sqlite";
const ROLLBACK_JOURNAL: &str = "forget.sqlite-journal";
const APPLICATION_ID: i64 = 0x414d464c; // AMFL
const SCHEMA_VERSION: i64 = 1;

/// One archive's independently durable deletion intents. Cold storage also
/// keeps its catalog and revocable per-session keys in this database.
pub(super) struct Ledger {
    db: Connection,
    directory: PathBuf,
    file_id: (u64, u64),
    scope: Scope,
    identity: Vec<u8>,
    redactor: Redactor,
}

impl Ledger {
    /// Explicit one-time provisioning. Never use this to replace a lost ledger
    /// or as an automatic fallback on open. The caller must hold the archive
    /// maintenance lock and keep all archive operations offline.
    pub(super) fn initialize(dir: &Path, scope: &Scope) -> Result<Self> {
        let directory = private_directory(dir)?;
        let redactor = Redactor::with_key(None)?;
        ensure!(
            valid(&redactor, &scope.workspace) && valid(&redactor, &scope.principal),
            "invalid forget ledger scope"
        );
        let path = dir.join(DATABASE);
        ensure!(
            private_file(&path)?.is_none(),
            "forget ledger already exists"
        );
        ensure!(
            !check_sidecars(dir)?,
            "forget ledger recovery journal exists without its database"
        );

        let temporary = tempfile::NamedTempFile::new_in(dir)?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let mut db = connect(temporary.path())?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.execute_batch(
            "CREATE TABLE ledger_identity (
                 id INTEGER PRIMARY KEY CHECK(id = 1),
                 workspace TEXT NOT NULL,
                 principal TEXT NOT NULL,
                 identity BLOB NOT NULL CHECK(length(identity) = 32)
             ) STRICT;
             CREATE TABLE forget_intents (
                 session TEXT PRIMARY KEY NOT NULL
             ) STRICT, WITHOUT ROWID;",
        )?;
        tx.execute(
            "INSERT INTO ledger_identity VALUES(1, ?1, ?2, randomblob(32))",
            params![scope.workspace, scope.principal],
        )?;
        tx.commit()?;
        db.close().map_err(|(_, error)| error)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(&path)
            .map_err(|error| error.error)?;
        directory.sync_all()?;
        Self::open(dir, scope)
    }

    /// Require existing private, intact ledger state for this exact scope.
    /// Missing state, including on startup after restore, is an error.
    pub(super) fn open(dir: &Path, scope: &Scope) -> Result<Self> {
        private_directory(dir)?;
        let path = dir.join(DATABASE);
        let metadata = private_file(&path)?.context("forget ledger is missing")?;
        check_sidecars(dir)?;
        let db = connect(&path)?;
        let application: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(
            (application, version) == (APPLICATION_ID, SCHEMA_VERSION),
            "invalid forget ledger format"
        );
        let check: String = db.pragma_query_value(None, "quick_check", |r| r.get(0))?;
        ensure!(check == "ok", "damaged forget ledger");
        let identity: Option<Vec<u8>> = db
            .query_row(
                "SELECT identity FROM ledger_identity
                 WHERE id = 1 AND workspace = ?1 AND principal = ?2",
                params![scope.workspace, scope.principal],
                |r| r.get(0),
            )
            .optional()?;
        let identity = identity
            .filter(|value| value.len() == 32)
            .context("forget ledger scope mismatch")?;
        Ok(Self {
            db,
            directory: dir.to_owned(),
            file_id: (metadata.dev(), metadata.ino()),
            scope: scope.clone(),
            identity,
            redactor: Redactor::with_key(None)?,
        })
    }

    /// Replay outstanding intents against a legacy or migrated archive before
    /// serving it. Import archive tombstones to preserve earlier deletions.
    /// An error can follow some completed purges. Keep the archive unavailable
    /// until a full retry succeeds. The caller must verify archive scope first.
    pub(super) fn reconcile(&mut self, archive: &mut Connection) -> Result<()> {
        self.check_ledger_file()?;
        self.check_archive_location(archive)?;

        archive.execute_batch(
            "CREATE TABLE IF NOT EXISTS consolidation_forget_ledger (
                 id INTEGER PRIMARY KEY CHECK(id = 1),
                 identity BLOB NOT NULL CHECK(length(identity) = 32)
             ) STRICT;",
        )?;
        // Older backups have no binding. Once bound, a different ledger cannot
        // open that snapshot even if its scope matches.
        archive.execute(
            "INSERT INTO consolidation_forget_ledger VALUES(1, ?1)
             ON CONFLICT(id) DO NOTHING",
            [&self.identity],
        )?;
        self.check_archive_identity(archive)?;

        {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut query = archive.prepare(
                "SELECT session FROM consolidation_tombstones
                 WHERE workspace = ?1 AND principal = ?2",
            )?;
            let mut legacy = query.query(params![self.scope.workspace, self.scope.principal])?;
            while let Some(row) = legacy.next()? {
                let session: String = row.get(0)?;
                validate_session(&self.redactor, &session)?;
                record(&tx, &session)?;
            }
            tx.commit()?;
        }

        storage::verify_sessions(archive, &self.scope)?;
        let mut query = self.db.prepare("SELECT session FROM forget_intents")?;
        let mut intents = query.query([])?;
        while let Some(row) = intents.next()? {
            let session: String = row.get(0)?;
            validate_session(&self.redactor, &session)?;
            // storage::forget commits the archive tombstone and derivative
            // deletion in one transaction. Its committed tombstone is a receipt.
            if !storage::forgotten(archive, &self.scope, &session)? || (storage::has_tiers(archive)? && archive.query_row("SELECT EXISTS(SELECT 1 FROM consolidation_events WHERE workspace=? AND principal=? AND session=?)",rusqlite::params![self.scope.workspace,self.scope.principal,session],|r|r.get::<_,bool>(0))?) {
                storage::forget(archive, &self.scope, &session)?;
            }
        }
        Ok(())
    }

    /// Commit the intent before touching archive data. If deletion then fails,
    /// deny further archive access until reconciliation succeeds. The caller
    /// checkpoints the archive WAL after a successful return.
    pub(super) fn forget(&mut self, archive: &mut Connection, session: &str) -> Result<usize> {
        self.check_ledger_file()?;
        self.check_archive_location(archive)?;
        self.check_archive_identity(archive)?;
        validate_session(&self.redactor, session)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        record(&tx, session)?;
        tx.commit()?;
        storage::forget(archive, &self.scope, session)
    }

    /// Only lend the independent store to the archive bound to this live ledger.
    pub(super) fn cold_db(
        &mut self,
        archive: &Connection,
        scope: &Scope,
    ) -> Result<&mut Connection> {
        ensure!(scope == &self.scope, "cold storage scope mismatch");
        self.check_ledger_file()?;
        self.check_archive_location(archive)?;
        self.check_archive_identity(archive)?;
        Ok(&mut self.db)
    }

    fn check_ledger_file(&self) -> Result<()> {
        let metadata =
            private_file(&self.directory.join(DATABASE))?.context("forget ledger is missing")?;
        ensure!(
            (metadata.dev(), metadata.ino()) == self.file_id,
            "forget ledger file was replaced"
        );
        Ok(())
    }

    fn check_archive_location(&self, archive: &Connection) -> Result<()> {
        let directory = archive
            .path()
            .filter(|path| !path.is_empty())
            .and_then(|path| Path::new(path).parent())
            .context("forget ledger requires a file-backed archive")?
            .canonicalize()?;
        ensure!(
            !self.directory.starts_with(&directory) && !directory.starts_with(&self.directory),
            "forget ledger and archive directories must be separate"
        );
        Ok(())
    }

    fn check_archive_identity(&self, archive: &Connection) -> Result<()> {
        let matches: bool = archive.query_row(
            "SELECT identity = ?1 FROM consolidation_forget_ledger WHERE id = 1",
            [&self.identity],
            |r| r.get(0),
        )?;
        ensure!(matches, "archive forget ledger mismatch");
        Ok(())
    }
}

fn validate_session(redactor: &Redactor, session: &str) -> Result<()> {
    ensure!(
        !session.trim().is_empty() && valid(redactor, session),
        "invalid forget session identifier"
    );
    Ok(())
}

fn record(db: &Connection, session: &str) -> Result<()> {
    db.execute(
        "INSERT INTO forget_intents VALUES(?1) ON CONFLICT(session) DO NOTHING",
        [session],
    )?;
    Ok(())
}

fn private_directory(dir: &Path) -> Result<File> {
    ensure!(
        dir.is_absolute() && dir.canonicalize()?.as_os_str() == dir.as_os_str(),
        "forget ledger directory must be canonical and symlink-free"
    );
    let flags = rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(dir)?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o7777 == 0o700,
        "forget ledger directory must be owned by the service with mode 0700"
    );
    Ok(directory)
}

fn private_file(path: &Path) -> Result<Option<Metadata>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect forget ledger file"),
    };
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o7777 == 0o600
            && metadata.nlink() == 1,
        "forget ledger and its journal must be owner-only regular files with one link"
    );
    Ok(Some(metadata))
}

fn check_sidecars(dir: &Path) -> Result<bool> {
    let journal_exists = private_file(&dir.join(ROLLBACK_JOURNAL))?.is_some();
    for name in ["forget.sqlite-wal", "forget.sqlite-shm"] {
        ensure!(
            private_file(&dir.join(name))?.is_none(),
            "unexpected forget ledger WAL state"
        );
    }
    Ok(journal_exists)
}

fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.pragma_update(None, "secure_delete", "ON")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "trusted_schema", "OFF")?;
    let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    ensure!(
        mode == "delete",
        "forget ledger requires a rollback journal"
    );
    // EXTRA syncs the directory after SQLite unlinks a committed rollback journal.
    db.pragma_update(None, "synchronous", "EXTRA")?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::consolidation::{Event, archive, archive_tiers, cycle, review, semantic};

    const CANARY: &str = "Synthetic body canary";

    fn scope(principal: &str) -> Scope {
        Scope {
            workspace: "fixture-workspace".into(),
            principal: principal.into(),
        }
    }

    fn event(id: &str, session: &str) -> Event {
        Event {
            id: id.into(),
            session: session.into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 1,
            text: CANARY.into(),
        }
    }

    fn directory(parent: &Path, name: &str) -> Result<PathBuf> {
        let path = parent.canonicalize()?.join(name);
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    #[test]
    fn replays_newer_forget_over_a_backup_with_derivatives() -> Result<()> {
        replay_newer_forget_over_a_backup(false)
    }

    #[test]
    fn replays_newer_forget_over_a_tiered_backup_with_derivatives() -> Result<()> {
        replay_newer_forget_over_a_backup(true)
    }

    /// Restore a backup predating the forget and replay the private ledger.
    fn replay_newer_forget_over_a_backup(tiered: bool) -> Result<()> {
        let root = tempfile::tempdir()?;
        let archive_dir = directory(root.path(), "archive")?;
        let ledger_dir = directory(root.path(), "ledger")?;
        let backup = root.path().join("backup.sqlite");
        let archive_file = archive_dir.join("sessions.sqlite");
        let owner = scope("fixture-owner");
        let peer = scope("fixture-peer");
        let mut ledger = Ledger::initialize(&ledger_dir, &owner)?;
        let mut db = storage::open(&archive_dir)?;
        ledger.reconcile(&mut db)?;

        let mut removed = event("event-drop", "same-session-id");
        if tiered {
            removed.text = removed.text.repeat(80);
        }
        let survivor = event("event-keep", "independent-session");
        let events = [removed.clone(), survivor.clone()];
        archive::ingest(&mut db, &owner, "stream", 0, 1, &events)?;
        archive::ingest(
            &mut db,
            &peer,
            "stream",
            0,
            1,
            std::slice::from_ref(&removed),
        )?;
        semantic::index(&mut db, &owner, &events, "fixture-model", |texts| {
            Ok(vec![vec![1.0]; texts.len()])
        })?;
        let batch = cycle::prepare(&mut db, &owner, &events, "2026-12-11", 4096)?;
        let cycle_id = batch["id"].as_str().context("missing fixture cycle")?;
        cycle::complete(
            &mut db,
            &owner,
            cycle_id,
            &events,
            &json!([{
                "kind": "fact",
                "target": "Synthetic finding",
                "evidence": [{"id": removed.id, "quote": CANARY}]
            }]),
        )?;
        review::decide(&mut db, &owner, cycle_id, "accept", "fixture")?;
        assert_ne!(review::list(&db, &owner)?, json!([]));
        if tiered {
            archive_tiers::register(&db)?;
            archive_tiers::migrate(&mut db, 2)?;
            archive::compress_fixture_event(&db, &owner, &removed)?;
        }
        let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        assert_eq!(busy, 0);
        drop(db);
        fs::copy(&archive_file, &backup)?;

        let mut db = storage::open(&archive_dir)?;
        assert_eq!(ledger.forget(&mut db, &removed.session)?, 1);
        drop(db);
        drop(ledger);
        let ledger_bytes = fs::read(ledger_dir.join(DATABASE))?;
        assert!(
            !ledger_bytes
                .windows(CANARY.len())
                .any(|window| window == CANARY.as_bytes())
        );
        fs::copy(&backup, &archive_file)?;

        let mut db = storage::open(&archive_dir)?;
        assert_eq!(archive::read(&db, &owner)?, events);
        let mut ledger = Ledger::open(&ledger_dir, &owner)?;
        ledger.reconcile(&mut db)?;
        ledger.reconcile(&mut db)?;
        assert!(storage::forgotten(&db, &owner, &removed.session)?);
        assert!(!storage::forgotten(&db, &peer, &removed.session)?);
        assert_eq!(
            archive::read(&db, &owner)?.as_slice(),
            std::slice::from_ref(&survivor)
        );
        assert_eq!(archive::read(&db, &peer)?, [removed]);
        assert_eq!(
            semantic::search(&db, &owner, "fixture-model", &[1.0], 10)?,
            [survivor.id]
        );
        assert_eq!(review::list(&db, &owner)?, json!([]));
        if tiered {
            let fresh = event("event-new", "fresh-session");
            let fresh = std::slice::from_ref(&fresh);
            assert_eq!(archive::ingest(&mut db, &owner, "fresh", 0, 1, fresh)?, 1);
            assert_eq!(archive::read(&db, &owner)?[1..], *fresh);
        }
        Ok(())
    }

    #[test]
    fn recovers_a_durable_intent_after_archive_deletion_failed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let archive_dir = directory(root.path(), "archive")?;
        let ledger_dir = directory(root.path(), "ledger")?;
        let owner = scope("fixture-owner");
        let mut ledger = Ledger::initialize(&ledger_dir, &owner)?;
        let mut db = storage::open(&archive_dir)?;
        ledger.reconcile(&mut db)?;
        let stored = event("event-drop", "fixture-session");
        archive::ingest(
            &mut db,
            &owner,
            "stream",
            0,
            1,
            std::slice::from_ref(&stored),
        )?;
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON consolidation_events
             BEGIN SELECT RAISE(ABORT, 'fixture delete failure'); END;",
        )?;

        assert!(ledger.forget(&mut db, &stored.session).is_err());
        assert!(!storage::forgotten(&db, &owner, &stored.session)?);
        assert!(ledger.reconcile(&mut db).is_err());
        drop(ledger);
        drop(db);

        let mut ledger = Ledger::open(&ledger_dir, &owner)?;
        let mut db = storage::open(&archive_dir)?;
        ledger.reconcile(&mut db)?;
        assert!(storage::forgotten(&db, &owner, &stored.session)?);
        assert!(archive::read(&db, &owner)?.is_empty());
        assert_eq!(ledger.forget(&mut db, &stored.session)?, 0);
        Ok(())
    }

    #[test]
    fn imports_legacy_intents_and_requires_the_correct_ledger() -> Result<()> {
        let root = tempfile::tempdir()?;
        let archive_dir = directory(root.path(), "archive")?;
        let ledger_dir = directory(root.path(), "ledger")?;
        let replacement_dir = directory(root.path(), "replacement")?;
        let owner = scope("fixture-owner");
        let mut db = storage::open(&archive_dir)?;
        storage::forget(&mut db, &owner, "legacy-session")?;

        assert!(Ledger::open(&ledger_dir, &owner).is_err());
        let mut ledger = Ledger::initialize(&ledger_dir, &owner)?;
        assert!(Ledger::initialize(&ledger_dir, &owner).is_err());
        assert!(Ledger::open(&ledger_dir, &scope("other")).is_err());
        ledger.reconcile(&mut db)?;
        let session: String =
            ledger
                .db
                .query_row("SELECT session FROM forget_intents", [], |r| r.get(0))?;
        assert_eq!(session, "legacy-session");
        let mut replacement = Ledger::initialize(&replacement_dir, &owner)?;
        assert!(replacement.reconcile(&mut db).is_err());

        let mut nested = Ledger::initialize(&directory(&archive_dir, "nested")?, &owner)?;
        assert!(nested.reconcile(&mut db).is_err());

        let path = ledger_dir.join(DATABASE);
        let removed = ledger_dir.join("offline.sqlite");
        fs::rename(&path, &removed)?;
        assert!(ledger.reconcile(&mut db).is_err());
        assert!(ledger.forget(&mut db, "new-session").is_err());
        assert!(!storage::forgotten(&db, &owner, "new-session")?);
        drop(ledger);
        fs::write(&removed, b"synthetic damage")?;
        fs::rename(&removed, &path)?;
        assert!(Ledger::open(&ledger_dir, &owner).is_err());
        Ok(())
    }
}
