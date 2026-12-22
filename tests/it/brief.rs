//! The project memory brief: CLI, resident routing, MCP tool and host hooks.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use agent_memory_core::{
    notes::{
        self, Author, Limits,
        write::{self, Context, Draft},
    },
    redact::Redactor,
};
use anyhow::{Result, ensure};
use bridge_protocol::pull::{
    PullCookieUpdate, PullReplyV1, PullStatus, decode_pull_reply, decode_pull_request,
};
use serde_json::{Value, json};

use super::{execute, git, memory_bin};

/// A hermetic project with an initialized workspace and notes written straight into its store.
pub(super) struct Project {
    _temp: Option<tempfile::TempDir>,
    pub(super) base: PathBuf,
    pub(super) root: PathBuf,
    pub(super) service: PathBuf,
}

impl Project {
    pub(super) fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let service = base.join("service.toml");
        fs::write(&service, "")?;
        Self::create(Some(temp), base, "atlas", service)
    }

    /// Another project next to this one, under the same parent directory.
    pub(super) fn sibling(&self, name: &str) -> Result<Self> {
        Self::create(None, self.base.clone(), name, self.service.clone())
    }

    fn create(
        temp: Option<tempfile::TempDir>,
        base: PathBuf,
        name: &str,
        service: PathBuf,
    ) -> Result<Self> {
        let root = base.join(name);
        fs::create_dir(&root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        let project = Self {
            _temp: temp,
            base,
            root,
            service,
        };
        execute(project.memory().arg("init"))?;
        Ok(project)
    }

    pub(super) fn memory(&self) -> Command {
        let mut command = memory_bin();
        command
            .current_dir(&self.root)
            .arg("--service-config")
            .arg(&self.service);
        command
    }

    pub(super) fn store(&self) -> PathBuf {
        self.root.join(".agent-memory/notes.sqlite")
    }

    /// Add notes as `(category, title, fields)`; returns their ids.
    pub(super) fn add(&self, notes: &[(&str, &str, Value)]) -> Result<Vec<i64>> {
        let mut conn = notes::open_writable(&self.store())?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let author = Author {
            kind: "owner".into(),
            exempt: true,
            ..Author::default()
        };
        let mut ids = Vec::new();
        for (category, title, fields) in notes {
            let tx = write::begin(&mut conn)?;
            let ctx = Context {
                redactor: &redactor,
                index: None,
                limits: &limits,
                now: notes::now_ms(),
                workspace: "atlas",
                batch: None,
            };
            let draft = Draft {
                category: (*category).into(),
                title: (*title).into(),
                body: format!("Why: {title}."),
                fields: fields.as_object().cloned().unwrap_or_default(),
                ..Draft::default()
            };
            ids.push(write::add(&tx, &ctx, &author, &draft)?.id);
            tx.commit()?;
        }
        Ok(ids)
    }

    pub(super) fn sql(&self, sql: &str) -> Result<()> {
        notes::open_writable(&self.store())?.execute_batch(sql)?;
        Ok(())
    }

    /// The notes of the sample brief.
    pub(super) fn populate(&self) -> Result<()> {
        let ids = self.add(&[
            (
                "convention",
                "Run cargo xtask check before every commit",
                json!({"strength":"must"}),
            ),
            (
                "convention",
                "Prefer small modules over long files",
                json!({"strength":"should"}),
            ),
            (
                "gotcha",
                "The notes store is WAL: never copy notes.sqlite alone",
                json!({"severity":"high","workaround":"copy the -wal and -shm files too, or stop the resident first"}),
            ),
            (
                "task",
                "Wire the brief into the Crew session hook",
                json!({"status":"in_progress","assignee":"ag-crew"}),
            ),
            (
                "task",
                "Fix the stalled outbox on restart",
                json!({"status":"open","priority":"p0"}),
            ),
            (
                "task",
                "Document the hook",
                json!({"status":"blocked","priority":"p2"}),
            ),
            ("todo", "Trim the changelog", json!({})),
            (
                "decision",
                "Brief text is capped by bytes, not tokens",
                json!({"status":"accepted"}),
            ),
            ("fact", "The resident answers brief without embeddings", json!({})),
            ("fact", "Unconfirmed claim about quotas", json!({})),
            ("howto", "Restart the resident", json!({})),
        ])?;
        self.sql(&format!(
            "UPDATE notes SET confirmed_at=1 WHERE id={};
             UPDATE notes SET state='unverified' WHERE id={}",
            ids[8], ids[9]
        ))
    }
}

pub(super) fn run(command: &mut Command) -> Result<String> {
    Ok(String::from_utf8(execute(command)?.stdout)?)
}

/// The brief of a populated project is plain, bounded, ordered and the same on every run.
#[test]
fn brief_prints_the_sample_json_counts_and_budget() -> Result<()> {
    let project = Project::new()?;
    project.populate()?;
    let text = run(project.memory().arg("brief"))?;
    let rows: Vec<&str> = text.lines().collect();
    assert!(
        rows[0].starts_with("Project memory brief — atlas (all repos) · 11 notes · digest "),
        "{text}"
    );
    assert_eq!(
        &rows[1..rows.len() - 1],
        [
            "Conventions:",
            "- Run cargo xtask check before every commit [note-1]",
            "- Prefer small modules over long files [note-2]",
            "Gotchas:",
            "- The notes store is WAL: never copy notes.sqlite alone [note-3] → copy the -wal and -shm files too, or stop the resident first",
            "Tasks in progress:",
            "- note-4 Wire the brief into the Crew session hook (in_progress, ag-crew)",
            "Urgent open tasks:",
            "- note-5 Fix the stalled outbox on restart (open)",
            "Recent decisions:",
            "- Brief text is capped by bytes, not tokens [note-8]",
            "Facts:",
            "- The resident answers brief without embeddings [note-9]"
        ],
        "{text}"
    );
    assert_eq!(
        rows[rows.len() - 1],
        "For your task: memory_brief(query=\"…\", files=[…]) or `agent-memory brief \"…\" --file <path>`."
    );
    assert!(text.len() <= 1800 && !text.contains('\u{1b}'));
    assert_eq!(text, run(project.memory().arg("brief"))?, "deterministic");

    // --json carries the digest and the included notes per section.
    let json: Value = serde_json::from_str(&run(project.memory().args(["--json", "brief"]))?)?;
    assert_eq!(json["workspace"], "atlas");
    assert_eq!(json["repo"], Value::Null);
    assert_eq!(json["text"], text.as_str());
    assert_eq!(json["bytes"], text.len());
    assert_eq!(json["digest"].as_str().map(str::len), Some(16));
    assert_eq!(json["sections"]["Conventions"][0]["id"], "note-1");
    assert_eq!(
        json["sections"]["Tasks in progress"][0]["assignee"],
        "ag-crew"
    );
    assert!(text.contains(&format!(
        "digest {}",
        json["digest"].as_str().unwrap_or_default()
    )));

    // A small budget drops entries from the bottom; a count takes no place from an entry.
    let small = run(project.memory().args(["brief", "--budget", "420"]))?;
    assert!(small.len() <= 420, "{} bytes:\n{small}", small.len());
    assert!(
        small.contains("Conventions:") && !small.contains("Review:"),
        "{small}"
    );
    assert!(
        !small.contains(" more)") && !small.contains("Facts:"),
        "{small}"
    );
    assert!(!small.contains(json["digest"].as_str().unwrap_or_default()));
    let rejected = project
        .memory()
        .args(["brief", "--budget", "10"])
        .output()?;
    assert!(!rejected.status.success());

    // --counts is one line of task totals whose digest names the workspace.
    let counts = run(project.memory().args(["brief", "--counts"]))?;
    let digest = counts.rsplit(' ').next().unwrap_or_default().trim();
    assert_eq!(
        counts,
        format!(
            "Memory · atlas: tasks 1 open / 1 in progress / 1 blocked · todo 1 open · digest {digest}\n"
        )
    );
    let counts_json: Value = serde_json::from_str(&run(project
        .memory()
        .args(["--json", "brief", "--counts"]))?)?;
    assert_eq!(counts_json["digest"], digest);
    assert_eq!(counts_json["open"], 1);
    project.add(&[("convention", "Another rule", json!({}))])?;
    assert_eq!(run(project.memory().args(["brief", "--counts"]))?, counts);
    assert_ne!(run(project.memory().arg("brief"))?, text);
    Ok(())
}

/// The cwd's member repository scopes gotchas and facts; `--cwd` picks the directory.
#[test]
fn brief_scopes_to_the_repo_of_the_directory() -> Result<()> {
    let project = Project::new()?;
    let service = project.root.join("service");
    fs::create_dir(&service)?;
    git(&service, &["init", "-q", "-b", "main"])?;
    let config = project.root.join(".agent-memory/config.toml");
    let text = fs::read_to_string(&config)?;
    ensure!(text.contains("repos = []"), "{text}");
    fs::write(
        &config,
        text.replace(
            "repos = []",
            "repos = [{ name = \"service\", path = \"service\", base = \"HEAD\" }]",
        ),
    )?;
    project.add(&[
        ("gotcha", "Service trap", json!({"severity":"high"})),
        ("gotcha", "Elsewhere trap", json!({"severity":"high"})),
        ("fact", "Service fact", json!({})),
    ])?;
    project.sql(
        "UPDATE notes SET repo='service' WHERE title IN ('Service trap','Service fact');
         UPDATE notes SET repo='other' WHERE title='Elsewhere trap'",
    )?;
    let inside = run(project.memory().args(["brief", "--cwd"]).arg(&service))?;
    assert!(inside.contains("(service)"), "{inside}");
    assert!(
        inside.contains("Service trap") && inside.contains("Service fact"),
        "{inside}"
    );
    assert!(!inside.contains("Elsewhere trap"), "{inside}");
    let root = run(project.memory().arg("brief"))?;
    assert!(
        root.contains("(all repos)") && root.contains("Elsewhere trap"),
        "{root}"
    );
    assert!(
        !root.contains("Service fact"),
        "unconfirmed, no repo: {root}"
    );
    Ok(())
}

/// No workspace, no notes, or disabled notes: no output and exit 0, so hooks can run blind.
#[test]
fn brief_is_silent_without_a_workspace_notes_or_when_disabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let bare = temp.path().canonicalize()?.join("bare");
    fs::create_dir(&bare)?;
    let nothing = memory_bin().current_dir(&bare).arg("brief").output()?;
    assert!(nothing.status.success() && nothing.stdout.is_empty() && nothing.stderr.is_empty());

    let project = Project::new()?;
    for args in [&["brief"][..], &["brief", "--counts"], &["--json", "brief"]] {
        let none = project.memory().args(args).output()?;
        assert!(
            none.status.success() && none.stdout.is_empty(),
            "{args:?} before any note"
        );
    }
    project.populate()?;
    assert!(!run(project.memory().arg("brief"))?.is_empty());
    fs::write(&project.service, "[notes]\nenabled = false\n")?;
    for args in [&["brief"][..], &["brief", "--counts"]] {
        let off = project.memory().args(args).output()?;
        assert!(
            off.status.success() && off.stdout.is_empty() && off.stderr.is_empty(),
            "{args:?}: {off:?}"
        );
    }
    Ok(())
}

/// A caller who cannot read the project's state asks the resident: the request carries the
/// method, budget and directory, and the page is printed as is. A directory the resident does
/// not serve prints nothing.
#[test]
fn brief_routes_through_the_resident_when_the_index_is_private() -> Result<()> {
    struct Unlock(PathBuf);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let project = Project::new()?;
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
    let state = project.root.join(".agent-memory");
    let _unlock = Unlock(state.clone());
    fs::set_permissions(&state, fs::Permissions::from_mode(0o000))?;

    let listener = UnixListener::bind(&socket)?;
    let resident = std::thread::spawn(move || -> Result<Vec<Value>> {
        let mut seen = Vec::new();
        for call in 0..7 {
            let (mut stream, _) = listener.accept()?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            seen.push(serde_json::from_str::<Value>(&line)?);
            let reply = match call {
                0 => {
                    json!({"version":1,"result":{"text":"Project memory brief — atlas\n","cursor":null,
                    "data":{"digest":"0123456789abcdef","text":"Project memory brief — atlas\n"}}})
                }
                1 => {
                    json!({"version":1,"result":{"text":"Memory · atlas: tasks 0 open / 0 in progress / 0 blocked · digest 0123456789abcdef\n","cursor":null}})
                }
                2 => json!({"version":1,"result":{"text":"","cursor":null}}),
                // An older resident ignores the phrase and files and answers as usual.
                4 => {
                    json!({"version":1,"result":{"text":"Project memory brief — atlas\n","cursor":null,
                    "data":{"digest":"0123456789abcdef","sections":{}}}})
                }
                5 => {
                    json!({"version":1,"result":{"text":"Memory · atlas: tasks\n","cursor":null,
                    "data":{"overview":true,"workspaces":[]}}})
                }
                // An older resident answers a task with its focused sections.
                6 => {
                    json!({"version":1,"result":{"text":"Project memory brief — atlas\n","cursor":null,
                    "data":{"digest":"0123456789abcdef","sections":{"Task focus":[]}}}})
                }
                _ => json!({"version":1,"error":"invalid_workspace"}),
            };
            writeln!(stream, "{reply}")?;
        }
        Ok(seen)
    });
    assert_eq!(
        run(project.memory().args(["brief", "--budget", "900"]))?,
        "Project memory brief — atlas\n"
    );
    assert!(
        run(project.memory().args(["brief", "--counts"]))?
            .starts_with("Memory · atlas: tasks 0 open")
    );
    assert_eq!(
        run(project.memory().arg("brief"))?,
        "",
        "an empty page prints nothing"
    );
    let unserved = project.memory().arg("brief").output()?;
    assert!(
        unserved.status.success() && unserved.stdout.is_empty(),
        "{unserved:?}"
    );
    let ignored = run(project
        .memory()
        .args(["brief", "stale counter", "--file", "src/brief.rs"]))?;
    assert!(
        ignored.starts_with("Focus by phrase or files NOT applied: the memory service is older")
            && ignored.ends_with("Project memory brief — atlas\n"),
        "{ignored}"
    );
    let overview = run(project.memory().args(["brief", "stale counter"]))?;
    assert!(
        overview.starts_with("Focus NOT applied: this directory spans several workspaces."),
        "{overview}"
    );
    let earlier = run(project.memory().args(["brief", "--task", "note-4"]))?;
    assert!(
        earlier.starts_with("Task brief NOT available: the memory service is older")
            && earlier.ends_with("Project memory brief — atlas\n"),
        "{earlier}"
    );
    let seen = resident
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
    assert_eq!(seen[4]["arguments"]["query"], "stale counter");
    assert_eq!(seen[4]["arguments"]["files"], json!(["src/brief.rs"]));
    assert_eq!(seen[4]["arguments"].get("budget"), None);
    assert_eq!(
        seen[6]["arguments"],
        json!({"task":"note-4","task_page":true,"counts":false})
    );
    // A bare brief keeps its wire form.
    assert_eq!(seen[2]["arguments"], json!({"budget":1800,"counts":false}));
    assert_eq!(seen[0]["method"], "brief");
    assert_eq!(seen[0]["arguments"]["budget"], 900);
    assert_eq!(seen[0]["arguments"]["counts"], false);
    assert_eq!(
        seen[0]["selection"]["cwd"],
        project.root.to_str().unwrap_or_default()
    );
    assert_eq!(seen[1]["arguments"]["counts"], true);
    Ok(())
}

pub(super) struct Server(pub(super) std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A running resident answers the `brief` socket method and the `memory_brief` MCP tool with
/// the text the CLI prints, `counts` and `budget` included.
#[test]
fn the_resident_serves_the_brief_over_the_socket_and_mcp() -> Result<()> {
    let project = Project::new()?;
    project.populate()?;
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let server = Server(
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
    let local = run(project.memory().arg("brief"))?;
    let counts = run(project.memory().args(["brief", "--counts"]))?;

    // The socket method, spoken line by line like the CLI does.
    let ask = |arguments: Value| -> Result<Value> {
        let mut stream = std::os::unix::net::UnixStream::connect(&socket)?;
        let request = json!({"version":1,"selection":{"cwd":project.root},"method":"brief","arguments":arguments});
        writeln!(stream, "{request}")?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    };
    let reply = ask(json!({}))?;
    assert_eq!(reply["result"]["text"], local.as_str(), "{reply}");
    assert_eq!(reply["result"]["data"]["workspace"], "atlas");
    assert_eq!(
        ask(json!({"counts":true}))?["result"]["text"],
        counts.as_str()
    );
    let small = ask(json!({"budget":420}))?;
    assert!(
        small["result"]["text"]
            .as_str()
            .is_some_and(|t| t.len() <= 420)
    );

    // The MCP tool, through the same resident.
    let mut mcp =
        super::notes::Client::start(project.memory().args(["mcp", "--socket"]).arg(&socket))?;
    let tools = mcp.request("tools/list", json!({}))?;
    ensure!(
        tools["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["name"] == "memory_brief")),
        "memory_brief is offered: {tools}"
    );
    let (text, _) = mcp.call("memory_brief", json!({}))?;
    assert_eq!(text, local);
    let (text, _) = mcp.call("memory_brief", json!({"counts":true}))?;
    assert_eq!(text, counts);
    let (text, _) = mcp.call("memory_brief", json!({"budget":420,"cwd":project.root}))?;
    assert!(text.len() <= 420 && text.contains("Conventions:"), "{text}");
    // A task alone gets its own page, the same over MCP and in the CLI.
    let (focused, _) = mcp.call("memory_brief", json!({"task":"note-4"}))?;
    assert!(
        focused.starts_with("Task brief — atlas")
            && focused.contains("note-4 [task, in_progress")
            && focused.contains("Wire the brief"),
        "{focused}"
    );
    assert!(!focused.contains("Fix the stalled outbox"), "{focused}");
    let cli = run(project.memory().args(["brief", "--task", "note-4"]))?;
    assert_eq!(cli, focused);
    let (unknown, _) = mcp.call("memory_brief", json!({"task":"note-9999"}))?;
    assert!(
        unknown.contains("No live task or experiment `note-9999`")
            && !unknown.contains("Conventions:"),
        "{unknown}"
    );
    // A repository nothing matches is still stated above the general brief.
    let (fallback, _) = mcp.call("memory_brief", json!({"repo":"nowhere"}))?;
    assert_eq!(
        fallback,
        format!("No note matched the focus; this is the general brief.\n{local}")
    );
    // A phrase and files reach the notes over the same resident, in MCP and the CLI.
    let (topic, _) = mcp.call(
        "memory_brief",
        json!({"query":"stalled outbox","files":["README.md"]}),
    )?;
    assert!(
        topic.starts_with("Task brief — ") && topic.contains("Fix the stalled outbox"),
        "{topic}"
    );
    assert!(!topic.contains("Wire the brief"), "{topic}");
    let cli = run(project
        .memory()
        .args(["brief", "stalled outbox", "--file", "README.md"]))?;
    assert_eq!(cli, topic);
    let (nothing, _) = mcp.call(
        "memory_brief",
        json!({"query":"kubernetes certificate rotation"}),
    )?;
    assert!(
        nothing.contains("No recorded note matched these words") && !nothing.contains("[note-"),
        "{nothing}"
    );
    drop(server);
    Ok(())
}

/// Run `hook context` the way a host does and return stdout; asserts a quiet success.
pub(super) fn hook(project: &Project, host: &str, input: &str, state: &Path) -> Result<String> {
    hook_with_flags(project, host, input, state, &[])
}

/// Run the context hook with focus supplied in trusted hook configuration.
fn hook_with_flags(
    project: &Project,
    host: &str,
    input: &str,
    state: &Path,
    flags: &[&str],
) -> Result<String> {
    let mut child = memory_bin()
        .current_dir(&project.base)
        .env("XDG_STATE_HOME", state)
        .arg("--service-config")
        .arg(&project.service)
        .args(["hook", "context", "--host", host])
        .args(flags)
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

pub(super) fn envelope(output: &str, event: &str) -> Result<String> {
    let value: Value = serde_json::from_str(output.trim_end())?;
    ensure!(
        output.ends_with('\n') && output.matches('\n').count() == 1,
        "one line: {output}"
    );
    ensure!(
        value["hookSpecificOutput"]["hookEventName"] == event
            && value.as_object().is_some_and(|o| o.len() == 1)
            && value["hookSpecificOutput"]
                .as_object()
                .is_some_and(|o| o.len() == 2),
        "{value}"
    );
    Ok(value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// A synthetic `bridge.pull.v1` request for one event in the test workspace.
pub(super) fn request(
    host: &str,
    event: &str,
    source: Option<&str>,
    session: &str,
    cwd: &Path,
) -> Value {
    let harness = match host {
        "claude" => "claude-code",
        _ => "codex",
    };
    let mut request = json!({
        "protocol": "bridge.pull.v1",
        "request_id": format!("ev-{event}-{session}"),
        "mode": "deliver",
        "deadline_ms": 2500,
        "max_bytes": 16384,
        "event": {"name": event},
        "actor": {"address": format!("local/{harness}/synthetic/{session}"), "harness": harness,
                  "role": "root", "context_gen": 1},
        "native": {"session_id": session, "hook_event_name": event,
                   "cwd": cwd.to_str().unwrap_or_default(),
                   "transcript_path": "/synthetic/transcript.jsonl"},
    });
    if let Some(source) = source {
        request["event"]["source"] = source.into();
        request["native"]["source"] = source.into();
    }
    request
}

/// Set the actor generation and optional last delivered opaque cookie state.
pub(super) fn replay(
    mut request: Value,
    cookie: Option<&str>,
    same: bool,
    generation: u64,
) -> Value {
    request["actor"]["context_gen"] = generation.into();
    if let Some(cookie) = cookie {
        request["last_delivered"] = json!({"cookie": cookie, "same_context": same});
    }
    request
}

/// A legacy `hook context` input carrying projected native fields and a prompt.
pub(super) fn hook_input(cwd: &Path, event: &str, source: Option<&str>, session: &str) -> String {
    let mut value = json!({"cwd": cwd, "session_id": session, "hook_event_name": event,
                           "prompt": "private prompt text"});
    if let Some(source) = source {
        value["source"] = source.into();
    }
    value.to_string()
}

/// Run `hook bridge-pull` with one request line and return its strictly decoded reply.
pub(super) fn pull(p: &Project, host: &str, state: &Path, request: &Value) -> Result<PullReplyV1> {
    let line = request.to_string();
    let decoded = decode_pull_request(line.as_bytes())?;
    let mut child = p
        .memory()
        .env("XDG_STATE_HOME", state)
        .args(["hook", "bridge-pull", "--host", host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("stdin"))?;
    stdin.write_all(format!("{line}\n").as_bytes())?;
    drop(stdin);
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "bridge-pull failed: {output:?}");
    ensure!(output.stderr.is_empty(), "bridge-pull is quiet: {output:?}");
    let out = String::from_utf8(output.stdout)?;
    ensure!(
        out.ends_with('\n') && out.matches('\n').count() == 1,
        "one reply line: {out}"
    );
    let frame = out.strip_suffix('\n').unwrap_or(&out);
    Ok(decode_pull_reply(frame.as_bytes(), &decoded)?)
}

/// The opaque replacement cookie a reply stores.
pub(super) fn replaced(reply: &PullReplyV1) -> Result<String> {
    match &reply.cookie {
        PullCookieUpdate::Replace(cookie) => Ok(cookie.as_str().to_owned()),
        _ => Err(anyhow::anyhow!("missing cookie replacement: {reply:?}")),
    }
}

/// The opaque cookie Bridge carries into the next request after `reply`.
pub(super) fn carry(reply: &PullReplyV1, previous: Option<&str>) -> Option<String> {
    match &reply.cookie {
        PullCookieUpdate::Keep => previous.map(str::to_owned),
        PullCookieUpdate::Replace(cookie) => Some(cookie.as_str().to_owned()),
        PullCookieUpdate::Clear => None,
    }
}

/// Assert an `ok` reply carries one item matching optional `kind`/`text`; returns its text.
pub(super) fn ok_item<'a>(
    reply: &'a PullReplyV1,
    kind: Option<&str>,
    text: Option<&str>,
) -> Result<&'a str> {
    ensure!(
        reply.status == PullStatus::Ok && reply.items.len() == 1,
        "{reply:?}"
    );
    let item = &reply.items[0];
    ensure!(kind.is_none_or(|kind| item.kind == kind), "{reply:?}");
    ensure!(
        text.is_none_or(|text| item.text.as_str() == text),
        "{reply:?}"
    );
    Ok(item.text.as_str())
}

/// Assert an `empty` reply carries no items and keeps the bridge cookie unchanged.
fn quiet(reply: &PullReplyV1) -> Result<()> {
    ensure!(
        reply.status == PullStatus::Empty && reply.items.is_empty(),
        "{reply:?}"
    );
    ensure!(reply.cookie == PullCookieUpdate::Keep, "{reply:?}");
    Ok(())
}

/// Assert an over-budget reply omits the cookie key entirely and sends no item.
fn over_budget(reply: &PullReplyV1) -> Result<()> {
    ensure!(
        reply.status != PullStatus::Ok && reply.items.is_empty(),
        "{reply:?}"
    );
    ensure!(
        reply.cookie == PullCookieUpdate::Keep,
        "over-budget cookie: {reply:?}"
    );
    Ok(())
}

/// Assert a reply is rejected with `status`/`code`, keeps the cookie, and carries no items.
pub(super) fn denied(reply: &PullReplyV1, status: PullStatus, code: &str) -> Result<()> {
    ensure!(
        reply.status == status && reply.diag.code == code,
        "expected {status:?}/{code}: {reply:?}"
    );
    ensure!(reply.items.is_empty(), "items on rejection: {reply:?}");
    ensure!(
        reply.cookie == PullCookieUpdate::Keep,
        "cookie on rejection: {reply:?}"
    );
    Ok(())
}

/// Both hosts get the same envelope: SessionStart (every source) carries the brief, and
/// UserPromptSubmit the counts line once per session context, however the totals change.
#[test]
fn hooks_deliver_the_brief_at_session_start_and_counts_once_per_context() -> Result<()> {
    for host in ["claude", "codex"] {
        let project = Project::new()?;
        project.populate()?;
        let brief = run(project.memory().arg("brief"))?;
        let counts = run(project.memory().args(["brief", "--counts"]))?;
        let cwd = project.root.to_str().unwrap_or_default().to_owned();
        let state = project.base.join(format!("state-{host}"));
        let input = |event: &str, source: Option<&str>, session: &str| {
            let mut value = json!({"cwd":cwd,"session_id":session,"hook_event_name":event,
                "prompt":"private prompt text"});
            if let Some(source) = source {
                value["source"] = source.into();
            }
            value.to_string()
        };
        for source in ["startup", "resume", "compact", "clear"] {
            let out = hook(
                &project,
                host,
                &input("SessionStart", Some(source), "s-1"),
                &state,
            )?;
            assert_eq!(
                envelope(&out, "SessionStart")?,
                brief.trim_end(),
                "{host} {source}"
            );
        }
        let focused = hook_with_flags(
            &project,
            host,
            &input("SessionStart", Some("compact"), "s-focused"),
            &state,
            &["--task", "note-4"],
        )?;
        let focused = envelope(&focused, "SessionStart")?;
        assert!(
            focused.contains("selected note") && focused.contains("Wire the brief"),
            "{focused}"
        );
        assert!(!focused.contains("Fix the stalled outbox"), "{focused}");
        // First prompt shows the counts; the same counts stay quiet.
        let first = hook(
            &project,
            host,
            &input("UserPromptSubmit", None, "s-1"),
            &state,
        )?;
        assert_eq!(
            envelope(&first, "UserPromptSubmit")?,
            counts.trim_end(),
            "{host}"
        );
        assert_eq!(
            hook(
                &project,
                host,
                &input("UserPromptSubmit", None, "s-1"),
                &state
            )?,
            ""
        );
        // Another session has its own state.
        let other = hook(
            &project,
            host,
            &input("UserPromptSubmit", None, "s-2"),
            &state,
        )?;
        assert_eq!(envelope(&other, "UserPromptSubmit")?, counts.trim_end());
        // Another agent's write changes the totals, not what this reader already saw.
        project.add(&[(
            "task",
            &format!("New work for {host}"),
            json!({"status":"open"}),
        )])?;
        assert_eq!(
            hook(
                &project,
                host,
                &input("UserPromptSubmit", None, "s-1"),
                &state
            )?,
            ""
        );
        let line = run(project.memory().args(["brief", "--counts"]))?;
        let line = line.trim_end().to_owned();
        assert!(
            line.contains("tasks 2 open / 1 in progress / 1 blocked"),
            "{line}"
        );
        assert_ne!(line, counts.trim_end());
        // A new SessionStart (compaction) shows the counts again at the next prompt.
        hook(
            &project,
            host,
            &input("SessionStart", Some("compact"), "s-1"),
            &state,
        )?;
        let again = hook(
            &project,
            host,
            &input("UserPromptSubmit", None, "s-1"),
            &state,
        )?;
        assert_eq!(envelope(&again, "UserPromptSubmit")?, line);
        // Other events, and prompts without a session, behave.
        assert_eq!(
            hook(&project, host, &input("Stop", None, "s-1"), &state)?,
            ""
        );
        let unscoped = json!({"cwd":cwd,"hook_event_name":"UserPromptSubmit"}).to_string();
        assert_eq!(
            envelope(
                &hook(&project, host, &unscoped, &state)?,
                "UserPromptSubmit"
            )?,
            line
        );
        assert_eq!(
            envelope(
                &hook(&project, host, &unscoped, &state)?,
                "UserPromptSubmit"
            )?,
            line
        );
        // State is private and holds no prompt text or session secrets beyond the id.
        let dir = state.join("agent-memory/hooks");
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
        let file = dir.join("s-1");
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&file)?)?;
        let digest = saved["atlas"].as_str().unwrap_or_default();
        assert_eq!(digest.len(), 16);
        assert!(line.ends_with(&format!("digest {digest}")));
    }
    Ok(())
}

/// The `SessionStart` contract with Bridge and Run in a crowded workspace: the general brief
/// keeps the 1800-byte default, both routes give the same bytes including the last line, and
/// the counts line is due again after every kind of context reset. With checkpoint restore
/// (under 1.3 KB) and archive evidence (at most 2 KB) the whole answer stays far below 9,900.
#[test]
fn session_start_contract_holds_for_every_source() -> Result<()> {
    const LAST: &str = "For your task: memory_brief(query=\"…\", files=[…]) or \
                        `agent-memory brief \"…\" --file <path>`.";
    let p = Project::new()?;
    p.populate()?;
    let titles: Vec<String> = (0..30)
        .map(|n| format!("Entry {n:02} {}", "with long wording ".repeat(5)))
        .collect();
    let crowd: Vec<_> = titles
        .iter()
        .enumerate()
        .map(|(n, title)| match n % 3 {
            0 => ("convention", title.as_str(), json!({"strength": "must"})),
            1 => ("task", title.as_str(), json!({"status": "in_progress"})),
            _ => ("decision", title.as_str(), json!({"status": "accepted"})),
        })
        .collect();
    p.add(&crowd)?;
    let cwd = p.root.clone();
    for h in ["claude", "codex"] {
        let (old, new) = (
            p.base.join(format!("old-{h}")),
            p.base.join(format!("new-{h}")),
        );
        let mut cookie = None;
        for (generation, source) in ["startup", "resume", "compact", "clear"]
            .into_iter()
            .enumerate()
        {
            let generation = u64::try_from(generation)? + 1;
            let direct = hook(
                &p,
                h,
                &hook_input(&cwd, "SessionStart", Some(source), "s-1"),
                &old,
            )?;
            let brief = envelope(&direct, "SessionStart")?;
            assert!(brief.len() <= 1800, "{h} {source}: {}", brief.len());
            assert!(brief.ends_with(LAST), "{h} {source}: {brief}");
            assert!(
                brief.contains("more: memory_note_list(category=convention)"),
                "{brief}"
            );
            // Byte for byte what `agent-memory brief` prints, and what Bridge pull returns.
            assert_eq!(brief, run(p.memory().arg("brief"))?.trim_end());
            let start = replay(
                request(h, "SessionStart", Some(source), "s-1", &cwd),
                cookie.as_deref(),
                true,
                generation,
            );
            let reply = pull(&p, h, &new, &start)?;
            ok_item(&reply, Some("memory.brief"), Some(&brief))?;
            cookie = carry(&reply, cookie.as_deref());
            // The counts line returns after this reset, once, on both routes.
            let counts = run(p.memory().args(["brief", "--counts"]))?;
            let prompt = hook_input(&cwd, "UserPromptSubmit", None, "s-1");
            assert_eq!(
                envelope(&hook(&p, h, &prompt, &old)?, "UserPromptSubmit")?,
                counts.trim_end(),
                "{h} {source}"
            );
            assert_eq!(hook(&p, h, &prompt, &old)?, "", "{h} {source}");
            let ask = |cookie: Option<&str>| {
                let request = request(h, "UserPromptSubmit", None, "s-1", &cwd);
                pull(&p, h, &new, &replay(request, cookie, true, generation))
            };
            let reply = ask(cookie.as_deref())?;
            ok_item(&reply, None, Some(counts.trim_end()))?;
            cookie = carry(&reply, cookie.as_deref());
            quiet(&ask(cookie.as_deref())?)?;
        }
    }
    Ok(())
}

/// The hook never fails the host: garbage input, no workspace, a missing or unusable state
/// directory and unknown events all print nothing (or the counts) and exit 0.
#[test]
fn hooks_never_fail() -> Result<()> {
    let project = Project::new()?;
    let state = project.base.join("state");
    let bare = project.base.join("bare");
    fs::create_dir(&bare)?;
    let cwd = project.root.to_str().unwrap_or_default().to_owned();
    for host in ["claude", "codex"] {
        // No workspace at the cwd, no notes yet, notes off: nothing.
        let outside = json!({"cwd":bare,"session_id":"x","hook_event_name":"SessionStart","source":"startup"});
        assert_eq!(hook(&project, host, &outside.to_string(), &state)?, "");
        let empty = json!({"cwd":cwd,"session_id":"x","hook_event_name":"SessionStart"});
        assert_eq!(hook(&project, host, &empty.to_string(), &state)?, "");
        for garbage in ["", "not json", "{\"cwd\": 3}", "[]", "null"] {
            hook(&project, host, garbage, &state)?;
        }
        let missing = json!({"cwd":"/nonexistent/dir","hook_event_name":"SessionStart"});
        assert_eq!(hook(&project, host, &missing.to_string(), &state)?, "");
        let weird =
            json!({"cwd":cwd,"session_id":"../../escape","hook_event_name":"UserPromptSubmit"});
        hook(&project, host, &weird.to_string(), &state)?;
        assert!(!project.base.join("escape").exists());
    }
    project.populate()?;
    // An unusable state home still delivers (once per call) and never errors.
    let blocked = project.base.join("blocked");
    fs::write(&blocked, "a file, not a directory")?;
    let prompt =
        json!({"cwd":cwd,"session_id":"y","hook_event_name":"UserPromptSubmit"}).to_string();
    let out = hook(&project, "claude", &prompt, &blocked)?;
    assert!(envelope(&out, "UserPromptSubmit")?.starts_with("Memory · atlas: tasks"));
    fs::write(&project.service, "[notes]\nenabled = false\n")?;
    assert_eq!(hook(&project, "codex", &prompt, &state)?, "");
    Ok(())
}

/// Bridge pull pairs with `hook context`: brief, counts once and re-emission after reset.
#[test]
fn bridge_pull_pairs_with_hook_context_and_reemits_after_reset() -> Result<()> {
    for h in ["claude", "codex"] {
        let p = Project::new()?;
        p.populate()?;
        let brief = run(p.memory().arg("brief"))?;
        let counts = run(p.memory().args(["brief", "--counts"]))?;
        let (old, new) = (
            p.base.join(format!("old-{h}")),
            p.base.join(format!("new-{h}")),
        );
        let cwd = p.root.clone();
        let legacy = |event: &str, source: Option<&str>| {
            hook(&p, h, &hook_input(&cwd, event, source, "s-1"), &old)
        };
        let ask =
            |event: &str, source: Option<&str>, cookie: Option<&str>, same: bool, turn: u64| {
                let req = replay(request(h, event, source, "s-1", &cwd), cookie, same, turn);
                pull(&p, h, &new, &req)
            };
        // SessionStart emits the nonempty brief, paired with legacy `hook context`.
        let mb = envelope(&legacy("SessionStart", Some("startup"))?, "SessionStart")?;
        assert_eq!(mb, brief.trim_end(), "{h}");
        let reply = ask("SessionStart", Some("startup"), None, true, 1)?;
        ok_item(&reply, Some("memory.brief"), Some(&mb))?;
        let cookie = Some(replaced(&reply)?);
        // First prompt shows the counts; replaying the opaque cookie stays quiet.
        let mc = envelope(&legacy("UserPromptSubmit", None)?, "UserPromptSubmit")?;
        assert_eq!(mc, counts.trim_end(), "{h}");
        let reply = ask("UserPromptSubmit", None, cookie.as_deref(), true, 1)?;
        ok_item(&reply, None, Some(&mc))?;
        let cookie = Some(replaced(&reply)?);
        assert_eq!(legacy("UserPromptSubmit", None)?, "", "{h}");
        quiet(&ask("UserPromptSubmit", None, cookie.as_deref(), true, 1)?)?;
        // Changed totals stay quiet on both routes; a reset emits the current line.
        p.add(&[(
            "task",
            &format!("New work for {h}"),
            json!({"status":"open"}),
        )])?;
        assert_eq!(legacy("UserPromptSubmit", None)?, "", "{h}");
        quiet(&ask("UserPromptSubmit", None, cookie.as_deref(), true, 1)?)?;
        let changed = run(p.memory().args(["brief", "--counts"]))?;
        let changed = changed.trim_end().to_owned();
        assert_ne!(changed, mc);
        let reset = ask("UserPromptSubmit", None, cookie.as_deref(), false, 2)?;
        ok_item(&reset, None, Some(&changed))?;
        let cookie = carry(&reset, cookie.as_deref());
        // Compaction re-emits the brief and lets the next prompt show counts again.
        let compact = envelope(&legacy("SessionStart", Some("compact"))?, "SessionStart")?;
        let reply = ask("SessionStart", Some("compact"), cookie.as_deref(), false, 3)?;
        ok_item(&reply, Some("memory.brief"), Some(&compact))?;
        let cookie = carry(&reply, cookie.as_deref());
        assert_eq!(
            envelope(&legacy("UserPromptSubmit", None)?, "UserPromptSubmit")?,
            changed,
            "{h}"
        );
        ok_item(
            &ask("UserPromptSubmit", None, cookie.as_deref(), true, 3)?,
            None,
            Some(&changed),
        )?;
    }
    Ok(())
}

/// Shadow pull matches deliver's meaningful reply fields and leaves legacy state untouched.
#[test]
fn bridge_pull_shadow_matches_deliver_without_mutating_the_legacy_ledger() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    let (st, deliver_st) = (p.base.join("st"), p.base.join("deliver-st"));
    let cwd = p.root.clone();
    let seeded = hook(
        &p,
        "claude",
        &hook_input(&cwd, "UserPromptSubmit", None, "s-1"),
        &st,
    )?;
    ensure!(!envelope(&seeded, "UserPromptSubmit")?.is_empty());
    let ledger = st.join("agent-memory/hooks");
    let snapshot = |dir: &Path| -> Result<Vec<String>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_file() {
                files.push(format!(
                    "{}:{:?}:{:?}",
                    entry.file_name().to_string_lossy(),
                    meta.modified()?,
                    fs::read(entry.path())?
                ));
            }
        }
        files.sort();
        Ok(files)
    };
    let (before, notes) = (snapshot(&ledger)?, fs::read(p.store())?);
    let mut cookie = None;
    for (event, source) in [
        ("SessionStart", Some("startup")),
        ("UserPromptSubmit", None),
    ] {
        let req = replay(
            request("claude", event, source, "s-1", &cwd),
            cookie.as_deref(),
            true,
            1,
        );
        let mut shadow_req = req;
        shadow_req["mode"] = "shadow".into();
        let shadow = pull(&p, "claude", &st, &shadow_req)?;
        assert_eq!(
            snapshot(&ledger)?,
            before,
            "shadow {event} mutated the ledger"
        );
        assert_eq!(fs::read(p.store())?, notes, "shadow {event} changed notes");
        shadow_req["mode"] = "deliver".into();
        let deliver = pull(&p, "claude", &deliver_st, &shadow_req)?;
        assert_eq!(shadow.status, deliver.status, "{event}");
        assert_eq!(shadow.items, deliver.items, "{event}");
        assert_eq!(shadow.cookie, deliver.cookie, "{event}");
        cookie = carry(&shadow, cookie.as_deref());
        ensure!(
            cookie.is_some(),
            "shadow {event} returned no cookie: {shadow:?}"
        );
    }
    // The context hook next to it still considers the counts shown; a shadow reset does not
    // change that either.
    let prompt = hook_input(&cwd, "UserPromptSubmit", None, "s-1");
    assert_eq!(hook(&p, "claude", &prompt, &st)?, "");
    p.add(&[("task", "Work after the shadow", json!({"status":"open"}))])?;
    let mut shadow = request("claude", "UserPromptSubmit", None, "s-1", &cwd);
    shadow["mode"] = "shadow".into();
    ok_item(
        &pull(&p, "claude", &st, &shadow)?,
        Some("memory.counts"),
        None,
    )?;
    assert_eq!(hook(&p, "claude", &prompt, &st)?, "");
    Ok(())
}

/// Bridge pull rejects other sessions and unsupported requests without context.
#[test]
fn bridge_pull_isolates_sessions_and_admits_child_events() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    let counts = run(p.memory().args(["brief", "--counts"]))?;
    let cwd = p.root.clone();
    let st = p.base.join("st");
    let notes = fs::read(p.store())?;
    let untouched = |step: &str| -> Result<()> {
        ensure!(!st.exists(), "{step} wrote hook state");
        assert_eq!(fs::read(p.store())?, notes, "{step} changed notes");
        Ok(())
    };
    let base = |host: &str, event: &str, source: Option<&str>, session: &str| {
        request(host, event, source, session, &cwd)
    };
    let root = base("claude", "SessionStart", Some("startup"), "s-1");
    assert_eq!(root["actor"]["role"], "root", "{root}");
    ok_item(&pull(&p, "claude", &st, &root)?, Some("memory.brief"), None)?;
    let mut wrong_event = base("claude", "SessionStart", Some("startup"), "s-1");
    wrong_event["native"]["hook_event_name"] = "UserPromptSubmit".into();
    let mut cross = base("claude", "SessionStart", Some("startup"), "s-1");
    cross["native"]["session_id"] = "s-2".into();
    // An unsupported event name is unqualified; a supported event whose native identity
    // differs from event.name is an event mismatch.
    for (host, req, status, code) in [
        (
            "codex",
            base("claude", "SessionStart", Some("startup"), "s-1"),
            PullStatus::Unavailable,
            "unsupported_harness",
        ),
        (
            "claude",
            wrong_event,
            PullStatus::Unavailable,
            "event_mismatch",
        ),
        (
            "claude",
            base("claude", "Stop", None, "s-1"),
            PullStatus::Empty,
            "unqualified_event",
        ),
        ("claude", cross, PullStatus::Unavailable, "session_mismatch"),
    ] {
        denied(&pull(&p, host, &st, &req)?, status, code)?;
    }
    untouched("rejection")?;
    // A child, here marked by either native field alone, receives the brief and counts.
    for (field, value) in [
        ("agent_id", json!("child-1")),
        ("agent_transcript_path", json!("/synthetic/child.jsonl")),
    ] {
        for (event, kind) in [
            ("SessionStart", "memory.brief"),
            ("UserPromptSubmit", "memory.counts"),
        ] {
            let mut child = base("claude", event, None, "s-1");
            child["native"][field] = value.clone();
            ok_item(&pull(&p, "claude", &st, &child)?, Some(kind), None)?;
        }
    }
    untouched("child control")?;
    // Each session gets its own first counts line with no shared producer-side ledger.
    for session in ["s-1", "s-2"] {
        let req = base("claude", "UserPromptSubmit", None, session);
        ok_item(
            &pull(&p, "claude", &st, &req)?,
            None,
            Some(counts.trim_end()),
        )?;
    }
    untouched("session")?;
    Ok(())
}

/// An item over budget is omitted with no cookie key, and replaying the cookie recovers it.
#[test]
fn bridge_pull_does_not_advance_the_cookie_when_an_item_exceeds_budget() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    let cwd = p.root.clone();
    let st = p.base.join("st");
    let prompt = request("claude", "UserPromptSubmit", None, "s-1", &cwd);
    // SessionStart's brief over budget: no item and no cookie key; a larger budget recovers it.
    let mut start = request("claude", "SessionStart", Some("startup"), "s-1", &cwd);
    start["max_bytes"] = 64.into();
    over_budget(&pull(&p, "claude", &st, &start)?)?;
    start["max_bytes"] = 16384.into();
    ok_item(
        &pull(&p, "claude", &st, &start)?,
        Some("memory.brief"),
        None,
    )?;
    // A counts line over budget stores nothing; with room it is sent and then stays quiet.
    let mut tiny = prompt.clone();
    tiny["max_bytes"] = 64.into();
    over_budget(&pull(&p, "claude", &st, &tiny)?)?;
    let counts = run(p.memory().args(["brief", "--counts"]))?;
    let reply = pull(&p, "claude", &st, &prompt)?;
    ok_item(&reply, None, Some(counts.trim_end()))?;
    let cookie = replaced(&reply)?;
    let repeat = replay(
        request("claude", "UserPromptSubmit", None, "s-1", &cwd),
        Some(&cookie),
        true,
        1,
    );
    quiet(&pull(&p, "claude", &st, &repeat)?)?;
    Ok(())
}

/// A resident that never answers costs the host at most two seconds and prints nothing.
#[test]
fn a_hung_resident_cannot_stall_the_hook() -> Result<()> {
    struct Unlock(PathBuf);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let project = Project::new()?;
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
    let state = project.root.join(".agent-memory");
    let _unlock = Unlock(state.clone());
    fs::set_permissions(&state, fs::Permissions::from_mode(0o000))?;
    let listener = UnixListener::bind(&socket)?;
    std::thread::spawn(move || {
        // Accept and say nothing for longer than the hook may take.
        let held = listener.accept();
        std::thread::sleep(Duration::from_secs(6));
        drop(held);
    });
    let input = json!({"cwd":project.root,"session_id":"slow","hook_event_name":"SessionStart"});
    let started = Instant::now();
    let out = hook(
        &project,
        "claude",
        &input.to_string(),
        &project.base.join("state"),
    )?;
    assert_eq!(out, "");
    assert!(
        started.elapsed() < Duration::from_millis(2600),
        "{:?}",
        started.elapsed()
    );
    Ok(())
}
