//! Reads by workspace name from any directory, unknown-repository hints and CLI note writes,
//! all against an isolated resident.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::json;

use super::{
    brief::{Project, Server, run},
    git, memory_bin,
    notes::{Client, IDENTITY},
};

/// Commit a file so that the project has its own repository as a member.
fn member(project: &Project) -> Result<()> {
    fs::write(project.root.join("README.md"), "# Fixture\n")?;
    git(&project.root, &["add", "README.md"])?;
    git(&project.root, &["commit", "-qm", "Add readme"])?;
    run(project.memory().arg("init"))?;
    run(project.memory().args(["build", "--bm25"]))?;
    Ok(())
}

/// Point the service config at a private socket and serve `projects` from it.
fn serve(first: &Project, projects: &[&Project]) -> Result<(Server, PathBuf)> {
    let socket_dir = first.base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    fs::write(
        &first.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let mut command = memory_bin();
    command
        .current_dir(&first.base)
        .arg("--service-config")
        .arg(&first.service)
        .args(["serve", "--refresh-seconds", "1", "--socket"])
        .arg(&socket)
        .stderr(Stdio::null());
    for project in projects {
        command.arg("--workspace-root").arg(&project.root);
    }
    let server = Server(command.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(Instant::now() < deadline, "resident did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok((server, socket))
}

/// A CLI invocation from `cwd`, without the identity of the agent running the tests.
fn cli(project: &Project, cwd: &Path) -> Command {
    let mut command = memory_bin();
    command
        .current_dir(cwd)
        .arg("--service-config")
        .arg(&project.service);
    for name in IDENTITY {
        command.env_remove(name);
    }
    command
}

/// Run with `input` on stdin.
fn feed(command: &mut Command, input: &str) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing stdin"))?
        .write_all(input.as_bytes())?;
    Ok(child.wait_with_output()?)
}

fn streams(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The stderr of a command that must fail.
fn refused(command: &mut Command) -> Result<String> {
    let output = command.output()?;
    let (stdout, stderr) = streams(&output);
    ensure!(!output.status.success(), "succeeded: {stdout}");
    Ok(format!("{stdout}{stderr}"))
}

#[test]
fn a_named_workspace_is_read_from_any_directory() -> Result<()> {
    let alpha = Project::new()?;
    let beta = alpha.sibling("beta")?;
    alpha.add(&[("task", "Alpha open", json!({"status":"open"}))])?;
    beta.add(&[("convention", "Beta rule", json!({"strength":"must"}))])?;
    let outside = alpha.base.join("elsewhere");
    fs::create_dir(&outside)?;
    member(&beta)?;
    let (_server, _) = serve(&alpha, &[&alpha, &beta])?;

    for command in [&["show", "note-1"][..], &["status"]] {
        let message = refused(cli(&alpha, &outside).args(command))?;
        assert!(
            message.contains("Add `--workspace NAME` with one of: atlas, beta"),
            "{message}"
        );
    }
    let message = refused(cli(&alpha, &outside).args(["--workspace", "betta", "show", "note-1"]))?;
    assert!(
        message.contains("no workspace named `betta`") && message.contains("Did you mean `beta`?"),
        "{message}"
    );
    // From outside, and from inside another workspace.
    for cwd in [&outside, &alpha.root] {
        let named =
            |command: &[&str]| run(cli(&alpha, cwd).args(["--workspace", "beta"]).args(command));
        assert!(named(&["show", "note-1"])?.contains("Beta rule"));
        assert!(named(&["status"])?.contains("beta"));
        assert!(named(&["brief"])?.contains("Beta rule"));
        assert!(named(&["notes", "list"])?.contains("Beta rule"));
        named(&["search", "Beta rule"])?;
    }

    // An unknown repository is named, with the closest member, without any path.
    for command in [
        &["show", "betaa@HEAD:src/lib.rs"][..],
        &["pack", "betaa@HEAD:src/lib.rs", "--query", "x"],
        &["trace", "betaa@HEAD:src/lib.rs"],
    ] {
        let message = refused(
            cli(&alpha, &outside)
                .args(["--workspace", "beta"])
                .args(command),
        )?;
        assert!(
            message.contains(
                "invalid_reference: Unknown repository `betaa` in workspace beta. Did you mean \
                 `beta`? Repositories: beta."
            ),
            "{message}"
        );
        assert!(
            !message.contains(alpha.base.to_str().unwrap_or_default())
                && !message.contains("atlas"),
            "{message}"
        );
    }
    Ok(())
}

#[test]
fn mcp_names_an_unknown_scope_or_facet_repository() -> Result<()> {
    let project = Project::new()?;
    project.add(&[("convention", "Atlas rule", json!({"strength":"must"}))])?;
    member(&project)?;
    let (_server, socket) = serve(&project, &[&project])?;
    let mut mcp = Client::start(
        cli(&project, &project.root)
            .args(["mcp", "--socket"])
            .arg(&socket),
    )?;

    let reply = mcp.raw(
        "memory_search",
        json!({"query":"rule","scope":{"repo":"atlass"}}),
    )?;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("invalid_scope: Unknown repository `atlass` in workspace atlas."),
        "{text}"
    );
    let (text, _) = mcp.call(
        "memory_search",
        json!({"query":"rule","facets":[{"query":"rule","repo":"atlass"}]}),
    )?;
    assert!(text.contains("Did you mean `atlas`?"), "{text}");

    let reply = mcp.raw(
        "memory_note_add",
        json!({"category":"gotcha","title":"Broken anchor","body":"x",
               "links":[{"kind":"seen_in","target":"atlass@HEAD:README.md"}]}),
    )?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("note_unresolved_ref") && text.contains("Unknown repository `atlass`"),
        "{text}"
    );
    Ok(())
}

#[test]
fn cli_writes_notes_through_the_resident() -> Result<()> {
    let project = Project::new()?;
    let outside = project.base.join("elsewhere");
    fs::create_dir(&outside)?;
    let (_server, _) = serve(&project, &[&project])?;
    let note = |command: &[&str], input: &str| -> Result<String> {
        let output = feed(
            cli(&project, &project.root).arg("notes").args(command),
            input,
        )?;
        let (stdout, stderr) = streams(&output);
        ensure!(output.status.success(), "{stdout}{stderr}");
        Ok(stdout)
    };

    let body = "It's `quoted` $text\nsecond line";
    let added = note(
        &[
            "add",
            "--category",
            "task",
            "--title",
            "Journal",
            "--field",
            "status=open",
            "--body-file",
            "-",
        ],
        body,
    )?;
    assert!(
        added.starts_with("Added note-1 · task · active · rev 1"),
        "{added}"
    );
    // A task holds four atomic notes' worth, and says when little room is left.
    let grown = note(
        &["update", "note-1", "--append-file", "-"],
        &"x ".repeat(3000),
    )?;
    assert!(!grown.contains("Warning"), "{grown}");
    let near = note(
        &["update", "note-1", "--append-file", "-"],
        &"y ".repeat(3500),
    )?;
    assert!(
        near.contains("Warning: body ") && near.contains(" of 16000 bytes, "),
        "{near}"
    );
    let over = feed(
        cli(&project, &project.root).args(["notes", "update", "note-1", "--append-file", "-"]),
        &"z ".repeat(3000),
    )?;
    let (stdout, _) = streams(&over);
    assert!(
        !over.status.success()
            && stdout.contains("note_too_large: body: the body would be ")
            && stdout.contains("at most 16000 bytes per task"),
        "{stdout}"
    );
    // Moving an oversized task to a smaller category is refused.
    let moved = refused(cli(&project, &project.root).args([
        "notes",
        "update",
        "note-1",
        "--category",
        "fact",
    ]))?;
    assert!(moved.contains("at most 4000 bytes"), "{moved}");

    // From outside, by name; the file form; then replace it.
    let file = outside.join("body.md");
    fs::write(&file, "Measured once.")?;
    let file = file.to_str().unwrap_or_default();
    let fact = run(cli(&project, &outside).args([
        "--workspace",
        "atlas",
        "notes",
        "add",
        "--category",
        "fact",
        "--title",
        "Timing",
        "--body-file",
        file,
        "--label",
        "perf",
        "--link",
        "see=note-1",
    ]))?;
    assert!(fact.starts_with("Added note-2 · fact"), "{fact}");
    let replaced = note(
        &[
            "supersede",
            "note-2",
            "--title",
            "Timing again",
            "--body-file",
            "-",
        ],
        "Measured twice.",
    )?;
    assert!(
        replaced.starts_with("Superseded note-2 with note-3"),
        "{replaced}"
    );
    let listed = run(cli(&project, &outside).args(["--workspace", "atlas", "notes", "list"]))?;
    assert!(
        listed.contains("Journal") && listed.contains("Timing again"),
        "{listed}"
    );
    // The stored note is what an MCP write would store: attributed, with the body verbatim.
    let shown = run(cli(&project, &project.root).args(["show", "note-1"]))?;
    assert!(shown.contains(body), "{shown}");

    // A private workspace the resident does not serve keeps its config message apart.
    let private = project.sibling("private")?;
    let message = refused(cli(&project, &private.root).args([
        "notes",
        "add",
        "--category",
        "fact",
        "--title",
        "T",
        "--body-file",
        file,
    ]))?;
    assert!(
        message.contains("does not serve the workspace"),
        "{message}"
    );

    let message = refused(cli(&project, &outside).args([
        "notes",
        "add",
        "--category",
        "fact",
        "--title",
        "T",
        "--body-file",
        file,
    ]))?;
    assert!(
        message.contains("--workspace NAME` with one of: atlas"),
        "{message}"
    );
    Ok(())
}

/// A resident that takes a request and closes, as one unable to read the frame does: the
/// write is reported as unconfirmed and is sent exactly once.
#[test]
fn an_unconfirmed_write_is_not_resent() -> Result<()> {
    let project = Project::new()?;
    let socket = project.base.join("s");
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let listener = UnixListener::bind(&socket)?;
    let resident = std::thread::spawn(move || -> std::io::Result<usize> {
        let mut requests = 0;
        let (stream, _) = listener.accept()?;
        requests += usize::from(BufReader::new(&stream).read_line(&mut String::new())? > 0);
        drop(stream);
        listener.set_nonblocking(true)?;
        std::thread::sleep(Duration::from_millis(300));
        requests += usize::from(listener.accept().is_ok());
        Ok(requests)
    });
    let output = feed(
        cli(&project, &project.root).args([
            "notes",
            "add",
            "--category",
            "fact",
            "--title",
            "T",
            "--body-file",
            "-",
        ]),
        "b",
    )?;
    let (_, stderr) = streams(&output);
    assert!(
        !output.status.success() && stderr.contains("may have been saved"),
        "{stderr}"
    );
    let requests = resident
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
    assert_eq!(requests, 1);
    Ok(())
}
