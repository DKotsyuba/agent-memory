//! Read-only measurements of logical event volume and shared database storage.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{Scope, archive, archive_plan::Plan, storage};

/// Measure all event rows in an authorized partition using original body lengths.
pub(super) fn read(db: &Connection, scope: &Scope, now_ms: i64) -> Result<Value> {
    let mut plan = Plan::default();
    {
        let tiered = storage::has_tiers(db)?;
        let columns = if tiered {
            archive::body_columns(true)
        } else {
            // Legacy BLOB lengths are already original lengths. Keep measuring
            // even when a legacy payload cannot be decoded as an event.
            "CASE WHEN typeof(e.body) = 'blob' THEN length(e.body) END, NULL, NULL, NULL"
        };
        let mut statement = db.prepare(&format!(
            "SELECT {columns}, at
             FROM main.consolidation_events e
             WHERE workspace = ?1 AND principal = ?2"
        ))?;
        let mut rows = statement.query(params![scope.workspace, scope.principal])?;
        while let Some(row) = rows.next()? {
            let at = row
                .get::<_, i64>(4)
                .context("invalid stored event timestamp")?;
            let body_bytes = if tiered {
                u64::try_from(archive::read_body(row, true)?.len())?
            } else {
                let bytes = row
                    .get::<_, i64>(0)
                    .context("invalid stored event body length")?;
                u64::try_from(bytes)?
            };
            plan.observe(now_ms, at, body_bytes)?;
        }
    }

    let (page_size, page_count, free_pages): (i64, i64, i64) = db.query_row(
        "SELECT page_size, page_count, freelist_count
         FROM pragma_page_size, pragma_page_count, pragma_freelist_count",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let allocated_page_bytes = page_count
        .checked_mul(page_size)
        .context("database page byte count overflow")?;
    let free_page_bytes = free_pages
        .checked_mul(page_size)
        .context("database free page byte count overflow")?;
    let database_path = db.path().map(Path::new).filter(|path| path.is_absolute());
    let main_file_bytes = database_path.and_then(private_file_len);
    let wal_bytes = database_path.and_then(|path| {
        let mut wal = OsString::from(path.as_os_str());
        wal.push("-wal");
        private_file_len(Path::new(&wal))
    });
    Ok(json!({
        "scope": plan.report(),
        "database_file": {
            "includes_all_scopes": true,
            "page_size": page_size,
            "page_count": page_count,
            "free_pages": free_pages,
            "allocated_page_bytes": allocated_page_bytes,
            "free_page_bytes": free_page_bytes,
            "main_file_bytes": main_file_bytes,
            "wal_bytes": wal_bytes,
        },
    }))
}

// The archive opener supplies a path under a stable private directory.
// Sample the file length without opening files or following a sidecar symlink.
// Missing or unverifiable lengths are absent from the sample (JSON null).
fn private_file_len(path: &Path) -> Option<u64> {
    let metadata = path.symlink_metadata().ok()?;
    (metadata.is_file()
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.mode() & 0o7777 == 0o600
        && metadata.nlink() == 1)
        .then_some(metadata.len())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const NOW_MS: i64 = 1_800_000_000_000;

    fn scope() -> Scope {
        Scope {
            workspace: "workspace".into(),
            principal: "principal".into(),
        }
    }

    #[test]
    fn streams_large_partition_without_inspecting_bodies_or_mutating() -> Result<()> {
        let db = Connection::open_in_memory()?;
        archive::init(&db)?;
        db.execute(
            "WITH RECURSIVE n(i) AS (
                 VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 20001
             )
             INSERT INTO consolidation_events
             SELECT 'workspace', 'principal', CAST(i AS TEXT), ?1, x'ff00' FROM n",
            [NOW_MS],
        )?;
        db.execute_batch(
            "INSERT INTO consolidation_events VALUES
                ('workspace', 'other', 'id', 'malformed', 'ignored'),
                ('other', 'principal', 'id', 'malformed', 'ignored');
             PRAGMA query_only = ON;",
        )?;
        let changes = db.total_changes();

        let report = read(&db, &scope(), NOW_MS)?;
        assert_eq!(
            report["scope"]["total"],
            json!({"events": 20_001, "body_bytes": 40_002})
        );
        let file = &report["database_file"];
        assert_eq!(file["includes_all_scopes"], true);
        assert!(
            file["allocated_page_bytes"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("missing numeric field"))?
                > 0
        );
        assert_eq!(file["wal_bytes"], Value::Null);
        assert_eq!(db.total_changes(), changes);
        assert!(db.is_autocommit());
        Ok(())
    }

    #[test]
    fn samples_physical_files_without_checkpointing_wal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("archive.sqlite");
        let wal = directory.path().join("archive.sqlite-wal");
        let db = Connection::open(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        archive::init(&db)?;
        fs::set_permissions(&wal, fs::Permissions::from_mode(0o600))?;
        let main_before = fs::read(&path)?;
        let wal_before = fs::read(&wal)?;
        db.pragma_update(None, "query_only", true)?;

        let report = read(&db, &scope(), NOW_MS)?;
        let file = &report["database_file"];
        assert_eq!(file["main_file_bytes"], json!(main_before.len()));
        assert_eq!(file["wal_bytes"], json!(wal_before.len()));
        assert!(!wal_before.is_empty());
        assert_eq!(fs::read(&path)?, main_before);
        assert_eq!(fs::read(&wal)?, wal_before);
        Ok(())
    }

    #[test]
    fn fails_closed_on_malformed_sqlite_types() -> Result<()> {
        let db = Connection::open_in_memory()?;
        archive::init(&db)?;
        db.execute_batch(
            "INSERT INTO consolidation_events
             VALUES ('workspace', 'principal', 'id', 'malformed', x'00');",
        )?;
        let error = read(&db, &scope(), NOW_MS)
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected corrupt row rejection"))?;
        assert_eq!(error.to_string(), "invalid stored event timestamp");
        db.execute_batch("UPDATE consolidation_events SET at = 1, body = 'malformed';")?;
        let error = read(&db, &scope(), NOW_MS)
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected corrupt row rejection"))?;
        assert_eq!(error.to_string(), "invalid stored event body length");
        Ok(())
    }
}
