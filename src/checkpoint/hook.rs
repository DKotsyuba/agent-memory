//! Native lifecycle hints. The resident authenticates the socket peer and derives the assigned
//! execution. Hook payloads contribute only the event enum and project directory selection.

use std::{path::Path, time::Duration};

use agent_memory_mcp::{CheckpointEvent, Method};

/// Outcome of the write-free restore read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Restore {
    /// The resident's answer. Empty when this caller has nothing to restore.
    Text(String),
    /// No restore was read: not an eligible `SessionStart`, or no usable answer, including
    /// from a resident that predates the method.
    Skipped,
}

/// Read the `SessionStart` restore text without writing anything, within `wait` and never
/// longer than the hook's own bound. No time left reads nothing.
pub(crate) fn restore(
    select: &crate::brief::Select,
    cwd: &Path,
    input: &crate::brief::Input,
    wait: Duration,
) -> Restore {
    if wait.is_zero() || event(input) != Some(CheckpointEvent::SessionStart) {
        return Restore::Skipped;
    }
    let budget = wait.min(Duration::from_millis(350));
    send(select, cwd, Method::CheckpointRestore, budget).map_or(Restore::Skipped, Restore::Text)
}

/// Capture observations for `SessionStart` and `UserPromptSubmit`. Never prints.
pub(crate) fn persist(select: &crate::brief::Select, cwd: &Path, input: &crate::brief::Input) {
    let _ = context(select, cwd, input);
}

pub(crate) fn context(
    select: &crate::brief::Select,
    cwd: &Path,
    input: &crate::brief::Input,
) -> Option<String> {
    lifecycle(select, cwd, event(input)?).filter(|text| !text.is_empty())
}

/// The lifecycle event of a context hook that names its session.
fn event(input: &crate::brief::Input) -> Option<CheckpointEvent> {
    let event = match input.hook_event_name.as_deref()? {
        "SessionStart" => CheckpointEvent::SessionStart,
        "UserPromptSubmit" => CheckpointEvent::Periodic,
        _ => return None,
    };
    if input.session_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    Some(event)
}

pub(crate) fn precompact(select: &crate::brief::Select, cwd: &Path) {
    let _ = lifecycle(select, cwd, CheckpointEvent::PreCompact);
}

fn lifecycle(select: &crate::brief::Select, cwd: &Path, event: CheckpointEvent) -> Option<String> {
    // Together with conversation capture and the brief, leave headroom under the hook cap.
    let budget = Duration::from_millis(if event == CheckpointEvent::PreCompact {
        550
    } else {
        350
    });
    send(select, cwd, Method::CheckpointLifecycle(event), budget)
}

fn send(
    select: &crate::brief::Select,
    cwd: &Path,
    method: Method,
    budget: Duration,
) -> Option<String> {
    if std::env::var_os("AGENT_MEMORY_HERMETIC").is_some() {
        return None;
    }
    crate::resident::checkpoint_hook(select, cwd, method, budget)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, ErrorKind, Write as _},
        os::unix::net::UnixListener,
        sync::mpsc,
    };

    use agent_memory_mcp::{Page, Response, ResultPage, VERSION};
    use anyhow::{Context as _, Result};

    use super::*;

    /// Run `client` against a scripted resident and return the requests it received.
    /// `text: None` closes without a reply, as a resident that cannot parse the method does.
    fn against<T>(
        text: Option<&'static str>,
        client: impl FnOnce(&crate::brief::Select, &Path) -> T,
    ) -> Result<(T, Vec<serde_json::Value>)> {
        let temp = tempfile::tempdir()?;
        let socket = temp.path().join("s");
        let config = temp.path().join("c.toml");
        std::fs::write(
            &config,
            format!(
                "[service]\nsocket = {:?}\nsocket_uid = {}\n",
                socket,
                rustix::process::geteuid().as_raw()
            ),
        )?;
        let listener = UnixListener::bind(&socket)?;
        let (sent, received) = mpsc::channel();
        // Detached: it ends with the test process, so a missing request cannot hang a join.
        std::thread::spawn(move || -> Result<()> {
            for stream in listener.incoming() {
                let mut stream = stream?;
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line)?;
                sent.send(serde_json::from_str(&line)?)?;
                if let Some(text) = text {
                    let response = Response {
                        version: VERSION,
                        result: Some(ResultPage {
                            page: Page {
                                text: text.into(),
                                cursor: None,
                                data: None,
                            },
                            service: None,
                        }),
                        error: None,
                    };
                    let mut frame = serde_json::to_vec(&response)?;
                    frame.push(b'\n');
                    stream.write_all(&frame)?;
                }
            }
            Err(std::io::Error::from(ErrorKind::BrokenPipe).into())
        });
        let select = crate::brief::Select {
            root: None,
            index_dir: None,
            workspace: None,
            service_config: Some(config),
        };
        let output = client(&select, temp.path());
        // The client has returned, so every request it made is at least queued.
        let mut requests = Vec::new();
        while let Ok(request) = received.recv_timeout(Duration::from_millis(200)) {
            requests.push(request);
        }
        Ok((output, requests))
    }

    fn input(event: &str, session: Option<&str>) -> crate::brief::Input {
        crate::brief::Input {
            hook_event_name: Some(event.into()),
            session_id: session.map(str::to_owned),
            ..Default::default()
        }
    }

    fn methods(requests: &[serde_json::Value]) -> Vec<Option<&str>> {
        requests.iter().map(|r| r["method"].as_str()).collect()
    }

    #[test]
    fn restore_returns_the_resident_text_including_empty() -> Result<()> {
        for text in ["restore", ""] {
            let (restored, requests) = against(Some(text), |select, cwd| {
                restore(
                    select,
                    cwd,
                    &input("SessionStart", Some("s")),
                    Duration::from_secs(1),
                )
            })?;
            assert_eq!(restored, Restore::Text(text.into()));
            assert_eq!(methods(&requests), [Some("checkpoint_restore")]);
        }
        Ok(())
    }

    /// An older resident closes the connection. There is no fallback to the writing call.
    #[test]
    fn restore_skips_an_older_resident_without_fallback() -> Result<()> {
        let (restored, requests) = against(None, |select, cwd| {
            restore(
                select,
                cwd,
                &input("SessionStart", Some("s")),
                Duration::from_secs(1),
            )
        })?;
        assert_eq!(restored, Restore::Skipped);
        assert_eq!(methods(&requests), [Some("checkpoint_restore")]);
        Ok(())
    }

    #[test]
    fn restore_reads_only_for_a_named_session_start() -> Result<()> {
        for (event, session) in [("UserPromptSubmit", Some("s")), ("SessionStart", None)] {
            let (restored, requests) = against(Some("restore"), |select, cwd| {
                restore(select, cwd, &input(event, session), Duration::from_secs(1))
            })?;
            assert_eq!(restored, Restore::Skipped);
            assert!(requests.is_empty());
        }
        let (restored, requests) = against(Some("restore"), |select, cwd| {
            restore(
                select,
                cwd,
                &input("SessionStart", Some("s")),
                Duration::ZERO,
            )
        })?;
        assert_eq!(restored, Restore::Skipped);
        assert!(requests.is_empty());
        Ok(())
    }

    #[test]
    fn persist_sends_the_lifecycle_event() -> Result<()> {
        for (name, event) in [
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "periodic"),
        ] {
            let ((), requests) = against(Some("discarded"), |select, cwd| {
                persist(select, cwd, &input(name, Some("s")));
            })?;
            let request = requests.first().context("missing request")?;
            assert_eq!(methods(&requests), [Some("checkpoint_lifecycle")]);
            assert_eq!(request["arguments"], event);
        }
        Ok(())
    }
}
