//! A directory above the served workspaces (an orchestrator's cwd) gets an overview.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::json;

use super::{
    brief::{
        Project, Server, carry, ok_item, pull, quiet as quiet_reply, replaced, replay, request, run,
    },
    memory_bin,
    notes::{Client, IDENTITY},
};

#[test]
fn a_directory_above_the_workspaces_gets_one_counts_line_per_workspace() -> Result<()> {
    let alpha = Project::new()?;
    let beta = alpha.sibling("beta")?;
    let quiet = alpha.sibling("quiet")?;
    let parent = alpha.base.clone();
    alpha.add(&[
        ("task", "Alpha open", json!({"status":"open"})),
        ("task", "Alpha doing", json!({"status":"in_progress"})),
    ])?;
    beta.add(&[
        ("task", "Beta blocked", json!({"status":"blocked"})),
        ("convention", "Beta rule", json!({"strength":"must"})),
    ])?;
    // `quiet` has a workspace but no notes: it adds no line.
    let socket_dir = parent.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &alpha.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let mut serve = memory_bin();
    serve
        .current_dir(&parent)
        .arg("--service-config")
        .arg(&alpha.service)
        .args(["serve", "--refresh-seconds", "1", "--socket"])
        .arg(&socket)
        .stderr(Stdio::null());
    for root in [&alpha.root, &beta.root, &quiet.root] {
        serve.arg("--workspace-root").arg(root);
    }
    let _server = Server(serve.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    // CLI: from the parent directory, in name order, with the pointer line.
    let overview = run(alpha.memory().args(["brief", "--cwd"]).arg(&parent))?;
    let lines: Vec<&str> = overview.lines().collect();
    assert_eq!(lines.len(), 3, "{overview}");
    assert!(
        lines[0].starts_with("Memory · atlas: tasks 1 open / 1 in progress / 0 blocked · digest "),
        "{overview}"
    );
    assert!(
        lines[1].starts_with("Memory · beta: tasks 0 open / 0 in progress / 1 blocked · digest "),
        "{overview}"
    );
    assert_eq!(
        lines[2],
        "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`"
    );
    assert!(!overview.contains("quiet"));
    // The shell form of the pointer works from this directory.
    let named = run(alpha
        .memory()
        .current_dir(&parent)
        .args(["brief", "--workspace", "beta"]))?;
    assert!(named.starts_with("Project memory brief — beta"), "{named}");
    // Counts and the full-brief flavor are the same overview from here.
    assert_eq!(
        run(alpha
            .memory()
            .args(["brief", "--counts", "--cwd"])
            .arg(&parent))?,
        overview
    );
    // Naming a workspace gives its full brief instead.
    let full = run(alpha
        .memory()
        .args(["--workspace", "beta", "brief", "--cwd"])
        .arg(&parent))?;
    assert!(
        full.starts_with("Project memory brief — beta (all repos) · 2 notes"),
        "{full}"
    );
    // From inside a workspace nothing changes.
    let inside = run(alpha.memory().args(["brief", "--counts"]))?;
    assert!(
        inside.starts_with("Memory · atlas: tasks 1 open"),
        "{inside}"
    );

    // Bridge pull: SessionStart shows the overview; prompts show only the workspace lines
    // not yet shown, whether the cwd sits above the workspaces or inside one of them.
    let state = parent.join("state");
    let cwd = parent.clone();
    let inside = alpha.root.clone();
    for host in ["claude", "codex"] {
        let session = format!("orchestrator-{host}");
        // The first host's changes are part of the second host's starting point.
        let overview = run(alpha.memory().args(["brief", "--cwd"]).arg(&parent))?;
        let start = pull(
            &alpha,
            host,
            &state,
            &request(host, "SessionStart", Some("startup"), &session, &cwd),
        )?;
        ok_item(&start, Some("memory.brief"), Some(overview.trim_end()))?;
        let cookie = Some(replaced(&start)?);
        let ask = |dir: &Path, cookie: Option<&str>| {
            let value = replay(
                request(host, "UserPromptSubmit", None, &session, dir),
                cookie,
                true,
                1,
            );
            pull(&alpha, host, &state, &value)
        };
        // The overview is made of the counts lines, so the prompt after it repeats none.
        quiet_reply(&ask(&cwd, cookie.as_deref())?)?;
        quiet_reply(&ask(&inside, cookie.as_deref())?)?;
        // Writes move the totals; nothing repeats, above the workspaces or inside one.
        beta.add(&[(
            "task",
            &format!("Beta {host} open"),
            json!({"status":"open"}),
        )])?;
        alpha.add(&[(
            "task",
            &format!("Atlas {host} open"),
            json!({"status":"open"}),
        )])?;
        for dir in [&cwd, &inside] {
            quiet_reply(&ask(dir, cookie.as_deref())?)?;
        }
        // A session that first prompts inside a workspace sees its line, and above the
        // workspaces only the lines it has not seen.
        let member = format!("member-{host}");
        let member_ask = |dir: &Path, cookie: Option<&str>| {
            let value = replay(
                request(host, "UserPromptSubmit", None, &member, dir),
                cookie,
                true,
                1,
            );
            pull(&alpha, host, &state, &value)
        };
        let own_reply = member_ask(&inside, None)?;
        let own = ok_item(&own_reply, Some("memory.counts"), None)?;
        assert!(
            own.starts_with("Memory · atlas: tasks") && !own.contains("beta"),
            "{own}"
        );
        let own_cookie = Some(replaced(&own_reply)?);
        quiet_reply(&member_ask(&inside, own_cookie.as_deref())?)?;
        let above_reply = member_ask(&cwd, own_cookie.as_deref())?;
        let above = ok_item(&above_reply, Some("memory.counts"), None)?;
        assert!(
            above.starts_with("Memory · beta: tasks")
                && !above.contains("Memory · atlas:")
                && above.ends_with("More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`"),
            "{above}"
        );
        let above_cookie = carry(&above_reply, own_cookie.as_deref());
        quiet_reply(&member_ask(&cwd, above_cookie.as_deref())?)?;
    }

    // MCP: memory_brief without a workspace, from the same directory, is the overview.
    let mut command = alpha.memory();
    command
        .current_dir(&parent)
        .args(["mcp", "--socket"])
        .arg(&socket);
    for name in IDENTITY {
        command.env_remove(name);
    }
    let mut mcp = Client::start(&mut command)?;
    let (text, _) = mcp.call("memory_brief", json!({}))?;
    assert!(text.starts_with("Memory · atlas: tasks"), "{text}");
    assert!(
        text.contains("Memory · beta:")
            && text.ends_with(
                "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n"
            )
    );
    let (text, _) = mcp.call("memory_brief", json!({"workspace":"beta"}))?;
    assert!(text.starts_with("Project memory brief — beta"), "{text}");
    let (text, _) = mcp.call("memory_brief", json!({"cwd":beta.root}))?;
    assert!(text.starts_with("Project memory brief — beta"), "{text}");
    Ok(())
}

/// Workspaces under the directory without any live note leave nothing to show, and the hook
/// stays silent.
#[test]
fn an_overview_of_workspaces_without_notes_is_empty() -> Result<()> {
    let alpha = Project::new()?;
    let beta = alpha.sibling("beta")?;
    let parent = alpha.base.clone();
    let socket_dir = parent.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &alpha.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let _server = Server(
        memory_bin()
            .current_dir(&parent)
            .arg("--service-config")
            .arg(&alpha.service)
            .args(["serve", "--refresh-seconds", "1", "--socket"])
            .arg(&socket)
            .arg("--workspace-root")
            .arg(&alpha.root)
            .arg("--workspace-root")
            .arg(&beta.root)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = alpha
        .memory()
        .args(["brief", "--cwd"])
        .arg(&parent)
        .output()?;
    assert!(output.status.success() && output.stdout.is_empty() && output.stderr.is_empty());
    let reply = pull(
        &alpha,
        "claude",
        &parent.join("state"),
        &request("claude", "SessionStart", Some("startup"), "s", &parent),
    )?;
    ensure!(
        !reply.items.iter().any(|item| item.kind == "memory.brief"),
        "{reply:?}"
    );
    ensure!(!parent.join("state").exists(), "pull wrote hook state");
    Ok(())
}
