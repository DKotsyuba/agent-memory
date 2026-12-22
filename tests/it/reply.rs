//! MCP replies are compact templated text; JSON is sent as `structuredContent` only when the
//! server is started with `--structured`.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{
    brief::{Project, Server},
    execute, git,
    notes::{Client, IDENTITY},
};

/// Dates and random batch ids vary between runs.
fn stable(text: &str) -> String {
    let mut out = String::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let rest: String = bytes[i..].iter().take(18).collect();
        let date = rest.len() >= 10
            && rest.chars().take(10).enumerate().all(|(n, c)| match n {
                4 | 7 => c == '-',
                _ => c.is_ascii_digit(),
            });
        let batch = rest.starts_with("b-")
            && rest.chars().skip(2).all(|c| c.is_ascii_hexdigit())
            && rest.chars().count() >= 18;
        if date {
            out.push_str("DATE");
            i += 10;
        } else if batch {
            out.push_str("BATCH");
            i += 18;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

struct Tools {
    client: Client,
}

impl Tools {
    /// Call a tool and return the text, checking that it is not JSON.
    fn call(&mut self, name: &str, arguments: Value) -> Result<(String, Value)> {
        let (text, structured) = self.client.call(name, arguments)?;
        ensure!(text.len() <= 8 * 1024, "{name} exceeds the text cap");
        ensure!(
            !text.trim_start().starts_with(['{', '[']) && !text.contains("\"action\""),
            "{name} text is not JSON: {text}"
        );
        Ok((stable(&text), structured))
    }
}

#[test]
fn every_note_tool_replies_with_templated_text_and_structured_content_on_request() -> Result<()> {
    let project = Project::new()?;
    fs::write(
        project.root.join("README.md"),
        "# Atlas\n\nUploads retry with a budget.\n",
    )?;
    git(&project.root, &["add", "."])?;
    git(&project.root, &["commit", "-q", "-m", "Add readme"])?;
    git(
        &project.root,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    execute(project.memory().args(["build", "--bm25"]))?;
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let _server = Server(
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
    // The agent running these tests must not leak its identity into the fixture.
    let mut mcp = project.memory();
    mcp.args(["mcp", "--structured", "--socket"]).arg(&socket);
    for name in IDENTITY {
        mcp.env_remove(name);
    }
    let mut tools = Tools {
        client: Client::start(&mut mcp)?,
    };

    // add
    let (text, data) = tools.call(
        "memory_note_add",
        json!({"category":"decision","title":"Uploads use a fixed retry budget",
               "body":"A fixed budget bounds upload latency.","labels":["uploads","retry"]}),
    )?;
    assert_eq!(
        text,
        "Added note-1 · decision · active · rev 1\nLabels: retry, uploads\n"
    );
    assert_eq!(
        (data["id"].as_i64(), data["action"].as_str()),
        (Some(1), Some("added"))
    );
    assert_eq!(data["labels"], json!(["retry", "uploads"]));

    // exact duplicate
    let (text, data) = tools.call(
        "memory_note_add",
        json!({"category":"decision","title":"Uploads use a fixed retry budget",
               "body":"A fixed budget bounds upload latency."}),
    )?;
    assert_eq!(
        text,
        "Duplicate: note-1 already records this · nothing added\n"
    );
    assert_eq!(data["action"], "duplicate");

    // near duplicate: written, with a similar-note hint
    tools.call(
        "memory_note_add",
        json!({"category":"gotcha","title":"Refresh holds one WRITE transaction",
               "body":"The refresh holds one IMMEDIATE write transaction for the whole build, embedding included."}),
    )?;
    let (text, data) = tools.call(
        "memory_note_add",
        json!({"category":"gotcha","title":"Refresh holds one write transaction during build",
               "body":"The refresh holds one IMMEDIATE write transaction for the whole build, embedding included too."}),
    )?;
    assert!(
        text.starts_with("Added note-3 · gotcha · active · rev 1\nSimilar, not merged:\n- note-2 Refresh holds one WRITE transaction (0."),
        "{text}"
    );
    assert!(
        text.ends_with("\nNext: memory_note_supersede id=note-2 if note-3 replaces it, or memory_note_forget id=note-3\n"),
        "{text}"
    );
    assert_eq!(data["similar"][0]["id"], 2);

    // task with fields, then update and an unchanged update
    let (text, _) = tools.call(
        "memory_note_add",
        json!({"category":"task","title":"Wire the brief into the session hook",
               "body":"Crew installs the hook.","fields":{"status":"in_progress","priority":"p1"}}),
    )?;
    assert_eq!(text, "Added note-4 · task · active · rev 1\n");
    let (text, data) = tools.call(
        "memory_note_update",
        json!({"id":"note-4","fields":{"status":"blocked"},"reason":"waiting for Crew"}),
    )?;
    assert_eq!(text, "Updated note-4 · task · active · rev 2\n");
    assert_eq!(
        (data["revision"].as_i64(), data["action"].as_str()),
        (Some(2), Some("updated"))
    );
    let (text, data) = tools.call(
        "memory_note_update",
        json!({"id":"note-4","fields":{"status":"blocked"}}),
    )?;
    assert_eq!(text, "Unchanged note-4 · rev 2\n");
    assert_eq!(data["action"], "unchanged");

    // append adds a paragraph without replacing the body
    let (text, data) = tools.call(
        "memory_note_update",
        json!({"id":"note-4","append":"Blocked on Crew shipping the hook."}),
    )?;
    assert_eq!(text, "Updated note-4 · task · active · rev 3\n");
    assert_eq!(data["revision"].as_i64(), Some(3));
    let (text, _) = tools.call("memory_show", json!({"reference":"note-4"}))?;
    assert!(
        text.contains("Crew installs the hook.\n\nBlocked on Crew shipping the hook."),
        "{text}"
    );
    // body and append together, and an oversized append, are refused with a clear error
    let error = tools.client.raw(
        "memory_note_update",
        json!({"id":"note-4","body":"Rewritten.","append":"More."}),
    )?;
    assert!(error["result"]["isError"] == true, "{error}");
    assert_eq!(
        error["result"]["structuredContent"]["error"]["code"],
        "note_invalid"
    );
    let error = tools.client.raw(
        "memory_note_update",
        json!({"id":"note-4","append":"x".repeat(16_000)}),
    )?;
    assert!(error["result"]["isError"] == true, "{error}");
    assert_eq!(
        error["result"]["structuredContent"]["error"]["code"],
        "note_too_large"
    );
    assert!(
        error["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("16000 bytes per task")),
        "{error}"
    );

    // supersede
    let (text, data) = tools.call(
        "memory_note_supersede",
        json!({"id":"note-1","title":"Uploads use exponential backoff","body":"Latency is no longer interactive.",
               "reason":"requirements changed"}),
    )?;
    assert_eq!(
        text,
        "Superseded note-1 with note-5 · decision · active · rev 1\n"
    );
    assert_eq!(
        (data["id"].as_i64(), data["replaced"].as_i64()),
        (Some(5), Some(1))
    );

    // list: numbered compact lines, then the family continuation line
    let (text, data) = tools.call("memory_note_list", json!({"limit":3}))?;
    assert_eq!(
        text,
        "Notes · all categories · active · 1-3 of 4 · atlas\n\
         1. note-5 decision · accepted · Uploads use exponential backoff (updated DATE)\n\
         2. note-4 task · blocked · p1 · Wire the brief into the session hook (updated DATE)\n\
         3. note-3 gotcha · Refresh holds one write transaction during build (updated DATE)\n\
         \nNext cursor: o3\n"
    );
    assert_eq!(data["total"], 4);
    assert_eq!(data["items"][1]["id"], "note-4");
    assert_eq!(data["items"][1]["priority"], "p1");
    assert_eq!(data["next_arguments"]["cursor"], "o3");
    let (text, data) = tools.call(
        "memory_note_list",
        json!({"category":"task","status":"blocked"}),
    )?;
    assert_eq!(
        text,
        "Notes · task · active · 1-1 of 1 · atlas\n\
         1. note-4 task · blocked · p1 · Wire the brief into the session hook (updated DATE)\n"
    );
    assert_eq!(data["items"].as_array().map(Vec::len), Some(1));
    let (text, _) = tools.call("memory_note_list", json!({"category":"howto"}))?;
    assert_eq!(text, "Notes · howto · active · none · atlas\n");
    let (text, _) = tools.call(
        "memory_note_list",
        json!({"state":"all","category":"decision"}),
    )?;
    assert!(text.contains("2. note-1 decision · accepted · Uploads use a fixed retry budget (updated DATE) · SUPERSEDED"), "{text}");

    // forget
    let (text, data) = tools.call(
        "memory_note_forget",
        json!({"id":"note-3","reason":"obsolete"}),
    )?;
    assert_eq!(text, "Forgot note-3 · gotcha · rev 1\n");
    assert_eq!(data["action"], "forgotten");

    // review confirm names the batch so the whole change can be undone
    let (text, data) = tools.call(
        "memory_note_review",
        json!({"id":"note-5","action":"confirm"}),
    )?;
    assert_eq!(
        text,
        "Confirmed note-5 · decision · active · rev 1\nBatch: BATCH (memory_note_undo reverts it)\n"
    );
    let batch = data["batch"].as_str().unwrap_or_default().to_owned();
    assert!(batch.starts_with("b-"));

    // undo
    let (text, data) = tools.call("memory_note_undo", json!({"batch":batch}))?;
    assert!(text.starts_with("Undo BATCH · restored note-5\n"), "{text}");
    assert_eq!(data["restored"], json!([5]));

    // show keeps its detail format
    let (text, _) = tools.call("memory_show", json!({"reference":"note-4"}))?;
    assert!(
        text.starts_with("note-4 · task · active · rev 3 · atlas\ntitle: Wire the brief"),
        "{text}"
    );

    // status: a human summary, no JSON block; the report is in structuredContent
    let (text, data) = tools.call("memory_status", json!({}))?;
    assert!(text.starts_with("Workspace"), "{text}");
    assert!(text.contains("State") && text.contains("Notes"), "{text}");
    assert!(
        !text.contains('{') && !text.contains("\"workspace\""),
        "{text}"
    );
    assert_eq!(data["workspace"], "atlas");
    assert!(
        data["notes"]
            .as_str()
            .is_some_and(|line| line.starts_with("Notes: 3 live")),
        "{data}"
    );

    // brief keeps its format
    let (text, _) = tools.call("memory_brief", json!({}))?;
    assert!(text.starts_with("Project memory brief — atlas"), "{text}");

    // The family text cap: twenty long titles still fit one list page, with a continuation.
    for n in 0..24 {
        tools.call(
            "memory_note_add",
            json!({"category":"fact","title":format!("{n:02} {}", "long fact title ".repeat(7)),
                   "body":format!("Body {n}.")}),
        )?;
    }
    let (text, data) = tools.call("memory_note_list", json!({"limit":20}))?;
    assert!(
        text.len() <= 8 * 1024 && text.contains("\nNext cursor: o20\n"),
        "{} bytes",
        text.len()
    );
    assert_eq!(data["items"].as_array().map(Vec::len), Some(20));
    Ok(())
}

/// The default server sends text only (hosts show `structuredContent` to the model instead
/// of the text), errors carry their code in the text, and a list paginates from the text.
#[test]
fn the_default_server_sends_text_only_and_paginates_from_the_text() -> Result<()> {
    let project = Project::new()?;
    let socket_dir = project.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let _server = Server(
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
    let mut command = project.memory();
    command.args(["mcp", "--socket"]).arg(&socket);
    for name in IDENTITY {
        command.env_remove(name);
    }
    let mut client = Client::start(&mut command)?;
    for n in 1..=3 {
        let response = client.raw(
            "memory_note_add",
            json!({"category":"fact","title":format!("Fact number {n}"),"body":format!("Body {n}, distinct.")}),
        )?;
        ensure!(response["result"]["isError"] != true, "{response}");
        ensure!(
            response["result"]["structuredContent"].is_null(),
            "no structuredContent by default: {response}"
        );
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        ensure!(
            text.starts_with(&format!("Added note-{n} · fact")),
            "{text}"
        );
    }

    for limit in [0, 21, 30, 100] {
        let invalid = client.raw("memory_note_list", json!({"limit":limit}))?;
        assert_eq!(invalid["error"]["code"], -32602);
        assert!(
            invalid["error"]["message"]
                .as_str()
                .is_some_and(|s| s.contains("1 through 20"))
        );
    }
    // Page one names the cursor; the same call plus that cursor returns the rest.
    let first = client.raw("memory_note_list", json!({"limit":2}))?;
    ensure!(first["result"]["structuredContent"].is_null(), "{first}");
    let text = first["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    ensure!(
        text.starts_with("Notes · all categories · active · 1-2 of 3 · atlas\n"),
        "{text}"
    );
    let (_, cursor) = text
        .rsplit_once("\nNext cursor: ")
        .ok_or_else(|| anyhow::anyhow!("no continuation line: {text}"))?;
    let cursor = cursor.trim();
    assert_eq!(cursor, "o2");
    let second = client.raw("memory_note_list", json!({"limit":2,"cursor":cursor}))?;
    ensure!(second["result"]["structuredContent"].is_null(), "{second}");
    let text = second["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("Notes · all categories · active · 3-3 of 3 · atlas\n"),
        "{text}"
    );
    assert!(text.contains("3. note-1 fact"), "{text}");
    assert!(!text.contains("Next cursor"), "{text}");

    // A refused call: an error result whose text names the code.
    let refused = client.raw(
        "memory_note_add",
        json!({"category":"rumor","title":"t","body":"b"}),
    )?;
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        refused["result"]["structuredContent"].is_null(),
        "{refused}"
    );
    let text = refused["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.starts_with("note_invalid: category:"), "{text}");

    // Status carries no JSON in the text and no structured block.
    let status = client.raw("memory_status", json!({}))?;
    assert!(status["result"]["structuredContent"].is_null(), "{status}");
    Ok(())
}
