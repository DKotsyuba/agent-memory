//! `agent-memory duplicates` on a small workspace of two repositories.

use std::{fs, os::unix::fs::PermissionsExt};

use anyhow::Result;
use serde_json::Value;

use super::{execute, git, memory_bin};

const BLOCK: &str = "pub fn normalize_title(input: &str) -> String {
    let trimmed = input.trim();
    let mut out = String::new();
    for (index, ch) in trimmed.chars().enumerate() {
        if index == 0 || !out.ends_with(' ') {
            out.extend(ch.to_uppercase());
        } else {
            out.extend(ch.to_lowercase());
        }
    }
    out
}
";
/// The same function with its own comments, blank lines and indentation: lines 3-15.
const PADDED: &str = "// Beta keeps its own title helper.\n\npub fn normalize_title(input: &str) -> String {\n\n        let trimmed = input.trim();   /* trim */\n    let mut out = String::new();\n        for (index, ch) in trimmed.chars().enumerate() {\n            if index == 0 || !out.ends_with(' ') {\n                out.extend(ch.to_uppercase());   // upper\n            } else {\n                out.extend(ch.to_lowercase());\n            }\n        }\n    out\n}\n";
/// Three lines: below every default threshold.
const SMALL: &str = "pub fn small_helper() -> u64 {\n    42\n}\n";
/// Eight lines shared by two files of one repository.
const MEDIUM: &str = "fn medium() {\n    step_zero(gears[zero]);\n    step_one(gears[one]);\n    step_two(gears[two]);\n    step_three(gears[three]);\n    step_four(gears[four]);\n    step_five(gears[five]);\n}\n";

/// Commit `files` as a repository on `main`.
fn repository(root: &std::path::Path, files: &[(&str, &str)]) -> Result<()> {
    fs::create_dir_all(root)?;
    for (path, body) in files {
        let file = root.join(path);
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(file, body)?;
    }
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "Add fixture"])?;
    Ok(())
}

/// Exact duplicates across two repositories, a copy that differs only in comments and
/// whitespace, a short block that is ignored, and the ranking order.
#[test]
fn duplicates_report_ranks_copies_across_repositories() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("family");
    let service = temp.path().join("service.toml");
    fs::write(&service, "")?;
    repository(
        &root.join("alpha"),
        &[
            ("src/calc.rs", BLOCK),
            ("src/short.rs", SMALL),
            ("src/util.rs", MEDIUM),
            ("src/extra.rs", MEDIUM),
            ("vendor/lib.rs", BLOCK),
        ],
    )?;
    repository(
        &root.join("beta"),
        &[
            ("src/title.rs", PADDED),
            ("src/short.rs", SMALL),
            ("tests/title.rs", BLOCK),
        ],
    )?;
    // The index records the base revision the snapshot was read at.
    let head = |repo: &str| -> Result<String> {
        Ok(String::from_utf8(
            std::process::Command::new("git")
                .current_dir(root.join(repo))
                .args(["rev-parse", "HEAD"])
                .output()?
                .stdout,
        )?
        .trim()
        .to_owned())
    };
    let alpha = head("alpha")?;
    let beta = head("beta")?;
    let state = root.join(".agent-memory");
    fs::create_dir_all(&state)?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    fs::write(
        state.join("config.toml"),
        "name = \"family\"\nembeddings = false\n\n[[repos]]\nname = \"alpha\"\npath = \"alpha\"\nbase = \"HEAD\"\n\n[[repos]]\nname = \"beta\"\npath = \"beta\"\nbase = \"HEAD\"\n",
    )?;
    fs::set_permissions(state.join("config.toml"), fs::Permissions::from_mode(0o600))?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .args(["--workspace", "family", "--service-config"])
            .arg(&service);
        command
    };
    execute(memory().args(["build", "--bm25"]))?;
    let run = |args: &[&str]| -> Result<String> {
        Ok(String::from_utf8(execute(memory().args(args))?.stdout)?)
    };
    let json = |args: &[&str]| -> Result<Value> {
        Ok(serde_json::from_slice(
            &execute(memory().args(["--json"]).args(args))?.stdout,
        )?)
    };

    let text = run(&["duplicates"])?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "Duplicates of workspace family: 2 groups, 1 across repositories; blocks of 6+ lines; 6 files compared.",
        "{text}"
    );
    assert_eq!(
        lines[1], "1. 2 copies, 25 lines duplicated in total, cross-repo",
        "{text}"
    );
    assert_eq!(
        lines[2],
        format!("   12 lines  alpha@{alpha}:src/calc.rs:1-12"),
        "{text}"
    );
    assert_eq!(
        lines[3],
        format!("   13 lines  beta@{beta}:src/title.rs:3-15"),
        "{text}"
    );
    assert_eq!(
        lines[5], "2. 2 copies, 16 lines duplicated in total, in repo alpha",
        "{text}"
    );
    assert_eq!(
        lines[6],
        format!("   8 lines  alpha@{alpha}:src/extra.rs:1-8"),
        "{text}"
    );
    assert_eq!(
        lines[7],
        format!("   8 lines  alpha@{alpha}:src/util.rs:1-8"),
        "{text}"
    );
    assert!(lines[4].starts_with("   Hint: "), "{text}");
    assert!(
        !text.contains("short.rs") && !text.contains("vendor"),
        "{text}"
    );

    let report = json(&["duplicates"])?;
    assert_eq!(report["files"], 6, "{report}");
    assert_eq!(report["cross_repo"], 1, "{report}");
    assert_eq!(
        report["groups"].as_array().map(Vec::len),
        Some(2),
        "{report}"
    );
    assert_eq!(report["groups"][0]["total"], 25, "{report}");
    assert_eq!(report["groups"][0]["cross_repo"], true, "{report}");
    assert_eq!(
        report["groups"][0]["copies"][1]["reference"],
        format!("beta@{beta}:src/title.rs:3-15"),
        "{report}"
    );
    let cross = json(&["duplicates", "--cross-repo"])?;
    assert_eq!(cross["groups"].as_array().map(Vec::len), Some(1), "{cross}");
    assert_eq!(cross["cross_only"], true, "{cross}");
    let strict = json(&["duplicates", "--min-lines", "9"])?;
    assert_eq!(
        strict["groups"].as_array().map(Vec::len),
        Some(1),
        "{strict}"
    );
    assert!(
        !memory()
            .args(["duplicates", "--min-lines", "1"])
            .output()?
            .status
            .success(),
        "thresholds below two lines are refused"
    );
    assert_eq!(
        run(&["duplicates", "--min-lines", "200"])?,
        "No duplicate blocks of 200+ lines in 6 files.\n"
    );

    // The modes name themselves; these blocks are all exact, so near adds no group.
    assert_eq!(
        run(&["duplicates", "--mode", "renamed"])?.lines().next(),
        Some(
            "Duplicates of workspace family: 2 groups, 1 across repositories; blocks of 6+ lines (renamed mode: names and literals ignored); 6 files compared."
        )
    );
    let near = run(&["duplicates", "--mode", "near"])?;
    assert!(
        near.starts_with(
            "Duplicates of workspace family: 2 groups, 1 across repositories; blocks of 6+ lines (near mode: names and literals ignored); 6 files compared."
        ) && !near.contains("similar,"),
        "{near}"
    );
    let near = json(&["duplicates", "--mode", "near", "--similarity", "90"])?;
    assert_eq!(near["mode"], "near", "{near}");
    assert_eq!(
        (
            near["groups"].as_array().map(Vec::len),
            near["files"].as_u64()
        ),
        (Some(2), Some(6)),
        "{near}"
    );
    // The exact pass reports them: no similarity, no differing lines.
    assert!(near["groups"][0].get("similarity").is_none(), "{near}");
    assert_eq!(near["groups"][0]["differing"], 0, "{near}");
    let exact = json(&["duplicates"])?;
    assert_eq!(exact["mode"], "exact", "{exact}");
    assert!(
        !memory()
            .args(["duplicates", "--mode", "near", "--similarity", "49"])
            .output()?
            .status
            .success(),
        "similarities below 50 are refused"
    );
    Ok(())
}
