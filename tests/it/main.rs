//! CLI tests against isolated, real Git objects and SQLite.

#![cfg(feature = "source-git")]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use anyhow::{Result, ensure};
use rusqlite::Connection;

const BIN: &str = env!("CARGO_BIN_EXE_agent-memory");

/// Capture the output of one command and return useful diagnostics for fixture failures.
fn execute(command: &mut Command) -> Result<Output> {
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "fixture command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

/// Execute a fixture-only Git command with local identity and hooks disabled.
fn git(path: &Path, args: &[&str]) -> Result<Output> {
    execute(
        Command::new("git")
            .current_dir(path)
            .args([
                "-c",
                "user.name=Memory Test",
                "-c",
                "user.email=memory@example.test",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args),
    )
}

/// Verify workspace discovery and real CLI reads of committed docs and an unmerged worktree.
#[test]
fn cli_uses_committed_workspace_sources() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("family");
    let linked = temp.path().join("linked");
    let service = temp.path().join("service.toml");
    fs::create_dir_all(root.join("docs"))?;
    fs::create_dir_all(root.join("db/migrations"))?;
    fs::create_dir_all(root.join("vendor"))?;
    fs::write(&service, "")?;
    fs::write(root.join("docs/usage.md"), "# Guide\nsnapshotoriginal")?;
    fs::write(
        root.join("db/migrations/001.sql"),
        "CREATE TABLE migrationexample (id INT);",
    )?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(root.join("vendor/skip.md"), "vendorignored")?;
    fs::write(root.join(".env"), "credentialignored")?;
    git(&root, &["init", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-m", "Establish snapshot fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;

    let linked_path = linked
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
    git(&root, &["worktree", "add", "-b", "task", linked_path])?;
    fs::write(linked.join("new.go"), "package worktreeexample")?;
    git(&linked, &["add", "new.go"])?;
    git(&linked, &["commit", "-m", "Add worktree fixture"])?;
    fs::write(root.join("docs/usage.md"), "dirtyreplacement")?;

    execute(Command::new(BIN).current_dir(&root).arg("init"))?;
    git(&root, &["check-ignore", "-q", ".agent-memory/config.toml"])?;
    assert!(!root.join(".gitignore").exists());
    let state = root.join(".agent-memory");
    let file = state.join("config.toml");
    let config = fs::read_to_string(&file)?
        .replace("path = \".\"", "path = \".\"\nworktrees = [\"../linked\"]");
    fs::write(&file, config)?;
    let memory = || {
        let mut command = Command::new(BIN);
        command
            .current_dir(root.join("docs"))
            .args(["--workspace", "family", "--service-config"])
            .arg(&service);
        command
    };
    let output = execute(memory().args(["build", "--bm25"]))?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report["revisions"]["family"].as_array().map(Vec::len),
        Some(2)
    );
    let db = Connection::open_with_flags(
        state.join("index.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let kind = |path| {
        db.query_row("SELECT file_kind FROM chunks WHERE path=?", [path], |row| {
            row.get::<_, String>(0)
        })
    };
    assert_eq!(kind("db/migrations/001.sql")?, "migration");
    assert_eq!(kind("Cargo.toml")?, "config");
    assert_eq!(kind("new.go")?, "code");
    let output = execute(memory().args(["show", "family@origin/main:docs/usage.md:1-1"]))?;
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "# Guide\nsnapshotoriginal"
    );
    for term in ["dirtyreplacement", "vendorignored", "credentialignored"] {
        assert!(
            execute(memory().args(["search", "--bm25", term]))?
                .stdout
                .is_empty()
        );
    }
    assert!(
        String::from_utf8(execute(memory().args(["search", "--bm25", "worktreeexample"]))?.stdout)?
            .contains("new.go")
    );
    Ok(())
}
