//! `agent-memory hook search`: the grep nudge toward `memory_search` and the miss log.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{brief::Project, execute, git, memory_bin};

/// An indexed project with one committed source file, and a directory outside it.
fn indexed() -> Result<(Project, PathBuf)> {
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

/// On a shared host `.agent-memory` belongs to the memory service: the hook user can neither
/// list it nor read the index, so a local look finds nothing. The resident decides instead,
/// as it does for `hook context`; without one the hook stays silent.
#[test]
fn a_private_workspace_is_decided_by_the_resident() -> Result<()> {
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
    };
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
