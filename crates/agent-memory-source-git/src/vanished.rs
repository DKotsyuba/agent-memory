//! Refresh behavior when configured worktrees or recorded revisions no longer resolve.

use std::{fs, path::Path, process::Command};

use agent_memory_core::{
    classify::{Classifier, FileRules},
    redact::Redactor,
    source::{Repo, SourcePlugin},
    work::RunWindow,
};
use anyhow::{Result, ensure};

use crate::{GitSource, checkout_roots, work};

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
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

/// A member with a base commit and one linked worktree holding an unmerged `extra.md`.
struct Fixture {
    _temp: tempfile::TempDir,
    repo: std::path::PathBuf,
    linked: std::path::PathBuf,
}

fn fixture() -> Result<Fixture> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("member");
    let linked = temp.path().join("worktrees").join("task");
    fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    fs::write(repo.join("base.md"), "# base\nbasemarker")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-q", "-m", "base"])?;
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    fs::create_dir_all(temp.path().join("worktrees"))?;
    let target = linked
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
    git(&repo, &["worktree", "add", "-q", "-b", "task", target])?;
    fs::write(linked.join("extra.md"), "# extra\nworktreemarker")?;
    git(&linked, &["add", "."])?;
    git(&linked, &["commit", "-q", "-m", "worktree-only change"])?;
    Ok(Fixture {
        _temp: temp,
        repo,
        linked,
    })
}

fn member(fixture: &Fixture) -> Repo {
    Repo {
        name: "member".into(),
        path: fixture.repo.clone(),
        worktrees: vec![fixture.linked.clone()],
        base: None,
    }
}

fn collect(repos: &[Repo]) -> Result<(String, agent_memory_core::source::SourceBatch)> {
    let classifier = Classifier::new(&FileRules::default())?;
    let source = GitSource {
        repos,
        docs_roots: &[],
        classifier: &classifier,
        commit_days: 30,
        index: None,
        languages: &[],
        branches: &crate::Discovery::default(),
    };
    let stamp = source.stamp()?.unwrap_or_default();
    Ok((stamp, source.collect(&Redactor::with_key(None)?)?))
}

fn has_file(batch: &agent_memory_core::source::SourceBatch, path: &str) -> bool {
    batch.files.iter().any(|file| file.path == path)
}

/// A removed worktree (pruned or not) is skipped with a warning naming its path and `HEAD`,
/// and its content is no longer part of the snapshot.
#[test]
fn removed_worktree_is_skipped_and_retired() -> Result<()> {
    let fixture = fixture()?;
    let repos = [member(&fixture)];
    let (before, batch) = collect(&repos)?;
    assert!(has_file(&batch, "extra.md"));
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
    assert_eq!(batch.revisions["member"].len(), 2);

    fs::remove_dir_all(&fixture.linked)?;
    for pruned in [false, true] {
        if pruned {
            git(&fixture.repo, &["worktree", "prune"])?;
        }
        let (after, batch) = collect(&repos)?;
        assert_ne!(before, after, "a vanished worktree must change the stamp");
        assert!(has_file(&batch, "base.md"));
        assert!(!has_file(&batch, "extra.md"));
        assert_eq!(batch.revisions["member"].len(), 1);
        assert!(batch.worktrees.is_empty());
        assert!(
            !batch
                .chunks
                .iter()
                .any(|chunk| chunk.body.contains("worktreemarker")),
            "retired worktree content must not stay indexed"
        );
        assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
        let warning = &batch.warnings[0];
        assert!(warning.contains("member"), "{warning}");
        assert!(
            warning.contains(&fixture.linked.display().to_string()),
            "{warning}"
        );
        assert!(warning.contains("--git-common-dir"), "{warning}");
    }
    Ok(())
}

/// A worktree whose HEAD no longer resolves is skipped, naming the path and revision.
#[test]
fn unresolvable_worktree_head_is_skipped() -> Result<()> {
    let fixture = fixture()?;
    let admin = fixture.repo.join(".git/worktrees/task/HEAD");
    fs::write(&admin, "0123456789abcdef0123456789abcdef01234567\n")?;
    let (_, batch) = collect(&[member(&fixture)])?;
    assert!(has_file(&batch, "base.md"));
    assert!(!has_file(&batch, "extra.md"));
    assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
    assert!(
        batch.warnings[0].contains("resolve HEAD in"),
        "{:?}",
        batch.warnings
    );
    assert!(
        batch.warnings[0].contains(&fixture.linked.display().to_string()),
        "{:?}",
        batch.warnings
    );
    Ok(())
}

/// A worktree head whose blobs vanished is skipped whole: no partial files or revision remain.
#[test]
fn unreadable_worktree_content_is_skipped_whole() -> Result<()> {
    let fixture = fixture()?;
    let blob = git(&fixture.linked, &["rev-parse", "HEAD:extra.md"])?;
    let object = fixture
        .repo
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    let mut mode = fs::metadata(&object)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    mode.set_readonly(false);
    fs::set_permissions(&object, mode)?;
    fs::remove_file(&object)?;
    let (_, batch) = collect(&[member(&fixture)])?;
    assert!(!has_file(&batch, "extra.md"));
    assert_eq!(batch.revisions["member"].len(), 1);
    assert!(batch.worktrees.is_empty());
    assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
    assert!(batch.warnings[0].contains(" of "), "{:?}", batch.warnings);
    assert!(batch.warnings[0].contains("read "), "{:?}", batch.warnings);
    Ok(())
}

/// A configured worktree of a different repository stays a configuration error.
#[test]
fn foreign_worktree_still_fails() -> Result<()> {
    let fixture = fixture()?;
    let other = fixture._temp.path().join("other");
    fs::create_dir_all(&other)?;
    git(&other, &["init", "-q", "-b", "main"])?;
    fs::write(other.join("o.md"), "o")?;
    git(&other, &["add", "."])?;
    git(&other, &["commit", "-q", "-m", "o"])?;
    let mut repo = member(&fixture);
    repo.worktrees = vec![other];
    let Err(error) = collect(&[repo]) else {
        anyhow::bail!("a foreign worktree must fail the snapshot");
    };
    assert!(
        format!("{error:#}").contains("belongs to another repository"),
        "{error:#}"
    );
    Ok(())
}

/// Work-history lineages pointing into a removed worktree produce no commits and no error.
#[test]
fn work_history_ignores_removed_worktrees() -> Result<()> {
    let fixture = fixture()?;
    let repos = [member(&fixture)];
    let run = RunWindow {
        execution: "ag-20260101-000000-aaaaaaaaaa".into(),
        lineage: "lineage".into(),
        workdir: fixture.linked.join("src"),
        repo: Some("member".into()),
        started: 0.0,
        finished: Some(u32::MAX.into()),
        cursor: 0,
    };
    let redactor = Redactor::with_key(None)?;
    assert!(checkout_roots(&fixture.repo)?.contains(&fixture.linked));
    let live = work::commits(&repos, std::slice::from_ref(&run), &redactor)?;
    assert!(
        !live.is_empty(),
        "the live worktree reflog links its commit"
    );
    fs::remove_dir_all(&fixture.linked)?;
    assert!(!checkout_roots(&fixture.repo)?.contains(&fixture.linked));
    assert!(work::commits(&repos, &[run], &redactor)?.is_empty());
    Ok(())
}
