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

/// Add a linked worktree of `project` inside `other` and let `project` follow it there.
fn member_worktree(project: &Project, parent: &Path) -> Result<PathBuf> {
    let config = project.root.join(".agent-memory/config.toml");
    let text = fs::read_to_string(&config)?;
    ensure!(!text.contains("[branches]"), "{text}");
    fs::write(
        &config,
        format!(
            "{text}
[branches]
roots = [\"../other\"]
"
        ),
    )?;
    let worktree = parent.join("wt");
    let target = worktree.to_str().unwrap_or_default();
    git(
        &project.root,
        &["worktree", "add", "-q", "--detach", target],
    )?;
    Ok(worktree)
}

/// A member's linked worktree inside another workspace is served as its own workspace, so an
/// unnamed write from there is refused instead of landing in the enclosing one.
#[test]
fn a_member_worktree_inside_another_workspace_takes_no_unnamed_write() -> Result<()> {
    let project = Project::new()?;
    let other = project.sibling("other")?;
    member(&project)?;
    let worktree = member_worktree(&project, &other.root)?;
    let (_server, _) = serve(&project, &[&project, &other])?;
    let add = [
        "notes",
        "add",
        "--category",
        "fact",
        "--title",
        "T",
        "--body-file",
        "-",
    ];
    let refused = feed(cli(&project, &worktree).args(add), "b")?;
    let (stdout, stderr) = streams(&refused);
    assert!(
        !refused.status.success() && stderr.contains("Nothing was written"),
        "{stdout}{stderr}"
    );
    let named = feed(
        cli(&project, &worktree)
            .args(["--workspace", "other"])
            .args(add),
        "b",
    )?;
    let (stdout, stderr) = streams(&named);
    assert!(stdout.contains("Added note-1"), "{stdout}{stderr}");
    Ok(())
}

/// A project with its own workspace inside `project`, which the resident does not serve.
fn nested(project: &Project) -> Result<PathBuf> {
    let root = project.root.join("inner");
    fs::create_dir(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    run(cli(project, &root)
        .arg("--root")
        .arg(&root)
        .args(["init", "--local"]))?;
    ensure!(
        root.join(".agent-memory/config.toml").exists(),
        "the nested directory has no workspace of its own"
    );
    Ok(root)
}

/// A workspace the resident does not serve, inside a served one: MCP writes from there are
/// refused unless they name a workspace, instead of landing in the enclosing one.
#[test]
fn an_unserved_nested_workspace_takes_no_unnamed_mcp_write() -> Result<()> {
    let project = Project::new()?;
    let inner = nested(&project)?;
    let deep = inner.join("src");
    fs::create_dir(&deep)?;
    let (_server, socket) = serve(&project, &[&project])?;
    let add = |extra: serde_json::Value| {
        let mut arguments = json!({"category":"fact","title":"T","body":"b"});
        if let (Some(all), Some(extra)) = (arguments.as_object_mut(), extra.as_object()) {
            all.extend(extra.clone());
        }
        arguments
    };
    let mut mcp = Client::start(cli(&project, &deep).args(["mcp", "--socket"]).arg(&socket))?;
    let response = mcp.raw("memory_note_add", add(json!({})))?;
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(response["result"]["isError"], true, "{text}");
    assert!(
        text.contains("`atlas`") && text.contains("Nothing was written"),
        "{text}"
    );
    let listed = run(cli(&project, &project.root).args(["notes", "list"]))?;
    assert!(!listed.contains("note-1"), "{listed}");
    let checkpoint = json!({
        "task":"t","expect_revision":0,
        "checkpoint":{"goal":"g","assignee":"ag-1","stage":"s"}
    });
    let response = mcp.raw("memory_checkpoint_save", checkpoint)?;
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("Nothing was written"), "{text}");

    // A named workspace, or a directory of the served one, is a deliberate target.
    let (named, _) = mcp.call("memory_note_add", add(json!({"workspace":"atlas"})))?;
    assert!(named.contains("note-1"), "{named}");
    let served = add(json!({"cwd":project.root,"title":"Served"}));
    let (served, _) = mcp.call("memory_note_add", served)?;
    assert!(served.contains("note-2"), "{served}");
    // Reads keep following the enclosing workspace.
    let (read, _) = mcp.call("memory_note_list", json!({}))?;
    assert!(read.contains("Served"), "{read}");
    Ok(())
}

/// An MCP write from a member's linked worktree goes to the member's workspace, as every
/// other tool does, even when another served workspace encloses the worktree.
#[test]
fn an_mcp_write_follows_the_member_worktree() -> Result<()> {
    let project = Project::new()?;
    let other = project.sibling("other")?;
    member(&project)?;
    let worktree = member_worktree(&project, &other.root)?;
    let (_server, socket) = serve(&project, &[&project, &other])?;
    let mut mcp = Client::start(
        cli(&project, &worktree)
            .args(["mcp", "--socket"])
            .arg(&socket),
    )?;
    let note = json!({"category":"fact","title":"From the worktree","body":"b"});
    mcp.call("memory_note_add", note)?;
    let listed = run(cli(&project, &project.root).args(["notes", "list"]))?;
    assert!(listed.contains("From the worktree"), "{listed}");
    Ok(())
}

/// The member's worktree is nearer than an unserved workspace around it, so the write goes
/// to the member's workspace.
#[test]
fn an_mcp_write_follows_the_member_worktree_in_an_unserved_workspace() -> Result<()> {
    let project = Project::new()?;
    let other = project.sibling("other")?;
    member(&project)?;
    let worktree = member_worktree(&project, &nested(&other)?)?;
    let (_server, socket) = serve(&project, &[&project, &other])?;
    let mut mcp = Client::start(
        cli(&project, &worktree)
            .args(["mcp", "--socket"])
            .arg(&socket),
    )?;
    let note = json!({"category":"fact","title":"From the worktree","body":"b"});
    mcp.call("memory_note_add", note)?;
    let listed = run(cli(&project, &project.root).args(["notes", "list"]))?;
    assert!(listed.contains("From the worktree"), "{listed}");
    Ok(())
}

/// A resident that does not report `root_match` still takes unnamed MCP writes.
#[test]
fn an_older_resident_takes_an_unnamed_mcp_write() -> Result<()> {
    let project = Project::new()?;
    let socket = project.base.join("fake");
    let listener = UnixListener::bind(&socket)?;
    std::thread::spawn(move || -> std::io::Result<()> {
        loop {
            let (mut stream, _) = listener.accept()?;
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request)?;
            let text = if request.contains("From an older service") {
                "Added note-1"
            } else {
                "status"
            };
            let reply = json!({"version":1,"result":{"text":text,"data":{"workspace":"atlas"}}});
            stream.write_all(format!("{reply}\n").as_bytes())?;
        }
    });
    let mut mcp = Client::start(
        cli(&project, &project.root)
            .args(["mcp", "--socket"])
            .arg(&socket),
    )?;
    let note = json!({"category":"fact","title":"From an older service","body":"b"});
    let (added, _) = mcp.call("memory_note_add", note)?;
    assert!(added.contains("Added note-1"), "{added}");
    Ok(())
}

/// The launcher commands use the target check of note writes.
#[test]
fn launcher_commands_do_not_act_on_an_enclosing_workspace() -> Result<()> {
    let project = Project::new()?;
    let inner = nested(&project)?;
    let (_server, _) = serve(&project, &[&project])?;
    let commands = [
        &["notes", "vacuum", "plan"][..],
        &["notes", "vacuum", "apply", "--force"],
        &["notes", "vacuum", "close", "b-1"],
        &["notes", "review-digest"],
        &["notes", "review-digest", "--ack", "sha256:0"],
    ];
    for command in commands {
        let message = refused(cli(&project, &inner).args(command))?;
        assert!(
            message.contains("the resident does not serve the workspace of this directory"),
            "{command:?}: {message}"
        );
    }
    let message = refused(
        cli(&project, &project.root)
            .arg("--root")
            .arg(&project.root)
            .arg("--index-dir")
            .arg(&project.base)
            .args(["notes", "vacuum", "plan"]),
    )?;
    assert!(message.contains("--index-dir does not apply"), "{message}");
    for plan in [
        cli(&project, &project.root).args(["notes", "vacuum", "plan"]),
        cli(&project, &inner).args(["--workspace", "atlas", "notes", "vacuum", "plan"]),
        cli(&project, &project.root).args(["notes", "review-digest"]),
    ] {
        run(plan)?;
    }
    Ok(())
}

/// A note saved before the first index build is readable by its id.
#[test]
fn a_note_is_shown_before_the_first_index() -> Result<()> {
    let project = Project::new()?;
    project.add(&[("fact", "Early", json!({}))])?;
    ensure!(
        !project.store().with_file_name("index.sqlite").exists(),
        "the index was built"
    );
    let shown = run(cli(&project, &project.root).args(["show", "note-1"]))?;
    assert!(shown.contains("Early"), "{shown}");
    let message = refused(cli(&project, &project.root).args(["show", "note-9"]))?;
    assert!(message.contains("note-9"), "{message}");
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
            "--workspace",
            "atlas",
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

/// The notes of a project, as its own local read sees them.
fn stored(project: &Project) -> Result<Vec<(i64, i64, String)>> {
    let conn = rusqlite::Connection::open_with_flags(
        project.store(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut rows = conn.prepare("SELECT id, revision, title FROM notes ORDER BY id")?;
    let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Writes reach only the workspace of the directory: not an enclosing served project, not a
/// namesake of a private workspace, and not the served store when `--index-dir` picks another.
#[test]
fn a_write_never_lands_in_another_workspace() -> Result<()> {
    let alpha = Project::new()?;
    let beta = alpha.sibling("beta")?;
    alpha.add(&[("task", "Alpha open", json!({"status":"open"}))])?;
    beta.add(&[("task", "Beta open", json!({"status":"open"}))])?;
    let child = alpha.root.join("child");
    let namesake = alpha.root.join("nested/beta");
    let index = alpha.base.join("index");
    for dir in [&child, &namesake, &index] {
        fs::create_dir_all(dir)?;
    }
    for dir in [&child, &namesake] {
        run(cli(&alpha, dir)
            .arg("--root")
            .arg(dir)
            .args(["init", "--local"]))?;
        ensure!(
            dir.join(".agent-memory/config.toml").is_file(),
            "no private config"
        );
    }
    let (_server, _) = serve(&alpha, &[&alpha, &beta])?;
    let before = (stored(&alpha)?, stored(&beta)?);
    let body = alpha.base.join("body.md");
    fs::write(&body, "Body.")?;
    let body = body.to_str().unwrap_or_default();
    let add = [
        "notes",
        "add",
        "--category",
        "fact",
        "--title",
        "Stray",
        "--body-file",
        body,
    ];
    let update = ["notes", "update", "note-1", "--title", "Stray"];
    let supersede = [
        "notes",
        "supersede",
        "note-1",
        "--title",
        "Stray",
        "--body-file",
        body,
    ];
    for command in [&add[..], &update, &supersede] {
        for (dir, expected) in [
            (&child, "does not serve the workspace of this directory"),
            (&namesake, "serves another directory as workspace `beta`"),
        ] {
            let message = refused(cli(&alpha, dir).args(command))?;
            assert!(
                message.contains(expected) && message.contains("nothing was written"),
                "{message}"
            );
        }
        // A state directory this user cannot read says nothing about its workspace.
        let state = child.join(".agent-memory");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o000))?;
        let message = refused(cli(&alpha, &child).args(command));
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        let message = message?;
        assert!(message.contains("nothing was written"), "{message}");

        let message = refused(
            cli(&alpha, &alpha.base)
                .arg("--root")
                .arg(&alpha.root)
                .arg("--index-dir")
                .arg(&index)
                .args(command),
        )?;
        assert!(
            message.contains("--index-dir does not apply to note writes"),
            "{message}"
        );
    }
    assert_eq!((stored(&alpha)?, stored(&beta)?), before);

    // The same commands from a served root, or a directory inside it, name their target.
    let added = run(cli(&alpha, &beta.root).args(add))?;
    assert!(
        added.starts_with("Added note-2") && added.ends_with("Workspace: beta\n"),
        "{added}"
    );
    let inside = alpha.root.join("nested");
    let updated = run(cli(&alpha, &inside).args(update))?;
    assert!(updated.ends_with("Workspace: atlas\n"), "{updated}");
    let data: serde_json::Value =
        serde_json::from_str(&run(cli(&alpha, &beta.root).arg("--json").args(update))?)?;
    assert_eq!(data["workspace"], "beta", "{data}");
    Ok(())
}

/// Run a CLI command against a socket that answers one request with `reply`.
fn answered(project: &Project, command: &mut Command, reply: &str) -> Result<String> {
    let socket = project.base.join("fake");
    let _ = fs::remove_file(&socket);
    fs::write(
        &project.service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let listener = UnixListener::bind(&socket)?;
    let reply = format!("{reply}\n");
    let resident = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut stream, _) = listener.accept()?;
        BufReader::new(&stream).read_line(&mut String::new())?;
        stream.write_all(reply.as_bytes())
    });
    let message = refused(command)?;
    resident
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
    Ok(message)
}

#[test]
fn refusals_from_the_resident_are_worded_exactly() -> Result<()> {
    let project = Project::new()?;
    let message = answered(
        &project,
        cli(&project, &project.base).args(["show", "note-1"]),
        r#"{"version":1,"error":"unauthorized"}"#,
    )?;
    assert_eq!(
        message,
        "no .agent-memory/config.toml found from this directory upward. Add `--workspace NAME` \
         to read a workspace the memory service serves; this account may not list the served \
         workspaces; use the `name` from the project's .agent-memory/config.toml, by default \
         its directory name. `agent-memory init` creates a workspace here.\n"
    );

    let body = project.base.join("body.md");
    fs::write(&body, "Body.")?;
    let add = |cwd: &Path, workspace: &[&str]| {
        let mut command = cli(&project, cwd);
        command
            .args(workspace)
            .args(["notes", "add", "--category", "fact", "--title", "T"])
            .arg("--body-file")
            .arg(&body);
        command
    };
    // A failure reported after sending a write may follow the commit.
    let message = answered(
        &project,
        &mut add(&project.root, &["--workspace", "atlas"]),
        r#"{"version":1,"error":"request_unavailable"}"#,
    )?;
    assert!(message.contains("may have been saved"), "{message}");
    // A resident that cannot confirm the root of a local config is not written to.
    let message = answered(
        &project,
        &mut add(&project.root, &[]),
        r#"{"version":1,"result":{"text":"","data":{"workspace":"atlas"}}}"#,
    )?;
    assert!(
        message.contains("older than this command") && message.contains("Nothing was written"),
        "{message}"
    );
    Ok(())
}
