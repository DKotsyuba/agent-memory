//! Task handoff checkpoints. Only the assigned live execution or the configured checkpoint owner may
//! read a task. The hook derives execution identity exclusively from the socket peer.

mod evidence;
pub(crate) mod hook;
#[cfg(feature = "source-run")]
mod membership;
mod store;
pub(crate) mod v1;

use std::fmt::Write as _;

use agent_memory_core::{archive, notes, redact, reference::FileRef};
use agent_memory_mcp::{
    CheckpointDraft, CheckpointEvent, CheckpointGetArgs, CheckpointLinkKind, CheckpointSaveArgs,
    Method, Page, ResidentError,
};
use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::{config::Workspace, registration::Peer};
use evidence::{Evidence, Snapshot};
use store::{Saved, Scope};

const MAX_LIST: usize = 8;
const PERIOD_MS: i64 = 60_000;
const SELF_EXECUTION: &str = "self";
pub(crate) const STORE_FILES: &[&str] = &["checkpoints.sqlite", "checkpoints.sqlite-journal"];

/// Resident authority and the kernel peer. Receipt identity uses the UID even
/// on platforms where live worker verification is unavailable.
pub(crate) struct Caller {
    is_owner: bool,
    uid: u32,
    #[cfg(all(feature = "source-run", target_os = "linux"))]
    process: Option<crate::notes::launch::Process>,
}

impl Caller {
    /// Capture the kernel peer before sending the request to the blocking pool.
    pub(crate) fn new(peer: Peer, is_owner: bool) -> Self {
        Self {
            is_owner,
            uid: peer.uid,
            #[cfg(all(feature = "source-run", target_os = "linux"))]
            process: peer
                .pid
                .and_then(|pid| crate::notes::launch::Process::read(pid).ok()),
        }
    }

    fn execution(&self, _evidence: &Evidence<'_>) -> Option<String> {
        #[cfg(all(feature = "source-run", target_os = "linux"))]
        return _evidence.identify(self.process?, self.uid);
        #[cfg(not(all(feature = "source-run", target_os = "linux")))]
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Actor {
    Owner,
    Worker(String),
}

impl Actor {
    fn authorize(
        owner: bool,
        claim: Option<&str>,
        current: impl FnOnce() -> Option<String>,
    ) -> Result<Self> {
        if owner && claim.is_none() {
            return Ok(Self::Owner);
        }
        let claim = claim
            .filter(|claim| *claim == SELF_EXECUTION || run_id(claim))
            .context(ResidentError::Unauthorized)?;
        let verified = current()
            .filter(|execution| {
                run_id(execution) && (claim == SELF_EXECUTION || execution == claim)
            })
            .context(ResidentError::Unauthorized)?;
        Ok(Self::Worker(verified))
    }

    fn may_read(&self, assigned: &str) -> bool {
        match self {
            Self::Owner => true,
            Self::Worker(execution) => execution == assigned,
        }
    }

    fn may_save(&self, existing: Option<&Saved>, draft: &CheckpointDraft) -> bool {
        match self {
            Self::Owner => true,
            Self::Worker(execution) => {
                execution == &draft.assignee
                    && existing.is_some_and(|saved| execution == &saved.checkpoint.assignee)
            }
        }
    }
}

pub(crate) fn method(
    workspace: &Workspace,
    workspaces: &[&Workspace],
    redactor: &redact::Redactor,
    method: Method,
    caller: &Caller,
) -> Result<Page> {
    let scope = Scope::of(workspace)?;
    if matches!(
        method,
        Method::CheckpointLifecycle(_) | Method::CheckpointRestore
    ) && store::open(workspace, false)?.is_none()
    {
        return Ok(empty());
    }
    let evidence = Evidence::open(workspace, workspaces, redactor);
    match method {
        Method::CheckpointGet(CheckpointGetArgs { task, execution }) => {
            validate_task(&task, redactor)?;
            let actor = Actor::authorize(caller.is_owner, execution.as_deref(), || {
                caller.execution(&evidence)
            })?;
            let saved = store::open(workspace, false)?
                .map(|conn| store::get(&conn, scope, &task))
                .transpose()?
                .flatten()
                .filter(|saved| actor.may_read(&saved.checkpoint.assignee));
            Ok(match saved {
                Some(mut saved) => {
                    let current = evidence.reconcile(&saved.checkpoint);
                    evidence.restrict_history(&mut saved.last_capture);
                    render(&saved, &current)
                }
                None => problem(
                    "checkpoint_unavailable",
                    "Checkpoint unavailable for this caller.",
                ),
            })
        }
        Method::CheckpointSave(mut args) => {
            let actor = Actor::authorize(caller.is_owner, args.execution.as_deref(), || {
                caller.execution(&evidence)
            })?;
            validate(&mut args, redactor)?;
            if actor == Actor::Owner {
                ensure!(
                    evidence.run_visible(&args.checkpoint.assignee),
                    "checkpoint assignee is not a visible Agent Run execution"
                );
            }
            if matches!(actor, Actor::Worker(_)) && store::open(workspace, false)?.is_none() {
                return Err(ResidentError::Unauthorized.into());
            }
            let snapshot = evidence.reconcile(&args.checkpoint);
            let mut conn = store::open(workspace, true)?.context("missing checkpoint writer")?;
            let tx = store::begin(&mut conn)?;
            // Consult the assignment in the same transaction used for the revision check.
            let prior = store::get(&tx, scope, &args.task)?;
            ensure!(
                actor.may_save(prior.as_ref(), &args.checkpoint),
                ResidentError::Unauthorized
            );
            let revision = prior.as_ref().map_or(0, |saved| saved.revision);
            if revision != args.expect_revision {
                return Ok(problem(
                    "checkpoint_revision_conflict",
                    "Checkpoint revision changed. Read the checkpoint before retrying.",
                ));
            }
            ensure!(
                store::save(
                    &tx,
                    scope,
                    &args.task,
                    revision,
                    &args.checkpoint,
                    &snapshot
                )?,
                "checkpoint revision conflict"
            );
            let saved = store::get(&tx, scope, &args.task)?.context("missing saved checkpoint")?;
            tx.commit()?;
            Ok(render(&saved, &snapshot))
        }
        Method::CheckpointLifecycle(event) => {
            // Even the service UID must prove the live execution for an automatic restore.
            let Some(execution) = caller.execution(&evidence) else {
                return Ok(empty());
            };
            lifecycle(workspace, scope, &evidence, &execution, event)
        }
        Method::CheckpointRestore => {
            let Some(execution) = caller.execution(&evidence) else {
                return Ok(empty());
            };
            let event = CheckpointEvent::SessionStart;
            Ok(observe(workspace, scope, &evidence, &execution, event)?.0)
        }
        _ => anyhow::bail!("not a checkpoint method"),
    }
}

/// Reconcile the assigned tasks without writing. Returns the restore page, which only
/// `SessionStart` fills, and the observations a lifecycle capture would persist.
fn observe(
    workspace: &Workspace,
    scope: Scope<'_>,
    evidence: &Evidence<'_>,
    execution: &str,
    event: CheckpointEvent,
) -> Result<(Page, Vec<(Saved, Snapshot)>)> {
    let Some(reader) = store::open(workspace, false)? else {
        return Ok((empty(), Vec::new()));
    };
    let saved = store::assigned(&reader, scope, execution)?;
    drop(reader);
    let mut captures = Vec::new();
    let mut page = empty();
    let assigned = saved.len();
    for task in saved.into_iter().take(4) {
        if event == CheckpointEvent::Periodic
            && notes::now_ms().saturating_sub(task.last_capture.checked_at_ms) < PERIOD_MS
        {
            continue;
        }
        let current = evidence.reconcile(&task.checkpoint);
        if event == CheckpointEvent::SessionStart {
            if page.text.is_empty() {
                writeln!(
                    page.text,
                    "Task checkpoints for execution {execution}. Restore a task with memory_checkpoint_get(task=<key>, execution=\"{SELF_EXECUTION}\").",
                )?;
            }
            let count = |status| {
                current
                    .runs
                    .iter()
                    .filter(|run| run.status == status)
                    .count()
            };
            writeln!(
                page.text,
                "- {} rev {}. Runs: {} completed, {} active, {} review, {} unknown.",
                task.task,
                task.revision,
                count(evidence::Status::Completed),
                count(evidence::Status::Active),
                count(evidence::Status::Review),
                count(evidence::Status::Unknown),
            )?;
        }
        captures.push((task, current));
    }
    if assigned > 4 && event == CheckpointEvent::SessionStart {
        page.text
            .push_str("More tasks are assigned. Restore them by task key.\n");
    }
    Ok((page, captures))
}

fn lifecycle(
    workspace: &Workspace,
    scope: Scope<'_>,
    evidence: &Evidence<'_>,
    execution: &str,
    event: CheckpointEvent,
) -> Result<Page> {
    let (page, captures) = observe(workspace, scope, evidence, execution, event)?;
    if captures.is_empty() {
        return Ok(page);
    }
    // A racing authored update keeps its own observations. Persist only captures for the
    // exact revision observed above. A busy capture can still deliver a reconciled restore.
    let persist = || -> Result<()> {
        let mut writer = store::open(workspace, true)?.context("missing checkpoint writer")?;
        let tx = store::begin(&mut writer)?;
        for (task, current) in captures {
            store::capture(&tx, scope, &task, &current, event)?;
        }
        tx.commit()?;
        Ok(())
    };
    let persisted = persist();
    if event != CheckpointEvent::SessionStart {
        persisted?;
    }
    Ok(page)
}

fn run_id(id: &str) -> bool {
    id.starts_with("ag-") && archive::valid_id(id)
}

fn note_id(id: &str) -> bool {
    id.starts_with("note-") && notes::note_id(id).is_ok_and(|value| format!("note-{value}") == id)
}

fn validate_task(task: &str, redactor: &redact::Redactor) -> Result<()> {
    ensure!(
        task.len() <= 80 && archive::valid_id(task) && redact::safe_identifier(redactor, task),
        "invalid checkpoint task key"
    );
    Ok(())
}

/// Validate the legacy envelope and sanitize its authored content in place.
fn validate(args: &mut CheckpointSaveArgs, redactor: &redact::Redactor) -> Result<()> {
    validate_task(&args.task, redactor)?;
    ensure!(
        args.expect_revision < i64::MAX as u64,
        "invalid checkpoint revision"
    );
    validate_draft(&mut args.checkpoint, redactor)
}

/// Apply the same identifier, reference, size and redaction rules to every
/// authored checkpoint and to saved v1 content before returning it.
fn validate_draft(draft: &mut CheckpointDraft, redactor: &redact::Redactor) -> Result<()> {
    let text = |value: &mut String, bound| -> Result<()> {
        let stripped = value.trim();
        ensure!(
            !stripped.is_empty() && value.len() <= bound && !value.chars().any(char::is_control),
            "checkpoint text must be bounded and single-line"
        );
        *value = redactor.text(stripped);
        ensure!(
            value.len() <= bound,
            "checkpoint text too long after redaction"
        );
        Ok(())
    };
    text(&mut draft.goal, 600)?;
    text(&mut draft.stage, 240)?;
    ensure!(
        [
            draft.runs.len(),
            draft.experiments.len(),
            draft.links.len(),
            draft.remaining_checks.len()
        ]
        .into_iter()
        .all(|len| len <= MAX_LIST),
        "checkpoint lists contain too many entries"
    );
    ensure!(
        run_id(&draft.assignee) && redact::safe_identifier(redactor, &draft.assignee),
        "invalid checkpoint assignee"
    );
    let mut seen = std::collections::BTreeSet::new();
    for run in &draft.runs {
        ensure!(
            run_id(&run.id) && redact::safe_identifier(redactor, &run.id) && seen.insert(&run.id),
            "invalid or repeated checkpoint run"
        );
    }
    seen.clear();
    for id in &draft.experiments {
        ensure!(
            note_id(id) && redact::safe_identifier(redactor, id) && seen.insert(id),
            "invalid or repeated experiment note reference"
        );
    }
    let mut links = std::collections::HashSet::new();
    for link in &draft.links {
        let reference = &link.reference;
        let syntax = match link.kind {
            CheckpointLinkKind::Report => run_id(reference),
            CheckpointLinkKind::Note => note_id(reference),
            CheckpointLinkKind::File => FileRef::parse(reference).is_ok_and(|file| {
                matches!(file.rev.len(), 40 | 64)
                    && file.rev.bytes().all(|b| b.is_ascii_hexdigit())
                    && file.lines.is_none()
                    && redact::eligible(file.path)
            }),
        };
        ensure!(
            syntax
                && reference.len() <= 256
                && redact::safe_identifier(redactor, reference)
                && links.insert((link.kind, reference)),
            "invalid or repeated checkpoint evidence reference"
        );
    }
    for check in &mut draft.remaining_checks {
        text(check, 240)?;
    }
    Ok(())
}

fn empty() -> Page {
    Page {
        text: String::new(),
        cursor: None,
        data: None,
    }
}

fn problem(code: &str, text: &str) -> Page {
    Page {
        text: text.into(),
        cursor: None,
        data: Some(json!({"error": code})),
    }
}

fn render(saved: &Saved, current: &Snapshot) -> Page {
    let draft = &saved.checkpoint;
    let mut text = format!(
        "Checkpoint {} rev {}\nGoal: {}\nAssigned execution: {}\nStage: {}\nCurrent evidence checked at {} ms UTC. Saved evidence checked at {} ms UTC.\n",
        saved.task,
        saved.revision,
        draft.goal,
        draft.assignee,
        draft.stage,
        current.checked_at_ms,
        saved.last_capture.checked_at_ms,
    );
    for run in &current.runs {
        let report = run.report.as_ref().map_or_else(
            || "report unavailable".to_owned(),
            |reference| format!("report {reference}"),
        );
        let _ = writeln!(text, "- Run {} {} ({report})", run.id, run.status.label());
    }
    for experiment in &current.experiments {
        let _ = writeln!(
            text,
            "- Experiment {} {}",
            experiment.id,
            experiment.status.label()
        );
    }
    for link in &current.links {
        let availability = if link.available {
            "available"
        } else {
            "unavailable"
        };
        let _ = writeln!(text, "- Evidence {} ({availability})", link.reference);
    }
    for check in &draft.remaining_checks {
        let _ = writeln!(text, "- Remaining check: {check}");
    }
    Page {
        text,
        cursor: None,
        data: Some(json!({"saved": saved, "current": current})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evidence::Status;

    pub(super) fn draft() -> CheckpointDraft {
        CheckpointDraft {
            goal: "Verify transfer".into(),
            assignee: "ag-assigned".into(),
            stage: "Check results".into(),
            runs: Vec::new(),
            experiments: Vec::new(),
            links: Vec::new(),
            remaining_checks: vec!["Check source".into()],
        }
    }

    pub(super) fn empty_snapshot(checked_at_ms: i64) -> Snapshot {
        Snapshot {
            checked_at_ms,
            runs: Vec::new(),
            experiments: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn caller_claims_do_not_grant_access_or_handoff() -> Result<()> {
        let saved = Saved {
            task: "task".into(),
            revision: 1,
            updated_at_ms: 1,
            checkpoint: draft(),
            last_capture: empty_snapshot(1),
            last_event: None,
            last_event_at_ms: None,
        };
        let current = || Some("ag-assigned".into());
        assert!(Actor::authorize(false, None, current).is_err());
        assert!(Actor::authorize(false, Some("ag-other"), current).is_err());
        assert!(Actor::authorize(false, Some("ag-assigned"), || None).is_err());
        assert!(Actor::authorize(true, Some("ag-other"), current).is_err());
        assert!(Actor::authorize(false, Some(SELF_EXECUTION), || None).is_err());
        assert!(Actor::authorize(true, Some(SELF_EXECUTION), || None).is_err());
        assert!(Actor::authorize(true, Some(SELF_EXECUTION), || Some("invalid".into())).is_err());
        let worker = Actor::authorize(false, Some("ag-assigned"), current)?;
        assert_eq!(
            Actor::authorize(false, Some(SELF_EXECUTION), current)?,
            worker
        );
        assert_eq!(
            Actor::authorize(true, Some(SELF_EXECUTION), current)?,
            worker
        );
        assert!(worker.may_read(&saved.checkpoint.assignee));
        assert!(!worker.may_read("ag-other"));
        assert!(!worker.may_save(None, &saved.checkpoint));
        assert!(worker.may_save(Some(&saved), &saved.checkpoint));
        let next = CheckpointDraft {
            assignee: "ag-other".into(),
            ..draft()
        };
        assert!(!worker.may_save(Some(&saved), &next));
        assert!(Actor::authorize(true, None, || None)?.may_save(Some(&saved), &next));
        assert!(!Actor::Worker("ag-other".into()).may_save(Some(&saved), &next));
        Ok(())
    }

    #[test]
    fn storage_validates_reference_shape_and_redacts_authored_text() -> Result<()> {
        let redactor = redact::Redactor::with_key(None)?;
        let mut args = CheckpointSaveArgs {
            task: "task".into(),
            expect_revision: 0,
            execution: None,
            checkpoint: draft(),
        };
        args.checkpoint.goal = "Confirm token=my-verification-token".into();
        validate(&mut args, &redactor)?;
        assert_eq!(args.checkpoint.goal, "Confirm token=[REDACTED]");
        args.checkpoint
            .links
            .push(agent_memory_mcp::CheckpointLink {
                kind: CheckpointLinkKind::File,
                reference: "repo@HEAD:../elsewhere".into(),
            });
        assert!(validate(&mut args, &redactor).is_err());
        assert!(
            serde_json::from_value::<CheckpointDraft>(json!({
                "goal":"one", "assignee":"ag-one","stage":"ready","tool_input":{"cmd":"write"}
            }))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn default_text_restore_exposes_current_status_instead_of_saved_evidence() -> Result<()> {
        let mut saved = Saved {
            task: "task".into(),
            revision: 1,
            updated_at_ms: 1,
            checkpoint: draft(),
            last_capture: empty_snapshot(1),
            last_event: None,
            last_event_at_ms: None,
        };
        saved.last_capture.runs.push(evidence::RunObservation {
            id: "ag-later".into(),
            status: Status::Active,
            report: None,
        });
        let mut current = empty_snapshot(2);
        current.runs.push(evidence::RunObservation {
            id: "ag-later".into(),
            status: Status::Unknown,
            report: None,
        });
        let page = render(&saved, &current);
        assert!(page.text.contains("ag-later unknown"));
        assert!(!page.text.contains("ag-later active"));
        let data = page.data.context("missing structured checkpoint")?;
        assert_eq!(data["saved"]["last_capture"]["runs"][0]["status"], "active");
        assert_eq!(data["current"]["runs"][0]["status"], "unknown");
        Ok(())
    }

    /// Every file in the workspace state directory with its content.
    fn state_files(
        workspace: &Workspace,
    ) -> Result<std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>> {
        let dir = workspace.db.parent().context("missing state directory")?;
        let mut files = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_file() {
                let body = std::fs::read(&path)?;
                files.insert(path, body);
            }
        }
        Ok(files)
    }

    /// The restore read returns the `SessionStart` text, writes nothing, and keeps the
    /// lifecycle call's identity rules.
    #[cfg(all(feature = "source-run", target_os = "linux"))]
    #[test]
    fn restore_matches_session_start_without_writing() -> Result<()> {
        use rusqlite::{Connection, params};
        use std::os::unix::fs::MetadataExt as _;

        let root = tempfile::tempdir()?;
        let run_home = tempfile::tempdir()?;
        crate::config::init(
            Some(root.path()),
            None,
            crate::config::InitOptions {
                name: Some("restore"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let mut ws = crate::config::discover(Some(root.path()), None, None)?;
        ws.run = crate::config::RunConfig {
            enabled: true,
            home: run_home.path().to_owned(),
            binary: run_home.path().join("not-executable"),
            ..Default::default()
        };
        // The launch row binds this test process by the identity Run records for it.
        let pid = i32::try_from(std::process::id())?;
        let uid = rustix::process::geteuid().as_raw();
        let namespace = i64::try_from(std::fs::metadata("/proc/self/ns/pid")?.ino())?;
        let stat = std::fs::read_to_string("/proc/self/stat")?;
        let ticks: i64 = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_ascii_whitespace().nth(19))
            .context("missing birth time")?
            .parse()?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let db = Connection::open(run_home.path().join("state.db"))?;
        db.execute_batch(
            "CREATE TABLE agents(id PRIMARY KEY,sequence,model,status,finished_at,workdir);
             CREATE TABLE attempts(id,agent_id,ownership_active,finished_at);
             CREATE TABLE attempt_launches(execution_id,sequence,attempt_id,launch_id,state,boot_id,pid_namespace_inode,uid,pid,start_ticks);
             CREATE TABLE commands(agent_id,kind,state);
             INSERT INTO attempts VALUES ('active','ag-active',1,NULL);",
        )?;
        db.execute(
            "INSERT INTO agents VALUES ('ag-active',1,'model','running',NULL,?)",
            [root.path().to_str().context("test path")?],
        )?;
        db.execute(
            "INSERT INTO attempt_launches VALUES ('ag-active',1,'active','launch','bound',?,?,?,?,?)",
            params![boot.trim(), namespace, uid, pid, ticks],
        )?;
        let peer = |pid| Peer { uid, gid: 0, pid };
        let owner = Caller::new(peer(Some(pid)), true);
        let worker = Caller::new(peer(Some(pid)), false);
        let unmanaged = Caller::new(peer(None), false);
        let redactor = redact::Redactor::with_key(None)?;
        let call = |request, caller: &Caller| method(&ws, &[&ws], &redactor, request, caller);
        let restore = |caller: &Caller| call(Method::CheckpointRestore, caller);

        // No store yet: empty, and nothing is created.
        let pristine = state_files(&ws)?;
        assert!(restore(&worker)?.text.is_empty());
        assert_eq!(state_files(&ws)?, pristine);
        assert!(store::open(&ws, false)?.is_none());

        // One more assignment than a restore lists, to cover the overflow line.
        for index in 0..5 {
            call(
                Method::CheckpointSave(CheckpointSaveArgs {
                    // The longest key a task may have, to bound the restore text.
                    task: format!("task-{index}-{}", "k".repeat(73)),
                    expect_revision: 0,
                    execution: None,
                    checkpoint: CheckpointDraft {
                        assignee: "ag-active".into(),
                        ..draft()
                    },
                }),
                &owner,
            )?;
        }
        let rows = || -> Result<Vec<String>> {
            let conn = store::open(&ws, false)?.context("missing checkpoint store")?;
            let mut stmt = conn.prepare(
                "SELECT quote(task)||quote(revision)||quote(assignee)||quote(updated_at_ms)
                 ||quote(draft)||quote(capture)||quote(event)||quote(event_at_ms)
                 FROM checkpoints ORDER BY task",
            )?;
            Ok(stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let saved_rows = rows()?;
        let saved_files = state_files(&ws)?;

        let restored = restore(&worker)?;
        assert!(
            restored
                .text
                .contains("Task checkpoints for execution ag-active.")
        );
        assert!(restored.text.contains("More tasks are assigned."));
        // Part of the `SessionStart` size contract: at most four tasks are listed, so even
        // with the longest keys (and up to 119 more bytes of execution id) it stays small.
        assert!(restored.text.len() < 1_100, "{}", restored.text.len());
        assert!(restore(&unmanaged)?.text.is_empty());
        assert!(restore(&Caller::new(peer(None), true))?.text.is_empty());
        assert_eq!(rows()?, saved_rows);
        assert_eq!(state_files(&ws)?, saved_files);

        let lifecycle = call(
            Method::CheckpointLifecycle(CheckpointEvent::SessionStart),
            &worker,
        )?;
        assert_eq!(restored.text, lifecycle.text);
        assert_eq!(restored.data, lifecycle.data);
        assert_eq!(restored.cursor, lifecycle.cursor);
        // The writing call does change these rows, so the comparison above can detect writes.
        assert_ne!(rows()?, saved_rows);
        Ok(())
    }
}
