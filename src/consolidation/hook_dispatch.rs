//! Dispatch native hook hints with the capability enrolled for the target session.

use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use crate::brief::{Host, Input, Select};

use super::{
    client,
    service::{Client, settings},
};

const CONTEXT_DEADLINE: Duration = Duration::from_millis(650);
const LIFECYCLE_DEADLINE: Duration = Duration::from_millis(1500);
const MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;
const CLIENT_CAPABILITIES: &str = "/etc/agent-memory-conversations/clients";

/// Capture on the existing context hook and return evidence for SessionStart only.
pub(crate) fn on_context(host: &str, payload: &Value) -> Option<String> {
    let event = payload["hook_event_name"].as_str()?;
    if hermetic() || !matches!(event, "SessionStart" | "UserPromptSubmit") {
        return None;
    }
    let restore = event == "SessionStart";
    let host = host.to_owned();
    let payload = payload.clone();
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(capture(&host, payload, restore));
    });
    let result = receive.recv_timeout(CONTEXT_DEADLINE).ok()??;
    if !restore {
        return None;
    }
    session_start_evidence(&result)
}

/// Return the evidence a primary `SessionStart` would receive from [`on_context`], read
/// without capture through the archive's read-only restore operation.
///
/// Call it only when the archive daemon is independently confirmed to support that
/// operation. The evidence covers only captures committed before this call, never the
/// current event. `Ok(None)` means the session has no enrolled capability or evidence; a
/// capability that is present but cannot be used, and any refusal, including a pending
/// archive recovery, is an error and never falls back to the capturing read.
///
/// The read waits at most `wait`, and never longer than [`on_context`] waits for its
/// capture. No time left, or a read still running at the bound, is an error; a late result
/// is dropped unread.
pub(crate) fn restore_evidence(
    host: &str,
    payload: &Value,
    wait: Duration,
) -> anyhow::Result<Option<String>> {
    if hermetic() || payload["hook_event_name"] != "SessionStart" {
        return Ok(None);
    }
    let host = host.to_owned();
    let payload = payload.clone();
    bounded(wait.min(CONTEXT_DEADLINE), move || {
        let Some((c, payload)) = enrolled(Path::new(CLIENT_CAPABILITIES), &host, payload)? else {
            return Ok(None);
        };
        let Some((root, transcripts)) = roots(&c, &host) else {
            return Ok(None);
        };
        let result = client::restore_read(root, transcripts, &host, &payload, |request| {
            c.send(request)
        })?;
        Ok(result.as_ref().and_then(session_start_evidence))
    })
}

/// Capture a primary `SessionStart` idempotently, then read its restore evidence: the deliver
/// mode counterpart of [`restore_evidence`], for an archive that lacks the read-only restore.
///
/// A capture that loses to a concurrent one still reads the evidence already committed.
/// `Ok(None)` means there is no evidence: an ineligible event, no enrolled capability or an
/// empty restore. `Err` means it failed, including an unreadable, unsafe or invalid
/// capability and a read refused or still running at the
/// bound, which is `wait` and never longer than 650 ms; a late result is dropped unread.
pub(crate) fn capture_and_restore(
    host: &str,
    payload: &Value,
    wait: Duration,
) -> anyhow::Result<Option<String>> {
    if hermetic() || payload["hook_event_name"] != "SessionStart" {
        return Ok(None);
    }
    let host = host.to_owned();
    let payload = payload.clone();
    bounded(wait.min(CONTEXT_DEADLINE), move || {
        let Some((c, payload)) = enrolled(Path::new(CLIENT_CAPABILITIES), &host, payload)? else {
            return Ok(None);
        };
        let Some((root, transcripts)) = roots(&c, &host) else {
            return Ok(None);
        };
        let result = client::capture(root, transcripts, &host, &payload, |request| {
            c.send(request)
        })?;
        Ok(result.as_ref().and_then(session_start_evidence))
    })
}

/// Run `read` on a worker and wait at most `wait` for its result. A zero wait starts
/// nothing; a result arriving after the bound is dropped unread.
fn bounded<T: Send + 'static>(
    wait: Duration,
    read: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    anyhow::ensure!(!wait.is_zero(), "no time left for the read");
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(read());
    });
    receive
        .recv_timeout(wait)
        .map_err(|_| anyhow::anyhow!("the read did not finish within {} ms", wait.as_millis()))?
}

/// Extract `SessionStart` context from a formatted hook result.
fn session_start_evidence(result: &Value) -> Option<String> {
    if result["hookSpecificOutput"]["hookEventName"] != "SessionStart" {
        return None;
    }
    result["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .map(str::to_owned)
}

/// Record the state of one native hook event within the lifecycle command's deadline. Never
/// prints: only Agent Bridge puts context into a session.
pub(crate) fn lifecycle(host: Host, select: Select) {
    if hermetic() || io::stdin().is_terminal() {
        return;
    }
    let _ = bounded(LIFECYCLE_DEADLINE, move || {
        if let Some(payload) = read_payload(io::stdin().lock()) {
            dispatch(host, &select, payload, |payload| {
                let _ = capture(host.name(), payload, false);
            });
        }
        Ok(())
    });
}

/// Route one parsed event. Tool events only record nudge state. The other handled events run
/// `archive`, beside the checkpoint write for a primary session, prompt or compaction event.
fn dispatch(host: Host, select: &Select, payload: Value, archive: impl FnOnce(Value)) {
    let (start_or_prompt, precompact) = match payload["hook_event_name"].as_str() {
        Some("PreToolUse" | "PostToolUse") => {
            let input = serde_json::from_value(payload).unwrap_or_default();
            crate::nudge::collect(select, host, input);
            return;
        }
        Some("SessionStart" | "UserPromptSubmit") => (true, false),
        Some("PreCompact") => (false, target_session(host.name(), &payload).is_some()),
        Some("Stop" | "SubagentStart" | "SubagentStop" | "PostCompact") => (false, false),
        _ => return,
    };
    let primary = payload["agent_id"].is_null() && payload["agent_transcript_path"].is_null();
    let input = (start_or_prompt && primary)
        .then(|| Input::deserialize(&payload).ok())
        .flatten();
    let cwd = payload["cwd"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    std::thread::scope(|scope| {
        if let Some(cwd) = cwd {
            if precompact {
                scope.spawn(move || crate::checkpoint::hook::precompact(select, &cwd));
            } else if let Some(input) = input {
                scope.spawn(move || crate::checkpoint::hook::persist(select, &cwd, &input));
            }
        }
        archive(payload);
    });
}

fn hermetic() -> bool {
    std::env::var_os("AGENT_MEMORY_HERMETIC").is_some()
}

fn read_payload(input: impl Read) -> Option<Value> {
    let mut bytes = Vec::new();
    input.take(MAX_INPUT_BYTES).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 >= MAX_INPUT_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn capture(host: &str, payload: Value, restore: bool) -> Option<Value> {
    let (c, payload) = enrolled(Path::new(CLIENT_CAPABILITIES), host, payload).ok()??;
    let (root, transcripts) = roots(&c, host)?;
    client::capture_with(root, transcripts, host, &payload, restore, |request| {
        c.send(request)
    })
    .ok()
    .flatten()
}

/// Load the capability enrolled for the target session from `directory` and apply its
/// transcript fallback. `None` means the session is not enrolled: it names no single target,
/// or the capability file or its directory is absent. A present file that cannot be opened,
/// is unsafe or is invalid is an error.
fn enrolled(
    directory: &Path,
    host: &str,
    mut payload: Value,
) -> anyhow::Result<Option<(Client, Value)>> {
    let Some(session) = target_session(host, &payload) else {
        return Ok(None);
    };
    let uid = rustix::process::geteuid().as_raw();
    let config = directory.join(format!("{uid}/{session}.toml"));
    let c: Client = match settings(&config) {
        Ok(c) => c,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if payload["transcript_path"].is_null()
        && !child_event(&payload)
        && let Some(file) = &c.transcript
    {
        payload["transcript_path"] = serde_json::to_value(file)?;
    }
    Ok(Some((c, payload)))
}

/// The workspace root and the approved transcript root for the host. Only capture needs
/// them, so a capability without them is valid and simply not enrolled for this host.
fn roots<'a>(c: &'a Client, host: &str) -> Option<(&'a Path, &'a Path)> {
    let transcripts = match host {
        "codex" => c.codex.as_deref()?,
        "claude" => c.claude.as_deref()?,
        _ => return None,
    };
    Some((c.root.as_deref()?, transcripts))
}

fn child_event(payload: &Value) -> bool {
    matches!(
        payload["hook_event_name"].as_str(),
        Some("SubagentStart" | "SubagentStop")
    )
}

/// Select a single capability. The collector and resident verify the native
/// file identity and enrollment before advancing an archive checkpoint.
fn target_session<'a>(host: &str, payload: &'a Value) -> Option<&'a str> {
    if !matches!(host, "codex" | "claude") {
        return None;
    }
    let parent = session_id(&payload["session_id"])?;
    if child_event(payload) {
        let child = session_id(&payload["agent_id"])?;
        let file = Path::new(payload["agent_transcript_path"].as_str()?);
        let parent_file = payload["transcript_path"].as_str().map(Path::new);
        if child == parent || !file.is_absolute() || Some(file) == parent_file {
            return None;
        }
        if host == "claude"
            && file
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                != Some(parent.as_ref())
        {
            return None;
        }
        return Some(child);
    }
    if !payload["agent_id"].is_null() || !payload["agent_transcript_path"].is_null() {
        return None;
    }
    Some(parent)
}

pub(super) fn session_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        io::{BufRead as _, BufReader, Write as _},
        os::unix::{fs::PermissionsExt as _, net::UnixListener},
        process::{Command, Stdio},
    };

    use anyhow::Context as _;
    use serde_json::json;

    use super::*;

    #[test]
    fn child_uses_only_its_own_capability() {
        let mut payload = json!({
            "hook_event_name": "SubagentStop",
            "session_id": "parent",
            "transcript_path": "/sessions/parent.jsonl",
            "agent_id": "child",
            "agent_transcript_path": "/sessions/parent/subagents/agent-child.jsonl"
        });
        for host in ["codex", "claude"] {
            assert_eq!(target_session(host, &payload), Some("child"));
        }
        payload["agent_transcript_path"] = json!("/sessions/other/subagents/agent-child.jsonl");
        assert_eq!(target_session("claude", &payload), None);
        for bad_path in [
            json!(null),
            json!("child.jsonl"),
            payload["transcript_path"].clone(),
        ] {
            payload["agent_transcript_path"] = bad_path;
            assert_eq!(target_session("codex", &payload), None);
        }
        payload["agent_transcript_path"] = json!("/sessions/child.jsonl");
        for bad_id in ["parent", "../child", ""] {
            payload["agent_id"] = json!(bad_id);
            assert_eq!(target_session("codex", &payload), None);
        }
    }

    #[test]
    fn primary_events_cannot_select_child_or_unsupported_host() {
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "Stop",
            "PreCompact",
            "PostCompact",
        ] {
            let mut payload = json!({"hook_event_name": event, "session_id": "session"});
            assert_eq!(target_session("codex", &payload), Some("session"));
            assert_eq!(target_session("opencode", &payload), None);
            payload["agent_id"] = json!("child");
            assert_eq!(target_session("claude", &payload), None);
            payload["agent_id"] = Value::Null;
            payload["agent_transcript_path"] = json!("/sessions/child.jsonl");
            assert_eq!(target_session("codex", &payload), None);
        }
    }

    /// Only a primary `SessionStart` can reach the archive; everything else reads nothing.
    #[test]
    fn restore_evidence_is_primary_session_start_only() -> anyhow::Result<()> {
        for payload in [
            json!({"hook_event_name": "UserPromptSubmit", "session_id": "session"}),
            json!({"hook_event_name": "SessionStart", "session_id": "session",
                "agent_id": "child"}),
            json!({"hook_event_name": "SessionStart", "session_id": "session",
                "agent_transcript_path": "/sessions/child.jsonl"}),
            json!({"hook_event_name": "SessionStart", "session_id": "../escape"}),
        ] {
            assert_eq!(restore_evidence("codex", &payload, CONTEXT_DEADLINE)?, None);
            assert_eq!(
                capture_and_restore("codex", &payload, CONTEXT_DEADLINE)?,
                None
            );
        }
        assert_eq!(
            session_start_evidence(&json!({"hookSpecificOutput": {
                "hookEventName": "SessionStart", "additionalContext": "evidence"}})),
            Some("evidence".into())
        );
        assert_eq!(
            session_start_evidence(&json!({"hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit", "additionalContext": "evidence"}})),
            None
        );
        Ok(())
    }

    /// Only an absent capability means "not enrolled"; one that is there but unusable is
    /// an error.
    #[test]
    fn only_a_missing_capability_is_not_enrolled() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let payload = json!({"hook_event_name": "SessionStart", "session_id": "session"});
        let load = || enrolled(temp.path(), "codex", payload.clone());
        assert!(load()?.is_none(), "missing directory");
        let directory = temp
            .path()
            .join(rustix::process::geteuid().as_raw().to_string());
        fs::create_dir(&directory)?;
        assert!(load()?.is_none(), "missing file");

        let file = directory.join("session.toml");
        let protect = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode));
        fs::write(&file, "not a capability")?;
        protect(0o600)?;
        assert!(load().is_err(), "malformed");
        // Valid, without the fields that only capture needs.
        fs::write(
            &file,
            "workspace = \"atlas\"\nsocket = \"/absent\"\nserver_uid = 0\ntoken = \"t\"\n",
        )?;
        let (client, _) = load()?.context("valid capability")?;
        assert!(roots(&client, "codex").is_none());
        protect(0o644)?;
        assert!(load().is_err(), "shared");
        protect(0o000)?;
        // Root reads any file, so only other users see the refusal.
        if !rustix::process::geteuid().is_root() {
            assert!(load().is_err(), "unreadable");
        }
        Ok(())
    }

    /// The restore read is bounded: no time starts nothing, a slow read is an error at the
    /// bound, and a fast read returns its result.
    #[test]
    fn bounded_reads_fail_at_the_bound_without_late_results() -> anyhow::Result<()> {
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = started.clone();
        let refused = bounded(Duration::ZERO, move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        assert!(refused.is_err());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!started.load(std::sync::atomic::Ordering::SeqCst));

        let begin = std::time::Instant::now();
        let slow = bounded(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(5));
            Ok("late")
        });
        assert!(slow.is_err());
        assert!(begin.elapsed() < Duration::from_secs(2));
        assert_eq!(bounded(Duration::from_secs(5), || Ok("fast"))?, "fast");
        assert!(bounded::<()>(Duration::from_secs(5), || anyhow::bail!("refused")).is_err());
        Ok(())
    }

    /// Set in the child process of [`lifecycle_entry_point_is_silent_and_matches_search`].
    const CHILD_COMMAND: &str = "AGENT_MEMORY_TEST_HOOK_COMMAND";
    const CHILD_CONFIG: &str = "AGENT_MEMORY_TEST_HOOK_CONFIG";
    const BEGIN: &str = "<hook-begin>";
    const END: &str = "<hook-end>";

    /// Inert unless the parent test re-executes it: runs the real hook command on this
    /// process's stdin and stdout, between two markers.
    #[test]
    fn hook_entry_point_child() -> anyhow::Result<()> {
        use clap::Parser;

        let (Some(command), Some(config)) = (
            std::env::var_os(CHILD_COMMAND),
            std::env::var_os(CHILD_CONFIG),
        ) else {
            return Ok(());
        };
        let parsed = if command == "search" {
            "search"
        } else {
            "lifecycle"
        };
        let cli = crate::Cli::try_parse_from([
            "agent-memory".into(),
            "--service-config".into(),
            config,
            "hook".into(),
            std::ffi::OsString::from(parsed),
            "--host".into(),
            "claude".into(),
        ])?;
        let mut stdout = io::stdout();
        stdout.write_all(BEGIN.as_bytes())?;
        stdout.flush()?;
        match command.to_str() {
            Some("search") => crate::nudge::hook(&cli, Host::Claude),
            // The routing of `hook lifecycle` without its deadline, for state comparisons
            // that must not depend on how loaded the machine is.
            Some("dispatch") => {
                let payload = read_payload(io::stdin().lock()).context("missing payload")?;
                dispatch(Host::Claude, &Select::of(&cli), payload, |_| {});
            }
            _ => lifecycle(Host::Claude, Select::of(&cli)),
        }
        stdout.write_all(END.as_bytes())?;
        stdout.flush()?;
        Ok(())
    }

    /// Run one hook command in a child process and return what it wrote to stdout.
    fn run_hook(command: &str, base: &Path, state: &str, event: &Value) -> anyhow::Result<String> {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "consolidation::hook_dispatch::tests::hook_entry_point_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_remove("AGENT_MEMORY_HERMETIC")
            .env(CHILD_COMMAND, command)
            .env(CHILD_CONFIG, base.join("service.toml"))
            .env("XDG_STATE_HOME", base.join(state))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .context("missing stdin")?
            .write_all(&serde_json::to_vec(event)?)?;
        let output = child.wait_with_output()?;
        anyhow::ensure!(output.status.success(), "hook child failed");
        let stdout = String::from_utf8(output.stdout)?;
        let (_, rest) = stdout.split_once(BEGIN).context("missing begin marker")?;
        let (written, _) = rest.split_once(END).context("missing end marker")?;
        Ok(written.to_owned())
    }

    /// An indexed workspace `atlas` and a service configuration whose socket nobody serves.
    fn indexed() -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("project");
        let data = root.join(".agent-memory");
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
        for (name, text) in [("config.toml", "name = \"atlas\"\n"), ("index.sqlite", "")] {
            fs::write(data.join(name), text)?;
            fs::set_permissions(data.join(name), fs::Permissions::from_mode(0o600))?;
        }
        write_service_config(&base)?;
        Ok((temp, root))
    }

    fn write_service_config(base: &Path) -> anyhow::Result<()> {
        fs::write(
            base.join("service.toml"),
            format!(
                "[service]\nsocket = {:?}\nsocket_uid = {}\n",
                base.join("s"),
                rustix::process::geteuid().as_raw()
            ),
        )?;
        Ok(())
    }

    /// Session state files and miss records below a child's state home, without clocks.
    fn recorded(state: &Path) -> anyhow::Result<BTreeMap<String, Vec<Value>>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(state.join("agent-memory/hooks"))? {
            let entry = entry?;
            let lines = fs::read_to_string(entry.path())?
                .lines()
                .map(|line| {
                    let mut value: Value = serde_json::from_str(line)?;
                    for clock in ["/t", "/search/ms"] {
                        if let Some(at) = value.pointer_mut(clock) {
                            *at = json!(0);
                        }
                    }
                    Ok(value)
                })
                .collect::<anyhow::Result<_>>()?;
            files.insert(entry.file_name().to_string_lossy().into_owned(), lines);
        }
        Ok(files)
    }

    /// The lifecycle routing of tool events leaves the state and misses `hook search` leaves,
    /// and `hook lifecycle` writes nothing to stdout for any handled event, while `hook search`
    /// does print its hint.
    #[test]
    fn lifecycle_entry_point_is_silent_and_matches_search() -> anyhow::Result<()> {
        let (temp, root) = indexed()?;
        let base = temp.path().canonicalize()?;
        let event = |name: &str, tool: &str, input: Value| {
            json!({"cwd": root, "session_id": "silent-session", "hook_event_name": name,
                "tool_name": tool, "tool_input": input})
        };
        let grep = json!({"command": "rg -n 'fn evaluate' src"});
        let tools = [
            event("PreToolUse", "Bash", grep.clone()),
            event("PostToolUse", "Bash", grep.clone()),
            event(
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                json!({"query": "fn evaluate"}),
            ),
            event("PreToolUse", "Bash", grep.clone()),
            event("PostToolUse", "Bash", grep),
        ];
        let mut printed = String::new();
        for tool in &tools {
            assert_eq!(run_hook("dispatch", &base, "lifecycle", tool)?, "");
            printed.push_str(&run_hook("search", &base, "search", tool)?);
        }
        assert!(printed.contains("additionalContext"), "{printed}");
        let state = recorded(&base.join("lifecycle"))?;
        assert_eq!(state, recorded(&base.join("search"))?);
        assert_eq!(state.get(crate::nudge::MISSES).map(Vec::len), Some(2));

        for name in [
            "PreToolUse",
            "PostToolUse",
            "SessionStart",
            "UserPromptSubmit",
            "Stop",
            "SubagentStart",
            "SubagentStop",
            "PreCompact",
            "PostCompact",
        ] {
            let payload = event(name, "Bash", json!({"command": "rg -n 'fn evaluate' src"}));
            assert_eq!(
                run_hook("lifecycle", &base, "other", &payload)?,
                "",
                "{name}"
            );
        }
        Ok(())
    }

    /// Accept checkpoint requests without answering and report their lifecycle events.
    fn silent_resident(base: &Path) -> anyhow::Result<mpsc::Receiver<Value>> {
        write_service_config(base)?;
        let listener = UnixListener::bind(base.join("s"))?;
        let (sent, received) = mpsc::channel();
        // Detached: it ends with the test process.
        std::thread::spawn(move || -> anyhow::Result<()> {
            for stream in listener.incoming() {
                let stream = stream?;
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line)?;
                let request: Value = serde_json::from_str(&line)?;
                sent.send(request["arguments"].clone())?;
            }
            Ok(())
        });
        Ok(received)
    }

    fn select(base: &Path) -> Select {
        Select {
            root: None,
            index_dir: None,
            workspace: None,
            service_config: Some(base.join("service.toml")),
        }
    }

    /// Only a primary session or prompt event with a session and an absolute cwd persists a
    /// checkpoint; tool events never reach the archive.
    #[test]
    fn dispatch_routes_checkpoints_and_archive_capture() -> anyhow::Result<()> {
        // `persist` sends nothing in an environment that asks for hermetic hooks.
        if hermetic() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let resident = silent_resident(&base)?;
        let cases = [
            (
                json!({"hook_event_name": "SessionStart"}),
                Some("session_start"),
                true,
            ),
            (
                json!({"hook_event_name": "UserPromptSubmit"}),
                Some("periodic"),
                true,
            ),
            (
                json!({"hook_event_name": "PreCompact"}),
                Some("pre_compact"),
                true,
            ),
            (
                json!({"hook_event_name": "SessionStart", "agent_id": "child"}),
                None,
                true,
            ),
            (
                json!({"hook_event_name": "UserPromptSubmit",
                    "agent_transcript_path": "/sessions/child.jsonl"}),
                None,
                true,
            ),
            (
                json!({"hook_event_name": "SessionStart", "session_id": ""}),
                None,
                true,
            ),
            (
                json!({"hook_event_name": "SessionStart", "cwd": "relative"}),
                None,
                true,
            ),
            (json!({"hook_event_name": "Stop"}), None, true),
            (json!({"hook_event_name": "PreToolUse"}), None, false),
            (json!({"hook_event_name": "PostToolUse"}), None, false),
            (json!({"hook_event_name": "Unknown"}), None, false),
        ];
        for (mut payload, checkpoint, archived) in cases {
            for (key, value) in [("cwd", json!(base)), ("session_id", json!("session"))] {
                if payload.get(key).is_none() {
                    payload[key] = value;
                }
            }
            let mut captured = false;
            dispatch(Host::Codex, &select(&base), payload.clone(), |_| {
                captured = true;
            });
            assert_eq!(captured, archived, "{payload}");
            let sent = resident.recv_timeout(Duration::from_millis(100)).ok();
            assert_eq!(
                sent.as_ref().and_then(Value::as_str),
                checkpoint,
                "{payload}"
            );
        }
        Ok(())
    }

    /// An archive that outlasts the command neither delays the checkpoint write nor holds
    /// the command past its deadline.
    #[test]
    fn a_slow_archive_keeps_the_checkpoint_and_the_deadline() -> anyhow::Result<()> {
        if hermetic() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let resident = silent_resident(&base)?;
        let payload = json!({"hook_event_name": "UserPromptSubmit", "session_id": "session",
            "cwd": base});
        let select = select(&base);
        let begin = std::time::Instant::now();
        let result = bounded(LIFECYCLE_DEADLINE, move || {
            dispatch(Host::Codex, &select, payload, |_| {
                std::thread::sleep(Duration::from_secs(30));
            });
            Ok(())
        });
        assert!(result.is_err());
        assert!(begin.elapsed() < LIFECYCLE_DEADLINE + Duration::from_secs(2));
        assert_eq!(resident.recv_timeout(Duration::from_secs(5))?, "periodic");
        Ok(())
    }

    #[test]
    fn lifecycle_rejects_malformed_and_oversized_input() {
        assert!(read_payload(&b"{"[..]).is_none());
        assert!(read_payload(io::repeat(b' ').take(MAX_INPUT_BYTES)).is_none());
        assert_eq!(read_payload(&b"{}"[..]), Some(json!({})));
    }
}
