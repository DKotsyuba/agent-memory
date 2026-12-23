//! Removed hook commands keep failing harmlessly for existing hook configurations.

use std::process::Stdio;

use anyhow::{Result, ensure};

use super::brief::Project;

/// Removed hook commands fail harmlessly for existing configurations: exit 0, no stdout,
/// and one short stderr line naming the replacement.
#[test]
fn removed_hook_commands_fail_harmlessly() -> Result<()> {
    let project = Project::new()?;
    for (args, name) in [
        (
            vec![
                "hook", "context", "--host", "claude", "--task", "note-1", "--repo", "app",
                "--path", "src",
            ],
            "hook context",
        ),
        (vec!["hook", "search", "--host", "codex"], "hook search"),
    ] {
        let output = project.memory().args(&args).stdin(Stdio::null()).output()?;
        ensure!(output.status.success(), "removed hook failed: {output:?}");
        ensure!(
            output.stdout.is_empty(),
            "removed hook wrote stdout: {output:?}"
        );
        let stderr = String::from_utf8(output.stderr)?;
        ensure!(
            stderr.lines().count() == 1
                && stderr.contains(name)
                && stderr.contains("agent-memory hook bridge-pull"),
            "removed hook stderr: {stderr:?}"
        );
    }
    let output = project
        .memory()
        .args(["conversations", "hook", "--config"])
        .arg(&project.service)
        .args(["--host", "claude"])
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success() && output.stdout.is_empty(),
        "removed conversations hook: {output:?}"
    );
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        stderr.lines().count() == 1
            && stderr.contains("conversations hook")
            && stderr.contains("agent-memory hook bridge-pull"),
        "removed conversations hook stderr: {stderr:?}"
    );
    Ok(())
}
