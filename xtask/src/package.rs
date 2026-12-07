//! Produce a verified family binary bundle with deployment templates beside it.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use agent_mcp_delivery::{Manifest, package, verify};
use anyhow::{Context, Result, ensure};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Package a local release candidate without publishing or installing it.
pub(super) fn build(output: Option<&Path>) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("missing workspace root")?;
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rust = capture(Command::new(rustc).current_dir(root).arg("-vV"))?;
    let host = rust
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("missing toolchain host")?;
    let mut git = Command::new("git");
    git.current_dir(root)
        .arg("-c")
        .arg(format!("safe.directory={}", root.display()));
    let commit = capture(git.arg("rev-parse").arg("HEAD"))?;
    let dirty = capture(
        Command::new("git")
            .current_dir(root)
            .arg("-c")
            .arg(format!("safe.directory={}", root.display()))
            .args(["status", "--porcelain"]),
    )?;
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |dir| root.join(dir));
    let output = output.map_or_else(
        || target_dir.join(format!("agent-memory-{VERSION}-{host}")),
        PathBuf::from,
    );
    ensure!(!output.exists(), "package output already exists");
    let status = Command::new(cargo)
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "--release",
            "--bin",
            "agent-memory",
        ])
        .status()?;
    ensure!(status.success(), "release build failed ({status})");
    let binary = target_dir.join("release/agent-memory");
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    fs::create_dir(&output)?;
    let result: Result<()> = (|| {
        let schema = u32::try_from(agent_memory_core::store::SCHEMA_VERSION)?;
        let manifest = Manifest {
            schema_version: 1,
            profile: "single-binary-v1".into(),
            product: "agent-memory".into(),
            version: VERSION.into(),
            source_commit: commit.trim().into(),
            target: host.into(),
            binary: format!("agent-memory-{host}"),
            size: 0,
            sha256: String::new(),
            state_schema: schema,
            run_id: None,
            run_attempt: None,
        };
        let release = output.join("release");
        package(&binary, &release, manifest, schema).map_err(|e| anyhow::anyhow!("{e}"))?;
        verify(&release, schema).map_err(|e| anyhow::anyhow!("{e}"))?;
        for file in [
            "config.toml",
            "agent-memory.service",
            "agent-memory.user.service",
        ] {
            fs::copy(root.join("packaging").join(file), output.join(file))?;
        }
        for file in ["README.md", "CHANGELOG.md"] {
            fs::copy(root.join(file), output.join(file))?;
        }
        if !dirty.trim().is_empty() {
            fs::write(
                output.join("LOCAL-BUILD.txt"),
                "Local candidate from a modified worktree. The manifest source_commit records the base checkout.\n",
            )?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&output);
    }
    result?;
    eprintln!("Verified bundle at {}", output.display());
    Ok(())
}

fn capture(command: &mut Command) -> Result<String> {
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "package metadata command failed ({})",
        output.status
    );
    Ok(String::from_utf8(output.stdout)?)
}
