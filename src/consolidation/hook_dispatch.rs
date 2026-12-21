//! Dispatch native hook hints with the capability enrolled for the target session.

use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use serde_json::Value;

use super::{
    client,
    service::{Client, settings},
};

const CONTEXT_DEADLINE: Duration = Duration::from_millis(650);
const LIFECYCLE_DEADLINE: Duration = Duration::from_millis(1500);
const MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;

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
        let _ = send.send(capture(&host, payload));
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
/// current event. `Ok(None)` means the session has no enrolled capability or evidence, as
/// for [`on_context`]; any refusal, including a pending archive recovery, is an error and
/// never falls back to the capturing read.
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
        let Some((c, payload)) = enrolled(&host, payload) else {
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

/// Capture turn completion, explicit child and compaction hints within the lifecycle command's deadline.
pub(crate) fn lifecycle(host: &str, select: crate::brief::Select) {
    if hermetic() || io::stdin().is_terminal() {
        return;
    }
    let host = host.to_owned();
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        if let Some(payload) = read_payload(io::stdin().lock())
            && matches!(
                payload["hook_event_name"].as_str(),
                Some("Stop" | "SubagentStart" | "SubagentStop" | "PreCompact" | "PostCompact")
            )
        {
            let checkpoint_cwd = (payload["hook_event_name"] == "PreCompact"
                && target_session(&host, &payload).is_some())
            .then(|| payload["cwd"].as_str().map(PathBuf::from))
            .flatten()
            .filter(|path| path.is_absolute());
            std::thread::scope(|scope| {
                if let Some(cwd) = checkpoint_cwd {
                    scope.spawn(move || crate::checkpoint::hook::precompact(&select, &cwd));
                }
                let _ = capture(&host, payload);
            });
        }
        let _ = send.send(());
    });
    let _ = receive.recv_timeout(LIFECYCLE_DEADLINE);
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

fn capture(host: &str, payload: Value) -> Option<Value> {
    let (c, payload) = enrolled(host, payload)?;
    let (root, transcripts) = roots(&c, host)?;
    client::capture(root, transcripts, host, &payload, |request| c.send(request))
        .ok()
        .flatten()
}

/// Load the capability enrolled for the target session and apply its transcript fallback.
fn enrolled(host: &str, mut payload: Value) -> Option<(Client, Value)> {
    let session = target_session(host, &payload)?;
    let uid = rustix::process::geteuid().as_raw();
    let config = PathBuf::from(format!(
        "/etc/agent-memory-conversations/clients/{uid}/{session}.toml"
    ));
    let c: Client = settings(&config).ok()?;
    if payload["transcript_path"].is_null()
        && !child_event(&payload)
        && let Some(file) = &c.transcript
    {
        payload["transcript_path"] = serde_json::to_value(file).ok()?;
    }
    Some((c, payload))
}

/// The workspace root and the approved transcript root for the host.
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

    #[test]
    fn lifecycle_rejects_malformed_and_oversized_input() {
        assert!(read_payload(&b"{"[..]).is_none());
        assert!(read_payload(io::repeat(b' ').take(MAX_INPUT_BYTES)).is_none());
        assert_eq!(read_payload(&b"{}"[..]), Some(json!({})));
    }
}
