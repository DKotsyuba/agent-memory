//! Non-mutating local development gate for agent-memory.

mod package;

use std::{
    error::Error,
    process::{Command, ExitCode},
};

/// Run the requested developer check and report the first failing command.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Run the workspace checks offline with isolated test temporaries under the inherited TMPDIR.
fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [operation] if operation == "package" => return Ok(package::build(None)?),
        [operation, flag, path] if operation == "package" && flag == "--out" => {
            return Ok(package::build(Some(path.as_ref()))?);
        }
        [operation] if operation == "check" => {}
        _ => return Err("usage: cargo xtask check | cargo xtask package [--out DIR]".into()),
    }
    let temp = tempfile::Builder::new().prefix("am-").tempdir()?;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("missing workspace root")?;
    if root.join(".git").exists() {
        eprintln!("sh xtask/check-bridge-only.sh");
        let status = Command::new("sh")
            .current_dir(root)
            .arg("xtask/check-bridge-only.sh")
            .env("TMPDIR", temp.path())
            .env("TMP", temp.path())
            .env("TEMP", temp.path())
            .status()?;
        if !status.success() {
            return Err(format!("sh xtask/check-bridge-only.sh exited with {status}").into());
        }
    }
    for args in [
        &["fmt", "--all", "--", "--check"][..],
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--offline",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
        &[
            "nextest",
            "run",
            "--workspace",
            "--no-fail-fast",
            "--offline",
            "--locked",
        ],
        &["test", "--doc", "--workspace", "--offline", "--locked"],
        &["doc", "--workspace", "--no-deps", "--offline", "--locked"],
    ] {
        eprintln!("cargo {}", args.join(" "));
        let status = Command::new("cargo")
            .args(args)
            .env("TMPDIR", temp.path())
            .env("TMP", temp.path())
            .env("TEMP", temp.path())
            .env("RUSTDOCFLAGS", "-D warnings")
            .status()?;
        if !status.success() {
            return Err(format!("cargo {} exited with {status}", args[0]).into());
        }
    }
    Ok(())
}
