//! Private SQLite storage. Authored revisions and automatic captures have separate clocks.

use std::{
    fs::{self, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

use agent_memory_mcp::{CheckpointDraft, CheckpointEvent};
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::Serialize;

use super::evidence::Snapshot;
use crate::config::Workspace;

const APP_ID: u32 = 0x414d_4350; // AMCP
const VERSION: u32 = 1;

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) workspace: &'a str,
    pub(super) root: &'a str,
}

impl<'a> Scope<'a> {
    pub(super) fn of(workspace: &'a Workspace) -> Result<Self> {
        Ok(Self {
            workspace: &workspace.name,
            root: workspace.root.to_str().context("invalid workspace root")?,
        })
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Saved {
    pub(super) task: String,
    pub(super) revision: u64,
    pub(super) updated_at_ms: i64,
    pub(super) checkpoint: CheckpointDraft,
    pub(super) last_capture: Snapshot,
    pub(super) last_event: Option<CheckpointEvent>,
    pub(super) last_event_at_ms: Option<i64>,
}

/// A v1 save requires a previously provisioned file. Discovery by an owner
/// and ordinary legacy writers may initialize the private AMCP schema.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    ExistingWriter,
    Create,
}

/// Preserve the legacy choice between a read-only open and a creating writer.
pub(super) fn open(workspace: &Workspace, write: bool) -> Result<Option<Connection>> {
    open_with(workspace, if write { Access::Create } else { Access::Read })
}

/// Verify that the configured state directory still denotes the registered
/// directory before opening a checkpoint connection.
pub(super) fn open_with(workspace: &Workspace, access: Access) -> Result<Option<Connection>> {
    let dir = workspace
        .db
        .parent()
        .context("missing workspace state directory")?;
    let directory = fs::symlink_metadata(dir)?;
    let owner = rustix::process::geteuid().as_raw();
    ensure!(
        directory.is_dir()
            && directory.uid() == owner
            && directory.mode() & 0o027 == 0
            && directory.dev() == workspace.state_metadata.dev()
            && directory.ino() == workspace.state_metadata.ino(),
        "workspace checkpoint directory is not owner-controlled"
    );
    open_at(&dir.join(super::STORE_FILES[0]), owner, access)
}

/// Open a private, unaliased file. Only a creating writer can initialize a
/// pristine database or create a missing path.
fn open_at(path: &Path, owner: u32, access: Access) -> Result<Option<Connection>> {
    if access == Access::Create {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    let file = match fs::symlink_metadata(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound && access != Access::Create => {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    ensure!(
        file.is_file() && file.uid() == owner && file.nlink() == 1 && file.mode() & 0o077 == 0,
        "unsafe checkpoint store"
    );
    let flags = if access != Access::Read {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    conn.busy_timeout(Duration::from_millis(250))?;
    if access == Access::Create && schema(&conn)? == (0, 0) {
        let tx = begin(&mut conn)?;
        match schema(&tx)? {
            (0, 0) => {
                let objects: i64 =
                    tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
                ensure!(
                    objects == 0,
                    "checkpoint database belongs to another application"
                );
                tx.execute_batch(
                    "CREATE TABLE checkpoints (
                         workspace TEXT NOT NULL, root TEXT NOT NULL, task TEXT NOT NULL,
                         revision INTEGER NOT NULL CHECK(revision > 0),
                         assignee TEXT NOT NULL, updated_at_ms INTEGER NOT NULL,
                         draft TEXT NOT NULL CHECK(length(CAST(draft AS BLOB)) <= 16384),
                         capture TEXT NOT NULL CHECK(length(CAST(capture AS BLOB)) <= 8192),
                         event TEXT, event_at_ms INTEGER,
                         PRIMARY KEY(workspace,root,task)
                     ) WITHOUT ROWID;
                     CREATE INDEX checkpoint_assignments
                     ON checkpoints(workspace,root,assignee,updated_at_ms DESC,task);",
                )?;
                tx.pragma_update(None, "application_id", APP_ID)?;
                tx.pragma_update(None, "user_version", VERSION)?;
            }
            (APP_ID, VERSION) => {}
            _ => anyhow::bail!("unsupported checkpoint database"),
        }
        tx.commit()?;
    } else {
        match schema(&conn)? {
            (0, 0) => return Ok(None),
            (APP_ID, VERSION) => {}
            _ => anyhow::bail!("unsupported checkpoint database"),
        }
    }
    Ok(Some(conn))
}

fn schema(conn: &Connection) -> Result<(u32, u32)> {
    // Read as one statement so a concurrent initialization cannot mix pragma generations.
    Ok(conn.query_row(
        "SELECT application_id,user_version FROM pragma_application_id(),pragma_user_version()",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

pub(super) fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
}

fn parse_json<T: serde::de::DeserializeOwned>(data: String) -> rusqlite::Result<T> {
    serde_json::from_str(&data).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Saved> {
    let revision: i64 = row.get(1)?;
    let revision = u64::try_from(revision)
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, revision))?;
    Ok(Saved {
        task: row.get(0)?,
        revision,
        updated_at_ms: row.get(2)?,
        checkpoint: parse_json(row.get(3)?)?,
        last_capture: parse_json(row.get(4)?)?,
        last_event: row
            .get::<_, Option<String>>(5)?
            .map(parse_json)
            .transpose()?,
        last_event_at_ms: row.get(6)?,
    })
}

const SELECT: &str =
    "SELECT task,revision,updated_at_ms,draft,capture,event,event_at_ms FROM checkpoints
     WHERE workspace=?1 AND root=?2";

pub(super) fn get(conn: &Connection, scope: Scope<'_>, task: &str) -> Result<Option<Saved>> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} AND task=?3"))?
        .query_row(params![scope.workspace, scope.root, task], decode)
        .optional()?)
}

pub(super) fn assigned(conn: &Connection, scope: Scope<'_>, execution: &str) -> Result<Vec<Saved>> {
    Ok(conn
        .prepare_cached(&format!(
            "{SELECT} AND assignee=?3 ORDER BY updated_at_ms DESC,task LIMIT 5"
        ))?
        .query_map(params![scope.workspace, scope.root, execution], decode)?
        .collect::<rusqlite::Result<_>>()?)
}

/// A conditional mutation checked inside the same immediate transaction as authorization.
pub(super) fn save(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    task: &str,
    expected: u64,
    draft: &CheckpointDraft,
    capture: &Snapshot,
) -> Result<bool> {
    let expected = i64::try_from(expected)?;
    let draft_json = serde_json::to_string(draft)?;
    let capture_json = serde_json::to_string(capture)?;
    let changed = if expected == 0 {
        tx.execute(
            "INSERT INTO checkpoints(workspace,root,task,revision,assignee,updated_at_ms,draft,capture)
             VALUES (?1,?2,?3,1,?4,?5,?6,?7)
             ON CONFLICT(workspace,root,task) DO NOTHING",
            params![scope.workspace, scope.root, task, draft.assignee, capture.checked_at_ms, draft_json, capture_json],
        )?
    } else {
        tx.execute(
            "UPDATE checkpoints SET revision=revision+1,assignee=?4,updated_at_ms=?5,draft=?6,
             capture=?7,event=NULL,event_at_ms=NULL
             WHERE workspace=?1 AND root=?2 AND task=?3 AND revision=?8",
            params![
                scope.workspace,
                scope.root,
                task,
                draft.assignee,
                capture.checked_at_ms,
                draft_json,
                capture_json,
                expected
            ],
        )?
    };
    Ok(changed == 1)
}

pub(super) fn capture(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    saved: &Saved,
    snapshot: &Snapshot,
    event: CheckpointEvent,
) -> Result<()> {
    tx.execute(
        "UPDATE checkpoints SET capture=?1,event=?2,event_at_ms=?3
         WHERE workspace=?4 AND root=?5 AND task=?6 AND revision=?7
         AND capture=?8",
        params![
            serde_json::to_string(snapshot)?,
            serde_json::to_string(&event)?,
            snapshot.checked_at_ms,
            scope.workspace,
            scope.root,
            saved.task,
            i64::try_from(saved.revision)?,
            serde_json::to_string(&saved.last_capture)?,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::tests::{draft, empty_snapshot};

    #[test]
    fn revisions_conflict_across_connections_and_survive_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("checkpoints.sqlite");
        let uid = rustix::process::geteuid().as_raw();
        let mut a = open_at(&path, uid, Access::Create)?.context("missing checkpoint writer")?;
        let mut b = open_at(&path, uid, Access::Create)?.context("missing checkpoint writer")?;
        let scope = Scope {
            workspace: "one",
            root: "/one",
        };
        let mut checkpoint = draft();
        let tx = begin(&mut a)?;
        assert!(save(
            &tx,
            scope,
            "task",
            0,
            &checkpoint,
            &empty_snapshot(1)
        )?);
        tx.commit()?;

        let observed = get(&b, scope, "task")?.context("missing checkpoint")?;
        checkpoint.stage = "new stage".into();
        let tx = begin(&mut a)?;
        assert!(save(
            &tx,
            scope,
            "task",
            1,
            &checkpoint,
            &empty_snapshot(2)
        )?);
        tx.commit()?;
        let tx = begin(&mut b)?;
        assert!(!save(
            &tx,
            scope,
            "task",
            observed.revision,
            &observed.checkpoint,
            &empty_snapshot(3)
        )?);
        tx.commit()?;
        drop(a);
        drop(b);
        let reader = open_at(&path, uid, Access::Read)?.context("missing checkpoint reader")?;
        let saved = get(&reader, scope, "task")?.context("missing checkpoint")?;
        assert_eq!(saved.revision, 2);
        assert_eq!(saved.checkpoint.stage, "new stage");
        assert_eq!(saved.last_capture.checked_at_ms, 2);
        Ok(())
    }

    #[test]
    fn scope_and_assignee_isolate_lookups_and_capture_does_not_change_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("checkpoints.sqlite");
        let uid = rustix::process::geteuid().as_raw();
        let mut conn = open_at(&path, uid, Access::Create)?.context("missing checkpoint writer")?;
        let scope = Scope {
            workspace: "one",
            root: "/one",
        };
        let checkpoint = draft();
        let tx = begin(&mut conn)?;
        assert!(save(
            &tx,
            scope,
            "shared-key",
            0,
            &checkpoint,
            &empty_snapshot(1)
        )?);
        tx.commit()?;
        let tx = begin(&mut conn)?;
        assert!(assigned(&tx, scope, "other-execution")?.is_empty());
        for other in [
            Scope {
                workspace: "two",
                root: "/one",
            },
            Scope {
                workspace: "one",
                root: "/two",
            },
        ] {
            assert!(assigned(&tx, other, &checkpoint.assignee)?.is_empty());
            assert!(get(&tx, other, "shared-key")?.is_none());
        }
        let saved = assigned(&tx, scope, &checkpoint.assignee)?
            .pop()
            .context("missing assignment")?;
        capture(
            &tx,
            scope,
            &saved,
            &empty_snapshot(3),
            CheckpointEvent::PreCompact,
        )?;
        tx.commit()?;
        let restored = get(&conn, scope, "shared-key")?.context("missing checkpoint")?;
        assert_eq!(restored.revision, 1);
        assert_eq!(restored.updated_at_ms, 1);
        assert_eq!(restored.last_event, Some(CheckpointEvent::PreCompact));
        assert_eq!(restored.last_capture.checked_at_ms, 3);
        Ok(())
    }
}
