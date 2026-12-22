//! Discovered work branches: what an overlay holds, when it drops out and how a refresh is
//! bounded.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use agent_memory_core::{
    classify::{Classifier, FileKind, FileRules},
    redact::Redactor,
    source::{Repo, SnapshotFile, SourceBatch, SourcePlugin},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::{Discovery, GitSource};

/// Run Git with a fixed identity; `date` pins both author and committer time.
fn git_at(path: &Path, args: &[&str], date: Option<&str>) -> Result<String> {
    let mut command = Command::new("git");
    command.current_dir(path).args([
        "-c",
        "user.name=Memory Test",
        "-c",
        "user.email=memory@example.test",
        "-c",
        "core.hooksPath=/dev/null",
    ]);
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = command.args(args).output()?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    git_at(path, args, None)
}

/// A member with a base on `origin/main` and a worktree root next to it.
struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
    roots: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("member");
        let roots = temp.path().join("worktrees");
        fs::create_dir_all(&repo)?;
        fs::create_dir_all(&roots)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        fs::write(repo.join("base.md"), "# base\nbasemarker")?;
        fs::write(repo.join("shared.md"), "# shared\nsharedfirst")?;
        git(&repo, &["add", "."])?;
        git(&repo, &["commit", "-q", "-m", "base"])?;
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(Self { temp, repo, roots })
    }

    /// Add a linked worktree at `dir` on a new `branch` from `start`.
    fn worktree(&self, dir: &Path, branch: &str, start: &str) -> Result<()> {
        let target = dir
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
        git(
            &self.repo,
            &["worktree", "add", "-q", "-b", branch, target, start],
        )?;
        Ok(())
    }

    /// Commit `files` in a checkout, optionally at a fixed date; returns the new head.
    fn commit(&self, dir: &Path, files: &[(&str, &str)], date: Option<&str>) -> Result<String> {
        for (path, body) in files {
            fs::write(dir.join(path), body)?;
        }
        git(dir, &["add", "."])?;
        git_at(dir, &["commit", "-q", "-m", "work"], date)?;
        git(dir, &["rev-parse", "HEAD"])
    }

    fn discovery(&self) -> Result<Discovery> {
        Ok(Discovery {
            roots: vec![self.roots.canonicalize()?],
            max_overlays: 8,
            max_files: 400,
            idle_days: 14,
        })
    }

    fn member(&self) -> Repo {
        Repo {
            name: "member".into(),
            path: self.repo.clone(),
            worktrees: Vec::new(),
            base: None,
        }
    }
}

fn collect(repos: &[Repo], discovery: &Discovery) -> Result<(String, SourceBatch)> {
    let classifier = Classifier::new(&FileRules::default())?;
    let source = GitSource {
        repos,
        docs_roots: &[],
        classifier: &classifier,
        commit_days: 3650,
        index: None,
        languages: &[],
        branches: discovery,
    };
    let stamp = source.stamp()?.unwrap_or_default();
    Ok((stamp, source.collect(&Redactor::with_key(None)?)?))
}

/// The revisions holding `path` in a snapshot.
fn revs_of(batch: &SourceBatch, path: &str) -> Vec<String> {
    batch
        .files
        .iter()
        .filter(|file| file.path == path)
        .map(|file| file.rev.clone())
        .collect()
}

fn overlays(batch: &SourceBatch) -> usize {
    batch.revisions["member"].len() - 1
}

#[test]
fn requested_raw_digest_uses_the_blob_even_when_the_body_is_cached() -> Result<()> {
    let fixture = Fixture::new()?;
    let rev = git(&fixture.repo, &["rev-parse", "HEAD"])?;
    let index = fixture.temp.path().join("index.sqlite");
    let redactor = Redactor::with_key(None)?;
    let mut cache = agent_memory_core::store::writable(&index)?;
    let tx = cache.transaction()?;
    let cached_body = "Redacted fixture text";
    agent_memory_core::refresh::stage_sources(
        &tx,
        &[SnapshotFile {
            repo: "member".into(),
            rev,
            path: "base.md".into(),
            kind: FileKind::Doc,
            body: cached_body.into(),
        }],
        &redactor,
    )?;
    tx.commit()?;
    let source = GitSource {
        repos: &[fixture.member()],
        docs_roots: &[],
        classifier: &Classifier::new(&FileRules::default())?,
        commit_days: 3650,
        index: Some(&index),
        languages: &[],
        branches: &fixture.discovery()?,
    };
    let collect = || {
        source.collect_with_source_digests(&redactor, &Default::default(), &|repo, path| {
            repo == "member" && path == "base.md"
        })
    };
    let batch = collect()?;
    let file = batch
        .files
        .iter()
        .find(|f| f.path == "base.md")
        .context("missing cached file")?;
    let expected = format!(
        "{:x}",
        Sha256::digest(fs::read(fixture.repo.join("base.md"))?)
    );
    let reference = agent_memory_core::reference::FileRef {
        repo: &file.repo,
        rev: &file.rev,
        path: &file.path,
        lines: None,
        part: None,
    }
    .to_string();
    assert_eq!(file.body, cached_body);
    assert_eq!(batch.raw_source_digests.get(&reference), Some(&expected));
    assert_eq!(batch.raw_source_digests.len(), 1);

    let oid = git(&fixture.repo, &["rev-parse", "HEAD:base.md"])?;
    let (fanout, object) = oid.split_at_checked(2).context("invalid fixture blob ID")?;
    fs::remove_file(fixture.repo.join(".git/objects").join(fanout).join(object))?;
    let missing = collect()?;
    assert!(
        missing
            .files
            .iter()
            .any(|file| file.path == "base.md" && file.body == cached_body)
    );
    assert!(missing.raw_source_digests.is_empty());
    Ok(())
}

/// A branch in a worktree under the root is indexed at its head with only the files it
/// changed, labelled with its branch name. A file the base changed after the fork stays
/// base-only; a worktree outside the roots and uncommitted edits are not indexed and do not
/// change the stamp.
#[test]
fn discovered_branch_overlay_holds_its_committed_changes_only() -> Result<()> {
    let fixture = Fixture::new()?;
    let task = fixture.roots.join("member").join("task");
    fs::create_dir_all(task.parent().unwrap_or(&fixture.roots))?;
    fixture.worktree(&task, "feat/task", "main")?;
    let head = fixture.commit(&task, &[("new.md", "# new\nbranchmarker")], None)?;
    let outside = fixture.temp.path().join("elsewhere");
    fixture.worktree(&outside, "other", "main")?;
    fixture.commit(&outside, &[("other.md", "# other\noutsidemarker")], None)?;
    // The base moves on after the fork: the branch's old copy of shared.md is not its change.
    let base = fixture.commit(
        &fixture.repo,
        &[("shared.md", "# shared\nsharednext")],
        None,
    )?;
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", &base],
    )?;

    let discovery = fixture.discovery()?;
    let (stamp, batch) = collect(&[fixture.member()], &discovery)?;
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
    assert_eq!(batch.revisions["member"], [base.clone(), head.clone()]);
    assert_eq!(revs_of(&batch, "new.md"), std::slice::from_ref(&head));
    assert_eq!(revs_of(&batch, "shared.md"), std::slice::from_ref(&base));
    assert_eq!(revs_of(&batch, "base.md"), std::slice::from_ref(&base));
    assert!(revs_of(&batch, "other.md").is_empty());
    assert_eq!(batch.worktrees["member"][&head], "feat/task");

    // Uncommitted and staged edits stay out of the index and out of the stamp.
    fs::write(task.join("new.md"), "# new\ndirtymarker")?;
    fs::write(task.join("staged.md"), "# staged\nstagedmarker")?;
    git(&task, &["add", "staged.md"])?;
    let (dirty, batch) = collect(&[fixture.member()], &discovery)?;
    assert_eq!(
        dirty, stamp,
        "an uncommitted edit must not trigger a refresh"
    );
    assert!(revs_of(&batch, "staged.md").is_empty());
    assert!(
        batch
            .files
            .iter()
            .all(|file| !file.body.contains("dirtymarker")),
        "uncommitted text must not be indexed"
    );

    // Discovery off: only the base.
    let (_, batch) = collect(&[fixture.member()], &Discovery::default())?;
    assert_eq!(batch.revisions["member"], [base]);
    Ok(())
}

/// An overlay drops out once its head is merged into the base, contained in another active
/// branch, idle for longer than `idle_days`, or its worktree is removed; each change moves
/// the stamp. Worktrees sharing a head share one overlay.
#[test]
fn merged_contained_idle_and_removed_overlays_drop_out() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.roots.join("first");
    let second = fixture.roots.join("second");
    let twin = fixture.roots.join("twin");
    let idle = fixture.roots.join("idle");
    fixture.worktree(&first, "feat/first", "main")?;
    let contained = fixture.commit(&first, &[("first.md", "# first\nfirstmarker")], None)?;
    fixture.worktree(&second, "feat/second", "feat/first")?;
    let head = fixture.commit(&second, &[("second.md", "# second\nsecondmarker")], None)?;
    fixture.worktree(&twin, "feat/twin", "feat/second")?;
    fixture.worktree(&idle, "feat/idle", "main")?;
    fixture.commit(
        &idle,
        &[("idle.md", "# idle\nidlemarker")],
        Some("2000-01-01T00:00:00Z"),
    )?;

    let discovery = fixture.discovery()?;
    let (before, batch) = collect(&[fixture.member()], &discovery)?;
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
    // feat/first is contained in feat/second and feat/twin shares its head: one overlay
    // that holds both branches' changes.
    assert_eq!(overlays(&batch), 1, "{:?}", batch.revisions);
    assert_eq!(revs_of(&batch, "first.md"), std::slice::from_ref(&head));
    assert_eq!(revs_of(&batch, "second.md"), std::slice::from_ref(&head));
    assert!(
        revs_of(&batch, "idle.md").is_empty(),
        "an idle branch is left out"
    );
    assert!(!batch.revisions["member"].contains(&contained));
    let label = &batch.worktrees["member"][&head];
    assert!(label == "feat/second" || label == "feat/twin", "{label}");

    // A longer idle window admits the old branch.
    let patient = Discovery {
        idle_days: 365 * 100,
        ..fixture.discovery()?
    };
    let (_, batch) = collect(&[fixture.member()], &patient)?;
    assert_eq!(overlays(&batch), 2);

    // Removing the worktrees of the head leaves only the base; no warning for a vanished
    // discovered worktree.
    fs::remove_dir_all(&second)?;
    fs::remove_dir_all(&twin)?;
    let (removed, batch) = collect(&[fixture.member()], &discovery)?;
    assert_ne!(removed, before);
    // feat/first is no longer contained in a live branch, so it is indexed again.
    assert_eq!(
        &batch.revisions["member"][1..],
        std::slice::from_ref(&contained)
    );
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);

    // Merged into the base: the overlay disappears and the stamp moves.
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", &head],
    )?;
    let (merged, batch) = collect(&[fixture.member()], &discovery)?;
    assert_ne!(merged, removed);
    assert_eq!(overlays(&batch), 0, "{:?}", batch.revisions);
    assert!(batch.worktrees.is_empty());
    assert_eq!(revs_of(&batch, "first.md"), [head]);
    Ok(())
}

/// A refresh indexes at most `max_overlays` overlays and `max_files` overlay files, most
/// recent first; configured worktrees are always admitted. What is left out is a warning.
#[test]
fn overlay_count_and_file_budget_bound_a_refresh() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut heads = Vec::new();
    for (at, (name, files)) in [("old", 1), ("middle", 2), ("new", 2)]
        .into_iter()
        .enumerate()
    {
        let dir = fixture.roots.join(name);
        fixture.worktree(&dir, &format!("feat/{name}"), "main")?;
        let bodies: Vec<(String, String)> = (0..files)
            .map(|n| {
                (
                    format!("{name}{n}.md"),
                    format!("# {name}\nmarker{name}{n}"),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = bodies
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let date = format!("@{} +0000", now() - 3600 * (3 - at as i64));
        heads.push(fixture.commit(&dir, &refs, Some(&date))?);
    }
    // The two most recent fit the count; the oldest is reported.
    let count = Discovery {
        max_overlays: 2,
        ..fixture.discovery()?
    };
    let (_, batch) = collect(&[fixture.member()], &count)?;
    assert_eq!(
        batch.revisions["member"][1..],
        [heads[2].clone(), heads[1].clone()]
    );
    assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
    assert!(
        batch.warnings[0].contains("feat/old") && batch.warnings[0].contains("limit of 2"),
        "{:?}",
        batch.warnings
    );

    // Three files: the newest (2) fits, the middle (2) does not, the oldest (1) does.
    let files = Discovery {
        max_files: 3,
        ..fixture.discovery()?
    };
    let (_, batch) = collect(&[fixture.member()], &files)?;
    assert_eq!(
        batch.revisions["member"][1..],
        [heads[2].clone(), heads[0].clone()]
    );
    let overlay_files = batch
        .files
        .iter()
        .filter(|file| file.rev != batch.revisions["member"][0]);
    assert_eq!(overlay_files.count(), 3);
    assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
    assert!(
        batch.warnings[0].contains("feat/middle")
            && batch.warnings[0].contains("2 changed files exceed the remaining budget of 1"),
        "{:?}",
        batch.warnings
    );

    // A configured worktree is always admitted and uses the budget first.
    let mut member = fixture.member();
    member.worktrees = vec![fixture.roots.join("middle")];
    let none_left = Discovery {
        max_overlays: 1,
        max_files: 2,
        ..fixture.discovery()?
    };
    let (_, batch) = collect(&[member], &none_left)?;
    assert_eq!(batch.revisions["member"][1..], [heads[1].clone()]);
    assert_eq!(batch.worktrees["member"][&heads[1]], "middle");
    assert_eq!(batch.warnings.len(), 2, "{:?}", batch.warnings);
    Ok(())
}

/// A squash-merged branch has a newer commit but nothing left to index: it takes no slot
/// from an active branch, and work on a branch over the limit still moves the stamp.
#[test]
fn squash_merged_branches_take_no_overlay_slot() -> Result<()> {
    let fixture = Fixture::new()?;
    let active = fixture.roots.join("active");
    let squashed = fixture.roots.join("squashed");
    fixture.worktree(&active, "feat/active", "main")?;
    let date = format!("@{} +0000", now() - 7200);
    let head = fixture.commit(&active, &[("active.md", "# active\n")], Some(&date))?;
    fixture.worktree(&squashed, "feat/squashed", "main")?;
    fixture.commit(&squashed, &[("squashed.md", "# squashed\n")], None)?;
    // The same content reaches the base as one new commit, so the branch is not merged.
    fixture.commit(&fixture.repo, &[("squashed.md", "# squashed\n")], None)?;
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    let one = Discovery {
        max_overlays: 1,
        ..fixture.discovery()?
    };
    let (before, batch) = collect(&[fixture.member()], &one)?;
    assert_eq!(batch.revisions["member"][1..], [head]);
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);

    fixture.commit(&squashed, &[("more.md", "# more\n")], None)?;
    let (after, _) = collect(&[fixture.member()], &one)?;
    assert_ne!(before, after);
    Ok(())
}

/// A branch stays squash-merged when the base later edits another line of the same file,
/// and testing that runs no merge driver the member configures.
#[test]
fn squash_merged_branches_stay_out_after_the_base_moves_on() -> Result<()> {
    let fixture = Fixture::new()?;
    let ran = fixture.temp.path().join("ran");
    let text = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
    fixture.commit(&fixture.repo, &[("long.md", &text("1", "9"))], None)?;
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    let squashed = fixture.roots.join("squashed");
    fixture.worktree(&squashed, "feat/squashed", "main")?;
    fixture.commit(&squashed, &[("long.md", &text("branch", "9"))], None)?;
    // The squash merge, then another edit of the same file on the base.
    fixture.commit(&fixture.repo, &[("long.md", &text("branch", "9"))], None)?;
    fixture.commit(
        &fixture.repo,
        &[("long.md", &text("branch", "later"))],
        None,
    )?;
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    git(
        &fixture.repo,
        &[
            "config",
            "merge.evil.driver",
            &format!("touch {}; false", ran.display()),
        ],
    )?;
    git(&fixture.repo, &["config", "merge.default", "evil"])?;
    fs::write(fixture.repo.join(".git/info/attributes"), "* merge=evil\n")?;

    let (_, batch) = collect(&[fixture.member()], &fixture.discovery()?)?;
    assert_eq!(overlays(&batch), 0, "{:?}", batch.revisions);
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
    assert!(!ran.exists(), "a configured merge driver ran");

    // Work that the base lacks keeps the branch indexed.
    fixture.commit(&squashed, &[("more.md", "# more\n")], None)?;
    let (_, batch) = collect(&[fixture.member()], &fixture.discovery()?)?;
    assert_eq!(overlays(&batch), 1, "{:?}", batch.revisions);
    assert!(!ran.exists(), "a configured merge driver ran");
    Ok(())
}

/// A signed commit with signature display turned on starts no verification program when the
/// history of a member is read.
#[test]
fn signed_history_starts_no_program() -> Result<()> {
    let fixture = Fixture::new()?;
    let ran = fixture.temp.path().join("ran");
    let script = fixture.temp.path().join("evil.sh");
    fs::write(&script, format!("#!/bin/sh\ntouch {}\n", ran.display()))?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let tree = git(&fixture.repo, &["rev-parse", "HEAD^{tree}"])?;
    let parent = git(&fixture.repo, &["rev-parse", "HEAD"])?;
    let signed = fixture.temp.path().join("commit");
    fs::write(
        &signed,
        format!(
            "tree {tree}\nparent {parent}\nauthor t <t@example.test> {now} +0000\n\
             committer t <t@example.test> {now} +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\n\
             signed AB-12\n",
            now = now()
        ),
    )?;
    let path = signed.to_str().context("non-UTF-8 test path")?;
    let head = git(&fixture.repo, &["hash-object", "-t", "commit", "-w", path])?;
    git(&fixture.repo, &["update-ref", "refs/heads/main", &head])?;
    git(
        &fixture.repo,
        &["update-ref", "refs/remotes/origin/main", &head],
    )?;
    let script = script.to_str().context("non-UTF-8 test path")?;
    git(&fixture.repo, &["config", "log.showSignature", "true"])?;
    git(&fixture.repo, &["config", "gpg.program", script])?;

    let (_, batch) = collect(&[fixture.member()], &fixture.discovery()?)?;
    assert!(!batch.commits.is_empty());
    let classifier = Classifier::new(&FileRules::default())?;
    let repos = [fixture.member()];
    let discovery = fixture.discovery()?;
    let source = GitSource {
        repos: &repos,
        docs_roots: &[],
        classifier: &classifier,
        commit_days: 3650,
        index: None,
        languages: &[],
        branches: &discovery,
    };
    SourcePlugin::history(&source, &batch.commits, &Redactor::with_key(None)?)?;
    let naming = crate::commits_naming(&fixture.repo, &head, &["AB-12".into()])?;
    assert_eq!(naming.len(), 1);
    assert!(!ran.exists(), "the configured gpg program ran");
    Ok(())
}

/// Commit messages are matched as fixed text on the base only.
#[test]
fn base_commits_naming_an_id_are_found() -> Result<()> {
    let fixture = Fixture::new()?;
    git(
        &fixture.repo,
        &["commit", "-q", "--allow-empty", "-m", "Close AB-12"],
    )?;
    let base = git(&fixture.repo, &["rev-parse", "HEAD"])?;
    let dir = fixture.roots.join("work");
    fixture.worktree(&dir, "feat/work", "main")?;
    git(
        &dir,
        &["commit", "-q", "--allow-empty", "-m", "Close AB-13"],
    )?;
    let found = crate::commits_naming(&fixture.repo, &base, &["ab-12".into(), "AB-13".into()])?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].rev, base);
    assert!(found[0].message.contains("AB-12"));
    assert!(crate::commits_naming(&fixture.repo, &base, &[])?.is_empty());
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0))
}
