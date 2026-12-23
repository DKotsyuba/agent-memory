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
    dead: bool,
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
        let state = fields.next().context("missing process state")?;
        let parent = fields.next().context("missing parent")?.parse()?;
        let ticks = fields.nth(17).context("missing birth time")?.parse()?;
        Ok(Self {
            pid,
            parent,
            ticks,
            namespace: i64::try_from(fs::metadata(format!("{path}/ns/pid"))?.ino())?,
            uid: fs::metadata(&path)?.uid(),
            dead: matches!(state, "Z" | "X" | "x"),
        })
    }
}

const LIVE_LAUNCH: &str =
    "SELECT l.pid,l.start_ticks,l.pid_namespace_inode,l.launch_id,a.model,a.id,l.uid
     FROM attempt_launches l JOIN attempts t ON t.id=l.attempt_id AND t.agent_id=l.execution_id
     JOIN agents a ON a.id=t.agent_id AND a.sequence=l.sequence
     WHERE l.boot_id=?1 AND l.state='bound'
     AND t.ownership_active=1 AND t.finished_at IS NULL AND a.status IN ('starting','running')
     AND NOT EXISTS (SELECT 1 FROM commands c WHERE c.agent_id=a.id AND c.kind='cancel'
                     AND c.state IN ('pending','claimed'))";

struct Launch {
    pid: i32,
    ticks: i64,
    namespace: i64,
    id: String,
    model: String,
    #[cfg(feature = "source-run")]
    execution: String,
    uid: u32,
}

impl Launch {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            pid: row.get(0)?,
            ticks: row.get(1)?,
            namespace: row.get(2)?,
            id: row.get(3)?,
            model: row.get(4)?,
            #[cfg(feature = "source-run")]
            execution: row.get(5)?,
            uid: row.get(6)?,
        })
    }

    fn matches(&self, process: Process) -> bool {
        !process.dead
            && self.pid == process.pid
            && self.ticks == process.ticks
            && self.namespace == process.namespace
            && self.uid == process.uid
    }

    fn ancestry(&self, chain: &[Process], uid: u32) -> Result<()> {
        ensure!(
            chain
                .iter()
                .all(|p| p.uid == uid && p.namespace == self.namespace),
            "different launch principal"
        );
        ensure!(chain.last().is_some_and(|p| self.matches(*p)));
        for process in chain.iter().rev() {
            ensure!(Process::read(process.pid)? == *process);
        }
        Ok(())
    }
}

/// Read-only checks against the current boot and Agent Run ownership.
pub(crate) struct Live {
    db: Connection,
    boot: String,
}

impl Live {
    pub(crate) fn open(home: &Path) -> Result<Self> {
        // Recorded launch PIDs can only be used with the host's process view.
        ensure!(fs::read_link("/proc/self")? == Path::new(&std::process::id().to_string()));
        let db = Connection::open_with_flags(
            home.join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::from_millis(250))?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(Self { db, boot })
    }

    fn by_execution(&self, execution: &str) -> Result<Launch> {
        let sql = format!("{LIVE_LAUNCH} AND a.id=?2");
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![self.boot.trim(), execution])?;
        let launch = Launch::read(rows.next()?.context("no active launch")?)?;
        ensure!(rows.next()?.is_none());
        Ok(launch)
    }

    /// Require current Run ownership and a live launch process with the recorded identity.
    #[cfg(feature = "source-run")]
    pub(crate) fn active(&self, execution: &str) -> bool {
        self.by_execution(execution).is_ok_and(|launch| {
            Process::read(launch.pid).is_ok_and(|process| launch.matches(process))
        })
    }

    /// Identify the closest managed ancestor. Native hook data supplies no identity.
    #[cfg(feature = "source-run")]
    pub(crate) fn identify(&self, peer: Process, uid: u32) -> Result<String> {
        let sql = format!(
            "{LIVE_LAUNCH} AND l.uid=?2 AND l.pid=?3 AND l.start_ticks=?4 AND l.pid_namespace_inode=?5"
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut chain = vec![peer];
        loop {
            let process = *chain.last().context("missing peer")?;
            ensure!(process.uid == uid && process.namespace == peer.namespace);
            let mut rows = stmt.query(params![
                self.boot.trim(),
                uid,
                process.pid,
                process.ticks,
                process.namespace
            ])?;
            if let Some(row) = rows.next()? {
                let launch = Launch::read(row)?;
                ensure!(rows.next()?.is_none());
                launch.ancestry(&chain, uid)?;
                return Ok(launch.execution);
            }
            ensure!(chain.len() < 64 && process.parent > 1, "no active launch");
            chain.push(Process::read(process.parent)?);
        }
    }
}

/// Verify a claimed execution against the current socket peer's ancestry.
pub(crate) fn verify(
    home: &Path,
    execution: &str,
    peer: Process,
    uid: u32,
) -> Result<(String, String)> {
    let launch = Live::open(home)?.by_execution(execution)?;
    let mut chain = vec![peer];
    loop {
        let process = *chain.last().context("missing peer")?;
        ensure!(process.uid == uid && process.namespace == launch.namespace);
        if process.pid == launch.pid {
            launch.ancestry(&chain, uid)?;
            return Ok((launch.id, launch.model));
        }
        ensure!(chain.len() < 64 && process.parent > 1);
        chain.push(Process::read(process.parent)?);
    }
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
        let applied = [true, false]
            .into_iter()
            .try_for_each(|force| scheduled_write(home.path(), observed, force));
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

    /// Exercise legacy handoff and independent v1 worker access with one
    /// disposable Run database bound to this test process.
    #[cfg(feature = "source-run")]
    #[test]
    fn checkpoint_restore_reconciles_exact_runs_and_handoff_with_verified_peer() -> Result<()> {
        use crate::{checkpoint, config, registration::Peer};
        use agent_memory_core::{
            archive::{self, Record, RecordSource, RecordState},
            redact::Redactor,
        };
        use agent_memory_mcp::{
            CheckpointDraft, CheckpointEvent, CheckpointGetArgs, CheckpointLink,
            CheckpointLinkKind, CheckpointRun, CheckpointSaveArgs, Method,
        };

        let root = tempfile::tempdir()?;
        let run_home = tempfile::tempdir()?;
        let foreign = tempfile::tempdir()?;
        let nested = root.path().join("nested");
        fs::create_dir(&nested)?;
        config::init(
            Some(root.path()),
            None,
            config::InitOptions {
                name: Some("handoff"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let mut ws = config::discover(Some(root.path()), None, None)?;
        ws.run = config::RunConfig {
            enabled: true,
            home: run_home.path().to_owned(),
            binary: run_home.path().join("not-executable"),
            ..Default::default()
        };
        let db = Connection::open(run_home.path().join("state.db"))?;
        db.execute_batch(
            "CREATE TABLE agents(id PRIMARY KEY,sequence,model,status,finished_at,workdir);
             CREATE TABLE attempts(id,agent_id,ownership_active,finished_at);
             CREATE TABLE attempt_launches(execution_id,sequence,attempt_id,launch_id,state,boot_id,pid_namespace_inode,uid,pid,start_ticks);
             CREATE TABLE commands(agent_id,kind,state);
             INSERT INTO attempts VALUES ('active','ag-active',1,NULL);"
        )?;
        for (id, status, finished, dir) in [
            ("ag-first", "succeeded", Some(1.0), nested.as_path()),
            ("ag-second", "succeeded", Some(2.0), root.path()),
            ("ag-active", "running", None, root.path()),
            ("ag-review", "failed", Some(3.0), root.path()),
            ("ag-foreign", "succeeded", Some(4.0), foreign.path()),
        ] {
            db.execute(
                "INSERT INTO agents VALUES (?,1,'model',?,?,?)",
                params![id, status, finished, dir.to_str().context("test path")?],
            )?;
        }
        let process = Process::read(i32::try_from(std::process::id())?)?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        db.execute(
            "INSERT INTO attempt_launches VALUES ('ag-active',1,'active','launch','bound',?,?,?,?,?)",
            params![boot.trim(), process.namespace, process.uid, process.pid, process.ticks],
        )?;
        let mut index = agent_memory_core::store::writable(&ws.db)?;
        let tx = index.transaction()?;
        archive::refresh(
            &tx,
            RecordSource::Report,
            &[Record {
                source: RecordSource::Report,
                id: "ag-first".into(),
                agent_id: Some("ag-first".into()),
                kind: "run-answer".into(),
                digest: "fixture".into(),
                digest_kind: "answer-sha256",
                completed_at: Some(1.0),
                title: "Test report".into(),
                body: std::sync::Arc::from("Verified archived result"),
                repo: None,
                state: RecordState::Live,
            }],
            &Default::default(),
        )?;
        tx.commit()?;
        drop(index);

        let peer = Peer {
            uid: process.uid,
            gid: 0,
            pid: Some(process.pid),
        };
        let owner = checkpoint::Caller::new(peer, true);
        let worker = checkpoint::Caller::new(peer, false);
        let redactor = Redactor::with_key(None)?;
        let mut save = CheckpointSaveArgs {
            task: "handoff".into(),
            execution: None,
            expect_revision: 0,
            checkpoint: CheckpointDraft {
                goal: "Check run reports".into(),
                assignee: "ag-active".into(),
                stage: "Review".into(),
                runs: [
                    "ag-first",
                    "ag-second",
                    "ag-active",
                    "ag-review",
                    "ag-foreign",
                ]
                .into_iter()
                .map(|id| CheckpointRun {
                    id: id.into(),
                    review_required: false,
                })
                .collect(),
                experiments: vec!["note-1".into()],
                links: vec![CheckpointLink {
                    kind: CheckpointLinkKind::Report,
                    reference: "ag-first".into(),
                }],
                remaining_checks: vec!["Read the first report".into()],
            },
        };
        checkpoint::method(
            &ws,
            &[&ws],
            &redactor,
            Method::CheckpointSave(save.clone()),
            &owner,
        )?;
        let get = |execution| {
            Method::CheckpointGet(CheckpointGetArgs {
                task: "handoff".into(),
                execution: Some(execution),
            })
        };
        let result = checkpoint::method(&ws, &[&ws], &redactor, get("ag-active".into()), &worker)?
            .data
            .context("missing checkpoint")?;
        let states: Vec<_> = result["current"]["runs"]
            .as_array()
            .context("missing runs")?
            .iter()
            .map(|entry| entry["status"].as_str())
            .collect();
        assert_eq!(
            states,
            [
                Some("completed"),
                Some("completed"),
                Some("active"),
                Some("review"),
                Some("unknown")
            ]
        );
        assert_eq!(result["current"]["runs"][0]["report"], "ag-first");
        assert!(result["current"]["runs"][1]["report"].is_null());
        assert_eq!(result["current"]["experiments"][0]["status"], "unknown");
        let self_get = || get("self".into());
        let discovered = checkpoint::method(&ws, &[&ws], &redactor, self_get(), &worker)?
            .data
            .context("missing self checkpoint")?;
        assert_eq!(discovered["saved"]["checkpoint"]["assignee"], "ag-active");
        assert!(
            checkpoint::method(&ws, &[&ws], &redactor, get("ag-first".into()), &worker).is_err()
        );
        let hint = checkpoint::method(
            &ws,
            &[&ws],
            &redactor,
            Method::CheckpointLifecycle(CheckpointEvent::SessionStart),
            &worker,
        )?;
        assert!(
            hint.text
                .contains("2 completed, 1 active, 1 review, 1 unknown")
        );
        assert!(hint.text.contains("execution=\"self\""));
        assert!(!hint.text.contains("Read the first report"));

        // A newly registered nested project invalidates Run evidence even if the outer
        // checkpoint and its archive still contain the prior observation.
        config::init(
            Some(&nested),
            None,
            config::InitOptions {
                name: Some("nested"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let nested_workspace = config::discover(Some(&nested), None, Some("nested"))?;
        let registered = [&ws, &nested_workspace];
        let resolved = checkpoint::method(
            &ws,
            &registered,
            &redactor,
            get("ag-active".into()),
            &worker,
        )?
        .data
        .context("missing reconciled checkpoint")?;
        for snapshot in [&resolved["current"], &resolved["saved"]["last_capture"]] {
            assert_eq!(snapshot["runs"][0]["status"], "unknown");
            assert!(snapshot["runs"][0]["report"].is_null());
            assert_eq!(snapshot["links"][0]["available"], false);
            assert_eq!(snapshot["runs"][1]["status"], "completed");
        }
        db.execute(
            "UPDATE agents SET workdir=? WHERE id='ag-active'",
            [nested.to_str().context("test path")?],
        )?;
        assert!(checkpoint::method(&ws, &registered, &redactor, self_get(), &worker).is_err());
        let hint = checkpoint::method(
            &ws,
            &registered,
            &redactor,
            Method::CheckpointLifecycle(CheckpointEvent::SessionStart),
            &worker,
        )?;
        assert!(hint.text.is_empty());
        db.execute(
            "UPDATE agents SET workdir=? WHERE id='ag-active'",
            [root.path().to_str().context("test path")?],
        )?;

        let mut worker_save = save.clone();
        worker_save.execution = Some("self".into());
        worker_save.expect_revision = 1;
        worker_save.checkpoint.assignee = "ag-second".into();
        assert!(
            checkpoint::method(
                &ws,
                &[&ws],
                &redactor,
                Method::CheckpointSave(worker_save.clone()),
                &worker,
            )
            .is_err()
        );
        worker_save.checkpoint.assignee = "ag-active".into();
        worker_save.checkpoint.stage = "Ready for owner handoff".into();
        let saved = checkpoint::method(
            &ws,
            &[&ws],
            &redactor,
            Method::CheckpointSave(worker_save.clone()),
            &worker,
        )?
        .data
        .context("missing worker save")?;
        assert_eq!(saved["saved"]["revision"], 2);
        assert_eq!(
            saved["saved"]["checkpoint"]["stage"],
            "Ready for owner handoff"
        );
        let stale = checkpoint::method(
            &ws,
            &[&ws],
            &redactor,
            Method::CheckpointSave(worker_save),
            &worker,
        )?
        .data
        .context("missing conflict")?;
        assert_eq!(stale["error"], "checkpoint_revision_conflict");

        save.expect_revision = 2;
        save.checkpoint.stage = "Ready for owner handoff".into();
        save.checkpoint.assignee = "ag-second".into();
        checkpoint::method(&ws, &[&ws], &redactor, Method::CheckpointSave(save), &owner)?;
        let former = checkpoint::method(&ws, &[&ws], &redactor, self_get(), &worker)?;
        assert_eq!(
            former.data.context("missing denial")?["error"],
            "checkpoint_unavailable"
        );
        let hint = checkpoint::method(
            &ws,
            &[&ws],
            &redactor,
            Method::CheckpointLifecycle(CheckpointEvent::SessionStart),
            &worker,
        )?;
        assert!(hint.text.is_empty());
        v1_worker_checkpoint(&ws, &registered, &redactor, &owner, &worker, &db)
    }

    /// Verify the actual v1 authorization path before and after a pending
    /// cancellation in the fixture. Even an exact retry requires a live launch.
    #[cfg(feature = "source-run")]
    fn v1_worker_checkpoint(
        workspace: &crate::config::Workspace,
        registered: &[&crate::config::Workspace],
        redactor: &agent_memory_core::redact::Redactor,
        owner: &crate::checkpoint::Caller,
        worker: &crate::checkpoint::Caller,
        run_db: &Connection,
    ) -> Result<()> {
        use crate::checkpoint;
        use serde_json::json;

        const GET: &str = "memory_v1_checkpoint_get";
        const SAVE: &str = "memory_v1_checkpoint_save";
        let call = |caller, method, args| {
            checkpoint::v1::execute(workspace, registered, redactor, caller, method, args)
                .data
                .context("missing v1 checkpoint envelope")
        };
        let store_id = checkpoint::v1::initialize_notes(workspace)?;
        let caps = call(
            owner,
            "memory_v1_capabilities",
            json!({"workspace":workspace.name,"scope":"checkpoints","store_id":store_id}),
        )?;
        let selector = json!({"workspace":workspace.name,"store_id":store_id,
            "checkpoint_store_id":caps["data"]["checkpoint_store_id"],"task":"handoff"});
        let mut create = selector.clone();
        create["idempotency_key"] = json!("aaaaaaaa-0000-4000-8000-000000000001");
        create["expect_revision"] = json!(0);
        create["draft"] = json!({"goal":"Check reports","assignee":"ag-active",
            "stage":"Review","runs":[{"id":"ag-active"}]});
        assert_eq!(call(owner, SAVE, create)?["data"]["revision"], 1);

        let mut self_get = selector.clone();
        self_get["execution"] = json!("self");
        let first = call(worker, GET, self_get.clone())?;
        assert_eq!(first["data"]["revision"], 1);
        assert_eq!(first["data"]["saved"]["assignee"], "ag-active");
        assert_eq!(first["data"]["current"]["runs"][0]["status"], "active");
        let mut save = selector.clone();
        save["execution"] = json!("ag-active");
        save["idempotency_key"] = json!("aaaaaaaa-0000-4000-8000-000000000002");
        save["expect_revision"] = json!(1);
        save["draft"] = first["data"]["saved"].clone();
        save["draft"]["stage"] = json!("Reviewed");
        let result = call(worker, SAVE, save.clone())?;
        assert_eq!(
            result,
            json!({"ok":true,"replayed":false,
            "data":{"task":"handoff","revision":2}})
        );

        let reader = Connection::open_with_flags(
            workspace.db.with_file_name(checkpoint::STORE_FILES[0]),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let version = || reader.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0));
        let committed = version()?;
        let replay = call(worker, SAVE, save.clone())?;
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["data"], result["data"]);
        assert_eq!(
            call(worker, GET, self_get.clone())?["data"]["saved"]["stage"],
            "Reviewed"
        );

        run_db.execute(
            "INSERT INTO commands VALUES ('ag-active','cancel','pending')",
            [],
        )?;
        let mut fresh = save.clone();
        fresh["idempotency_key"] = json!("aaaaaaaa-0000-4000-8000-000000000003");
        fresh["expect_revision"] = json!(2);
        fresh["draft"]["stage"] = json!("Must not commit");
        for (method, args) in [(GET, self_get), (SAVE, save), (SAVE, fresh)] {
            assert_eq!(
                call(worker, method, args)?,
                agent_memory_mcp::spaces_v1::failure("forbidden", false)
            );
        }
        let head = call(owner, GET, selector)?;
        assert_eq!(head["data"]["revision"], 2);
        assert_eq!(head["data"]["saved"]["stage"], "Reviewed");
        assert_eq!(version()?, committed);
        Ok(())
    }

    /// A Codex MCP child has no launch variables. Verify a real note mutation
    /// through the scheduler marker, binding, single writer and journal.
    /// Both the forced consolidation batch and an ordinary due batch belong to the agent the
    /// scheduler bound, even in a workspace that does not index Run.
    #[cfg(feature = "source-run")]
    fn scheduled_write(home: &Path, peer: Process, force: bool) -> Result<()> {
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
                enabled: false,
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
                    || {
                        let mut limits = Limits::default();
                        limits.vacuum.enabled = true;
                        limits.vacuum.min_work = 1;
                        Ok((Redactor::with_key(None)?, limits))
                    },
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
        let pending = write(
            Method::NoteAdd(NoteAddArgs {
                category: "fact".into(),
                title: "Queue depth".into(),
                body: "Probably eight.".into(),
                state: Some("unverified".into()),
                ..Default::default()
            }),
            scheduler,
        )?;
        ensure!(pending["error"].is_null(), "{pending}");
        let plan = write(
            Method::NoteVacuum(NoteVacuumArgs {
                action: "apply".into(),
                force,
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
