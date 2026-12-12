//! Active work branches found automatically: a branch in a worktree under the project's
//! worktree root is searchable with its branch ref until it is merged.

use std::{fs, path::Path, process::Command};

use anyhow::Result;
use serde_json::Value;

use super::{execute, git, memory_bin};

/// A project whose root is the only member, with a worktree root next to it as on dobi.
#[test]
fn branch_overlay_is_found_labelled_ranked_below_the_base_and_dropped_after_merge() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("family");
    let task = temp.path().join("worktrees/family/task");
    let service = temp.path().join("service.toml");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(task.parent().unwrap_or(temp.path()))?;
    fs::write(&service, "")?;
    fs::write(root.join("README.md"), "# Base\nbasecontent stays put\n")?;
    fs::write(
        root.join("shared.md"),
        "# Shared\nsharedterm explains the release steps\n",
    )?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-q", "-m", "Establish base"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let target = task
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
    git(&root, &["worktree", "add", "-q", "-b", "feat/task", target])?;
    fs::write(
        task.join("branchonly.md"),
        "# Branch\nbranchmarker is new\n",
    )?;
    fs::write(
        task.join("shared.md"),
        "# Shared\nsharedterm explains the release steps and the rollback\n",
    )?;
    git(&task, &["add", "."])?;
    git(&task, &["commit", "-q", "-m", "Branch work"])?;
    let head = String::from_utf8(git(&task, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    execute(
        memory_bin()
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service)
            .arg("init"),
    )?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .args(["--workspace", "family", "--service-config"])
            .arg(&service);
        command
    };
    let build = || -> Result<Value> {
        Ok(serde_json::from_slice(
            &execute(memory().args(["--json", "build", "--bm25"]))?.stdout,
        )?)
    };
    let search = |args: &[&str]| -> Result<String> {
        let mut command: Command = memory();
        command.args(["search", "--bm25"]).args(args);
        Ok(String::from_utf8(execute(&mut command)?.stdout)?)
    };

    let report = build()?;
    assert!(report.get("warnings").is_none(), "{report}");
    assert_eq!(report["revisions"]["family"][1], head.as_str(), "{report}");
    assert_eq!(
        report["worktrees"]["family"][&head], "feat/task",
        "{report}"
    );
    // Base README.md and shared.md, plus the branch's two changed files only.
    assert_eq!(report["files"], 4, "{report}");

    // A new file on the branch is found with its branch ref and label.
    let found = search(&["branchmarker"])?;
    let short = &head[..12];
    assert!(
        found.contains(&format!("family@{short}:branchonly.md")),
        "{found}"
    );
    assert!(found.contains("(branch feat/task)"), "{found}");
    // An unchanged file has only its base copy.
    let base = search(&["basecontent"])?;
    assert!(base.contains("family@origin/main:README.md"), "{base}");
    assert!(!base.contains("(branch"), "{base}");
    // A file the branch changed: the base copy wins and names the branch.
    let shared = search(&["--evidence", "sharedterm release steps"])?;
    let first = shared
        .lines()
        .find(|line| line.starts_with("1. "))
        .unwrap_or_default();
    // Evidence pages freeze refs to the indexed commit: the base's, not the branch head's.
    let base_rev = report["revisions"]["family"][0]
        .as_str()
        .unwrap_or_default();
    assert!(
        first.contains(&format!("family@{}:shared.md", &base_rev[..12])),
        "{shared}"
    );
    assert!(first.contains("(also changed in feat/task)"), "{shared}");
    let status = String::from_utf8(execute(memory().arg("status"))?.stdout)?;
    assert!(status.contains("Branches"), "{status}");
    assert!(status.contains("feat/task"), "{status}");

    // Uncommitted edits are not indexed and do not trigger a refresh.
    fs::write(task.join("branchonly.md"), "# Branch\ndirtymarker\n")?;
    assert_eq!(build()?["mode"], "unchanged");
    assert!(search(&["dirtymarker"])?.is_empty());

    // Once merged into the base the overlay is gone and the base holds the file.
    git(&root, &["update-ref", "refs/remotes/origin/main", &head])?;
    let merged = build()?;
    assert_ne!(merged["mode"], "unchanged");
    assert_eq!(
        merged["revisions"]["family"].as_array().map(Vec::len),
        Some(1),
        "{merged}"
    );
    assert!(
        merged["worktrees"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "{merged}"
    );
    let found = search(&["branchmarker"])?;
    assert!(
        found.contains("family@origin/main:branchonly.md"),
        "{found}"
    );
    assert!(!found.contains("(branch"), "{found}");
    assert!(!Path::new(&task).join(".agent-memory").exists());
    Ok(())
}
