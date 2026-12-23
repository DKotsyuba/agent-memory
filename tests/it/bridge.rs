//! `hook bridge-pull` across processes and stores: what a shadow or refused read leaves on
//! disk, how Pull coexists with the passive `hook lifecycle`, Bridge's cookie cycle, and how
//! its counts lines compare with the ones `hook context` prints for the same events.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent_memory_core::notes;
use anyhow::{Result, ensure};
use bridge_protocol::pull::{
    PullCookieUpdate, PullItem, PullReplyV1, PullStatus, decode_pull_reply, decode_pull_request,
};
use serde_json::{Value, json};

use super::{
    brief::{
        Project, Server, carry, denied, envelope, hook, hook_input, ok_item, pull, replaced,
        replay, request,
    },
    memory_bin,
    nudge::indexed,
};

/// File names and bytes of a notes store directory.
type Store = Vec<(String, Vec<u8>)>;

fn store_files(project: &Project) -> Result<Store> {
    let mut files = Vec::new();
    for entry in fs::read_dir(project.root.join(".agent-memory"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            files.push((name, fs::read(entry.path())?));
        }
    }
    files.sort();
    Ok(files)
}

/// Names and lengths that differ between two store snapshots, without printing contents.
fn changes(before: &Store, after: &Store) -> Vec<(String, Option<usize>)> {
    let find = |store: &Store, name: &str| {
        store
            .iter()
            .find(|(other, _)| other == name)
            .map(|(_, bytes)| bytes.clone())
    };
    let mut names: Vec<&String> = before.iter().chain(after).map(|(name, _)| name).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| find(before, name) != find(after, name))
        .map(|name| (name.clone(), find(after, name).map(|bytes| bytes.len())))
        .collect()
}

/// A shadow pull of a closed WAL store leaves every file byte-identical and writes no hook
/// state. SQLite may only add an empty `-wal` and a 32 KiB `-shm`.
#[test]
fn bridge_pull_shadow_keeps_a_closed_wal_store_byte_identical() -> Result<()> {
    for (event, kind) in [
        ("SessionStart", "memory.brief"),
        ("UserPromptSubmit", "memory.counts"),
    ] {
        let p = Project::new()?;
        p.populate()?;
        let state = p.base.join("state");
        let before = store_files(&p)?;
        ensure!(
            !before
                .iter()
                .any(|(name, _)| name.starts_with("notes.sqlite-")),
            "the store is not closed"
        );
        let mut shadow = request("claude", event, None, "s-1", &p.root);
        shadow["mode"] = "shadow".into();
        ok_item(&pull(&p, "claude", &state, &shadow)?, Some(kind), None)?;
        let mut changed = changes(&before, &store_files(&p)?);
        changed.retain(|change| {
            *change != ("notes.sqlite-wal".into(), Some(0))
                && *change != ("notes.sqlite-shm".into(), Some(32 * 1024))
        });
        assert_eq!(changed, [], "{event}");
        assert!(!state.exists(), "{event} wrote hook state");
    }
    Ok(())
}

/// A note committed only to an active WAL is never read stale: a delivered pull reads it, and
/// a shadow pull reads it or refuses.
#[test]
fn bridge_pull_reads_a_current_active_wal_or_refuses() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    let state = p.base.join("state");
    let _held = notes::open_writable(&p.store())?;
    p.add(&[(
        "task",
        "Fresh WAL commit marker",
        json!({"status":"open","priority":"p0"}),
    )])?;
    let wal = PathBuf::from(format!("{}-wal", p.store().display()));
    ensure!(fs::metadata(&wal)?.len() > 0, "active WAL not present");
    for mode in ["shadow", "deliver"] {
        for (event, kind, marker) in [
            ("SessionStart", "memory.brief", "Fresh WAL commit marker"),
            ("UserPromptSubmit", "memory.counts", "tasks 2 open"),
        ] {
            let mut current = request("claude", event, None, "s-1", &p.root);
            current["mode"] = mode.into();
            let reply = pull(&p, "claude", &state, &current)?;
            if mode == "shadow" && reply.status == PullStatus::Unavailable {
                assert_eq!(reply.cookie, PullCookieUpdate::Keep, "{reply:?}");
            } else {
                let text = ok_item(&reply, Some(kind), None)?;
                assert!(text.contains(marker), "{mode} {event} is stale: {text}");
            }
        }
    }
    Ok(())
}

/// Disabled notes are never opened by a shadow pull, and a delivered one leaves the store's
/// main file alone. Neither answers with notes or stores a cookie.
#[test]
fn bridge_pull_with_disabled_notes_leaves_the_store_untouched() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    fs::write(&p.service, "[notes]\nenabled = false\n")?;
    let state = p.base.join("state");
    let main = fs::read(p.store())?;
    let before = store_files(&p)?;
    for mode in ["shadow", "deliver"] {
        for event in ["SessionStart", "UserPromptSubmit"] {
            let mut off = request("claude", event, None, "s-1", &p.root);
            off["mode"] = mode.into();
            let reply = pull(&p, "claude", &state, &off)?;
            // Without a resident the empty SessionStart also lacks its checkpoints.
            let expected = match event {
                "SessionStart" => (PullStatus::Unavailable, "checkpoints_skipped"),
                _ => (PullStatus::Empty, "empty"),
            };
            denied(&reply, expected.0, expected.1)?;
        }
        if mode == "shadow" {
            assert_eq!(changes(&before, &store_files(&p)?), []);
        }
    }
    assert_eq!(fs::read(p.store())?, main);
    Ok(())
}

/// Above the workspaces, a resident overview that fails is not an empty overview: both modes
/// report it and keep the stored cookie.
#[test]
fn bridge_pull_keeps_the_cookie_when_the_resident_overview_fails() -> Result<()> {
    let p = Project::new()?;
    let socket = p.base.join("s");
    let listener = UnixListener::bind(&socket)?;
    fs::write(&p.service, format!("[service]\nsocket = {socket:?}\n"))?;
    let resident = std::thread::spawn(move || -> Result<Vec<Value>> {
        let mut methods = Vec::new();
        for _ in 0..4 {
            let (mut stream, _) = listener.accept()?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            methods.push(serde_json::from_str::<Value>(&line)?["method"].clone());
            writeln!(
                stream,
                "{}",
                json!({"version":1,"error":"notes_workspace_mismatch"})
            )?;
        }
        Ok(methods)
    });
    for mode in ["shadow", "deliver"] {
        for event in ["SessionStart", "UserPromptSubmit"] {
            let mut above = request("claude", event, None, "s-1", &p.base);
            above["mode"] = mode.into();
            let above = replay(above, Some("p1:AAAA"), true, 1);
            let reply = pull(&p, "claude", &p.base.join("state"), &above)?;
            denied(&reply, PullStatus::Unavailable, "notes_mismatch")?;
        }
    }
    let methods = resident
        .join()
        .map_err(|_| anyhow::anyhow!("resident panicked"))??;
    assert_eq!(methods, ["brief_read", "brief_read", "brief", "brief"]);
    Ok(())
}

/// While another process holds a write transaction, the committed workspace binding decides:
/// a foreign one is refused even if the writer is about to restore it.
#[test]
fn bridge_pull_checks_the_committed_binding_during_a_write() -> Result<()> {
    let p = Project::new()?;
    p.populate()?;
    let state = p.base.join("state");
    let writer = notes::open_writable(&p.store())?;
    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    let start = request("claude", "SessionStart", None, "s-1", &p.root);
    let initial = pull(&p, "claude", &state, &start)?;
    ok_item(&initial, Some("memory.brief"), None)?;
    let cookie = replaced(&initial)?;
    writer.execute_batch(
        "INSERT OR REPLACE INTO note_meta(key,value) VALUES('spaces_workspace','other');
         BEGIN IMMEDIATE;
         UPDATE note_meta SET value='atlas' WHERE key='spaces_workspace';",
    )?;
    for event in ["SessionStart", "UserPromptSubmit"] {
        for mode in ["shadow", "deliver"] {
            let mut bound = request("claude", event, None, "s-1", &p.root);
            bound["mode"] = mode.into();
            let bound = replay(bound, Some(&cookie), true, 1);
            let reply = pull(&p, "claude", &state, &bound)?;
            denied(&reply, PullStatus::Unavailable, "notes_mismatch")?;
        }
    }
    writer.execute_batch("COMMIT")?;
    ok_item(
        &pull(&p, "claude", &state, &start)?,
        Some("memory.brief"),
        None,
    )?;
    Ok(())
}

/// A scripted resident that answers checkpoint calls and records each request's method and
/// arguments. It serves every connection on its own thread and ends with the test process.
fn checkpoint_resident(socket: &Path) -> Result<Arc<Mutex<Vec<String>>>> {
    let listener = UnixListener::bind(socket)?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let record = Arc::clone(&record);
            std::thread::spawn(move || -> Result<()> {
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line)?;
                let request: Value = serde_json::from_str(&line)?;
                let call = format!(
                    "{} {}",
                    request["method"].as_str().unwrap_or_default(),
                    request["arguments"].as_str().unwrap_or_default()
                );
                if let Ok(mut record) = record.lock() {
                    record.push(call.trim_end().to_owned());
                }
                writeln!(
                    stream,
                    "{}",
                    json!({"version":1,"result":{"text":"Task checkpoints.\n","cursor":null}})
                )?;
                Ok(())
            });
        }
    });
    Ok(seen)
}

/// Start one hook command outside hermetic mode, which would silence `hook lifecycle`. Its
/// service config names only the test's own socket.
fn spawn_hook(project: &Project, state: &Path, hook: &str) -> Result<Child> {
    let mut command: Command = project.memory();
    command
        .env_remove("AGENT_MEMORY_HERMETIC")
        .env("XDG_STATE_HOME", state)
        .args(["hook", hook, "--host", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command.spawn()?)
}

/// Write the input line and close stdin.
fn feed(child: &mut Child, input: &Value) -> Result<()> {
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("stdin"))?;
    writeln!(stdin, "{input}")?;
    Ok(())
}

/// The passive hook must succeed without a byte on either stream.
fn silent(child: Child) -> Result<()> {
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success() && output.stdout.is_empty() && output.stderr.is_empty(),
        "passive hook: {output:?}"
    );
    Ok(())
}

fn answered(child: Child, request: &Value) -> Result<PullReplyV1> {
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "bridge-pull: {output:?}"
    );
    let decoded = decode_pull_request(request.to_string().as_bytes())?;
    let out = String::from_utf8(output.stdout)?;
    Ok(decode_pull_reply(out.trim_end().as_bytes(), &decoded)?)
}

#[derive(Clone, Copy, Debug)]
enum Order {
    PassiveFirst,
    PullFirst,
    Together,
}

/// Run both hooks of one native event.
fn both(project: &Project, state: &Path, order: Order, pulled: &Value) -> Result<PullReplyV1> {
    let native = &pulled["native"];
    let passive = || -> Result<()> {
        let mut child = spawn_hook(project, state, "lifecycle")?;
        feed(&mut child, native)?;
        silent(child)
    };
    let pull = || -> Result<PullReplyV1> {
        let mut child = spawn_hook(project, state, "bridge-pull")?;
        feed(&mut child, pulled)?;
        answered(child, pulled)
    };
    match order {
        Order::PassiveFirst => {
            passive()?;
            pull()
        }
        Order::PullFirst => {
            let reply = pull()?;
            passive()?;
            Ok(reply)
        }
        Order::Together => {
            let mut lifecycle = spawn_hook(project, state, "lifecycle")?;
            let mut producer = spawn_hook(project, state, "bridge-pull")?;
            feed(&mut lifecycle, native)?;
            feed(&mut producer, pulled)?;
            silent(lifecycle)?;
            answered(producer, pulled)
        }
    }
}

/// One native event reaches the passive hook and Pull in any order: the passive hook records
/// and prints nothing, and Pull alone returns the same items once.
#[test]
fn bridge_pull_and_the_passive_hook_share_an_event_in_any_order() -> Result<()> {
    let cases = [
        // (event, child, item kinds, what the passive hook alone sends the resident)
        (
            "SessionStart",
            false,
            &["memory.brief", "memory.checkpoints"][..],
            Some("checkpoint_lifecycle session_start"),
        ),
        (
            "SessionStart",
            true,
            &["memory.brief", "memory.checkpoints"][..],
            None,
        ),
        (
            "UserPromptSubmit",
            false,
            &["memory.counts"][..],
            Some("checkpoint_lifecycle periodic"),
        ),
        ("PreToolUse", true, &["memory.nudge"][..], None),
    ];
    let (project, _outside) = indexed()?;
    project.add(&[("task", "Shared event", json!({"status":"open"}))])?;
    let socket = project.base.join("s");
    fs::write(
        &project.service,
        format!("[service]\nsocket = {socket:?}\n"),
    )?;
    let resident = checkpoint_resident(&socket)?;
    for (number, (event, child, kinds, recorded)) in cases.into_iter().enumerate() {
        let mut first: Option<Vec<PullItem>> = None;
        for order in [Order::PassiveFirst, Order::PullFirst, Order::Together] {
            let label = format!("{event} child={child} {order:?}");
            // Its own hook state, so one order cannot see what another recorded.
            let state = project.base.join(format!("state-{number}-{order:?}"));
            let mut pulled = request("claude", event, None, "passive-s-1", &project.root);
            pulled["deadline_ms"] = 10_000.into();
            if child {
                pulled["native"]["agent_id"] = "passive-child-1".into();
            }
            if event == "PreToolUse" {
                pulled["native"]["tool_name"] = "Bash".into();
                pulled["native"]["tool_input"] = json!({"command": "rg -n 'fn evaluate' src"});
            }
            let reply = both(&project, &state, order, &pulled)?;
            assert_eq!(reply.status, PullStatus::Ok, "{label}: {reply:?}");
            assert_eq!(reply.diag.code, "ok", "{label}: {reply:?}");
            let found: Vec<&str> = reply.items.iter().map(|item| item.kind.as_str()).collect();
            assert_eq!(found, kinds, "{label}");
            match &first {
                Some(items) => assert_eq!(items, &reply.items, "{label}"),
                None => first = Some(reply.items.clone()),
            }

            let calls = std::mem::take(
                &mut *resident
                    .lock()
                    .map_err(|_| anyhow::anyhow!("resident lock"))?,
            );
            let lifecycle: Vec<&str> = calls
                .iter()
                .map(String::as_str)
                .filter(|call| call.starts_with("checkpoint_lifecycle"))
                .collect();
            assert_eq!(
                lifecycle,
                recorded.into_iter().collect::<Vec<_>>(),
                "{label}"
            );
            // The passive hook alone records the grep; Pull records no miss of its own.
            let misses = state.join("agent-memory/hooks/misses.jsonl");
            if event == "PreToolUse" {
                assert_eq!(fs::read_to_string(misses)?.lines().count(), 1, "{label}");
                let repeat = replay(pulled, Some(&replaced(&reply)?), true, 1);
                let again = both(&project, &state, order, &repeat)?;
                denied(&again, PullStatus::Empty, "unchanged")?;
            } else {
                assert!(!state.exists(), "{label}");
            }
        }
    }
    Ok(())
}

/// Start a resident that serves `roots` on the socket of `project`'s service config.
fn serve(project: &Project, roots: &[&Path]) -> Result<Server> {
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &project.service,
        format!("[service]\nsocket = {socket:?}\n"),
    )?;
    let mut serve = memory_bin();
    serve
        .current_dir(&project.base)
        .arg("--service-config")
        .arg(&project.service)
        .args(["serve", "--refresh-seconds", "1", "--socket"])
        .arg(&socket)
        .stderr(Stdio::null());
    for root in roots {
        serve.arg("--workspace-root").arg(root);
    }
    let server = Server(serve.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(server)
}

/// Bridge's cookie cycle above two served workspaces: the overview, a quiet prompt, one
/// changed line, the same line again while its cookie is unconfirmed, and after a context
/// reset every line again but no second nudge.
#[test]
fn bridge_pull_cookie_cycle_repeats_unconfirmed_and_reset_context() -> Result<()> {
    let (alpha, _outside) = indexed()?;
    let beta = alpha.sibling("beta")?;
    alpha.add(&[("task", "Alpha open", json!({"status":"open"}))])?;
    beta.add(&[("task", "Beta open", json!({"status":"open"}))])?;
    let _server = serve(&alpha, &[&alpha.root, &beta.root])?;

    let state = alpha.base.join("state");
    let ask = |event: &str, cookie: Option<&str>, same: bool, generation: u64| {
        let mut value = request("claude", event, None, "s-1", &alpha.base);
        value["deadline_ms"] = 10_000.into();
        if event == "PreToolUse" {
            value["native"]["tool_name"] = "Grep".into();
            value["native"]["tool_input"] = json!({
                "pattern": "LIMIT", "path": alpha.root.join("src/lib.rs"),
            });
        }
        pull(
            &alpha,
            "claude",
            &state,
            &replay(value, cookie, same, generation),
        )
    };
    let start = ask("SessionStart", None, false, 1)?;
    let overview = ok_item(&start, Some("memory.brief"), None)?;
    ensure!(
        overview.contains("Memory · atlas:") && overview.contains("Memory · beta:"),
        "{overview}"
    );
    let shown = replaced(&start)?;
    let quiet = ask("UserPromptSubmit", Some(&shown), true, 1)?;
    denied(&quiet, PullStatus::Empty, "unchanged")?;

    // Another agent's write changes the totals only: the lines were already shown.
    beta.add(&[("task", "Beta more", json!({"status":"open"}))])?;
    denied(
        &ask("UserPromptSubmit", Some(&shown), true, 1)?,
        PullStatus::Empty,
        "unchanged",
    )?;
    let again = ask("UserPromptSubmit", Some(&shown), false, 2)?;
    let line = ok_item(&again, Some("memory.counts"), None)?;
    ensure!(line.contains("Memory · beta: tasks 2 open"), "{line}");
    // Bridge never confirmed that reply, so it sends the old cookie: nothing is lost.
    let repeated = ask("UserPromptSubmit", Some(&shown), false, 2)?;
    assert_eq!(repeated.items, again.items);
    let cookie = replaced(&repeated)?;
    denied(
        &ask("UserPromptSubmit", Some(&cookie), true, 2)?,
        PullStatus::Empty,
        "unchanged",
    )?;

    let nudged = ask("PreToolUse", Some(&cookie), true, 2)?;
    ok_item(&nudged, Some("memory.nudge"), None)?;
    let cookie = replaced(&nudged)?;
    let reset = ask("UserPromptSubmit", Some(&cookie), false, 3)?;
    let counts = ok_item(&reset, Some("memory.counts"), None)?;
    ensure!(
        counts.contains("Memory · atlas:") && counts.contains("Memory · beta:"),
        "{counts}"
    );
    let cookie = carry(&reset, Some(&cookie));
    denied(
        &ask("PreToolUse", cookie.as_deref(), false, 3)?,
        PullStatus::Empty,
        "unchanged",
    )?;
    Ok(())
}

/// What Bridge keeps for one actor.
#[derive(Default)]
struct Actor {
    generation: u64,
    /// The stored cookie and the generation it was stored in.
    stored: Option<(String, u64)>,
}

/// Bridge's side of the cookie, as Bridge 0.12.1 handles it: every root `SessionStart` starts
/// a context generation and nothing else does. A delivered reply's cookie is stored with its
/// generation (each reply counts as confirmed); shadow stores and replays nothing.
struct Bridge<'a> {
    project: &'a Project,
    state: PathBuf,
    shadow: bool,
    actors: BTreeMap<String, Actor>,
}

/// One native event of the Claude host, as both paths receive it.
#[derive(Clone, Copy)]
struct Native<'a> {
    event: &'a str,
    source: Option<&'a str>,
    session: &'a str,
    cwd: &'a Path,
    /// The id of a child actor, which shares its parent's `session`.
    agent: Option<&'a str>,
}

impl<'a> Native<'a> {
    fn start(source: &'a str, session: &'a str, cwd: &'a Path) -> Self {
        Self {
            event: "SessionStart",
            source: Some(source),
            session,
            cwd,
            agent: None,
        }
    }

    fn prompt(session: &'a str, cwd: &'a Path) -> Self {
        Self {
            event: "UserPromptSubmit",
            source: None,
            session,
            cwd,
            agent: None,
        }
    }

    fn child(mut self, agent: &'a str) -> Self {
        self.agent = Some(agent);
        self
    }

    /// The text `hook context` prints for this event, if any.
    fn direct(&self, project: &Project, state: &Path) -> Result<Option<String>> {
        let mut input: Value =
            serde_json::from_str(&hook_input(self.cwd, self.event, self.source, self.session))?;
        if let Some(agent) = self.agent {
            input["agent_id"] = agent.into();
        }
        let out = hook(project, "claude", &input.to_string(), state)?;
        (!out.is_empty())
            .then(|| envelope(&out, self.event))
            .transpose()
    }
}

impl<'a> Bridge<'a> {
    fn new(project: &'a Project, state: &str, shadow: bool) -> Self {
        Self {
            project,
            state: project.base.join(state),
            shadow,
            actors: BTreeMap::new(),
        }
    }

    fn actor(&mut self, native: Native<'_>) -> &mut Actor {
        let key = format!("{}/{}", native.session, native.agent.unwrap_or_default());
        self.actors.entry(key).or_default()
    }

    /// Ask the producer about one event and keep what Bridge would keep.
    fn reply(&mut self, native: Native<'_>, max_bytes: u64) -> Result<PullReplyV1> {
        let mut value = request(
            "claude",
            native.event,
            native.source,
            native.session,
            native.cwd,
        );
        value["deadline_ms"] = 10_000.into();
        value["max_bytes"] = max_bytes.into();
        if self.shadow {
            value["mode"] = "shadow".into();
        }
        if let Some(agent) = native.agent {
            value["native"]["agent_id"] = agent.into();
            value["actor"]["role"] = "child".into();
            value["actor"]["address"] = format!("local/claude-code/synthetic/{agent}").into();
        }
        let actor = self.actor(native);
        if native.event == "SessionStart" && native.agent.is_none() {
            actor.generation += 1;
        }
        let generation = actor.generation;
        let (cookie, same) = match &actor.stored {
            Some((cookie, stored)) => (Some(cookie.clone()), *stored == generation),
            None => (None, false),
        };
        let value = replay(value, cookie.as_deref(), same, generation);
        let reply = pull(self.project, "claude", &self.state, &value)?;
        if !self.shadow {
            let actor = self.actor(native);
            match &reply.cookie {
                PullCookieUpdate::Keep => {}
                PullCookieUpdate::Replace(cookie) => {
                    actor.stored = Some((cookie.as_str().to_owned(), generation));
                }
                PullCookieUpdate::Clear => actor.stored = None,
            }
        }
        Ok(reply)
    }

    /// The one item text of an event, if any.
    fn text(&mut self, native: Native<'_>) -> Result<Option<String>> {
        let reply = self.reply(native, 16384)?;
        ensure!(reply.items.len() <= 1, "{reply:?}");
        Ok(reply
            .items
            .first()
            .map(|item| item.text.as_str().to_owned()))
    }

    /// A Bridge daemon restart: the cookie stays, but no longer counts as the same context.
    fn restart(&mut self) {
        for actor in self.actors.values_mut() {
            if let Some((_, stored)) = &mut actor.stored {
                *stored = u64::MAX;
            }
        }
    }
}

/// Totals that move inside one context send nothing on either delivered path: the line's
/// digest names the workspace. Shadow has no cookie, so it offers the current line at every
/// prompt, which a comparison by exact text sees as equal, a repeat, or producer-only.
#[test]
fn counts_changes_in_one_context_are_quiet_when_delivered_and_offered_in_shadow() -> Result<()> {
    let project = Project::new()?;
    project.populate()?;
    let ledger = project.base.join("direct");
    let mut deliver = Bridge::new(&project, "deliver", false);
    let mut shadow = Bridge::new(&project, "shadow", true);
    let start = Native::start("startup", "s-1", &project.root);
    let brief = start.direct(&project, &ledger)?;
    assert_eq!(deliver.text(start)?, brief);
    assert_eq!(shadow.text(start)?, brief);

    let prompt = Native::prompt("s-1", &project.root);
    let (mut direct, mut delivered, mut offered) = (Vec::new(), Vec::new(), Vec::new());
    for change in [false, false, true, false, true] {
        if change {
            project.add(&[(
                "task",
                &format!("Work before prompt {}", offered.len()),
                json!({"status":"open"}),
            )])?;
        }
        direct.push(prompt.direct(&project, &ledger)?);
        delivered.push(deliver.text(prompt)?);
        offered.push(shadow.text(prompt)?.unwrap_or_default());
    }
    let a = direct[0].clone().unwrap_or_default();
    assert_eq!(direct, [Some(a.clone()), None, None, None, None]);
    assert_eq!(delivered, direct);

    // Shadow offers A, A, B, B, C: three texts under one digest.
    let [a1, a2, b1, b2, c] = offered.as_slice() else {
        anyhow::bail!("five offers: {offered:?}");
    };
    assert_eq!((a1, a2, b1), (&a, &a, b2));
    assert!(a != *b1 && b1 != c && a != *c, "{offered:?}");
    let digests: BTreeSet<_> = offered
        .iter()
        .filter_map(|line| line.split_once(" \u{b7} digest "))
        .map(|(_, digest)| digest)
        .collect();
    assert_eq!(digests.len(), 1, "{offered:?}");

    let mut shown = BTreeSet::new();
    let classified: Vec<&str> = offered
        .iter()
        .zip(&direct)
        .map(|(offer, direct)| {
            if direct.as_ref() == Some(offer) {
                shown.insert(offer.clone());
                "equal"
            } else if shown.contains(offer) {
                "repeat"
            } else {
                "producer_only"
            }
        })
        .collect();
    assert_eq!(
        classified,
        [
            "equal",
            "repeat",
            "producer_only",
            "producer_only",
            "producer_only"
        ]
    );
    Ok(())
}

/// One session through startup, two prompts, compact, a prompt, resume, clear and a prompt:
/// each context gets one brief, and its first prompt one counts line, on both delivered
/// paths, however the totals move. Claude gives `clear` a new session id; the same id is
/// covered too.
#[test]
fn bridge_pull_shows_one_brief_and_one_counts_line_per_context() -> Result<()> {
    for cleared in ["s-2", "s-1"] {
        let project = Project::new()?;
        project.populate()?;
        let ledger = project.base.join("direct");
        let mut bridge = Bridge::new(&project, "deliver", false);
        let start = |source, session| Native::start(source, session, &project.root);
        let prompt = |session| Native::prompt(session, &project.root);
        let steps = [
            (start("startup", "s-1"), Some("Project memory brief")),
            (prompt("s-1"), Some("Memory \u{b7} atlas: tasks")),
            (prompt("s-1"), None),
            (start("compact", "s-1"), Some("Project memory brief")),
            (prompt("s-1"), Some("Memory \u{b7} atlas: tasks")),
            (start("resume", "s-1"), Some("Project memory brief")),
            (start("clear", cleared), Some("Project memory brief")),
            (prompt(cleared), Some("Memory \u{b7} atlas: tasks")),
            (prompt(cleared), None),
        ];
        for (number, (native, expected)) in steps.into_iter().enumerate() {
            project.add(&[(
                "task",
                &format!("Work before step {number}"),
                json!({"status":"open"}),
            )])?;
            let label = format!("clear={cleared} step {number}");
            let direct = native.direct(&project, &ledger)?;
            let delivered = bridge.text(native)?;
            assert_eq!(delivered, direct, "{label}");
            assert_eq!(delivered.is_some(), expected.is_some(), "{label}");
            if let (Some(text), Some(expected)) = (&delivered, expected) {
                assert!(text.starts_with(expected), "{label}: {text}");
            }
        }
    }
    Ok(())
}

/// Several workspaces, on both paths: an overview at `SessionStart`, moves between the
/// directory above and one workspace, and a compaction inside it.
#[test]
fn bridge_pull_and_hook_context_agree_across_workspaces() -> Result<()> {
    let (alpha, _outside) = indexed()?;
    let beta = alpha.sibling("beta")?;
    alpha.add(&[("task", "Alpha open", json!({"status":"open"}))])?;
    beta.add(&[("task", "Beta open", json!({"status":"open"}))])?;
    let _server = serve(&alpha, &[&alpha.root, &beta.root])?;
    let ledger = alpha.base.join("direct");
    let mut bridge = Bridge::new(&alpha, "deliver", false);
    let above = Native::prompt("s-1", &alpha.base);
    let inside = Native::prompt("s-1", &alpha.root);
    let steps = [
        (
            Native::start("startup", "s-1", &alpha.base),
            &["atlas", "beta"][..],
        ),
        (above, &[][..]),
        (inside, &[][..]),
        (Native::start("compact", "s-1", &alpha.root), &[][..]),
        (inside, &["atlas"][..]),
        (above, &["beta"][..]),
        (above, &[][..]),
        (inside, &[][..]),
    ];
    for (number, (native, lines)) in steps.into_iter().enumerate() {
        beta.add(&[(
            "task",
            &format!("Work before step {number}"),
            json!({"status":"open"}),
        )])?;
        let direct = native.direct(&alpha, &ledger)?;
        let delivered = bridge.text(native)?;
        assert_eq!(delivered, direct, "step {number}");
        // The brief of one workspace after the compaction is not a counts line.
        if number == 3 {
            continue;
        }
        let text = delivered.unwrap_or_default();
        for name in ["atlas", "beta"] {
            assert_eq!(
                text.contains(&format!("Memory \u{b7} {name}:")),
                lines.contains(&name),
                "step {number}: {text}"
            );
        }
    }
    Ok(())
}

/// Where the delivered paths part. A child shares its parent's session id, so `hook context`
/// keeps one ledger for both, while Bridge keeps a cookie per actor. A Bridge restart
/// withdraws `same_context` although the context is intact. A `SessionStart` whose pull
/// delivered nothing still starts a generation, so it costs no counts line.
#[test]
fn bridge_pull_differs_from_hook_context_for_children_and_after_a_restart() -> Result<()> {
    let project = Project::new()?;
    project.populate()?;
    let ledger = project.base.join("direct");
    let mut bridge = Bridge::new(&project, "deliver", false);
    let root = Native::prompt("s-1", &project.root);
    let line = root.direct(&project, &ledger)?;
    assert!(line.is_some());
    assert_eq!(bridge.text(root)?, line);

    // The child's own context never held the line: Pull sends it, the shared ledger does not.
    let child = root.child("child-1");
    assert_eq!(child.direct(&project, &ledger)?, None);
    assert_eq!(bridge.text(child)?, line);
    assert_eq!(bridge.text(child)?, None);
    // A child's start clears the shared ledger, so the root sees the line again from the
    // direct hook only.
    let started = Native::start("startup", "s-1", &project.root).child("child-1");
    started.direct(&project, &ledger)?;
    bridge.text(started)?;
    assert_eq!(root.direct(&project, &ledger)?, line);
    assert_eq!(bridge.text(root)?, None);

    // After a restart Pull cannot know that nothing was lost, and sends the line again.
    bridge.restart();
    assert_eq!(root.direct(&project, &ledger)?, None);
    assert_eq!(bridge.text(root)?, line);

    // A compaction whose brief did not fit keeps the old cookie, which no longer counts.
    let compact = Native::start("compact", "s-1", &project.root);
    compact.direct(&project, &ledger)?;
    let failed = bridge.reply(compact, 64)?;
    ensure!(
        failed.items.is_empty() && failed.cookie == PullCookieUpdate::Keep,
        "{failed:?}"
    );
    assert_eq!(root.direct(&project, &ledger)?, line);
    assert_eq!(bridge.text(root)?, line);
    Ok(())
}

/// Why `hook lifecycle` and `hook search` must not share a tool event: both mark the grep
/// nudge in the session's state file, so the hint is printed only if `hook search` runs
/// first. Pull keeps its own mark in the cookie.
#[test]
fn hook_lifecycle_takes_the_nudge_from_hook_search_but_not_from_pull() -> Result<()> {
    let (project, _outside) = indexed()?;
    let mut pulled = request("claude", "PreToolUse", None, "s-1", &project.root);
    pulled["deadline_ms"] = 10_000.into();
    pulled["native"]["tool_name"] = "Bash".into();
    pulled["native"]["tool_input"] = json!({"command": "rg -n 'fn evaluate' src"});
    let native = pulled["native"].clone();
    let search = |state: &Path| -> Result<String> {
        let mut child = spawn_hook(&project, state, "search")?;
        feed(&mut child, &native)?;
        let output = child.wait_with_output()?;
        ensure!(output.status.success(), "hook search: {output:?}");
        Ok(String::from_utf8(output.stdout)?)
    };
    let lifecycle = |state: &Path| -> Result<()> {
        let mut child = spawn_hook(&project, state, "lifecycle")?;
        feed(&mut child, &native)?;
        silent(child)
    };

    let first = project.base.join("search-first");
    let searched = json!({"hook_event_name": "PreToolUse", "session_id": "s-1",
        "cwd": project.root, "tool_name": "mcp__agent-memory__memory_search",
        "tool_input": {"query": "evaluate"}});
    let mut child = spawn_hook(&project, &first, "lifecycle")?;
    feed(&mut child, &searched)?;
    silent(child)?;
    assert!(search(&first)?.contains("memory_search"));
    lifecycle(&first)?;
    // One grep, logged by both hooks.
    let misses = fs::read_to_string(first.join("agent-memory/hooks/misses.jsonl"))?;
    let kinds = misses
        .lines()
        .map(|line| Ok(serde_json::from_str::<Value>(line)?["kind"].clone()))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(kinds, ["nudge", "fallback"]);
    let second = project.base.join("lifecycle-first");
    lifecycle(&second)?;
    assert_eq!(search(&second)?, "");

    let mut child = spawn_hook(&project, &second, "bridge-pull")?;
    feed(&mut child, &pulled)?;
    ok_item(&answered(child, &pulled)?, Some("memory.nudge"), None)?;
    Ok(())
}

/// The documented upgrade of an old notes store: shadow names it without changing it,
/// `agent-memory brief` upgrades it after a backup, and shadow then answers.
#[test]
fn an_old_notes_store_is_named_by_shadow_and_upgraded_by_brief() -> Result<()> {
    let project = Project::new()?;
    let store = project.store();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&store)?;
    let old = rusqlite::Connection::open(&store)?;
    for schema in [
        include_str!("../../crates/agent-memory-core/src/notes/schema.sql"),
        include_str!("../../crates/agent-memory-core/src/notes/v2.sql"),
        include_str!("../../crates/agent-memory-core/src/notes/v3.sql"),
        include_str!("../../crates/agent-memory-core/src/notes/v4.sql"),
    ] {
        old.execute_batch(schema)?;
    }
    old.execute_batch(
        "PRAGMA application_id=1095585364; PRAGMA user_version=4;
         INSERT INTO notes(category,title,body,text_digest,created_at,updated_at,author_kind,
             author_uid,workspace,seq)
         VALUES('fact','Old fact','Synthetic.',x'00',1,1,'cli',0,'atlas',1);
         INSERT INTO note_fact(note_id) VALUES(1);",
    )?;
    drop(old);
    let version = || -> Result<i32> {
        let conn = rusqlite::Connection::open_with_flags(
            &store,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
    };
    let mut probe = request("claude", "UserPromptSubmit", None, "probe", &project.root);
    probe["mode"] = "shadow".into();
    let state = project.base.join("state");
    let before = fs::read(&store)?;
    denied(
        &pull(&project, "claude", &state, &probe)?,
        PullStatus::Unavailable,
        "notes_upgrade",
    )?;
    assert_eq!(version()?, 4);
    assert_eq!(fs::read(&store)?, before);

    let output = project.memory().args(["brief", "--counts"]).output()?;
    ensure!(output.status.success(), "brief: {output:?}");
    assert_eq!(version()?, notes::SCHEMA_VERSION);
    assert!(store.with_file_name("notes.sqlite.v4.bak").exists());
    ok_item(
        &pull(&project, "claude", &state, &probe)?,
        Some("memory.counts"),
        None,
    )?;
    Ok(())
}
