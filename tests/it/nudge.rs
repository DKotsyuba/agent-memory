//! `agent-memory hook search`: the grep nudge toward `memory_search` and the miss log.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use bridge_protocol::pull::{decode_pull_reply, decode_pull_request};
use serde_json::{Value, json};

use super::{brief::Project, execute, git, memory_bin};

/// An indexed project with one committed source file, and a directory outside it.
pub(super) fn indexed() -> Result<(Project, PathBuf)> {
    let project = Project::new()?;
    fs::create_dir_all(project.root.join("src"))?;
    fs::write(
        project.root.join("src/lib.rs"),
        "pub fn evaluate() {}\npub const LIMIT: u32 = 8;\n",
    )?;
    git(&project.root, &["add", "."])?;
    git(&project.root, &["commit", "-q", "-m", "Add fixture"])?;
    git(
        &project.root,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    execute(project.memory().args(["build", "--bm25"]))?;
    let outside = project.base.join("outside");
    fs::create_dir_all(&outside)?;
    Ok((project, outside))
}

/// A tool event of a session working in `cwd`.
fn event(cwd: &Path, session: &str, name: &str, tool: &str, input: Value) -> String {
    json!({
        "cwd": cwd,
        "session_id": session,
        "hook_event_name": name,
        "tool_name": tool,
        "tool_input": input,
    })
    .to_string()
}

/// Run `hook search` the way a host does and return stdout; asserts a quiet success.
fn search(project: &Project, host: &str, input: &str, state: &Path) -> Result<String> {
    let mut child = memory_bin()
        .current_dir(&project.base)
        .env("XDG_STATE_HOME", state)
        .arg("--service-config")
        .arg(&project.service)
        .args(["hook", "search", "--host", host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin"))?
        .write_all(input.as_bytes())?;
    let started = Instant::now();
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "hook failed: {output:?}");
    ensure!(output.stderr.is_empty(), "hook is quiet: {output:?}");
    ensure!(
        started.elapsed() < Duration::from_secs(2),
        "hook took too long"
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// The miss log lives in the hook's own per-user state directory, never in the workspace's
/// `.agent-memory`, which belongs to the memory service on a real host.
fn misses(state: &Path) -> Result<Vec<Value>> {
    let path = state.join("agent-memory/hooks/misses.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

/// The context line of a tool-event envelope, which carries nothing that could block.
fn hint(output: &str, event: &str) -> Result<String> {
    let value: Value = serde_json::from_str(output.trim_end())?;
    ensure!(
        output.ends_with('\n') && output.matches('\n').count() == 1,
        "one line: {output}"
    );
    ensure!(
        value["hookSpecificOutput"]["hookEventName"] == event
            && value["hookSpecificOutput"]
                .as_object()
                .is_some_and(|fields| fields.len() == 2)
            && value.as_object().is_some_and(|fields| fields.len() == 1),
        "context only, never a decision: {value}"
    );
    Ok(value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

#[test]
fn a_grep_of_indexed_code_is_nudged_once_and_logged_as_a_miss() -> Result<()> {
    let (project, outside) = indexed()?;
    let state = project.base.join("state");
    let (root, session) = (project.root.as_path(), "s-1");
    let call = json!({"command": "rg -n 'fn evaluate' src"});

    // Other events never print.
    for name in ["SessionStart", "UserPromptSubmit", "Stop"] {
        assert_eq!(
            search(
                &project,
                "claude",
                &event(root, session, name, "Bash", call.clone()),
                &state
            )?,
            ""
        );
    }

    // A shell grep of the indexed repository: one line suggesting memory_search, and a miss
    // record in the hook's private state directory.
    let first = search(
        &project,
        "claude",
        &event(root, session, "PreToolUse", "Bash", call.clone()),
        &state,
    )?;
    let line = hint(&first, "PreToolUse")?;
    assert!(
        line.starts_with("Memory · atlas:")
            && line.contains("memory_search")
            && line.contains("memory_show")
            && line.lines().count() == 1
            && line.len() < 400,
        "{line}"
    );
    let log = misses(&state)?;
    ensure!(log.len() == 1, "{log:?}");
    assert_eq!(log[0]["kind"], "nudge");
    assert_eq!(log[0]["workspace"], "atlas");
    assert_eq!(log[0]["indexed"], true);
    assert_eq!(log[0]["tool"], "rg");
    assert_eq!(log[0]["pattern"], "fn evaluate");
    assert_eq!(log[0]["path"], json!([project.root.join("src")]));
    assert_eq!(log[0]["memory"], Value::Null);
    assert!(
        log[0]["t"].as_u64().is_some_and(|t| t > 1_700_000_000_000),
        "a timestamp: {}",
        log[0]
    );
    let log_file = state.join("agent-memory/hooks/misses.jsonl");
    assert_eq!(
        fs::metadata(state.join("agent-memory/hooks"))?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(
        !project.root.join(".agent-memory/misses.jsonl").exists(),
        "nothing is written into the workspace"
    );
    assert_eq!(fs::metadata(&log_file)?.permissions().mode() & 0o777, 0o600);

    // The same session is not nudged again, for either event or tool, and without a memory
    // call before them these greps add no miss.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, session, "PreToolUse", "Bash", call.clone()),
            &state
        )?,
        ""
    );
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, session, "PostToolUse", "Bash", call),
            &state
        )?,
        ""
    );
    let grep_tool = json!({"pattern":"LIMIT","path":"src/lib.rs","output_mode":"content"});
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, session, "PreToolUse", "Grep", grep_tool.clone()),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 1);

    // Paths outside every indexed repository stay quiet and leave no record.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                session,
                "PreToolUse",
                "Bash",
                json!({"command":"grep -rn LIMIT /etc/hosts"})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                session,
                "PreToolUse",
                "Grep",
                json!({"pattern":"LIMIT","path":outside})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 1);

    // Another session gets its own single nudge, on the PostToolUse event too, which
    // carries the hint but records nothing.
    let out = search(
        &project,
        "codex",
        &event(root, "s-2", "PostToolUse", "Grep", grep_tool),
        &state,
    )?;
    assert!(hint(&out, "PostToolUse")?.contains("memory_search"));
    assert_eq!(misses(&state)?.len(), 1);
    assert_eq!(
        search(
            &project,
            "codex",
            &event(
                root,
                "s-2",
                "PreToolUse",
                "Bash",
                json!({"command":"rg LIMIT src"})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 1);
    // A third session, on PreToolUse, is the second record.
    assert!(
        search(
            &project,
            "codex",
            &event(
                root,
                "s-3",
                "PreToolUse",
                "Grep",
                json!({"pattern":"LIMIT","path":"src/lib.rs","output_mode":"content"})
            ),
            &state
        )?
        .contains("memory_search")
    );
    let log = misses(&state)?;
    ensure!(log.len() == 2, "{log:?}");
    assert_eq!(log[1]["tool"], "Grep");
    Ok(())
}

#[test]
fn a_grep_after_a_memory_search_is_logged_as_a_fallback() -> Result<()> {
    let (project, outside) = indexed()?;
    let state = project.base.join("state");
    let (root, session) = (project.root.as_path(), "s-1");
    let memory = json!({"query":"default note limit","k":5});
    let grep = json!({"command":"grep -rn 'limit' ."});

    // The memory call itself prints nothing.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                session,
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                memory
            ),
            &state
        )?,
        ""
    );
    assert!(misses(&state)?.is_empty());
    // The nudge and its record, which names the memory call it follows.
    let out = search(
        &project,
        "claude",
        &event(root, session, "PreToolUse", "Bash", grep),
        &state,
    )?;
    assert!(hint(&out, "PreToolUse")?.contains("memory_search"));
    let log = misses(&state)?;
    ensure!(log.len() == 1, "{log:?}");
    assert_eq!(log[0]["kind"], "nudge");
    assert_eq!(log[0]["memory"]["query"], "default note limit");
    // The grep after it is a fallback of the memory call.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                session,
                "PreToolUse",
                "Bash",
                json!({"command":"rg -n limit src"})
            ),
            &state
        )?,
        ""
    );
    let log = misses(&state)?;
    ensure!(log.len() == 2, "{log:?}");
    assert_eq!(log[1]["kind"], "fallback");
    assert_eq!(log[1]["memory"]["tool"], "memory_search");
    assert_eq!(log[1]["memory"]["query"], "default note limit");
    assert_eq!(log[1]["indexed"], true);
    assert_eq!(log[1]["tool"], "rg");
    assert_eq!(log[1]["path"], json!([root.join("src")]));

    // From a directory without a workspace there is nowhere to record a grep memory cannot
    // see: nothing.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                &outside,
                session,
                "PreToolUse",
                "Bash",
                json!({"command":"rg limit"})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 2);
    // A grep naming a file outside the indexed repositories, run from inside the workspace,
    // is a fallback memory could not have answered: indexed false.
    let file = outside.join("x.log");
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                session,
                "PreToolUse",
                "Bash",
                json!({"command": format!("grep -n limit '{}'", file.display())})
            ),
            &state
        )?,
        ""
    );
    let log = misses(&state)?;
    ensure!(log.len() == 3, "{log:?}");
    assert_eq!(log[2]["kind"], "fallback");
    assert_eq!(log[2]["indexed"], false);
    assert_eq!(log[2]["repo"], Value::Null);
    assert_eq!(log[2]["path"], json!([file]));
    Ok(())
}

/// A host with both tool events registered reports one grep twice. It is recorded once, at
/// `PreToolUse`; `PostToolUse` may still carry the hint for a host that registers only it.
#[test]
fn a_grep_reported_by_both_tool_events_is_logged_once() -> Result<()> {
    let (project, _outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let grep = json!({"command":"rg -n 'LIMIT' src"});
    let memory = json!({"query":"note limits"});

    // Only PostToolUse: the hint still goes out, and the nudge is not logged twice once
    // PreToolUse follows.
    let post = event(root, "s-post", "PostToolUse", "Bash", grep.clone());
    let out = search(&project, "claude", &post, &state)?;
    assert!(hint(&out, "PostToolUse")?.contains("memory_search"));
    assert_eq!(misses(&state)?.len(), 0, "PostToolUse records nothing");
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, "s-post", "PreToolUse", "Bash", grep.clone()),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 0, "this session was already nudged");

    // Both events, in the order a host sends them.
    let pre = event(root, "s-both", "PreToolUse", "Bash", grep.clone());
    let after = event(root, "s-both", "PostToolUse", "Bash", grep.clone());
    assert!(search(&project, "claude", &pre, &state)?.contains("memory_search"));
    assert_eq!(search(&project, "claude", &after, &state)?, "");
    assert_eq!(misses(&state)?.len(), 1, "one nudge, one record");

    // A memory call, then the same grep again: one fallback record, not two.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                "s-both",
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                memory
            ),
            &state
        )?,
        ""
    );
    assert_eq!(search(&project, "claude", &pre, &state)?, "");
    assert_eq!(search(&project, "claude", &after, &state)?, "");
    let log = misses(&state)?;
    ensure!(log.len() == 2, "{log:?}");
    assert_eq!(log[1]["kind"], "fallback");
    assert_eq!(log[1]["memory"]["query"], "note limits");
    Ok(())
}

/// `Unlock` restores a state directory so the temp dir can be removed.
struct Unlock(PathBuf);

impl Drop for Unlock {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

/// A synthetic resident socket that records each method and answers it. An `old` one
/// predates `locate`: it closes such a request without a reply.
struct MockResident {
    stop: Arc<AtomicBool>,
    methods: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl MockResident {
    fn start(socket: &Path, old: bool) -> Result<Self> {
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let methods = Arc::new(Mutex::new(Vec::new()));
        let worker_stop = Arc::clone(&stop);
        let worker_methods = Arc::clone(&methods);
        let thread = std::thread::spawn(move || -> Result<()> {
            while !worker_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut line = String::new();
                        BufReader::new(&stream).read_line(&mut line)?;
                        let request: Value = serde_json::from_str(&line)?;
                        let method = request["method"].as_str().unwrap_or_default();
                        worker_methods
                            .lock()
                            .map_err(|_| anyhow::anyhow!("mock methods"))?
                            .push(method.to_owned());
                        if old && method == "locate" {
                            continue;
                        }
                        writeln!(
                            stream,
                            "{}",
                            json!({"version":1,"result":{"text":"Workspace atlas\n",
                                "cursor":null,"data":{"workspace":"atlas","service":"ready","repo":"lib"}}})
                        )?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        });
        Ok(Self {
            stop,
            methods,
            thread: Some(thread),
        })
    }

    /// The methods received so far; a request is recorded before its reply is written.
    fn methods(&self) -> Result<Vec<String>> {
        Ok(self
            .methods
            .lock()
            .map_err(|_| anyhow::anyhow!("mock methods"))?
            .clone())
    }
}

impl Drop for MockResident {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// On a shared host `.agent-memory` belongs to the memory service: the hook user can neither
/// list it nor read the index, so a local look finds nothing. The resident decides instead,
/// as it does for `hook context`; without one the hook stays silent.
#[test]
fn a_private_workspace_is_decided_by_the_resident() -> Result<()> {
    let (project, outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;

    // The real resident selects a member directory it serves and names the workspace.
    let server = super::brief::Server(
        project
            .memory()
            .args(["serve", "--refresh-seconds", "1", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut stream = std::os::unix::net::UnixStream::connect(&socket)?;
    writeln!(
        stream,
        "{}",
        json!({"version":1,"selection":{"cwd":root.join("src")},"method":"status"})
    )?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let status: Value = serde_json::from_str(&line)?;
    assert_eq!(status["result"]["data"]["workspace"], "atlas", "{status}");
    assert!(
        status["result"]["data"]["workspace"] == "atlas"
            && status["result"]["data"]
                .get("repo")
                .is_none_or(|repo| { repo.as_str().is_some_and(|repo| !repo.is_empty()) }),
        "the status names the workspace, and a member when there is one: {status}"
    );
    drop(server);

    // The index is private: the caller cannot even look inside the state directory.
    let private = project.root.join(".agent-memory");
    let _unlock = Unlock(private.clone());
    fs::set_permissions(&private, fs::Permissions::from_mode(0o000))?;
    assert!(
        project
            .root
            .join(".agent-memory/config.toml")
            .metadata()
            .is_err(),
        "the fixture hides the workspace from the hook"
    );

    // A resident that answers for the member directory only, on a socket of its own.
    let socket = socket_dir.join("f");
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let listener = UnixListener::bind(&socket)?;
    let inside = root.join("src");
    let inside_of_reply = inside.clone();
    let seen = std::thread::spawn(move || -> Result<Vec<Value>> {
        let mut seen = Vec::new();
        for _ in 0..4 {
            let (mut stream, _) = listener.accept()?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            let request: Value = serde_json::from_str(&line)?;
            seen.push(request.clone());
            let reply = if request["selection"]["cwd"].as_str() == inside_of_reply.to_str() {
                json!({"version":1,"result":{"text":"Workspace atlas\n","cursor":null,
                    "data":{"workspace":"atlas","service":"ready","repo":"lib"}}})
            } else {
                json!({"version":1,"error":"invalid_workspace"})
            };
            writeln!(stream, "{reply}")?;
        }
        Ok(seen)
    });
    let grep = json!({"command":"rg -n 'LIMIT' src"});
    let out = search(
        &project,
        "claude",
        &event(root, "s-1", "PreToolUse", "Bash", grep.clone()),
        &state,
    )?;
    assert!(
        hint(&out, "PreToolUse")?.contains("targets lib, which"),
        "{out}"
    );
    let log = misses(&state)?;
    ensure!(log.len() == 1, "{log:?}");
    assert_eq!(log[0]["workspace"], "atlas");
    assert_eq!(log[0]["repo"], "lib");
    assert_eq!(log[0]["indexed"], true);
    // The session was nudged: later events print nothing.
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, "s-1", "PreToolUse", "Bash", grep.clone()),
            &state
        )?,
        ""
    );
    assert_eq!(
        search(
            &project,
            "claude",
            &event(root, "s-1", "PostToolUse", "Bash", grep),
            &state
        )?,
        ""
    );
    // A path the resident does not serve stays silent.
    let file = outside.join("x.log");
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                "s-1",
                "PreToolUse",
                "Bash",
                json!({"command": format!("grep -n LIMIT '{}'", file.display())})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 1);
    let seen = seen
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
    for request in &seen {
        ensure!(request["method"] == "status", "{request}");
    }
    assert_eq!(seen[0]["selection"]["cwd"], json!(inside));
    assert_eq!(seen[3]["selection"]["cwd"], json!(outside));

    // No resident: silence, though the index exists.
    let gone = project.base.join("gone");
    fs::create_dir(&gone)?;
    fs::set_permissions(&gone, fs::Permissions::from_mode(0o700))?;
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            gone.join("s").to_str().unwrap_or_default()
        ),
    )?;
    assert_eq!(
        search(
            &project,
            "claude",
            &event(
                root,
                "s-2",
                "PreToolUse",
                "Bash",
                json!({"command":"rg -n LIMIT src"})
            ),
            &state
        )?,
        ""
    );
    assert_eq!(misses(&state)?.len(), 1);
    Ok(())
}

/// Without a session id nothing is tracked, so nothing is nudged; garbage and foreign input
/// never fail the hook.
#[test]
fn without_a_session_or_an_index_the_hook_stays_silent() -> Result<()> {
    let (project, _outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let anonymous = json!({"cwd":root,"hook_event_name":"PreToolUse","tool_name":"Bash",
        "tool_input":{"command":"rg -n pattern ."}});
    assert_eq!(
        search(&project, "claude", &anonymous.to_string(), &state)?,
        ""
    );
    assert!(misses(&state)?.is_empty());
    for garbage in ["", "not json", "[]", "null", "{\"tool_input\": 3}"] {
        assert_eq!(search(&project, "codex", garbage, &state)?, "");
    }

    // A workspace whose index was never built has nothing memory can see.
    let fresh = Project::new()?;
    assert_eq!(
        search(
            &fresh,
            "claude",
            &event(
                fresh.root.as_path(),
                "s",
                "PreToolUse",
                "Grep",
                json!({"pattern":"x"})
            ),
            &state
        )?,
        ""
    );
    assert!(!state.join("agent-memory/hooks/misses.jsonl").exists());

    // Neither has a directory without a workspace.
    let bare = project.base.join("bare");
    fs::create_dir_all(&bare)?;
    assert_eq!(
        search(
            &project,
            "claude",
            &event(&bare, "s", "PreToolUse", "Grep", json!({"pattern":"x"})),
            &state
        )?,
        ""
    );
    Ok(())
}

/// One synthetic `bridge.pull.v1` request for a root native session.
fn bridge_request(
    host: &str,
    event: &str,
    mode: &str,
    root: &Path,
    session: &str,
) -> Result<Value> {
    let harness = match host {
        "claude" => "claude-code",
        "codex" => "codex",
        other => anyhow::bail!("unsupported synthetic host {other}"),
    };
    Ok(json!({
        "protocol": "bridge.pull.v1",
        "request_id": "ev-1:agent-memory",
        "mode": mode,
        "deadline_ms": 2500,
        "max_bytes": 16384,
        "event": {"name": event},
        "actor": {
            "address": format!("local/{harness}/store-a/{session}"),
            "harness": harness,
            "role": "root",
            "context_gen": 1,
        },
        "native": {"session_id": session, "hook_event_name": event, "cwd": root},
    }))
}

/// Run `hook bridge-pull` as a synthetic paired CLI exchange and validate both frames.
fn bridge(project: &Project, host: &str, request: &Value, state: &Path) -> Result<Value> {
    bridge_from(project, &project.base, host, request, state)
}

/// [`bridge`] with an explicit producer working directory.
fn bridge_from(
    project: &Project,
    cwd: &Path,
    host: &str,
    request: &Value,
    state: &Path,
) -> Result<Value> {
    let line = request.to_string();
    let decoded = decode_pull_request(line.as_bytes())?;
    let mut command = memory_bin();
    command
        .current_dir(cwd)
        .env("XDG_STATE_HOME", state)
        .arg("--service-config")
        .arg(&project.service)
        .args(["hook", "bridge-pull", "--host", host]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("stdin"))?;
        stdin.write_all(line.as_bytes())?;
        stdin.write_all(b"\n")?;
    }
    let started = Instant::now();
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "bridge-pull failed: {output:?}");
    ensure!(output.stderr.is_empty(), "bridge-pull is quiet: {output:?}");
    ensure!(
        started.elapsed() < Duration::from_secs(2),
        "bridge-pull took too long"
    );
    let stdout = String::from_utf8(output.stdout)?;
    ensure!(
        stdout.ends_with('\n') && stdout.matches('\n').count() == 1,
        "one reply line: {stdout}"
    );
    let raw = stdout.trim_end_matches('\n');
    decode_pull_reply(raw.as_bytes(), &decoded)?;
    Ok(serde_json::from_str(raw)?)
}

/// A pull producer answers a root session's indexed grep with one `memory.nudge` item and
/// a dedicated opaque cookie; reset, compact and repeat suppress, other sessions nudge.
#[test]
fn bridge_pull_nudges_pre_tool_use_once_per_workspace_and_session() -> Result<()> {
    let (project, outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let mut pre = bridge_request("claude", "PreToolUse", "deliver", root, "s-1")?;
    pre["native"]["tool_name"] = json!("Bash");
    pre["native"]["tool_input"] = json!({"command": "rg -n 'fn evaluate' src"});

    // Default read-only delivery returns the existing hint as a protocol item, not a native
    // envelope, with a bounded opaque nudge cookie and no log or state file.
    let first = bridge(&project, "claude", &pre, &state)?;
    ensure!(first["status"] == "ok", "{first}");
    let items = first["items"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing items: {first}"))?;
    ensure!(
        items.len() == 1 && items[0]["kind"] == "memory.nudge",
        "{first}"
    );
    let text = items[0]["text"].as_str().unwrap_or_default();
    ensure!(
        text.starts_with("Memory \u{b7} atlas:")
            && text.contains("memory_search")
            && text.contains("memory_show")
            && !text.contains("fn evaluate")
            && !text.contains("src"),
        "{text}"
    );
    ensure!(
        first.get("hookSpecificOutput").is_none(),
        "no native envelope: {first}"
    );
    // The hook renders the same line for the same grep, usable with or without MCP tools.
    let direct = search(
        &project,
        "claude",
        &event(
            root,
            "s-direct",
            "PreToolUse",
            "Bash",
            json!({"command": "rg -n 'fn evaluate' src"}),
        ),
        &project.base.join("direct-state"),
    )?;
    assert_eq!(hint(&direct, "PreToolUse")?, text);
    assert!(
        text.contains("`agent-memory search \"<words>\"`")
            && text.contains("`agent-memory show <ref>`"),
        "{text}"
    );
    let diag = first["diag"].to_string();
    ensure!(
        !diag.contains("rg")
            && !diag.contains("fn evaluate")
            && !diag.contains("src")
            && !diag.contains("atlas"),
        "no raw command, pattern, path or workspace in diagnostics: {diag}"
    );
    let cookie = first["cookie"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing nudge cookie: {first}"))?;
    ensure!(
        cookie.starts_with("p1:")
            && cookie.len() <= 2048
            && !cookie.contains("atlas")
            && !cookie.contains("evaluate")
            && !cookie.contains("src"),
        "{cookie}"
    );
    let log = state.join("agent-memory/hooks/misses.jsonl");
    ensure!(!log.exists(), "read-only delivery writes no miss log");
    ensure!(
        !state.join("agent-memory/hooks/n-s-1").exists(),
        "bridge pull writes no legacy state file"
    );

    // Same session: suppressed even when same_context is false after a compaction.
    for same_context in [true, false] {
        let mut repeat = pre.clone();
        repeat["last_delivered"] = json!({"cookie": cookie, "same_context": same_context});
        let reply = bridge(&project, "claude", &repeat, &state)?;
        ensure!(
            reply["status"] == "empty" && reply["diag"]["code"] == "unchanged",
            "{reply}"
        );
        ensure!(
            reply.get("items").is_none() && reply.get("cookie").is_none(),
            "{reply}"
        );
    }

    // A SessionStart compaction keeps the dedicated nudge state in the cookie.
    let mut start = bridge_request("claude", "SessionStart", "deliver", root, "s-1")?;
    start["event"]["source"] = json!("compact");
    start["native"]["source"] = json!("compact");
    start["last_delivered"] = json!({"cookie": cookie, "same_context": false});
    let reset = bridge(&project, "claude", &start, &state)?;
    // No resident answers the checkpoint restore and there is nothing else to show: the
    // answer is not empty, and Bridge keeps the stored cookie.
    ensure!(
        reset["status"] == "unavailable"
            && reset["diag"]["code"] == "checkpoints_skipped"
            && reset.get("cookie").is_none(),
        "{reset}"
    );
    let mut after_reset = pre.clone();
    after_reset["last_delivered"] = json!({"cookie": cookie, "same_context": false});
    let reply = bridge(&project, "claude", &after_reset, &state)?;
    ensure!(
        reply["status"] == "empty" && reply["diag"]["code"] == "unchanged",
        "{reply}"
    );

    // Another session gets its own nudge even when the old cookie is carried along.
    let mut other = pre.clone();
    other["actor"]["address"] = json!("local/claude-code/store-a/s-2");
    other["native"]["session_id"] = json!("s-2");
    other["last_delivered"] = json!({"cookie": cookie, "same_context": false});
    let reply = bridge(&project, "claude", &other, &state)?;
    ensure!(
        reply["status"] == "ok" && reply["items"][0]["kind"] == "memory.nudge",
        "{reply}"
    );
    ensure!(reply["cookie"].as_str() != Some(cookie), "{reply}");

    // A supported Grep tool is detected as well.
    let mut grep = pre.clone();
    grep["native"]["tool_name"] = json!("Grep");
    grep["native"]["tool_input"] =
        json!({"pattern": "LIMIT", "path": "src/lib.rs", "output_mode": "content"});
    let reply = bridge(&project, "claude", &grep, &state)?;
    ensure!(
        reply["status"] == "ok" && reply["items"][0]["kind"] == "memory.nudge",
        "{reply}"
    );

    // Paths outside local indexed repositories need the resident probe, which fails without
    // a resident, and unsupported tools stay quiet with no cookie.
    let mut outside_grep = pre.clone();
    outside_grep["native"]["tool_input"] = json!({
        "command": format!("grep -n LIMIT '{}'", outside.join("x.log").display())
    });
    outside_grep["mode"] = json!("shadow");
    let reply = bridge(&project, "claude", &outside_grep, &state)?;
    ensure!(
        reply["status"] == "unavailable" && reply["diag"]["code"] == "probe_failed",
        "{reply}"
    );
    ensure!(reply.get("cookie").is_none(), "{reply}");
    let mut read = pre.clone();
    read["native"]["tool_name"] = json!("Read");
    read["native"]["tool_input"] = json!({"file_path": "src/lib.rs"});
    let reply = bridge(&project, "claude", &read, &state)?;
    ensure!(
        reply["status"] == "empty" && reply["diag"]["code"] == "not_grep",
        "{reply}"
    );
    ensure!(reply.get("cookie").is_none(), "{reply}");

    // An unsupported harness name is refused before any source is consulted.
    let mut opencode = pre.clone();
    opencode["actor"]["address"] = json!("local/opencode/store-a/s-1");
    opencode["actor"]["harness"] = json!("opencode");
    opencode["last_delivered"] = json!({"cookie": cookie, "same_context": true});
    let reply = bridge(&project, "claude", &opencode, &state)?;
    ensure!(
        reply["status"] == "unavailable" && reply["diag"]["code"] == "unsupported_harness",
        "{reply}"
    );
    ensure!(reply.get("cookie").is_none(), "{reply}");
    ensure!(!log.exists(), "no path wrote the miss log");
    Ok(())
}

/// Pull records nothing: no nudge in either mode writes the miss log, and budget, projection
/// and child cases behave as before.
#[test]
fn bridge_pull_never_records_a_nudge_miss() -> Result<()> {
    let (project, _outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let grep_input = json!({"pattern": "LIMIT", "path": "src/lib.rs", "output_mode": "content"});
    let tool_request = |mode: &str, session: &str| -> Result<Value> {
        let mut value = bridge_request("claude", "PreToolUse", mode, root, session)?;
        value["native"]["tool_name"] = json!("Grep");
        value["native"]["tool_input"] = grep_input.clone();
        Ok(value)
    };

    for (mode, session) in [("shadow", "s-shadow"), ("deliver", "s-live")] {
        let reply = bridge(&project, "claude", &tool_request(mode, session)?, &state)?;
        ensure!(
            reply["status"] == "ok" && reply["items"][0]["kind"] == "memory.nudge",
            "{reply}"
        );
        ensure!(reply["cookie"].is_string(), "{reply}");
    }
    ensure!(!state.exists(), "pull wrote hook state");

    // Budget failure fails closed without items, cookie or miss.
    let mut tight = tool_request("deliver", "s-tight")?;
    tight["max_bytes"] = json!(4);
    let reply = bridge(&project, "claude", &tight, &state)?;
    ensure!(
        reply["status"] == "empty"
            && reply["diag"]["code"] == "over_budget"
            && reply.get("cookie").is_none(),
        "{reply}"
    );

    // An input Bridge did not project (a command over its size limit) is nothing to judge,
    // not a failure, in either mode.
    let mut missing = tool_request("deliver", "s-missing")?;
    missing["native"]
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("native object"))?
        .remove("tool_input");
    for mode in ["shadow", "deliver"] {
        missing["mode"] = json!(mode);
        let reply = bridge(&project, "claude", &missing, &state)?;
        ensure!(
            reply["status"] == "empty"
                && reply["diag"]["code"] == "input_not_projected"
                && reply.get("cookie").is_none(),
            "{reply}"
        );
    }

    // A child gets its own nudge.
    let mut child = tool_request("deliver", "s-child")?;
    child["native"]["agent_id"] = json!("child-1");
    let reply = bridge(&project, "claude", &child, &state)?;
    ensure!(
        reply["status"] == "ok" && reply["items"][0]["kind"] == "memory.nudge",
        "{reply}"
    );
    ensure!(!state.exists(), "pull wrote hook state");
    Ok(())
}

/// Every readable path below `dir` with its size and modification time.
fn snapshot(dir: &Path) -> Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            let data = entry.metadata()?;
            if data.is_dir() {
                pending.push(entry.path());
            }
            found.push((entry.path(), data.len(), data.modified()?));
        }
    }
    found.sort();
    Ok(found)
}

/// Two hundred mixed `Bash` and `Grep` calls of a root session and one child over two
/// workspaces, with the cookie kept as Bridge keeps it. Delivered, each actor gets the hint
/// once per workspace, also after its context changed, and nothing is `unavailable`. Shadow
/// gets no stored cookie from Bridge, so it offers the hint at every indexed grep, and it
/// writes nothing.
#[test]
fn bridge_pull_delivers_one_nudge_per_workspace_over_many_calls() -> Result<()> {
    let (project, outside) = indexed()?;
    let other = project.sibling("borealis")?;
    execute(other.memory().args(["build", "--bm25"]))?;
    let state = project.base.join("state");
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let _server = super::brief::Server(
        project
            .memory()
            .args(["serve", "--refresh-seconds", "3600", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The first workspace is the service's alone, so the resident decides; the second is
    // readable and decided from its files.
    let private = project.root.join(".agent-memory");
    let _unlock = Unlock(private.clone());
    fs::set_permissions(&private, fs::Permissions::from_mode(0o000))?;

    let (atlas, borealis) = (project.root.as_path(), other.root.as_path());
    let elsewhere = format!("grep -n LIMIT '{}'", outside.join("x.log").display());
    // Each call with the workspace it searches, if any. `None` as input is one Bridge did
    // not project.
    let calls: [(&Path, &str, Option<Value>, Option<&str>); 8] = [
        (atlas, "Bash", Some(json!({"command": "cargo test"})), None),
        (
            atlas,
            "Bash",
            Some(json!({"command": "rg -n 'LIMIT' src"})),
            Some("atlas"),
        ),
        (atlas, "Bash", None, None),
        (
            atlas,
            "Grep",
            Some(json!({"pattern": "evaluate", "path": "src"})),
            Some("atlas"),
        ),
        (atlas, "Bash", Some(json!({"command": elsewhere})), None),
        (
            borealis,
            "Grep",
            Some(json!({"pattern": "anything"})),
            Some("borealis"),
        ),
        (
            borealis,
            "Bash",
            Some(json!({"command": "grep -rn anything ."})),
            Some("borealis"),
        ),
        (
            borealis,
            "Bash",
            Some(json!({"command": "ls | grep -c x"})),
            None,
        ),
    ];
    let before = snapshot(&project.base)?;
    for mode in ["shadow", "deliver"] {
        // Cookie and offered hints of the root actor and of one child.
        let mut cookies: [Option<Value>; 2] = [None, None];
        let mut hints: [Vec<&str>; 2] = [Vec::new(), Vec::new()];
        let mut searches = [0, 0];
        for index in 0..200 {
            let (cwd, tool, input, searched) = &calls[index % calls.len()];
            let actor = usize::from(index % 5 == 4);
            let mut request = bridge_request("claude", "PreToolUse", mode, cwd, "s-many")?;
            request["native"]["tool_name"] = json!(tool);
            if let Some(input) = input {
                request["native"]["tool_input"] = input.clone();
            }
            if actor == 1 {
                request["actor"]["role"] = json!("child");
                request["native"]["agent_id"] = json!("child-1");
            }
            // Bridge sends no stored cookie in shadow. The context changes halfway.
            if mode == "deliver"
                && let Some(cookie) = &cookies[actor]
            {
                request["last_delivered"] = json!({"cookie": cookie, "same_context": index != 100});
            }
            let reply = bridge(&project, "claude", &request, &state)?;
            ensure!(reply["status"] != "unavailable", "call {index}: {reply}");
            searches[actor] += usize::from(searched.is_some());
            if reply["status"] == "ok" {
                let workspace = searched.ok_or_else(|| anyhow::anyhow!("{index}: {reply}"))?;
                hints[actor].push(workspace);
            }
            if let Some(cookie) = reply.get("cookie") {
                cookies[actor] = Some(cookie.clone());
            }
        }
        for (actor, offered) in hints.iter_mut().enumerate() {
            if mode == "shadow" {
                assert_eq!(offered.len(), searches[actor], "{actor}");
            } else {
                offered.sort_unstable();
                assert_eq!(*offered, ["atlas", "borealis"], "{actor}");
            }
        }
        // Neither mode records anything: no hook state, miss log or other new file.
        ensure!(!state.exists(), "{mode}: pull wrote hook state");
        assert_eq!(snapshot(&project.base)?, before, "{mode}");
    }
    Ok(())
}

/// Against a resident-owned index, shadow and deliver answer the same nudge through
/// `locate`, which waits for no workspace reader. A failed probe, including a resident without
/// `locate`, is `unavailable`, and neither mode falls back to `status`.
#[test]
fn bridge_pull_shadow_decides_a_private_nudge_like_deliver() -> Result<()> {
    let (project, _outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let serve_at = |socket: &Path| {
        fs::write(
            &project.service,
            format!(
                "[service]\nsocket = {:?}\n",
                socket.to_str().unwrap_or_default()
            ),
        )
    };
    let socket = socket_dir.join("s");
    serve_at(&socket)?;
    let server = super::brief::Server(
        project
            .memory()
            .args(["serve", "--refresh-seconds", "3600", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let private = project.root.join(".agent-memory");
    let _unlock = Unlock(private.clone());
    fs::set_permissions(&private, fs::Permissions::from_mode(0o000))?;
    ensure!(
        private.join("config.toml").metadata().is_err(),
        "fixture hides the workspace"
    );

    let mut pre = bridge_request("claude", "PreToolUse", "deliver", root, "s-1")?;
    pre["native"]["tool_name"] = json!("Bash");
    pre["native"]["tool_input"] = json!({"command": "rg -n 'LIMIT' src"});
    let mut shadow = pre.clone();
    shadow["mode"] = json!("shadow");

    // The real resident.
    let delivered = bridge(&project, "claude", &pre, &state)?;
    let shadowed = bridge(&project, "claude", &shadow, &state)?;
    ensure!(
        delivered["status"] == "ok" && delivered["items"][0]["kind"] == "memory.nudge",
        "{delivered}"
    );
    for field in ["/status", "/items", "/diag/code", "/cookie"] {
        assert_eq!(
            shadowed.pointer(field),
            delivered.pointer(field),
            "{field}: {shadowed}"
        );
    }
    drop(server);

    // A resident without `locate`, and no resident at all.
    let old_socket = socket_dir.join("o");
    serve_at(&old_socket)?;
    let old = MockResident::start(&old_socket, true)?;
    let failed = |reply: Value| -> Result<()> {
        ensure!(
            reply["status"] == "unavailable"
                && reply["diag"]["code"] == "probe_failed"
                && reply.get("items").is_none()
                && reply.get("cookie").is_none(),
            "{reply}"
        );
        Ok(())
    };
    failed(bridge(&project, "claude", &shadow, &state)?)?;
    failed(bridge(&project, "claude", &pre, &state)?)?;
    serve_at(&socket_dir.join("gone"))?;
    failed(bridge(&project, "claude", &shadow, &state)?)?;
    failed(bridge(&project, "claude", &pre, &state)?)?;
    ensure!(!state.exists(), "pull wrote hook state");

    // The ordinary hook keeps asking `status`, which the older resident answers.
    serve_at(&old_socket)?;
    let out = search(
        &project,
        "claude",
        &event(
            root,
            "s-hook",
            "PreToolUse",
            "Bash",
            json!({"command":"rg -n 'LIMIT' src"}),
        ),
        &state,
    )?;
    ensure!(
        hint(&out, "PreToolUse")?.contains("targets lib, which"),
        "{out}"
    );
    assert_eq!(old.methods()?, ["locate", "locate", "status"]);
    Ok(())
}

/// Wrong-typed optional native fields refuse before any source call, never falling back
/// to the producer's working directory.
#[test]
fn bridge_pull_refuses_wrong_typed_input_without_cwd_fallback() -> Result<()> {
    let (project, outside) = indexed()?;
    let state = project.base.join("state");
    let root = project.root.as_path();
    for event in ["SessionStart", "UserPromptSubmit"] {
        let mut bad = bridge_request("claude", event, "deliver", &outside, "s-bad")?;
        bad["native"]["tool_name"] = json!(7);
        let reply = bridge_from(&project, root, "claude", &bad, &state)?;
        ensure!(
            reply["status"] == "unavailable"
                && reply["diag"]["code"] == "invalid_input"
                && reply.get("items").is_none()
                && reply.get("cookie").is_none(),
            "{event}: {reply}"
        );
    }

    // Existing preflight refusals keep precedence over typed-input validation.
    let mut pre = bridge_request("claude", "PreToolUse", "deliver", root, "s-pre")?;
    pre["native"]["tool_name"] = json!(7);
    pre["native"]["tool_input"] = json!({"command": "rg -n 'LIMIT' src"});
    let reply = bridge_from(&project, root, "claude", &pre, &state)?;
    ensure!(
        reply["status"] == "unavailable"
            && reply["diag"]["code"] == "missing_projection"
            && reply.get("cookie").is_none(),
        "{reply}"
    );
    Ok(())
}
