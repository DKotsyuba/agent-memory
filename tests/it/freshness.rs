//! Freshness signals end to end: a private resident and MCP clients in the project and in a
//! linked worktree.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde_json::json;

use super::{
    execute, git, memory_bin,
    notes::{Client, IDENTITY},
};

struct Resident(Child);

impl Drop for Resident {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn answers_say_what_is_outdated_for_the_caller() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("atlas");
    let task = base.join("worktrees/atlas/task");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(base.join("worktrees/atlas"))?;
    let socket_dir = base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = base.join("config.toml");
    fs::write(&service, "")?;
    fs::write(
        root.join("guide.md"),
        "# Stand guide\nThe teststand is working.\n",
    )?;
    fs::write(
        root.join("release.md"),
        "# Release\nreleaseterm explains the steps\n",
    )?;
    let publish = |message: &str| -> Result<()> {
        git(&root, &["add", "-A"])?;
        git(&root, &["commit", "-q", "--allow-empty", "-m", message])?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(())
    };
    git(&root, &["init", "-q", "-b", "main"])?;
    // The base is some days old: a document changed on the decision day counts as current.
    fs::write(
        root.join("current.md"),
        "# Current\nThe teststand is stopped.\n",
    )?;
    let earlier = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - 10 * 86_400;
    git(&root, &["add", "guide.md", "release.md"])?;
    execute(
        Command::new("git")
            .current_dir(&root)
            .env("GIT_COMMITTER_DATE", format!("@{earlier} +0000"))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(["commit", "-q", "-m", "Establish base"]),
    )?;
    publish("Say the stand is stopped")?;
    let target = task
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
    git(&root, &["worktree", "add", "-q", "-b", "feat/task", target])?;
    fs::write(
        task.join("release.md"),
        "# Release\nreleaseterm explains the steps and the rollback\n",
    )?;
    git(&task, &["add", "."])?;
    git(&task, &["commit", "-q", "-m", "Branch work"])?;
    let head = String::from_utf8(git(&task, &["rev-parse", "HEAD"])?.stdout)?;
    let short = &head.trim()[..12];

    let memory = |cwd: &Path| {
        let mut command = memory_bin();
        command
            .current_dir(cwd)
            .arg("--service-config")
            .arg(&service);
        for name in IDENTITY {
            command.env_remove(name);
        }
        command
    };
    execute(memory(&root).arg("init"))?;
    execute(memory(&root).args(["build", "--bm25"]))?;
    let mut server = Resident(
        memory(&root)
            .args(["serve", "--refresh-seconds", "1", "--socket"])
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
    let client = |cwd: &Path| {
        Client::start(
            memory(cwd)
                .args(["mcp", "--structured", "--socket"])
                .arg(&socket),
        )
    };
    let mut in_root = client(&root)?;
    let mut in_task = client(&task)?;

    // A clean checkout: no marker. The caller's branch wins over the matching base copy,
    // and the project checkout still gets the base.
    let query = json!({"query":"releaseterm explains the steps"});
    let (page, _) = in_task.call("memory_search", query.clone())?;
    let first = page.lines().find(|line| line.starts_with("1. "));
    ensure!(
        first.is_some_and(|line| line.contains(&format!("atlas@{short}:release.md"))),
        "{page}"
    );
    ensure!(!page.contains("your checkout"), "{page}");
    let (page, _) = in_root.call("memory_search", query.clone())?;
    let first = page.lines().find(|line| line.starts_with("1. "));
    ensure!(
        first.is_some_and(|line| line.contains("release.md") && !line.contains(short)),
        "the base stays first for the project checkout: {page}"
    );

    // An uncommitted edit marks search, show and pack; the content is not sent or indexed.
    fs::write(task.join("release.md"), "# Release\ndirtymarker\n")?;
    let marked = format!("check the local file: atlas@{short}:release.md");
    for (tool, arguments) in [
        ("memory_search", query.clone()),
        (
            "memory_show",
            json!({"reference":format!("atlas@{short}:release.md")}),
        ),
        (
            "memory_pack",
            json!({"refs":[format!("atlas@{short}:release.md:1-2")],"query":"releaseterm"}),
        ),
    ] {
        let (page, _) = in_task.call(tool, arguments)?;
        ensure!(page.contains(&marked), "{tool}: {page}");
        ensure!(!page.contains("dirtymarker"), "{tool}: {page}");
    }
    let found = execute(memory(&task).arg("--root").arg(&root).args([
        "search",
        "--bm25",
        "--evidence",
        "releaseterm explains",
    ]))?;
    // The CLI reports it on stderr and leaves stdout as indexed.
    let said = String::from_utf8_lossy(&found.stderr);
    ensure!(said.contains(&marked), "{said}");
    ensure!(!String::from_utf8_lossy(&found.stdout).contains("your checkout"));
    git(&task, &["checkout", "-q", "--", "release.md"])?;

    // A decision that affects the guide warns next to it, naming the decision and date.
    let (_, decision) = in_root.call(
        "memory_note_add",
        json!({
            "category":"decision",
            "title":"Stop the stand",
            "body":"The stand is stopped.",
            "links":[
                {"kind":"affects","target":"atlas@origin/main:guide.md"},
                {"kind":"affects","target":"atlas@origin/main:current.md"}
            ]
        }),
    )?;
    let warning = format!("newer decision note-{}", decision["id"]);
    // Changed today, on the decision day: it may well state the decision already.
    let (page, _) = in_root.call(
        "memory_show",
        json!({"reference":"atlas@origin/main:current.md"}),
    )?;
    ensure!(!page.contains("newer decision"), "{page}");
    // A note that a later decision affects warns in a batch read as in a single one.
    let (_, fact) = in_root.call(
        "memory_note_add",
        json!({"category":"fact","title":"Stand runs nightly","body":"Nightly tests."}),
    )?;
    let note = format!("note-{}", fact["id"]);
    std::thread::sleep(Duration::from_millis(10));
    let (_, later) = in_root.call(
        "memory_note_add",
        json!({
            "category":"decision","title":"No nightly runs","body":"Stop them.",
            "links":[{"kind":"affects","target":note}]
        }),
    )?;
    let about_note = format!("newer decision note-{}", later["id"]);
    for (tool, arguments) in [
        ("memory_show", json!({"reference":note})),
        ("memory_show_batch", json!({"refs":[note]})),
    ] {
        let (page, _) = in_root.call(tool, arguments)?;
        ensure!(page.contains(&about_note), "{tool}: {page}");
    }
    for (tool, arguments) in [
        (
            "memory_show_batch",
            json!({"refs":["atlas@origin/main:guide.md"]}),
        ),
        ("memory_search", json!({"query":"teststand working guide"})),
        (
            "memory_show",
            json!({"reference":"atlas@origin/main:guide.md"}),
        ),
        (
            "memory_pack",
            json!({"refs":["atlas@origin/main:guide.md:1-2"],"query":"teststand"}),
        ),
    ] {
        let (page, _) = in_root.call(tool, arguments)?;
        ensure!(page.contains(&warning), "{tool}: {page}");
    }

    // A task whose tracker id a later base commit names becomes possibly done.
    let (_, added) = in_root.call(
        "memory_note_add",
        json!({
            "category":"task","title":"Harden the upload","body":"Retry once.",
            "external_id":"AB-12"
        }),
    )?;
    let listing = json!({"category":"task","state":"possibly_done"});
    let (_, data) = in_root.call("memory_note_list", listing.clone())?;
    ensure!(data["total"] == 0, "{data}");
    // Commit times are whole seconds; the commit must not precede the task.
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(root.join("upload.md"), "# Upload\nretried\n")?;
    publish("Retry uploads once (AB-12)")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let data = loop {
        let (_, data) = in_root.call("memory_note_list", listing.clone())?;
        if data["total"] == 1 {
            break data;
        }
        ensure!(Instant::now() < deadline, "task not flagged: {data}");
        std::thread::sleep(Duration::from_millis(100));
    };
    ensure!(data["items"][0]["status"] == "open", "{data}");
    ensure!(
        data["items"][0]["possibly_done"]
            .as_str()
            .is_some_and(|reason| reason.contains("mentions AB-12"))
            && data["items"][0].get("stale").is_none(),
        "{data} {added}"
    );
    // The hint is no staleness: search keeps the task and gives it no label.
    let (page, _) = in_root.call("memory_search", json!({"query":"Harden the upload"}))?;
    ensure!(
        page.contains("Harden the upload") && !page.contains("STALE"),
        "{page}"
    );
    // Updating the task dismisses it.
    in_root.call(
        "memory_note_update",
        json!({"id":format!("note-{}", added["id"]),"append":"Only step one is merged."}),
    )?;
    let (_, data) = in_root.call("memory_note_list", listing)?;
    ensure!(data["total"] == 0, "not dismissed: {data}");

    // The main checkout on a side branch: the answer says once why HEAD is not indexed.
    git(&root, &["checkout", "-q", "-b", "side"])?;
    git(&root, &["commit", "-q", "--allow-empty", "-m", "Side work"])?;
    let (page, _) = in_root.call("memory_search", query)?;
    ensure!(
        page.matches("is not indexed (the main checkout is not indexed as a branch)")
            .count()
            == 1,
        "{page}"
    );
    Ok(())
}
