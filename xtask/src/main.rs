//! Non-mutating local development gate for agent-memory.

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
    if !std::env::args().skip(1).eq(["check"]) {
        return Err("usage: cargo xtask check".into());
    }
    let temp = tempfile::Builder::new()
        .prefix("agent-memory-tests-")
        .tempdir()?;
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
