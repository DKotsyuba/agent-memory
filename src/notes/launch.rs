//! Confirm the socket peer descends from the live Run attempt of a vacuum batch.
//! No environment forwarding or credential access is needed.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

/// A process incarnation and its parent as observed in the resident's PID namespace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Process {
    pid: i32,
    parent: i32,
    ticks: i64,
    namespace: i64,
    uid: u32,
}

impl Process {
    /// Capture the connected peer before dispatch, and recheck it at mutation time.
    pub(crate) fn read(pid: i32) -> Result<Self> {
        ensure!(pid > 0);
        let path = format!("/proc/{pid}");
        let stat = fs::read(format!("{path}/stat"))?;
        let end = stat
            .iter()
            .rposition(|b| *b == b')')
            .context("missing process name")?;
        let mut fields = std::str::from_utf8(&stat[end + 1..])?.split_ascii_whitespace();
        let parent = fields.nth(1).context("missing parent")?.parse()?;
        let ticks = fields.nth(17).context("missing birth time")?.parse()?;
        Ok(Self {
            pid,
            parent,
            ticks,
            namespace: i64::try_from(fs::metadata(format!("{path}/ns/pid"))?.ino())?,
            uid: fs::metadata(&path)?.uid(),
        })
    }
}

/// Read only the active attempt for the bound execution. Historical launches stay
/// bound after exit, so the attempt and cancellation predicates are essential.
pub(crate) fn verify(
    home: &Path,
    execution: &str,
    peer: Process,
    uid: u32,
) -> Result<(String, String)> {
    ensure!(fs::read_link("/proc/self")? == Path::new(&std::process::id().to_string()));
    let db = Connection::open_with_flags(home.join("state.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(500))?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let mut statement = db.prepare(
        "SELECT l.pid,l.start_ticks,l.pid_namespace_inode,l.launch_id,a.model
         FROM attempt_launches l JOIN attempts t ON t.id=l.attempt_id AND t.agent_id=l.execution_id
         JOIN agents a ON a.id=t.agent_id AND a.sequence=l.sequence
         WHERE a.id=?1 AND l.uid=?2 AND l.boot_id=?3 AND l.state='bound'
         AND t.ownership_active=1 AND t.finished_at IS NULL AND a.status IN ('starting','running')
         AND NOT EXISTS (SELECT 1 FROM commands c WHERE c.agent_id=a.id AND c.kind='cancel'
                         AND c.state IN ('pending','claimed'))",
    )?;
    let mut rows = statement.query(params![execution, uid, boot.trim()])?;
    let row = rows.next()?.context("no active launch")?;
    let leader: i32 = row.get(0)?;
    let ticks: i64 = row.get(1)?;
    let namespace: i64 = row.get(2)?;
    let identity = (row.get(3)?, row.get(4)?);
    ensure!(rows.next()?.is_none());
    let mut chain = vec![peer];
    loop {
        let process = *chain.last().context("missing peer")?;
        ensure!(process.uid == uid && process.namespace == namespace);
        if process.pid == leader {
            ensure!(process.ticks == ticks);
            break;
        }
        ensure!(chain.len() < 64 && process.parent > 1);
        chain.push(Process::read(process.parent)?);
    }
    for process in chain.into_iter().rev() {
        ensure!(Process::read(process.pid)? == process);
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_live_bound_ancestor_can_write() -> Result<()> {
        let home = tempfile::tempdir()?;
        let db = Connection::open(home.path().join("state.db"))?;
        let peer = Process::read(i32::try_from(std::process::id())?)?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        db.execute_batch("CREATE TABLE agents(id,sequence,model,status);
        CREATE TABLE attempts(id,agent_id,ownership_active,finished_at);
        CREATE TABLE attempt_launches(execution_id,sequence,attempt_id,launch_id,state,boot_id,pid_namespace_inode,uid,pid,start_ticks);
        CREATE TABLE commands(agent_id,kind,state);
        INSERT INTO agents VALUES ('job',1,'model','running');
        INSERT INTO attempts VALUES ('active','job',1,NULL);")?;
        db.execute(
            "INSERT INTO attempt_launches VALUES ('job',1,'active','launch','bound',?,?,?,?,?)",
            params![boot.trim(), peer.namespace, peer.uid, peer.pid, peer.ticks],
        )?;
        let check = |p| verify(home.path(), "job", p, peer.uid);
        assert_eq!(check(peer)?, ("launch".into(), "model".into()));
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let observed = Process::read(i32::try_from(child.id())?)?;
        #[cfg(feature = "source-run")]
        let applied = scheduled_write(home.path(), observed);
        let identity = check(observed);
        drop(child.stdin.take());
        child.wait()?;
        #[cfg(feature = "source-run")]
        applied?;
        assert_eq!(identity?, ("launch".into(), "model".into()));
        assert!(check(observed).is_err());
        assert!(
            check(Process {
                ticks: peer.ticks + 1,
                ..peer
            })
            .is_err()
        );
        assert!(
            check(Process {
                namespace: 0,
                ..peer
            })
            .is_err()
        );
        assert!(verify(home.path(), "foreign", peer, peer.uid).is_err());
        db.execute_batch("INSERT INTO commands VALUES ('job','cancel','pending')")?;
        assert!(check(peer).is_err());
        db.execute_batch("DELETE FROM commands; UPDATE attempts SET ownership_active=0")?;
        assert!(check(peer).is_err());
        Ok(())
    }

    /// A Codex MCP child has no launch variables. Verify a real note mutation
    /// through the scheduler marker, binding, single writer and journal.
    #[cfg(feature = "source-run")]
    fn scheduled_write(home: &Path, peer: Process) -> Result<()> {
        use super::super::{AuthorHint, Caller, Limits, Method, Redactor, Writer};
        use crate::config;
        use agent_memory_mcp::{NoteAddArgs, NoteTriageArgs, NoteVacuumArgs};
        let root = tempfile::tempdir()?;
        config::init(
            Some(root.path()),
            None,
            config::InitOptions {
                name: Some("scheduled"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let ws = config::discover(Some(root.path()), None, None)?;
        // The scheduler reloads configuration between ticks, independently of indexing.
        let path = root.path().join(".agent-memory/config.toml");
        let mut cfg: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
        cfg.insert(
            "run".into(),
            toml::Value::try_from(crate::config::RunConfig {
                home: home.to_owned(),
                ..Default::default()
            })?,
        );
        fs::write(path, toml::to_string(&cfg)?)?;
        let writer = Writer::default();
        let scheduler = Caller {
            uid: peer.uid,
            owner: peer.uid,
            peer: None,
            run_home: None,
            scheduler: true,
        };
        let write = |method, caller| {
            writer
                .write(
                    &ws,
                    || Ok((Redactor::with_key(None)?, Limits::default())),
                    method,
                    caller,
                )?
                .data
                .context("missing result")
        };
        let add = write(
            Method::NoteAdd(NoteAddArgs {
                category: "fact".into(),
                title: "Retry cap".into(),
                body: "Ten retries.".into(),
                ..Default::default()
            }),
            scheduler,
        )?;
        ensure!(add["error"].is_null(), "{add}");
        let plan = write(
            Method::NoteVacuum(NoteVacuumArgs {
                action: "apply".into(),
                force: true,
                ..Default::default()
            }),
            scheduler,
        )?;
        let batch = plan["batch_id"].as_str().context("missing batch")?;
        for action in ["bind", "close"] {
            let refused = write(
                Method::NoteVacuum(NoteVacuumArgs {
                    action: action.into(),
                    batch: Some(batch.into()),
                    execution: Some("foreign".into()),
                    ..Default::default()
                }),
                Caller {
                    scheduler: false,
                    ..scheduler
                },
            )?;
            assert_eq!(refused["error"]["code"], "note_forbidden");
        }
        let triage = |selector: &str, proc| {
            write(
                Method::NoteTriage(NoteTriageArgs {
                    id: "note-1".into(),
                    action: "move_unverified".into(),
                    reason: "Needs checking".into(),
                    author: Some(AuthorHint {
                        batch: Some(selector.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                Caller {
                    scheduler: false,
                    peer: proc,
                    ..scheduler
                },
            )
        };
        assert_eq!(
            triage("open", Some(peer))?["error"]["code"],
            "note_forbidden"
        );
        write(
            Method::NoteVacuum(NoteVacuumArgs {
                action: "bind".into(),
                batch: Some(batch.into()),
                execution: Some("job".into()),
                ..Default::default()
            }),
            scheduler,
        )?;
        assert_eq!(triage(batch, None)?["error"]["code"], "note_forbidden");
        let applied = triage("open", Some(peer))?;
        ensure!(applied["error"].is_null(), "{applied}");
        let db = Connection::open(agent_memory_core::notes::path_for(&ws.db))?;
        let state: String =
            db.query_row("SELECT state FROM notes WHERE id=1", [], |row| row.get(0))?;
        assert_eq!(state, "unverified");
        let count: i64 = db.query_row(
            "SELECT count(*) FROM note_journal WHERE batch_id=?",
            [batch],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        Ok(())
    }
}
