//! Local-change marker tests against real Git checkouts.

use std::{fs, os::unix::fs::PermissionsExt};

use serde_json::{Value, json};

use super::*;

/// A main checkout `member` with three committed files and its base commit.
struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
    base: String,
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Memory Test",
            "-c",
            "user.email=memory@example.test",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().canonicalize()?.join("member");
        fs::create_dir_all(repo.join("docs"))?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (path, body) in [
            ("a.rs", "fn a() {}\n"),
            ("b.rs", "fn b() {}\n"),
            ("docs/Run Guide.md", "# Run\n"),
        ] {
            fs::write(repo.join(path), body)?;
        }
        git(&repo, &["add", "."])?;
        git(&repo, &["commit", "-q", "-m", "base"])?;
        let base = git(&repo, &["rev-parse", "HEAD"])?;
        Ok(Self { temp, repo, base })
    }

    fn facts(&self, overlays: &[(&str, &str)]) -> Value {
        let mut revisions = vec![self.base.clone()];
        revisions.extend(overlays.iter().map(|(rev, _)| (*rev).to_owned()));
        let names: BTreeMap<_, _> = overlays.iter().copied().collect();
        json!({"repo": "member", "revisions": {"member": revisions},
               "worktrees": {"member": names}})
    }

    /// Commit a new file on a linked worktree branch; returns the checkout and its HEAD.
    fn worktree(&self, branch: &str, date: Option<&str>) -> Result<(PathBuf, String)> {
        let dir = self.temp.path().canonicalize()?.join(branch);
        let target = dir.to_str().context("non-UTF-8 test path")?;
        git(&self.repo, &["worktree", "add", "-q", "-b", branch, target])?;
        fs::write(dir.join("a.rs"), format!("fn {branch}() {{}}\n"))?;
        git(&dir, &["add", "."])?;
        let mut commit = vec!["commit", "-q", "-m", "work"];
        let date = date.map(|date| format!("--date={date}"));
        commit.extend(date.as_deref());
        git(&dir, &commit)?;
        let head = git(&dir, &["rev-parse", "HEAD"])?;
        Ok((dir, head))
    }
}

const PAGE: &str = "1. [production] member@origin/main:a.rs:1-1\n    1  fn a() {}\n\
                    2. [production] member@origin/main:b.rs:1-1\n\
                    3. [doc] member@origin/main:docs/Run Guide.md:1-1\n\
                    4. [doc] other@origin/main:a.rs:1-1\n";

fn marker(page: &str, cwd: &Path, facts: &Value) -> Result<Marker> {
    Ok(Scan::new(page, &[], cwd)
        .context("no checkout")?
        .finish(Some(facts)))
}

#[test]
fn refs_are_read_from_pages_and_requests() {
    let text = "⟨r@abcdef123456:src/a b.rs:3-9⟩\nsee r@origin/main:docs/x.md.\n\
                commit r@abcdef123456 and mail@example.com: nothing";
    assert_eq!(
        shown(text, &["r@HEAD:c.rs"]),
        [
            ("r".into(), "abcdef123456".into(), "src/a b.rs".into()),
            ("r".into(), "origin/main".into(), "docs/x.md".into()),
            ("r".into(), "HEAD".into(), "c.rs".into()),
        ]
    );
}

/// Modified, staged, deleted and renamed files are marked; an unrelated untracked file is
/// not, and an untouched checkout gets no line at all.
#[test]
fn local_edits_of_shown_files_are_marked() -> Result<()> {
    let fixture = Fixture::new()?;
    let facts = fixture.facts(&[]);
    let clean = marker(PAGE, &fixture.repo, &facts)?;
    assert_eq!(clean, Marker::default());
    assert_eq!(clean.lines(1000), "");

    fs::write(fixture.repo.join("untracked.rs"), "fn new() {}\n")?;
    fs::write(fixture.repo.join("a.rs"), "fn a() { changed() }\n")?;
    fs::write(fixture.repo.join("docs/Run Guide.md"), "# Run it\n")?;
    git(&fixture.repo, &["add", "docs/Run Guide.md"])?;
    fs::remove_file(fixture.repo.join("b.rs"))?;
    let found = marker(PAGE, &fixture.repo.join("docs"), &facts)?;
    assert_eq!(
        found.changed,
        [
            "member@origin/main:b.rs (missing)",
            "member@origin/main:a.rs",
            "member@origin/main:docs/Run Guide.md",
        ]
    );
    let lines = found.lines(1000);
    assert!(lines.contains("check the local file: member@"), "{lines}");
    assert_eq!(
        found.lines(60),
        "3 shown files differ locally; check them.\n"
    );
    assert_eq!(found.lines(5), "");

    git(&fixture.repo, &["checkout", "-q", "--", "a.rs"])?;
    git(&fixture.repo, &["mv", "a.rs", "renamed.rs"])?;
    let renamed = marker(PAGE, &fixture.repo, &facts)?;
    assert!(
        renamed
            .changed
            .contains(&"member@origin/main:a.rs (missing)".into()),
        "{renamed:?}"
    );
    // An untracked file at an indexed path is compared by content like any other.
    git(&fixture.repo, &["rm", "-q", "--cached", "renamed.rs"])?;
    fs::write(fixture.repo.join("a.rs"), "fn a() {}\n")?;
    git(
        &fixture.repo,
        &["rm", "-q", "--cached", "--ignore-unmatch", "a.rs"],
    )?;
    let untracked = marker(PAGE, &fixture.repo, &facts)?;
    assert!(
        !untracked.changed.iter().any(|name| name.contains(":a.rs")),
        "{untracked:?}"
    );
    Ok(())
}

/// The checkout is the linked worktree that holds the working directory: a ref of its own
/// indexed head matches, the base ref of the file it changed does not.
#[test]
fn linked_worktrees_compare_their_own_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let (dir, head) = fixture.worktree("feat", None)?;
    let facts = fixture.facts(&[(&head, "feat")]);
    let page = format!(
        "1. member@origin/main:a.rs:1-1\n2. member@{}:a.rs:1-1\n",
        &head[..12]
    );
    let found = marker(&page, &dir, &facts)?;
    assert_eq!(found.changed, ["member@origin/main:a.rs"]);
    assert_eq!(found.unindexed, None);
    // Without the service naming the member, the indexed base commit identifies it.
    let mut anonymous = facts.clone();
    anonymous["repo"] = Value::Null;
    assert_eq!(marker(&page, &dir, &anonymous)?, found);
    Ok(())
}

/// A project directory outside any checkout compares the member checkouts under it.
#[test]
fn a_project_directory_compares_its_members() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.repo.join("a.rs"), "fn a() { changed() }\n")?;
    let mut facts = fixture.facts(&[]);
    facts["repo"] = Value::Null;
    let project = fixture.repo.parent().context("no parent")?;
    let found = marker(PAGE, project, &facts)?;
    assert_eq!(found.changed, ["member@origin/main:a.rs"]);
    assert!(Scan::new("no refs", &[], project).is_none());
    Ok(())
}

/// The reason an unindexed HEAD has no overlay is named once, when it is known.
#[test]
fn unindexed_heads_say_why() -> Result<()> {
    let fixture = Fixture::new()?;
    let (dir, head) = fixture.worktree("feat", None)?;
    let reason = |dir: &Path, facts: &Value| -> Result<String> {
        Ok(marker(PAGE, dir, facts)?.unindexed.unwrap_or_default())
    };
    let base = fixture.facts(&[]);
    assert!(reason(&dir, &base)?.contains("last refresh did not include it"));
    let mut limited = base.clone();
    limited["warnings"] = json!([format!(
        "member: skipped branch feat ({}): over the limit of 8 overlays",
        dir.display()
    )]);
    assert!(reason(&dir, &limited)?.ends_with("(over the limit of 8 overlays)"));
    let older = fixture.facts(&[(&fixture.base, "feat")]);
    let mut older = older;
    older["revisions"]["member"] = json!([fixture.base, "f".repeat(40)]);
    older["worktrees"]["member"] = json!({ "f".repeat(40): "feat" });
    assert!(reason(&dir, &older)?.contains("older commit of this branch"));
    let lines = marker(PAGE, &dir, &limited)?.lines(1000);
    assert!(
        lines.contains(&format!("HEAD {} of your checkout", &head[..12]))
            && lines.contains("results show the base and other branches"),
        "{lines}"
    );

    // Merged: the branch commit is the indexed base now.
    let mut merged = base.clone();
    merged["revisions"]["member"] = json!([head]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "after"])?;
    let after = git(&dir, &["rev-parse", "HEAD"])?;
    merged["revisions"]["member"] = json!([after]);
    git(&dir, &["reset", "-q", "--hard", &head])?;
    assert!(reason(&dir, &merged)?.contains("already contained in origin/main"));
    // The main checkout merely behind its base needs no line.
    assert_eq!(marker(PAGE, &fixture.repo, &merged)?.unindexed, None);

    let (idle, _) = fixture.worktree("old", Some("2000-01-01T00:00:00Z"))?;
    // `--date` sets the author time; idleness is judged by the committer time.
    let output = Command::new("git")
        .current_dir(&idle)
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["commit", "-q", "--amend", "--no-edit"])
        .output()?;
    ensure!(output.status.success(), "amend failed");
    assert!(reason(&idle, &base)?.contains("idle branches are left out"));
    Ok(())
}

/// Repository configuration that runs programs on status, diff, checkout or hashing is
/// never triggered.
#[test]
fn hostile_git_configuration_runs_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    let ran = fixture.temp.path().join("ran");
    let script = fixture.temp.path().join("evil.sh");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch {}\ncat\n", ran.display()),
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let script = script.to_str().context("non-UTF-8 test path")?;
    fs::create_dir_all(fixture.repo.join(".git/hooks"))?;
    fs::write(
        fixture.repo.join(".git/info/attributes"),
        "* filter=evil diff=evil\n",
    )?;
    for (key, value) in [
        ("core.fsmonitor", script),
        ("filter.evil.clean", script),
        ("filter.evil.smudge", script),
        ("filter.evil.process", script),
        ("diff.evil.textconv", script),
        ("core.hooksPath", ".git/hooks"),
    ] {
        git(&fixture.repo, &["config", key, value])?;
    }
    fs::write(fixture.repo.join("a.rs"), "fn a() { changed() }\n")?;
    let found = marker(PAGE, &fixture.repo, &fixture.facts(&[]))?;
    assert_eq!(found.changed, ["member@origin/main:a.rs"]);
    assert!(!ran.exists());
    Ok(())
}

/// A slow or failing check reports that nothing was checked and claims no file unchanged.
#[test]
fn failed_checks_say_that_nothing_was_checked() -> Result<()> {
    let fixture = Fixture::new()?;
    let facts = fixture.facts(&[]);
    let scan = Scan::new(PAGE, &[], &fixture.repo).context("no checkout")?;
    let missing = scan.finish(None);
    assert_eq!(
        missing.lines(1000),
        "Local changes were not checked: the index state is unavailable.\n"
    );

    let slow = fixture.temp.path().join("slow-git");
    fs::write(&slow, "#!/bin/sh\nexec sleep 30\n")?;
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o755))?;
    let scan = Scan {
        program: slow.into(),
        ..scan
    };
    let started = Instant::now();
    let timed_out = scan.finish_within(Some(&facts), Duration::from_millis(100));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(timed_out.unchecked.as_deref(), Some("Git timed out"));
    assert!(timed_out.changed.is_empty());

    // The indexed commit is not in this checkout.
    let mut unknown = facts.clone();
    unknown["revisions"]["member"] = json!(["f".repeat(40)]);
    let lacking = marker(PAGE, &fixture.repo, &unknown)?;
    assert!(
        lacking
            .unchecked
            .is_some_and(|reason| reason.contains("lacks the indexed commit"))
    );
    Ok(())
}
