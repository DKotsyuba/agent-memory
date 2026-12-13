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

    fn sql(&self, sql: &str) -> Result<()> {
        notes::open_writable(&self.store())?.execute_batch(sql)?;
        Ok(())
    }

    /// The notes of the sample brief.
    fn populate(&self) -> Result<()> {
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
            "- The resident answers brief without embeddings [note-9]",
            "Review: 1 unverified"
        ],
        "{text}"
    );
    assert_eq!(
        rows[rows.len() - 1],
        "More: memory_note_list(category=…) / memory_search."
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

    // A small budget trims from the bottom and says so.
    let small = run(project.memory().args(["brief", "--budget", "420"]))?;
    assert!(small.len() <= 420, "{} bytes:\n{small}", small.len());
    assert!(
        small.contains("Conventions:") && !small.contains("Review:"),
        "{small}"
    );
    assert!(small.contains("(+") && small.contains(" more)"), "{small}");
    assert!(!small.contains(json["digest"].as_str().unwrap_or_default()));
    let rejected = project
        .memory()
        .args(["brief", "--budget", "10"])
        .output()?;
    assert!(!rejected.status.success());

    // --counts is one line whose digest covers the counts only.
    let counts = run(project.memory().args(["brief", "--counts"]))?;
    let digest = counts.rsplit(' ').next().unwrap_or_default().trim();
    assert_eq!(
        counts,
        format!(
            "Memory · atlas: tasks 1 open / 1 in progress / 1 blocked · todo 1 open · unverified 1 · digest {digest}\n"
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
        for call in 0..4 {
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
    let seen = resident
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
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
    let (focused, _) = mcp.call("memory_brief", json!({"task":"note-4","budget":1200}))?;
    assert!(
        focused.contains("selected note") && focused.contains("Wire the brief"),
        "{focused}"
    );
    assert!(!focused.contains("Fix the stalled outbox"), "{focused}");
    let (fallback, _) = mcp.call("memory_brief", json!({"task":"note-9999"}))?;
    assert_eq!(fallback, local);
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

/// Both hosts get the same envelope: SessionStart (every source) carries the brief, and
/// UserPromptSubmit the counts line only when it changed since the last one shown.
#[test]
fn hooks_deliver_the_brief_at_session_start_and_changed_counts_at_prompts() -> Result<()> {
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
        // A change brings the line back, with the new digest.
        project.add(&[(
            "task",
            &format!("New work for {host}"),
            json!({"status":"open"}),
        )])?;
        let changed = hook(
            &project,
            host,
            &input("UserPromptSubmit", None, "s-1"),
            &state,
        )?;
        let line = envelope(&changed, "UserPromptSubmit")?;
        assert!(
            line.contains("tasks 2 open / 1 in progress / 1 blocked"),
            "{line}"
        );
        assert_ne!(line, counts.trim_end());
        assert_eq!(
            hook(
                &project,
                host,
                &input("UserPromptSubmit", None, "s-1"),
                &state
            )?,
            ""
        );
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
