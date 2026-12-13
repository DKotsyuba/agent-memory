//! Native lifecycle hints. The resident authenticates the socket peer and derives the assigned
//! execution. Hook payloads contribute only the event enum and project directory selection.

use std::{path::Path, time::Duration};

use agent_memory_mcp::CheckpointEvent;

pub(crate) fn context(
    select: &crate::brief::Select,
    cwd: &Path,
    input: &crate::brief::Input,
) -> Option<String> {
    let event = match input.hook_event_name.as_deref()? {
        "SessionStart" => CheckpointEvent::SessionStart,
        "UserPromptSubmit" => CheckpointEvent::Periodic,
        _ => return None,
    };
    if input.session_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    send(select, cwd, event)
}

pub(crate) fn precompact(select: &crate::brief::Select, cwd: &Path) {
    let _ = send(select, cwd, CheckpointEvent::PreCompact);
}

fn send(select: &crate::brief::Select, cwd: &Path, event: CheckpointEvent) -> Option<String> {
    if std::env::var_os("AGENT_MEMORY_HERMETIC").is_some() {
        return None;
    }
    // Together with conversation capture and the brief, leave headroom under the hook cap.
    let budget = Duration::from_millis(if event == CheckpointEvent::PreCompact {
        550
    } else {
        350
    });
    crate::resident::checkpoint_lifecycle(select, cwd, event, budget)
        .filter(|text| !text.is_empty())
}
