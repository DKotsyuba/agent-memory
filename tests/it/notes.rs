//! Agent notes end to end: a private resident, an MCP client and the `notes` CLI.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{execute, git, memory_bin};

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Identity variables of the agent running the tests must not leak into the fixture.
pub(super) const IDENTITY: &[&str] = &[
    "AGENT_RUN_LAUNCH_ID",
    "AGENT_RUN_AGENT_ID",
    "AGENT_RUN_EXECUTION_ID",
    "AGENT_BRIDGE_SESSION_ID",
    "BRIDGE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_SESSION_ID",
];

/// One MCP stdio client speaking JSON-RPC line by line.
pub(super) struct Client {
    _process: Process,
    input: std::process::ChildStdin,
    output: BufReader<std::process::ChildStdout>,
    id: u64,
}

impl Client {
    pub(super) fn start(command: &mut std::process::Command) -> Result<Self> {
        let mut process = Process(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let input = process
            .0
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdin"))?;
        let output = BufReader::new(
            process
                .0
                .stdout
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing stdout"))?,
        );
        let mut client = Self {
            _process: process,
            input,
            output,
            id: 0,
        };
        client.request(
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"notes-test","version":"1"}
            }),
        )?;
        writeln!(
            client.input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
        )?;
        Ok(client)
    }

    pub(super) fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let value = json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params});
        writeln!(self.input, "{value}")?;
        self.input.flush()?;
        let mut line = String::new();
        self.output.read_line(&mut line)?;
        let response: Value = serde_json::from_str(&line)?;
        ensure!(
            response["id"] == self.id,
            "out-of-order response {response}"
        );
        Ok(response)
    }

    /// Call a tool and return `(text, structuredContent)`, failing on a tool error.
    pub(super) fn call(&mut self, name: &str, arguments: Value) -> Result<(String, Value)> {
        let response = self.raw(name, arguments)?;
        ensure!(
            response["result"]["isError"] != true,
            "{name} failed: {response}"
        );
        Ok((
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            response["result"]["structuredContent"].clone(),
        ))
    }

    pub(super) fn raw(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
}

/// Wait until the resident has projected a note into the index.
fn projected(index: &Path, reference: &str, present: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let conn = Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM chunks WHERE ref=?",
            [reference],
            |row| row.get(0),
        )?;
        if (count > 0) == present {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "{reference} projection did not reach {present}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn note_ref(data: &Value) -> Result<String> {
    Ok(format!(
        "note-{}",
        data["id"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("missing id in {data}"))?
    ))
}

#[test]
fn notes_are_written_found_listed_superseded_forgotten_and_undone() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("atlas");
    fs::create_dir_all(root.join("src"))?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    fs::write(
        root.join("src/lib.rs"),
        "//! Upload helpers.\n\n/// Retry budget for flaky uploads.\npub fn upload_retry_budget(attempts: u32) -> u32 {\n    attempts.saturating_mul(3).min(12)\n}\n",
    )?;
    fs::write(
        root.join("README.md"),
        "# Atlas\n\nUploads retry with a budget.\n",
    )?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-q", "-m", "Add upload helpers"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let index = root.join(".agent-memory/index.sqlite");
    let mut server = Process(
        memory()
            .args(["serve", "--refresh-seconds", "1", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "notes resident did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut owner = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;
    let tools = owner.request("tools/list", json!({}))?;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    for name in [
        "memory_note_add",
        "memory_note_update",
        "memory_note_supersede",
        "memory_note_list",
        "memory_note_forget",
    ] {
        ensure!(names.contains(&name), "{name} missing from {names:?}");
    }

    // Several categories, one with a code anchor.
    let (text, gotcha) = owner.call(
        "memory_note_add",
        json!({
            "category":"gotcha",
            "title":"Upload retry budget caps at twelve attempts",
            "body":"upload_retry_budget silently clamps to 12, so raising attempts above 4 changes nothing.",
            "fields":{"severity":"med","workaround":"raise the cap in upload_retry_budget"},
            "links":[{"kind":"triggered_by","target":"atlas@origin/main:src/lib.rs:4-6"}],
            "labels":["uploads"]
        }),
    )?;
    ensure!(text.contains("note-"), "{text}");
    ensure!(gotcha["action"] == "added", "{gotcha}");
    ensure!(gotcha["quota"].is_null(), "the owner is exempt: {gotcha}");
    ensure!(
        gotcha["links"][0]["rev"]
            .as_str()
            .is_some_and(|rev| rev.len() == 40),
        "anchors pin a full revision: {gotcha}"
    );
    let gotcha_ref = note_ref(&gotcha)?;
    let (_, decision) = owner.call(
        "memory_note_add",
        json!({
            "category":"decision",
            "title":"Uploads use a fixed retry budget",
            "body":"We keep a fixed budget instead of exponential backoff to bound upload latency.",
            "fields":{"rationale":"bounded latency for interactive uploads"}
        }),
    )?;
    let decision_ref = note_ref(&decision)?;
    let (_, task) = owner.call(
        "memory_note_add",
        json!({
            "category":"task",
            "title":"Make the retry cap configurable",
            "body":"Expose the upload retry cap in the service config.",
            "fields":{"status":"in_progress","priority":"p1","assignee":"ag-test"}
        }),
    )?;
    let task_ref = note_ref(&task)?;
    let (_, todo) = owner.call(
        "memory_note_add",
        json!({
            "category":"todo","title":"Document retry budget","body":"README does not mention the retry clamp.",
            "author":{"agent_id":"ag-spoofed","launch_id":"00000000-0000-4000-8000-00000000beef"}
        }),
    )?;
    ensure!(todo["action"] == "added", "{todo}");
    // Attribution in tool arguments is dropped: the owner stays exempt and unspoofed.
    ensure!(todo["quota"].is_null(), "{todo}");
    let invalid = owner.raw(
        "memory_note_add",
        json!({"category":"rumor","title":"x","body":"y"}),
    )?;
    ensure!(invalid["result"]["isError"] == true, "{invalid}");
    ensure!(
        invalid["result"]["structuredContent"]["error"]["code"] == "note_invalid",
        "{invalid}"
    );

    // A write while another writer holds the index is not blocked; the fresh lane finds it.
    let mut lock = Connection::open(&index)?;
    lock.busy_timeout(Duration::from_secs(1))?;
    let held = lock.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let started = Instant::now();
    let (_, fact) = owner.call(
        "memory_note_add",
        json!({
            "category":"fact",
            "title":"Zephyrine uploads go through the retry budget",
            "body":"The zephyrine importer calls upload_retry_budget for each batch."
        }),
    )?;
    let elapsed = started.elapsed();
    ensure!(
        elapsed < Duration::from_secs(2),
        "note write waited for the index lock: {elapsed:?}"
    );
    let fact_ref = note_ref(&fact)?;
    let (page, _) = owner.call("memory_search", json!({"query":"zephyrine importer"}))?;
    ensure!(
        page.contains(&fact_ref),
        "fresh lane missed {fact_ref}: {page}"
    );
    let (status, _) = owner.call("memory_status", json!({}))?;
    ensure!(status.contains("5 live"), "{status}");
    ensure!(status.contains("pending projection"), "{status}");
    held.rollback()?;
    drop(lock);
    projected(&index, &fact_ref, true)?;
    projected(&index, &gotcha_ref, true)?;
    let (page, _) = owner.call("memory_search", json!({"query":"zephyrine importer"}))?;
    ensure!(
        page.contains(&fact_ref),
        "projection missed {fact_ref}: {page}"
    );
    ensure!(page.contains("[note:fact]"), "{page}");

    // A repo facet naming no member repository says so before the results, once per repo.
    let (page, _) = owner.call(
        "memory_search",
        json!({"query":"upload retry","facets":[
            {"query":"retry budget","repo":"zephyr"},
            {"query":"retry clamp","repo":"zephyr"},
            {"query":"upload latency","repo":"nimbus"}
        ]}),
    )?;
    ensure!(
        page.starts_with(
            "Unknown repository `zephyr` in workspace atlas. Repositories: atlas.\n\
             Unknown repository `nimbus` in workspace atlas. Repositories: atlas.\n"
        ),
        "{page}"
    );
    ensure!(
        page.matches("Unknown repository `zephyr`").count() == 1,
        "{page}"
    );
    // A member repository is not called out.
    let (page, _) = owner.call(
        "memory_search",
        json!({"query":"upload retry","facets":[{"query":"retry budget","repo":"atlas"}]}),
    )?;
    ensure!(!page.contains("Unknown repository"), "{page}");

    // Code pages mention notes attached to the shown code unless the note is a seed itself.
    let (page, _) = owner.call("memory_search", json!({"query":"saturating_mul"}))?;
    ensure!(
        page.contains("Notes on shown code") && page.contains(&gotcha_ref),
        "missing note footer: {page}"
    );
    ensure!(
        !page.contains(&format!("[note:gotcha] {gotcha_ref}")),
        "{page}"
    );
    let (shown, _) = owner.call("memory_show", json!({"reference":gotcha_ref}))?;
    ensure!(
        shown.contains("gotcha") && shown.contains("triggered_by"),
        "{shown}"
    );

    // Lists per category and by task status.
    let (_, tasks) = owner.call(
        "memory_note_list",
        json!({"category":"task","status":"in_progress"}),
    )?;
    ensure!(tasks["total"] == 1, "{tasks}");
    ensure!(tasks["items"][0]["id"] == task_ref, "{tasks}");
    let (_, open) = owner.call(
        "memory_note_list",
        json!({"category":"task","status":"open"}),
    )?;
    ensure!(open["total"] == 0, "{open}");
    let (listed, gotchas) = owner.call("memory_note_list", json!({"category":"gotcha"}))?;
    ensure!(
        gotchas["total"] == 1 && listed.contains(&gotcha_ref),
        "{listed}"
    );

    // Supersede replaces the decision; the old one leaves the live list.
    let (_, replaced) = owner.call(
        "memory_note_supersede",
        json!({
            "id":decision_ref,
            "title":"Uploads use exponential backoff within the retry budget",
            "body":"Backoff now grows exponentially, still capped by the retry budget.",
            "reason":"latency measurements favored backoff"
        }),
    )?;
    ensure!(replaced["action"] == "superseded", "{replaced}");
    ensure!(
        replaced["replaced"].as_i64().map(|id| format!("note-{id}")) == Some(decision_ref.clone()),
        "{replaced}"
    );
    let (_, decisions) = owner.call("memory_note_list", json!({"category":"decision"}))?;
    ensure!(decisions["total"] == 1, "{decisions}");
    ensure!(decisions["items"][0]["id"] != decision_ref, "{decisions}");
    let (_, old) = owner.call(
        "memory_note_list",
        json!({"category":"decision","state":"superseded"}),
    )?;
    ensure!(old["items"][0]["id"] == decision_ref, "{old}");

    // Forget hides the note at once; CLI undo restores it.
    let (_, forgotten) = owner.call(
        "memory_note_forget",
        json!({"id":fact_ref,"reason":"importer was removed"}),
    )?;
    let batch = forgotten["batch"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing batch"))?
        .to_owned();
    let (page, _) = owner.call("memory_search", json!({"query":"zephyrine importer"}))?;
    ensure!(
        !page.contains(&fact_ref),
        "forgotten note still found: {page}"
    );
    projected(&index, &fact_ref, false)?;
    let journal = execute(memory().args(["notes", "journal", "--note"]).arg(&fact_ref))?;
    let journal = String::from_utf8_lossy(&journal.stdout).into_owned();
    ensure!(
        journal.contains("forget") && journal.contains(&batch),
        "{journal}"
    );
    let undo = execute(memory().args(["notes", "undo"]).arg(&batch))?;
    let undo = String::from_utf8_lossy(&undo.stdout).into_owned();
    ensure!(undo.contains(&fact_ref), "{undo}");
    projected(&index, &fact_ref, true)?;
    let (page, _) = owner.call("memory_search", json!({"query":"zephyrine importer"}))?;
    ensure!(
        page.contains(&fact_ref),
        "undo did not restore {fact_ref}: {page}"
    );
    let listed = execute(memory().args(["notes", "list", "--category", "fact"]))?;
    ensure!(
        String::from_utf8_lossy(&listed.stdout).contains(&fact_ref),
        "CLI list"
    );

    // A Run-launched agent is attributed and quota-limited even under the owner's UID.
    let mut agent = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket)
            .env(
                "AGENT_RUN_LAUNCH_ID",
                "00000000-0000-4000-8000-000000000001",
            ),
    )?;
    let (_, howto) = agent.call(
        "memory_note_add",
        json!({
            "category":"howto",
            "title":"Rebuild the upload index",
            "body":"Run the build with --bm25 to refresh the upload index locally.",
            "fields":{"command":"agent-memory build --bm25"},
            "state":"unverified"
        }),
    )?;
    ensure!(howto["quota"]["used"] == 1, "{howto}");
    ensure!(howto["state"] == "unverified", "{howto}");
    let (_, mine) = owner.call(
        "memory_note_list",
        json!({"category":"howto","state":"unverified"}),
    )?;
    ensure!(mine["total"] == 1, "{mine}");
    // A structured experiment moves through MCP validation, persistence and list rendering.
    let (_, experiment) = owner.call(
        "memory_note_add",
        json!({
            "category":"experiment",
            "title":"Synthetic replay",
            "body":"Local replay fixture",
            "links":[{"kind":"run","target":fact_ref}],
            "fields":{
                "subject":"stop-execution",
                "hypothesis":"The price replay yields a positive return",
                "code_version":"replay-1.0.0",
                "dataset_id":"ticks",
                "dataset_version":"ticks-13",
                "period_start":"2026-01-01",
                "period_end":"2026-02-01",
                "methodology":"Replay against recorded bid and ask",
                "parameters":{"stop_window":24},
                "metrics":{"net_return":{"value":4.0,"unit":"R","source":fact_ref,"cost_basis":"after_costs"}},
                "limitations":"Synthetic sample",
                "verdict":"Positive measured return",
                "market_regime":"sideways",
                "cost_model":"Fee 1 bp each side"
            }
        }),
    )?;
    let experiment_ref = note_ref(&experiment)?;
    let (page, runs) = owner.call(
        "memory_note_list",
        json!({"experiment":{
            "market_regime":"sideways",
            "metric":{"name":"net_return","unit":"R","min_exclusive":0,"after_costs":true}
        }}),
    )?;
    ensure!(runs["total"] == 1, "{runs}");
    ensure!(runs["items"][0]["id"] == experiment_ref, "{runs}");
    ensure!(runs["items"][0]["metric"]["source"] == fact_ref, "{runs}");
    ensure!(
        page.contains("sideways") && page.contains("4 R") && page.contains(&fact_ref),
        "{page}"
    );
    let (shown, _) = owner.call("memory_show", json!({"reference":experiment_ref}))?;
    ensure!(shown.contains("metrics: {\"net_return\""), "{shown}");
    Ok(())
}

/// Poll a tool until its text satisfies `done`.
fn wait_for(
    client: &mut Client,
    name: &str,
    arguments: &Value,
    what: &str,
    done: impl Fn(&str, &Value) -> bool,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (text, data) = client.call(name, arguments.clone())?;
        if done(&text, &data) {
            return Ok(text);
        }
        ensure!(Instant::now() < deadline, "{what}: {text}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn an_edit_to_an_anchored_function_flags_its_note_within_one_refresh() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("atlas");
    fs::create_dir_all(root.join("src"))?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    let source = "//! Upload helpers.\n\n/// Retry budget for flaky uploads.\npub fn upload_retry_budget(attempts: u32) -> u32 {\n    attempts.saturating_mul(3).min(12)\n}\n";
    fs::write(root.join("src/lib.rs"), source)?;
    let commit = |message: &str| -> Result<()> {
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-q", "-m", message])?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(())
    };
    git(&root, &["init", "-q", "-b", "main"])?;
    commit("Add upload helpers")?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let mut server = Process(
        memory()
            .args(["serve", "--refresh-seconds", "1", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "notes resident did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut owner = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;
    let (_, gotcha) = owner.call(
        "memory_note_add",
        json!({
            "category":"gotcha",
            "title":"Upload retry budget caps at twelve attempts",
            "body":"upload_retry_budget clamps to 12.",
            "links":[{"kind":"triggered_by","target":"atlas@origin/main:src/lib.rs:4-6"}]
        }),
    )?;
    let id = note_ref(&gotcha)?;
    let show = json!({"reference":id});

    // Lines inserted above the function: the anchor moves with it and the note stays fresh.
    fs::write(root.join("src/lib.rs"), format!("// header\n\n{source}"))?;
    commit("Add a header")?;
    let shown = wait_for(
        &mut owner,
        "memory_show",
        &show,
        "anchor not re-pointed",
        |text, _| text.contains("src/lib.rs:6-8") && text.contains("(moved)"),
    )?;
    ensure!(!shown.contains("STALE"), "{shown}");

    // A real edit of the function body flags the note in one refresh.
    fs::write(
        root.join("src/lib.rs"),
        format!("// header\n\n{}", source.replace("min(12)", "min(16)")),
    )?;
    commit("Raise the cap")?;
    let stale = json!({"state":"stale"});
    wait_for(
        &mut owner,
        "memory_note_list",
        &stale,
        "note not flagged",
        |_, data| data["total"] == 1,
    )?;
    let (listed, data) = owner.call("memory_note_list", stale.clone())?;
    ensure!(data["items"][0]["id"] == id.as_str(), "{data}");
    ensure!(listed.contains("STALE "), "{listed}");
    let (shown, _) = owner.call("memory_show", show.clone())?;
    ensure!(
        shown.contains("STALE symbol-changed") && shown.contains("(stale)"),
        "{shown}"
    );
    let (page, _) = owner.call(
        "memory_search",
        json!({"query":"upload retry budget caps twelve attempts"}),
    )?;
    ensure!(
        page.contains(&id) && page.contains("STALE"),
        "search shows the stale label: {page}"
    );
    let journal = execute(memory().args(["notes", "journal", "--note"]).arg(&id))?;
    let journal = String::from_utf8_lossy(&journal.stdout).into_owned();
    ensure!(journal.contains("stale"), "{journal}");

    // Re-anchoring through update clears the flag.
    let (_, updated) = owner.call(
        "memory_note_update",
        json!({
            "id":id,
            "add_links":[{"kind":"triggered_by","target":"atlas@origin/main:src/lib.rs:6-8"}]
        }),
    )?;
    ensure!(updated["action"] == "updated", "{updated}");
    let (_, data) = owner.call("memory_note_list", stale)?;
    ensure!(data["total"] == 0, "{data}");
    let (shown, _) = owner.call("memory_show", show)?;
    ensure!(
        !shown.contains("STALE") && shown.contains("(fresh)"),
        "{shown}"
    );
    Ok(())
}

/// The names a client sees in `tools/list`.
fn tool_names(client: &mut Client) -> Result<Vec<String>> {
    let tools = client.request("tools/list", json!({}))?;
    Ok(tools["result"]["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

/// The structured error code of a refused tool call.
fn refused(client: &mut Client, name: &str, arguments: Value) -> Result<String> {
    let response = client.raw(name, arguments)?;
    ensure!(
        response["result"]["isError"] == true,
        "{name} should fail: {response}"
    );
    Ok(response["result"]["structuredContent"]["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// Phase 3 on the memory side: a seeded workspace with planted duplicates, a stale note and
/// a wrong claim is vacuumed through the vacuum MCP profile by a scripted agent within its
/// budget; duplicates merge, the doubtful claim lands in unverified, the confirmed note is
/// refused, the digest reports the queue once, and one owner undo restores everything.
#[test]
fn a_scripted_vacuum_agent_tidies_notes_within_budget_and_one_undo_restores_them() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("atlas");
    fs::create_dir_all(root.join("src"))?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(
        &service,
        "[notes.vacuum]\nmin_work = 3\nmax_actions = 3\nmax_minutes = 10\n",
    )?;
    let source = "//! Upload helpers.\n\n/// Retry budget for flaky uploads.\npub fn upload_retry_budget(attempts: u32) -> u32 {\n    attempts.saturating_mul(3).min(12)\n}\n";
    fs::write(root.join("src/lib.rs"), source)?;
    let commit = |message: &str| -> Result<()> {
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-q", "-m", message])?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(())
    };
    git(&root, &["init", "-q", "-b", "main"])?;
    commit("Add upload helpers")?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let mut server = Process(
        memory()
            .args(["serve", "--refresh-seconds", "1", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "notes resident did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut owner = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;
    let names = tool_names(&mut owner)?;
    for name in ["memory_note_review", "memory_note_undo"] {
        ensure!(names.iter().any(|n| n == name), "{name} missing: {names:?}");
    }
    for name in ["memory_note_merge", "memory_note_triage"] {
        ensure!(!names.iter().any(|n| n == name), "{name} is vacuum-only");
    }
    let add = |client: &mut Client, arguments: Value| -> Result<String> {
        note_ref(&client.call("memory_note_add", arguments)?.1)
    };
    // Seed: two near duplicates, a doubtful claim, a confirmed convention, a stale gotcha.
    let dup_a = add(
        &mut owner,
        json!({"category":"fact","title":"Upload retries are capped at twelve",
               "body":"upload_retry_budget never returns more than 12 attempts."}),
    )?;
    let dup_b = add(
        &mut owner,
        json!({"category":"fact","title":"Twelve is the upload retry ceiling",
               "body":"The retry budget for uploads tops out at 12."}),
    )?;
    let wrong = add(
        &mut owner,
        json!({"category":"fact","title":"Uploads never retry",
               "body":"Upload failures are returned at once without retries."}),
    )?;
    let confirmed = add(
        &mut owner,
        json!({"category":"convention","title":"Helpers saturate instead of overflowing",
               "body":"Arithmetic in helpers uses saturating operations."}),
    )?;
    let stale = add(
        &mut owner,
        json!({"category":"gotcha","title":"The retry cap hides larger attempt counts",
               "body":"Raising attempts above 4 changes nothing because of the cap.",
               "links":[{"kind":"triggered_by","target":"atlas@origin/main:src/lib.rs:4-6"}]}),
    )?;
    let (_, review) = owner.call(
        "memory_note_review",
        json!({"id":confirmed,"action":"confirm","reason":"owner checked"}),
    )?;
    ensure!(review["action"] == "confirmed", "{review}");
    let response = owner.raw("memory_note_merge", json!({}))?;
    ensure!(
        response["error"].is_object(),
        "vacuum tools are not offered outside the profile: {response}"
    );
    // A comment-only edit inside the function flags the gotcha.
    fs::write(
        root.join("src/lib.rs"),
        source.replace("min(12)", "min(12) // cap"),
    )?;
    commit("Comment the cap")?;
    wait_for(
        &mut owner,
        "memory_note_list",
        &json!({"state":"stale"}),
        "note not flagged",
        |_, data| data["total"] == 1,
    )?;
    let before = owner
        .call("memory_note_list", json!({"state":"all","limit":20}))?
        .1;

    // The launcher: plan, then open the batch.
    let notes_json = |args: &[&str]| -> Result<Value> {
        let output = execute(
            memory()
                .arg("--json")
                .arg("notes")
                .args(args)
                .arg("--socket")
                .arg(&socket),
        )?;
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let plan = notes_json(&["vacuum", "plan"])?;
    ensure!(plan["due"] == true && plan["batch_id"].is_null(), "{plan}");
    let plan = notes_json(&["vacuum", "apply"])?;
    let batch = plan["batch_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no batch: {plan}"))?
        .to_owned();
    ensure!(
        plan["max_actions"] == 3 && plan["model"] == "claude-haiku-5-5",
        "{plan}"
    );
    let brief = plan["brief"].as_str().unwrap_or_default();
    for id in [&dup_a, &dup_b, &wrong, &stale] {
        ensure!(
            brief.contains(id.as_str()),
            "{id} missing from the brief: {brief}"
        );
    }
    let args: Vec<String> = serde_json::from_value(plan["mcp_args"].clone())?;
    ensure!(args.contains(&batch), "{args:?}");
    let again = notes_json(&["vacuum", "apply"])?;
    ensure!(again["due"] == false, "one open batch: {again}");

    // The scripted vacuum agent, started the way Run starts it.
    let mut agent = Client::start(
        memory()
            .args(&args)
            .arg("--structured")
            .arg("--socket")
            .arg(&socket)
            .env("AGENT_RUN_AGENT_ID", "ag-20261210-000000-vacuum0001"),
    )?;
    let names = tool_names(&mut agent)?;
    for name in [
        "memory_note_merge",
        "memory_note_triage",
        "memory_note_update",
        "memory_show",
    ] {
        ensure!(names.iter().any(|n| n == name), "{name} missing: {names:?}");
    }
    for name in [
        "memory_note_add",
        "memory_note_forget",
        "memory_note_undo",
        "memory_note_review",
    ] {
        ensure!(
            !names.iter().any(|n| n == name),
            "{name} offered to the vacuum"
        );
    }
    let (_, merged) = agent.call(
        "memory_note_merge",
        json!({"survivor":dup_a,"ids":[dup_b],"title":"Upload retries are capped at twelve",
               "body":"upload_retry_budget never returns more than 12 attempts, however many are asked for.",
               "reason":"same claim"}),
    )?;
    ensure!(
        merged["action"] == "merged" && merged["batch"] == batch.as_str(),
        "{merged}"
    );
    // `--batch open`, the fixed arguments of a Run MCP catalog entry, joins the open batch;
    // once the batch is bound to a Run execution no other execution may join it.
    let open_args: Vec<String> = args
        .iter()
        .map(|arg| {
            if *arg == batch {
                "open".to_owned()
            } else {
                arg.clone()
            }
        })
        .collect();
    let open_agent = |id: &str| {
        Client::start(
            memory()
                .args(&open_args)
                .arg("--structured")
                .arg("--socket")
                .arg(&socket)
                .env("AGENT_RUN_AGENT_ID", id),
        )
    };
    let mut intruder = open_agent("ag-20261210-000000-intruder01")?;
    ensure!(
        refused(
            &mut intruder,
            "memory_note_triage",
            json!({"id":stale,"action":"unstale","reason":"only a comment changed"})
        )? == "note_forbidden",
        "another execution may not join the bound batch"
    );
    let mut opened = open_agent("ag-20261210-000000-vacuum0001")?;
    let (_, moved) = opened.call(
        "memory_note_triage",
        json!({"id":wrong,"action":"move_unverified","reason":"upload_retry_budget shows retries exist"}),
    )?;
    ensure!(
        moved["batch"] == batch.as_str(),
        "joined the open batch: {moved}"
    );
    ensure!(moved["state"] == "unverified", "{moved}");
    ensure!(
        refused(
            &mut agent,
            "memory_note_update",
            json!({"id":confirmed,"body":"Rewritten.","reason":"tighter"})
        )? == "note_forbidden",
        "confirmed notes are protected"
    );
    ensure!(
        refused(
            &mut agent,
            "memory_note_triage",
            json!({"id":wrong,"action":"forget","reason":"wrong"})
        )? == "note_forbidden",
        "forget needs a §10.4 case"
    );
    ensure!(
        refused(
            &mut agent,
            "memory_note_update",
            json!({"id":stale,"add_labels":["uploads"]})
        )? == "note_invalid",
        "a vacuum change needs a reason"
    );
    let (_, unstaled) = agent.call(
        "memory_note_triage",
        json!({"id":stale,"action":"unstale","reason":"only a comment changed"}),
    )?;
    ensure!(unstaled["state"] == "active", "{unstaled}");
    ensure!(
        refused(
            &mut agent,
            "memory_note_update",
            json!({"id":stale,"add_labels":["uploads"],"reason":"label"})
        )? == "note_forbidden",
        "the budget of 3 actions is used"
    );
    let (_, list) = owner.call("memory_note_list", json!({"state":"stale"}))?;
    ensure!(list["total"] == 0, "unstaled: {list}");

    // Run closes the batch; its execution is the excluded Run report.
    let closed = notes_json(&["vacuum", "close", &batch])?;
    ensure!(
        closed["execution_id"] == "ag-20261210-000000-vacuum0001",
        "{closed}"
    );
    let summary = closed["summary"].as_str().unwrap_or_default();
    ensure!(
        summary.contains("2 merge")
            && summary.contains("1 move_unverified")
            && summary.contains("3/3 actions"),
        "{summary}"
    );
    let digest = notes_json(&["review-digest"])?;
    ensure!(
        digest["kind"] == "agent-memory/notes-review"
            && digest["unverified"] == 1
            && digest["notify"] == true
            && digest["batch"] == batch.as_str()
            && digest["sample"][0]["id"] == wrong.as_str(),
        "{digest}"
    );
    let acked = notes_json(&[
        "review-digest",
        "--ack",
        digest["digest"].as_str().unwrap_or_default(),
    ])?;
    ensure!(acked["notify"] == false, "{acked}");
    ensure!(
        notes_json(&["review-digest"])?["notify"] == false,
        "acknowledged"
    );

    // One owner undo of the vacuum batch restores every note.
    let (_, undone) = owner.call("memory_note_undo", json!({"batch":batch}))?;
    ensure!(
        undone["conflicts"].as_array().is_some_and(Vec::is_empty),
        "{undone}"
    );
    let after = owner
        .call("memory_note_list", json!({"state":"all","limit":20}))?
        .1;
    let view = |page: &Value| -> Vec<(Value, Value, Value)> {
        page["items"]
            .as_array()
            .map(|items| {
                let mut rows: Vec<_> = items
                    .iter()
                    .map(|item| {
                        (
                            item["id"].clone(),
                            item["state"].clone(),
                            item["title"].clone(),
                        )
                    })
                    .collect();
                rows.sort_by_key(|row| row.0.to_string());
                rows
            })
            .unwrap_or_default()
    };
    ensure!(view(&after) == view(&before), "{after}\nvs\n{before}");
    let (_, list) = owner.call("memory_note_list", json!({"state":"stale"}))?;
    ensure!(list["total"] == 1, "the gotcha is stale again: {list}");
    let refused_plan = execute(
        memory()
            .args(["notes", "vacuum", "close", "b-unknown", "--socket"])
            .arg(&socket),
    );
    ensure!(refused_plan.is_err(), "unknown batch is refused");
    let notes = Connection::open_with_flags(
        root.join(".agent-memory/notes.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let execution: String = notes.query_row(
        "SELECT execution_id FROM vacuum_batches WHERE batch_id=?",
        [&batch],
        |r| r.get(0),
    )?;
    ensure!(execution == "ag-20261210-000000-vacuum0001");
    Ok(())
}

/// One NDJSON request to a resident socket and its parsed response.
fn socket_call(socket: &Path, request: &Value) -> Result<Value> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// A stand-in resident answering by method: `status` as a newer release, `search` as a
/// release before the version handshake, `note_add` with a refusal.
fn fake_resident(socket: &Path) -> Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(socket)?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            let response = match request["method"].as_str() {
                Some("status") => {
                    json!({"version":1,"result":{"text":"Workspace x\n","cursor":null,"service":"99.0.0"}})
                }
                Some("search") => json!({"version":1,"result":{"text":"old page\n","cursor":null}}),
                _ => json!({"version":1,"error":"request_unavailable"}),
            };
            let _ = writeln!(stream, "{response}");
        }
    });
    Ok(())
}

/// 0.8.11 agent feedback end to end: decisions link to repository files, tracker ids are
/// unique, listed exactly and found by search, every reply names a version mismatch, an
/// MCP older than the handshake is told so by the resident, and a read-only fallback says why.
#[test]
fn versions_fallback_reasons_file_links_and_external_ids() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("atlas");
    fs::create_dir_all(root.join("docs/adr"))?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    fs::write(
        root.join("docs/adr/0001-export.md"),
        "# ADR 1: Export format\n\nExports use CSV because every consumer reads it.\n",
    )?;
    fs::write(root.join("README.md"), "# Atlas\n\nExports data as CSV.\n")?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-q", "-m", "Add export ADR"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;

    // No resident: reads come from the local index and say why; writes say why they fail.
    let mut alone = Client::start(memory().args(["mcp", "--socket"]).arg(&socket))?;
    let (page, _) = alone.call("memory_search", json!({"query":"export format"}))?;
    ensure!(
        page.starts_with(&format!(
            "Read-only fallback: no agent-memory resident listens at {}",
            socket.display()
        )),
        "{page}"
    );
    let refused = alone.raw(
        "memory_note_add",
        json!({"category":"fact","title":"t","body":"b"}),
    )?;
    let text = refused["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    ensure!(refused["result"]["isError"] == true, "{refused}");
    ensure!(
        text.starts_with("Read-only fallback: no agent-memory resident listens at")
            && text.contains("\nNote writes need the agent-memory resident"),
        "{text}"
    );
    drop(alone);

    let mut server = Process(
        memory()
            .args(["serve", "--refresh-seconds", "60", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "resident did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut owner = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;

    // A decision links to its ADR file and a README span.
    let (text, decision) = owner.call(
        "memory_note_add",
        json!({
            "category":"decision",
            "title":"Exports use CSV",
            "body":"CSV is the export format; every consumer reads it.",
            "links":[
                {"kind":"decided_in","target":"atlas@origin/main:docs/adr/0001-export.md"},
                {"kind":"see","target":"atlas@origin/main:README.md:3-3"}
            ]
        }),
    )?;
    ensure!(!text.contains("outdated"), "{text}");
    ensure!(decision["links"][0]["target_type"] == "file", "{decision}");
    ensure!(decision["links"][1]["target_type"] == "code", "{decision}");
    ensure!(
        decision["links"][0]["anchor_digest"].is_string(),
        "{decision}"
    );

    // Tracker ids: stored, unique among live notes, listed exactly, found by search.
    let (_, task) = owner.call(
        "memory_note_add",
        json!({
            "category":"task","title":"Ship the CSV export","body":"Wire the exporter.",
            "external_id":"AB-225","fields":{"status":"open"}
        }),
    )?;
    let task_ref = note_ref(&task)?;
    let second = owner.raw(
        "memory_note_add",
        json!({"category":"task","title":"Export again","body":"Same issue.","external_id":"ab-225"}),
    )?;
    ensure!(second["result"]["isError"] == true, "{second}");
    let text = second["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    ensure!(
        text.starts_with(&format!(
            "note_conflict: external_id: live {task_ref} already has this external_id"
        )),
        "{text}"
    );
    let (listed, list) = owner.call("memory_note_list", json!({"external_id":"ab-225"}))?;
    ensure!(
        list["total"] == 1 && list["items"][0]["id"] == task_ref,
        "{list}"
    );
    ensure!(listed.contains("· AB-225 ·"), "{listed}");
    let (page, _) = owner.call("memory_search", json!({"query":"AB-225"}))?;
    ensure!(
        page.starts_with(&format!(
            "External id AB-225: {task_ref} task · open · Ship the CSV export"
        )),
        "{page}"
    );

    // The resident reports its version on every result page.
    let version = env!("CARGO_PKG_VERSION");
    let status = socket_call(
        &socket,
        &json!({"version":1,"selection":{"workspace":"atlas"},"cursor":null,
                "client":version,"method":"status"}),
    )?;
    ensure!(status["result"]["service"] == version, "{status}");
    // An MCP older than the handshake (no client version) is told so on its note writes.
    let old = socket_call(
        &socket,
        &json!({"version":1,"selection":{"workspace":"atlas"},"cursor":null,
                "method":"note_add","arguments":{"category":"fact","title":"Old client",
                "body":"Written by an MCP before 0.8.11.","author":{"client":"old/1"}}}),
    )?;
    let text = old["result"]["text"].as_str().unwrap_or_default();
    ensure!(
        text.starts_with(&format!(
            "agent-memory MCP is outdated (client older than 0.8.11, service {version}): restart the MCP server or the session\n"
        )),
        "{old}"
    );
    drop(owner);
    drop(server);

    // Against another release every reply names the mismatch, errors included.
    let fake_dir = temp.path().join("fake");
    fs::create_dir(&fake_dir)?;
    fs::set_permissions(&fake_dir, fs::Permissions::from_mode(0o700))?;
    let fake = fake_dir.join("s");
    fake_resident(&fake)?;
    let mut stale = Client::start(memory().args(["mcp", "--socket"]).arg(&fake))?;
    let refused = stale.raw(
        "memory_note_add",
        json!({"category":"fact","title":"t","body":"b"}),
    )?;
    let text = refused["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    ensure!(
        text.starts_with(&format!(
            "agent-memory MCP is outdated (client {version}, service 99.0.0): restart the MCP server or the session\n"
        )),
        "{refused}"
    );
    let (page, _) = stale.call("memory_search", json!({"query":"export"}))?;
    ensure!(
        page.starts_with(&format!(
            "agent-memory service is outdated (client {version}, service older than 0.8.11): restart the agent-memory service, then retry\nold page"
        )),
        "{page}"
    );
    Ok(())
}

/// Documents end to end: a large Markdown document is written through MCP with `mem:` links,
/// searched as `note-N#slug` after projection completes, read whole and by section,
/// edited by section, listed as a backlink, and read through the Hub socket methods.
#[test]
fn documents_are_written_found_by_section_and_read_by_the_hub() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("atlas");
    fs::create_dir_all(root.join("src"))?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    fs::write(
        root.join("src/lib.rs"),
        "//! Upload helpers.\n\n/// Retry budget for flaky uploads.\npub fn upload_retry_budget(attempts: u32) -> u32 {\n    attempts.saturating_mul(3).min(12)\n}\n",
    )?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-q", "-m", "Add upload helpers"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let index = root.join(".agent-memory/index.sqlite");
    let _server = Process(
        memory()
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
    let mut client = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;
    let (_, fact) = client.call(
        "memory_note_add",
        json!({"category":"fact","title":"Uploads clamp at twelve","body":"upload_retry_budget clamps to 12."}),
    )?;
    let fact_ref = note_ref(&fact)?;
    let refusal = client.raw(
        "memory_note_add",
        json!({"category":"document","title":"Broken","body":"See [gone](mem:note-999).",
               "fields":{"doc_kind":"plan","summary":"s"}}),
    )?;
    ensure!(
        refusal["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(
                "note_unresolved_ref: body: link [gone](mem:note-999) on line 1: note-999 does not exist"
            )),
        "{refusal}"
    );
    // About 60 KB: larger than the classic 64 KiB frame once JSON-escaped with quotes.
    let filler = "Filler \"quoted\" prose for the appendix.\n".repeat(1500);
    let body = format!(
        "Intro.\n\n# Background\n\nThe [budget](mem:atlas@origin/main:src/lib.rs:4-6) clamps; see [fact](mem:{fact_ref}) and [docs](https://example.org/retry).\n\n## Wombat rollout\n\nThe wombat importer adopts the clamp in phase two.\n\n# Appendix\n\n{filler}"
    );
    ensure!(body.len() > 60_000 && body.len() < 65_536, "{}", body.len());
    let (text, doc) = client.call(
        "memory_note_add",
        json!({"category":"document","title":"Upload retry plan","body":body,
               "fields":{"doc_kind":"plan","status":"current","summary":"How uploads adopt the retry clamp."}}),
    )?;
    ensure!(doc["action"] == "added", "{text}");
    ensure!(
        text.contains("body links: 2 mem: (checked), 1 web"),
        "{text}"
    );
    let doc_ref = note_ref(&doc)?;
    let section = format!("{doc_ref}#wombat-rollout");
    projected(&index, &section, true)?;
    let search_section = |client: &mut Client| {
        // Index chunks commit before the notes store marks them projected.
        // Until then search substitutes the base note for its sections.
        // The status line includes documents, which notes_summary excludes.
        wait_for(
            client,
            "memory_status",
            &json!({}),
            "document projection still pending",
            |_, data| {
                data["notes"].as_str().is_some_and(|line| {
                    line.contains("document 1") && !line.contains("pending projection")
                })
            },
        )?;
        client.call("memory_search", json!({"query":"wombat importer rollout"}))
    };
    let (page, _) = search_section(&mut client)?;
    ensure!(
        page.contains(&format!(
            "[note:document] {section} Upload retry plan — Background › Wombat rollout"
        )),
        "{page}"
    );
    let (shown, _) = client.call("memory_show", json!({"reference": section}))?;
    ensure!(
        shown.contains("path: Background › Wombat rollout"),
        "{shown}"
    );
    ensure!(shown.contains("phase two"), "{shown}");
    let (whole, _) = client.call("memory_show", json!({"reference": doc_ref}))?;
    ensure!(
        whole.contains("summary: How uploads adopt the retry clamp."),
        "{whole}"
    );
    ensure!(whole.contains("#wombat-rollout Wombat rollout"), "{whole}");
    ensure!(
        whole.contains("Next cursor: "),
        "a long document pages: {whole}"
    );
    let (linked, _) = client.call("memory_show", json!({"reference": fact_ref}))?;
    ensure!(
        linked.contains(&format!(
            "Linked from: {doc_ref} document \"Upload retry plan\""
        )),
        "{linked}"
    );
    let (updated, _) = client.call(
        "memory_note_update",
        json!({"id": doc_ref, "section": "wombat-rollout", "append": "Owner signed off."}),
    )?;
    ensure!(updated.contains("rev 2"), "{updated}");

    let call = |method: &str, arguments: Value| {
        socket_call(
            &socket,
            &json!({"version":1,"selection":{"workspace":"atlas"},"method":method,"arguments":arguments}),
        )
    };
    let listed = call("document_list", json!({"kind":"plan","status":"current"}))?;
    ensure!(
        listed["result"]["data"]["items"][0]["id"] == doc_ref.as_str(),
        "{listed}"
    );
    let got = call("document_get", json!({"id": doc_ref}))?;
    let data = &got["result"]["data"];
    ensure!(
        data["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("Owner signed off.") && m.len() > 60_000),
        "{got}"
    );
    ensure!(
        data["outline"].as_array().map(Vec::len) == Some(3),
        "{data}"
    );
    ensure!(
        data["revisions"].as_array().map(Vec::len) == Some(2),
        "{data}"
    );
    ensure!(
        data["links"].as_array().is_some_and(|links| links
            .iter()
            .any(|l| l["kind"] == "source" && l["label"] == "docs")),
        "{data}"
    );
    let first = call("document_revision", json!({"id": doc_ref, "revision": 1}))?;
    ensure!(
        first["result"]["data"]["markdown"]
            .as_str()
            .is_some_and(|m| !m.contains("Owner signed off.")),
        "{first}"
    );
    let (_, sections) = client.call(
        "memory_show_batch",
        json!({"refs":[section, format!("{doc_ref}#appendix")], "budget":131072}),
    )?;
    let content = sections["content"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing section text"))?;
    ensure!(
        sections["complete"] == true
            && sections["items"][0]["revision"] == 2
            && sections["items"][1]["revision"] == 2
            && matches!((content.find("Owner signed off."), content.find("Filler ")),
                (Some(rollout), Some(appendix)) if rollout < appendix),
        "ordered sections did not fit the requested budget"
    );

    let add_batch = json!({"idempotency_key":"rollout-import","items":[
        {"key":"next","note":{"category":"fact","title":"Rollout milestone","body":"Milestone reported."}}
    ]});
    let (_, added) = client.call("memory_note_add_batch", add_batch.clone())?;
    let (_, replay) = client.call("memory_note_add_batch", add_batch)?;
    ensure!(
        replay["replayed"] == true
            && replay["items"] == added["items"]
            && replay["batch"] == added["batch"],
        "{replay}"
    );
    let (_, changed) = client.call(
        "memory_note_update_batch",
        json!({"idempotency_key":"rollout-edit","items":[
            {"key":"rollout","note":{"id":doc_ref,"expect_revision":2,"section":"wombat-rollout","append":"Ready to deploy."}}
        ]}),
    )?;
    ensure!(changed["items"][0]["revision"] == 3, "{changed}");
    let fact_version = format!("{fact_ref}@1");
    let doc_version = format!("{doc_ref}@3");
    execute(memory().args([
        "notes",
        "dependencies",
        "link",
        &doc_version,
        "based_on",
        &fact_version,
    ]))?;
    execute(memory().args([
        "notes",
        "dependencies",
        "issue",
        &fact_version,
        "--reason",
        "Retry data from a faulty run",
    ]))?;
    let (shown, _) = client.call("memory_show", json!({"reference": section}))?;
    assert!(
        shown.contains("Needs recheck") && shown.contains(&fact_version),
        "{shown}"
    );
    let (warned, _) = search_section(&mut client)?;
    assert!(
        warned.contains("Needs recheck") && warned.contains("Retry data from a faulty run"),
        "{warned}"
    );
    let affected = call("document_list", json!({"state":"needs_recheck"}))?;
    let item = &affected["result"]["data"]["items"][0];
    assert_eq!(item["id"], doc_ref.as_str());
    assert_eq!(
        item["dependency_warnings"][0]["trace"][0]["target"],
        fact_version.as_str()
    );
    assert!(
        call("document_revision", json!({"id": doc_ref, "revision":1}))?["result"]["data"]
            .get("dependency_warnings")
            .is_none()
    );
    let missing = call("document_get", json!({"id": fact_ref}))?;
    ensure!(
        missing["result"]["data"]["error"]["code"] == "note_invalid",
        "{missing}"
    );
    Ok(())
}

/// The Hub contract over the socket: `note_list` with `category: task` and no sort pages by
/// priority, and `note_update` with `fields.priority` (a level or null) changes the order.
/// A refused write is a page with `data.error`; a read that fails validation and an unknown
/// workspace are top-level protocol errors. The CLI orders the same way.
#[test]
fn hub_lists_tasks_by_priority_and_sets_priority_through_the_socket() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("hubprio");
    fs::create_dir_all(&root)?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory().arg("init"))?;
    let _server = Process(
        memory()
            .args(["serve", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut client = Client::start(
        memory()
            .args(["mcp", "--structured", "--socket"])
            .arg(&socket),
    )?;
    let mut add = |title: &str, priority: Option<&str>| {
        let fields = match priority {
            Some(level) => json!({"priority": level}),
            None => json!({}),
        };
        client
            .call(
                "memory_note_add",
                json!({"category":"task","title":title,"body":"One work item.","fields":fields}),
            )
            .and_then(|(_, note)| note_ref(&note))
    };
    // Added oldest first, so an older p0 must beat a newer p2.
    let old_p0 = add("Old p0", Some("p0"))?;
    let p2 = add("New p2", Some("p2"))?;
    let unset = add("Unranked", None)?;
    let p1 = add("Middle", Some("p1"))?;
    let fact = client
        .call(
            "memory_note_add",
            json!({"category":"fact","title":"Not a task","body":"A fact."}),
        )
        .and_then(|(_, note)| note_ref(&note))?;
    // The continuation is the request's top-level `cursor`, not an argument.
    let call = |method: &str, cursor: Option<&str>, arguments: Value| {
        let mut request = json!({"version":1,"client":env!("CARGO_PKG_VERSION"),
                "selection":{"workspace":"hubprio"},"method":method,"arguments":arguments});
        if let Some(cursor) = cursor {
            request["cursor"] = json!(cursor);
        }
        socket_call(&socket, &request)
    };
    let listed = |arguments: Value| call("note_list", None, arguments);

    // Named workspace selection, no sort: p0, p1 | p2, then the task without a priority.
    let first = listed(json!({"category":"task","limit":2}))?;
    let page = |response: &Value| -> Vec<String> {
        response["result"]["data"]["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| item["id"].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    ensure!(first["result"]["data"]["total"] == 4, "{first}");
    ensure!(
        page(&first) == [old_p0.clone(), p1.clone()]
            && first["result"]["cursor"] == "o2"
            && first["result"]["data"]["items"][0]["priority"] == "p0",
        "{first}",
    );
    let second = call(
        "note_list",
        Some("o2"),
        json!({"category":"task","limit":2}),
    )?;
    ensure!(
        page(&second) == [p2.clone(), unset.clone()]
            && second["result"]["cursor"].is_null()
            && second["result"]["data"]["items"][1]
                .get("priority")
                .is_none(),
        "{second}"
    );
    // Explicit orders still win over the task default.
    let newest = listed(json!({"category":"task","sort":"updated","limit":20}))?;
    ensure!(
        page(&newest) == [p1.clone(), unset.clone(), p2.clone(), old_p0.clone()],
        "{newest}"
    );
    let facts = listed(json!({"category":"fact","sort":"priority"}))?;
    ensure!(page(&facts) == [fact.clone()], "{facts}");
    // Refusals of a write are pages with data.error, by code and field.
    let refused = |response: &Value, code: &str, field: &str| {
        ensure!(
            response["error"].is_null()
                && response["result"]["data"]["error"]["code"] == code
                // A revision conflict names no field.
                && (field.is_empty() || response["result"]["data"]["error"]["field"] == field),
            "refused with {code}/{field}: {response}"
        );
        Ok(())
    };
    // A read that fails validation is a top-level protocol error without a reason, as for
    // every other `note_list` argument: the Hub validates its own filters before sending.
    let rejected = |response: &Value| {
        ensure!(
            response["error"] == "request_unavailable" && response["result"].is_null(),
            "{response}"
        );
        Ok(())
    };
    rejected(&listed(json!({"category":"task","sort":"urgency"}))?)?;
    rejected(&listed(json!({"category":"task","limit":99}))?)?;
    let unknown = socket_call(
        &socket,
        &json!({"version":1,"selection":{"workspace":"no-such-workspace"},"method":"note_list",
                "arguments":{"category":"task"}}),
    )?;
    ensure!(
        unknown["error"].is_string() && unknown["result"].is_null(),
        "{unknown}"
    );

    // A new level, a cleared level, a bad level, a stale revision and a non-task note.
    let update = |id: &str, expect_revision: u64, priority: Value| {
        call(
            "note_update",
            None,
            json!({"id":id,"expect_revision":expect_revision,"fields":{"priority":priority}}),
        )
    };
    let raised = update(&p2, 1, json!("p0"))?;
    ensure!(
        raised["result"]["data"]["action"] == "updated"
            && raised["result"]["data"]["revision"] == 2
            && raised["result"]["data"]["id"] == 2,
        "{raised}"
    );
    let order = listed(json!({"category":"task","limit":20}))?;
    ensure!(
        page(&order) == [p2.clone(), old_p0.clone(), p1.clone(), unset.clone()],
        "{order}"
    );
    let same = update(&p2, 2, json!("p0"))?;
    ensure!(same["result"]["data"]["action"] == "unchanged", "{same}");
    let folded = update(&p2, 2, json!(" P1 "))?;
    ensure!(folded["result"]["data"]["action"] == "updated", "{folded}");
    let order = listed(json!({"category":"task","sort":"priority","limit":20}))?;
    ensure!(
        order["result"]["data"]["items"][1]["priority"] == "p1",
        "{order}"
    );
    let cleared = update(&p2, 3, json!(null))?;
    ensure!(
        cleared["result"]["data"]["action"] == "updated"
            && cleared["result"]["data"]["revision"] == 4,
        "{cleared}"
    );
    let order = listed(json!({"category":"task","limit":20}))?;
    ensure!(
        page(&order) == [old_p0.clone(), p1.clone(), p2.clone(), unset.clone()]
            && order["result"]["data"]["items"][2]
                .get("priority")
                .is_none(),
        "{order}"
    );
    let bad_level = update(&p2, 4, json!("urgent"))?;
    refused(&bad_level, "note_invalid", "fields.priority")?;
    let stale = update(&p2, 1, json!("p2"))?;
    refused(&stale, "note_conflict", "")?;
    let not_a_task = update(&fact, 1, json!("p0"))?;
    refused(&not_a_task, "note_invalid", "fields.priority")?;
    let order = listed(json!({"category":"task","limit":20}))?;
    ensure!(page(&order).len() == 4, "{order}");
    drop(client);
    drop(_server);

    // The CLI orders the same way by default for tasks and with an explicit --sort.
    let cli = |args: &[&str]| {
        let mut command = memory();
        command.args(["notes", "list"]).args(args);
        anyhow::Ok(String::from_utf8_lossy(&execute(&mut command)?.stdout).into_owned())
    };
    let positions = |text: &str| {
        [old_p0.clone(), p1.clone(), p2.clone(), unset.clone()]
            .map(|id| text.find(&id).unwrap_or(usize::MAX))
    };
    for text in [
        cli(&["--category", "task", "--limit", "20"])?,
        cli(&["--category", "task", "--limit", "20", "--sort", "priority"])?,
    ] {
        let found = positions(&text);
        ensure!(
            found[0] < found[1] && found[1] < found[2] && found[2] < found[3],
            "{text}"
        );
    }
    let newest = cli(&["--category", "task", "--limit", "20", "--sort", "updated"])?;
    let found = positions(&newest);
    ensure!(
        found[2] < found[1] && found[1] < found[3] && found[3] < found[0],
        "{newest}"
    );
    let mut bad = memory();
    bad.args(["notes", "list", "--sort", "urgency"]);
    ensure!(!bad.output()?.status.success(), "unknown --sort is refused");
    Ok(())
}
