//! A directory above the served workspaces (an orchestrator's cwd) gets an overview.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::json;

use super::{
    brief::{Project, Server, envelope, hook, run},
    memory_bin,
    notes::{Client, IDENTITY},
};

fn digest_of(line: &str) -> &str {
    line.rsplit(' ').next().unwrap_or_default().trim()
}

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
    assert_eq!(lines[2], "More: memory_brief(workspace=<name>)");
    assert!(!overview.contains("quiet"));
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

    // Hooks: SessionStart shows the overview; prompts show only the workspace lines whose
    // counts changed, whether the cwd sits above the workspaces or inside one of them.
    let state = parent.join("state");
    let cwd = parent.to_str().unwrap_or_default().to_owned();
    let inside = alpha.root.to_str().unwrap_or_default().to_owned();
    for host in ["claude", "codex"] {
        let input = |cwd: &str, event: &str, session: &str| {
            json!({"cwd":cwd,"session_id":session,"hook_event_name":event,"source":"startup"})
                .to_string()
        };
        let session = format!("orchestrator-{host}");
        // The first host's change is part of the second host's starting point.
        let overview = run(alpha.memory().args(["brief", "--cwd"]).arg(&parent))?;
        let lines: Vec<&str> = overview.lines().collect();
        let beta_line = lines[1];
        let start = hook(&alpha, host, &input(&cwd, "SessionStart", &session), &state)?;
        assert_eq!(
            envelope(&start, "SessionStart")?,
            overview.trim_end(),
            "{host}"
        );
        let first = hook(
            &alpha,
            host,
            &input(&cwd, "UserPromptSubmit", &session),
            &state,
        )?;
        assert_eq!(envelope(&first, "UserPromptSubmit")?, overview.trim_end());
        assert_eq!(
            hook(
                &alpha,
                host,
                &input(&cwd, "UserPromptSubmit", &session),
                &state
            )?,
            ""
        );
        // A count in one workspace prints only that workspace's line.
        beta.add(&[(
            "task",
            &format!("Beta {host} open"),
            json!({"status":"open"}),
        )])?;
        let changed = hook(
            &alpha,
            host,
            &input(&cwd, "UserPromptSubmit", &session),
            &state,
        )?;
        let text = envelope(&changed, "UserPromptSubmit")?;
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.starts_with("Memory · beta: tasks")
                && text.ends_with("More: memory_brief(workspace=<name>)"),
            "{text}"
        );
        assert_ne!(
            digest_of(text.lines().next().unwrap_or_default()),
            digest_of(beta_line)
        );
        assert_eq!(
            hook(
                &alpha,
                host,
                &input(&cwd, "UserPromptSubmit", &session),
                &state
            )?,
            ""
        );
        // Moving into a workspace whose line was just shown stays quiet, and its own change
        // prints its own line.
        assert_eq!(
            hook(
                &alpha,
                host,
                &input(&inside, "UserPromptSubmit", &session),
                &state
            )?,
            ""
        );
        alpha.add(&[(
            "task",
            &format!("Atlas {host} open"),
            json!({"status":"open"}),
        )])?;
        let own = hook(
            &alpha,
            host,
            &input(&inside, "UserPromptSubmit", &session),
            &state,
        )?;
        let own = envelope(&own, "UserPromptSubmit")?;
        assert!(
            own.starts_with("Memory · atlas: tasks") && !own.contains("beta"),
            "{own}"
        );
        assert_eq!(
            hook(
                &alpha,
                host,
                &input(&inside, "UserPromptSubmit", &session),
                &state
            )?,
            ""
        );
        // Back above the workspaces, neither the line just shown nor the earlier one repeats;
        // the next change shows its own line only.
        assert_eq!(
            hook(
                &alpha,
                host,
                &input(&cwd, "UserPromptSubmit", &session),
                &state
            )?,
            ""
        );
        alpha.add(&[(
            "task",
            &format!("Atlas {host} follow-up"),
            json!({"status":"open"}),
        )])?;
        let above = hook(
            &alpha,
            host,
            &input(&cwd, "UserPromptSubmit", &session),
            &state,
        )?;
        let above = envelope(&above, "UserPromptSubmit")?;
        assert!(
            above.starts_with("Memory · atlas: tasks") && !above.contains("Memory · beta:"),
            "{above}"
        );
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
        text.contains("Memory · beta:") && text.ends_with("More: memory_brief(workspace=<name>)\n")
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
    let input = json!({"cwd":parent,"session_id":"s","hook_event_name":"SessionStart"}).to_string();
    assert_eq!(hook(&alpha, "claude", &input, &parent.join("state"))?, "");
    Ok(())
}
