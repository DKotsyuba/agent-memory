//! Read-only quota usage for workspace settings.

use std::{fs, io, path::Path, time::Duration};

use agent_memory_core::{notes, store};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

use crate::config::Workspace;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const NOTES_APPLICATION_ID: i32 = 0x414D_4E54; // AMNT

/// Read the workspace's quota counters without creating or migrating its notes database.
pub(crate) fn read(workspace: &Workspace) -> Result<Value> {
    read_path(&notes::path_for(&workspace.db), notes::now_ms())
        .context("read workspace note quota usage")
}

/// Read supported store versions without upgrading, refusing unknown future layouts.
fn read_path(path: &Path, now: i64) -> Result<Value> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Usage::default().json()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    store::private_file(path)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let tx = conn.transaction()?;
    let identity: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if identity == 0 && version == 0 {
        // A concurrent writer may have created the file without committing its schema yet.
        return Ok(Usage::default().json());
    }
    ensure!(
        identity == NOTES_APPLICATION_ID && (1..=notes::SCHEMA_VERSION).contains(&version),
        "database is not a supported agent-memory notes store"
    );
    let usage = Usage::query(&tx, now, version)?;
    tx.commit()?;
    Ok(usage.json())
}

#[derive(Default)]
struct Usage {
    adds_per_hour: i64,
    mutations_per_hour: i64,
    adds_per_day: i64,
    max_live: i64,
    max_unverified: i64,
    oldest_hour_add: Option<i64>,
    oldest_day_add: Option<i64>,
}

impl Usage {
    /// Match project-wide write quotas across all spaces, including closed ones.
    /// Withdrawn notes count toward max_live and leave the unverified queue.
    /// Legacy status and brief counts have a separate general-space scope.
    /// Confirmed migration batches count toward storage and use separate rate accounting.
    /// Hourly metrics can peak for different authors. Tied add counts use the earliest release.
    fn query(conn: &Connection, now: i64, version: i32) -> Result<Self> {
        let events = notes::batch::metered_mutations_sql(version);
        // Settings readers also open pre-v6 stores without migrating them.
        let withdrawn = if version >= 6 { " OR withdrawn=1" } else { "" };
        Ok(conn.query_row(
            &format!(
                "WITH events AS NOT MATERIALIZED ({events}), hourly AS (
                 SELECT count(*) AS mutations,
                        count(*) FILTER (WHERE op = 'add') AS adds,
                        min(at) FILTER (WHERE op = 'add') AS oldest_add
                 FROM events WHERE at >= ?1 GROUP BY actor_id
             ), busiest_adds AS (
                 SELECT adds, oldest_add FROM hourly WHERE adds > 0
                 ORDER BY adds DESC, oldest_add ASC LIMIT 1
             ), daily AS (
                 SELECT count(*) AS adds, min(at) AS oldest_add
                 FROM events WHERE at >= ?2 AND op = 'add'
             ), capacity AS (
                 SELECT count(*) AS total,
                        count(*) FILTER (WHERE state = 'unverified') AS unverified
                 FROM notes WHERE state IN ('active', 'unverified'){withdrawn}
             )
             SELECT coalesce(busiest_adds.adds, 0),
                    coalesce((SELECT max(mutations) FROM hourly), 0),
                    daily.adds, capacity.total, capacity.unverified,
                    busiest_adds.oldest_add, daily.oldest_add
             FROM daily CROSS JOIN capacity LEFT JOIN busiest_adds ON true"
            ),
            params![now - HOUR_MS, now - DAY_MS],
            |row| {
                Ok(Self {
                    adds_per_hour: row.get(0)?,
                    mutations_per_hour: row.get(1)?,
                    adds_per_day: row.get(2)?,
                    max_live: row.get(3)?,
                    max_unverified: row.get(4)?,
                    oldest_hour_add: row.get(5)?,
                    oldest_day_add: row.get(6)?,
                })
            },
        )?)
    }

    /// Convert journal timestamps to the first millisecond outside each inclusive window.
    fn json(self) -> Value {
        let release =
            |oldest: Option<i64>, window: i64| oldest.map(|at| at.saturating_add(window + 1));
        json!({
            "adds_per_hour": self.adds_per_hour,
            "mutations_per_hour": self.mutations_per_hour,
            "adds_per_day": self.adds_per_day,
            "max_live": self.max_live,
            "max_unverified": self.max_unverified,
            "hour_release_ms": release(self.oldest_hour_add, HOUR_MS),
            "day_release_ms": release(self.oldest_day_add, DAY_MS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seed the general note referenced by journal fixtures. The exempt CLI
    /// write creates a valid history without adding a metered event.
    fn journal_store(path: &Path) -> Result<Connection> {
        let mut db = notes::open_writable(path)?;
        let tx = notes::write::begin(&mut db)?;
        let ctx = notes::write::Context {
            redactor: &agent_memory_core::redact::Redactor::with_key(None)?,
            limits: &notes::Limits::default(),
            index: None,
            now: DAY_MS,
            workspace: "demo",
            batch: None,
        };
        let note = notes::write::add(
            &tx,
            &ctx,
            &notes::Author::cli(123),
            &notes::write::Draft {
                category: "fact".into(),
                title: "Quota fixture".into(),
                body: "Journal target".into(),
                ..Default::default()
            },
        )?;
        assert_eq!(note.id, 1);
        tx.commit()?;
        Ok(db)
    }

    /// A workspace without a notes store reports empty counters and creates no file.
    #[test]
    fn missing_store_is_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        assert_eq!(
            read_path(&path, DAY_MS)?,
            json!({
                "adds_per_hour": 0,
                "mutations_per_hour": 0,
                "adds_per_day": 0,
                "max_live": 0,
                "max_unverified": 0,
                "hour_release_ms": null,
                "day_release_ms": null,
            })
        );
        assert!(!path.exists());
        Ok(())
    }

    /// Only a reserved batch receipt bound to its exact committed plan removes
    /// a journal write from the quota windows. Older schemas are tested below.
    #[test]
    fn quota_counts_require_a_matching_migration_plan_receipt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        let conn = journal_store(&path)?;
        let now = 2 * DAY_MS;
        let fingerprint = [1_u8; 32];
        let other_fingerprint = [2_u8; 32];
        conn.execute(
            "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt) VALUES(?,?,?,'null')",
            params![
                notes::batch::MARKDOWN_MIGRATION_PLAN_ACTOR,
                "reviewed-plan",
                fingerprint.as_slice()
            ],
        )?;
        for (batch, receipt_actor, receipt_fingerprint, plan) in [
            (
                "b-verified",
                notes::batch::MARKDOWN_MIGRATION_BATCH_ACTOR,
                fingerprint,
                "reviewed-plan",
            ),
            ("b-ordinary", "123", fingerprint, "reviewed-plan"),
            (
                "b-different-fingerprint",
                notes::batch::MARKDOWN_MIGRATION_BATCH_ACTOR,
                other_fingerprint,
                "reviewed-plan",
            ),
            (
                "b-missing-plan",
                notes::batch::MARKDOWN_MIGRATION_BATCH_ACTOR,
                fingerprint,
                "absent-plan",
            ),
        ] {
            conn.execute(
                "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at) VALUES(?,'session','uid:123','write',?)",
                params![batch, now],
            )?;
            conn.execute(
                "INSERT INTO note_journal(batch_id,at,op,note_id) VALUES(?,?,'add',1)",
                params![batch, now],
            )?;
            conn.execute(
                "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt) VALUES(?,?,?,?)",
                params![receipt_actor, batch, receipt_fingerprint.as_slice(), plan],
            )?;
        }
        let usage = read_path(&path, now)?;
        assert_eq!(usage["adds_per_hour"], 3);
        assert_eq!(usage["mutations_per_hour"], 3);
        assert_eq!(usage["adds_per_day"], 3);
        Ok(())
    }

    /// Count a receipt with no journal once, sharing the enforcement window and author key.
    #[test]
    fn receipt_display_matches_enforcement_at_the_window_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        let conn = journal_store(&path)?;
        let now = 2 * DAY_MS;
        let author = notes::Author {
            kind: "session".into(),
            uid: 123,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at) VALUES('b','session',?,'write',?)",
            params![author.key(), now],
        )?;
        conn.execute(
            "INSERT INTO note_journal(batch_id,at,op,note_id) VALUES('b',?,'add',1)",
            [now],
        )?;
        conn.execute(
            "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt,fingerprint_version,method,mutation_actor,mutation_at)
             VALUES('v1:123','retry',x'01','[]',1,'memory_v1_note_update_batch',?,?)",
            params![author.key(), now - HOUR_MS],
        )?;
        for (at, mutations) in [(now, 2), (now + 1, 1)] {
            let enforced = notes::write::hourly_usage(&conn, &author, at)?;
            let displayed = read_path(&path, at)?;
            assert_eq!(enforced.mutations, mutations);
            assert_eq!(displayed["mutations_per_hour"], enforced.mutations);
            assert_eq!(displayed["adds_per_hour"], 1);
            assert_eq!(displayed["adds_per_day"], 1);
        }
        Ok(())
    }

    /// A batch marked by the workspace's migration mode stays out of the rate windows but
    /// keeps its notes in the live count.
    #[test]
    fn migration_mode_batches_are_not_metered() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        let conn = journal_store(&path)?;
        let now = 2 * DAY_MS;
        for batch in ["b-default", "b-mode"] {
            conn.execute(
                "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at) VALUES(?,'run','run:a','write',?)",
                params![batch, now],
            )?;
            conn.execute(
                "INSERT INTO note_journal(batch_id,at,op,note_id) VALUES(?,?,'add',1)",
                params![batch, now],
            )?;
        }
        notes::batch::mark_unmetered(&conn, "b-mode")?;
        let usage = read_path(&path, now)?;
        assert_eq!(usage["adds_per_hour"], 1);
        assert_eq!(usage["mutations_per_hour"], 1);
        assert_eq!(usage["adds_per_day"], 1);
        Ok(())
    }

    /// Schema v6 counts withdrawn notes across spaces. Ordinary forgotten
    /// notes and superseded notes cost no slot.
    #[test]
    fn withdrawn_notes_reserve_capacity_across_spaces() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let conn = Connection::open(file.path())?;
        conn.pragma_update(None, "application_id", NOTES_APPLICATION_ID)?;
        conn.pragma_update(None, "user_version", 6)?;
        conn.execute_batch(
            "CREATE TABLE notes(space_slot INTEGER, state TEXT, withdrawn INTEGER);
             CREATE TABLE note_batches(id TEXT, actor_id TEXT);
             CREATE TABLE note_journal(batch_id TEXT, at INTEGER, op TEXT);
             CREATE TABLE note_write_receipts(actor TEXT, request_key TEXT, fingerprint BLOB,
                 receipt TEXT, mutation_actor TEXT, mutation_at INTEGER);
             INSERT INTO notes VALUES
                 (1,'active',0), (2,'unverified',0), (1,'forgotten',0),
                 (2,'superseded',0), (1,'forgotten',1), (3,'forgotten',1);",
        )?;
        let usage = || read_path(file.path(), 2 * DAY_MS);
        let before = usage()?;
        assert_eq!(before["max_live"], 4);
        assert_eq!(before["max_unverified"], 1);
        assert_eq!(before["adds_per_day"], 0);
        // Undoing a withdrawal changes visibility without increasing capacity.
        conn.execute(
            "UPDATE notes SET state='active',withdrawn=0 WHERE space_slot=1 AND withdrawn=1",
            [],
        )?;
        assert_eq!(usage()?["max_live"], before["max_live"]);
        conn.execute("UPDATE notes SET withdrawn=0 WHERE space_slot=3", [])?;
        assert_eq!(usage()?["max_live"], 3);
        Ok(())
    }

    /// Count independent author peaks, exclude exempt events, and keep the cutoff inclusive.
    #[test]
    fn quota_counts_follow_the_journal_and_live_states() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let conn = Connection::open(file.path())?;
        conn.pragma_update(None, "application_id", NOTES_APPLICATION_ID)?;
        conn.pragma_update(None, "user_version", 1)?;
        conn.execute_batch(
            "CREATE TABLE notes (state TEXT);
             CREATE TABLE note_batches (id INTEGER PRIMARY KEY, actor_id TEXT);
             CREATE TABLE note_journal (batch_id INTEGER, at INTEGER, op TEXT);
             INSERT INTO notes VALUES ('active'), ('unverified'), ('forgotten');
             INSERT INTO note_batches VALUES
                 (1, 'run:a'), (2, 'run:b'), (3, 'exempt:uid:1'), (4, 'run:a'),
                 (5, 'run:c'), (6, NULL);",
        )?;
        let now = 2 * DAY_MS;
        for (batch, at, op) in [
            (1, now - HOUR_MS + 15, "add"),
            (4, now, "add"),
            (2, now - HOUR_MS, "update"),
            (2, now, "update"),
            (2, now, "forget"),
            (2, now, "add"),
            (2, now - DAY_MS, "add"),
            (2, now - DAY_MS - 1, "add"),
            (3, now, "add"),
            (3, now, "add"),
            (3, now, "add"),
            (3, now, "add"),
            (3, now, "add"),
            (5, now - HOUR_MS, "add"),
            (5, now, "add"),
            (6, now, "add"),
        ] {
            conn.execute(
                "INSERT INTO note_journal VALUES (?1, ?2, ?3)",
                params![batch, at, op],
            )?;
        }
        assert_eq!(
            read_path(file.path(), now)?,
            json!({
                "adds_per_hour": 2,
                "mutations_per_hour": 4,
                "adds_per_day": 6,
                "max_live": 2,
                "max_unverified": 1,
                "hour_release_ms": now + 1,
                "day_release_ms": now + 1,
            })
        );
        assert_eq!(
            read_path(file.path(), now + 1)?,
            json!({
                "adds_per_hour": 2,
                "mutations_per_hour": 3,
                "adds_per_day": 5,
                "max_live": 2,
                "max_unverified": 1,
                "hour_release_ms": now + 16,
                "day_release_ms": now - HOUR_MS + DAY_MS + 1,
            })
        );
        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, 1);
        for version in 2..=5 {
            if version == 5 {
                conn.execute_batch("CREATE TABLE note_write_receipts(actor TEXT, request_key TEXT, fingerprint BLOB, receipt TEXT)")?;
            }
            conn.pragma_update(None, "user_version", version)?;
            assert_eq!(read_path(file.path(), now)?["mutations_per_hour"], 4);
            assert_eq!(
                conn.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?,
                version
            );
        }
        conn.pragma_update(None, "user_version", notes::SCHEMA_VERSION + 1)?;
        assert!(read_path(file.path(), now).is_err());
        Ok(())
    }
}
