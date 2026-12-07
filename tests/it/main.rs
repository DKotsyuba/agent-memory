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
    let output =
        execute(memory().args(["show", "--full", "family@origin/main:docs/usage.md:1-1"]))?;
    assert!(String::from_utf8(output.stdout)?.starts_with("# Guide\nsnapshotoriginal"));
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

/// Resolve cross-repo Cargo and Go bindings, frontend edges, and keep graph expansion separate.
#[cfg(all(
    feature = "lang-rust",
    feature = "lang-typescript",
    feature = "lang-css",
    feature = "lang-html",
    feature = "lang-go"
))]
#[test]
fn graph_connects_workspace_fixtures() -> Result<()> {
    use agent_memory_core::{
        classify::FileKind,
        graph,
        language::LanguagePlugin,
        redact::Redactor,
        search::Search,
        source::{SnapshotFile, SourceBatch},
        store,
    };
    let temp = tempfile::tempdir()?;
    let mut store = store::writable(&temp.path().join("graph.sqlite"))?;
    let tx = store::rebuild(&mut store)?;
    let redactor = Redactor::with_key(None)?;
    let languages: &[&dyn LanguagePlugin] = &[
        &agent_memory_lang_rust::Rust,
        &agent_memory_lang_go::Go,
        &agent_memory_lang_typescript::Typescript,
        &agent_memory_lang_css::Stylesheet,
        &agent_memory_lang_html::Html,
    ];
    let rev_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let rev_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let source = |repo: &str, path: &str, body: &str| SnapshotFile {
        repo: repo.into(),
        rev: if repo == "consumer" {
            rev_a.into()
        } else {
            rev_b.into()
        },
        path: path.into(),
        kind: if path.ends_with(".toml") || path.ends_with(".json") || path.ends_with(".mod") {
            FileKind::Config
        } else {
            FileKind::Code
        },
        body: body.into(),
    };
    let large = format!(
        "pub fn validate_handler(value: i32) -> i32 {{\n let mut sum = value;\n{}\n if value < 0 {{\n    return -77; // sentinelguard\n }}\n sum\n}}",
        " sum += 1;\n".repeat(130)
    );
    let mut batch = SourceBatch {
        revisions: [
            ("consumer".into(), vec![rev_a.into()]),
            ("producer".into(), vec![rev_b.into()]),
        ]
        .into_iter()
        .collect(),
        files: vec![
            source(
                "producer",
                "Cargo.toml",
                "[package]\nname='prod-kit'\nversion='1.0.0'",
            ),
            source(
                "producer",
                "src/lib.rs",
                "pub mod api; pub use api::Client;",
            ),
            source(
                "producer",
                "src/api.rs",
                "pub struct Client; impl Client { pub fn ping(&self) {} }",
            ),
            source(
                "consumer",
                "Cargo.toml",
                "[package]\nname='consumer'\n[dependencies]\nexternal_alias={package='prod-kit',path='../producer'}",
            ),
            source(
                "consumer",
                "src/lib.rs",
                "use external_alias::Client; pub fn run(client: &Client) {\n client.ping();\n Client::ping(client);\n }",
            ),
            source("consumer", "src/handler.rs", &large),
            source(
                "consumer",
                "tests/handler.rs",
                "fn validate_handler() { panic!(\"sentinelguard sentinelguard\"); }",
            ),
            source("producer", "go.mod", "module example.net/producer"),
            source(
                "producer",
                "go/lib/api.go",
                "package lib\nfunc Handle() {}\ntype Worker struct {}\nfunc (w *Worker) Run() {}",
            ),
            source("consumer", "go.mod", "module example.net/consumer"),
            source(
                "consumer",
                "go/app.go",
                "package app\nimport lib \"example.net/producer/go/lib\"\nfunc Handle(w *lib.Worker) { lib.Handle(); w.Run() }",
            ),
            source(
                "consumer",
                "web/tsconfig.json",
                r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
            ),
            source(
                "consumer",
                "web/src/helper.ts",
                "export function helper() {}",
            ),
            source(
                "consumer",
                "web/src/l10n.ts",
                "export const translations = {'Held title': 'Localized'};",
            ),
            source(
                "consumer",
                "web/src/app.tsx",
                "import {helper} from '@/helper';\nimport sheet from './app.module.css';\nexport function App() { helper(); document.getElementById('root'); return <div className={clsx('panel', sheet.focused)}>{label('Held title')}</div>; }",
            ),
            source(
                "consumer",
                "web/src/app.module.css",
                ":root { --ink: blue; }\n.panel,.focused { color:var(--ink); }",
            ),
            source(
                "consumer",
                "web/index.html",
                "<script src='./src/app.tsx'></script><div id='root' class='panel'></div>",
            ),
        ],
        ..SourceBatch::default()
    };
    let associations = graph::index(&tx, &mut batch, languages, &redactor)?;
    store::insert(&tx, &batch.chunks, None)?;
    associations.attach(&tx)?;
    tx.commit()?;
    let count = |edge: &str, from: &str, to: &str| -> Result<i64> {
        Ok(store.query_row(
            "SELECT count(*) FROM edges e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
             WHERE e.type=? AND a.path=? AND b.path=?",
            [edge, from, to],
            |r| r.get(0),
        )?)
    };
    assert_eq!(count("calls", "src/lib.rs", "src/api.rs")?, 2);
    assert_eq!(count("calls", "go/app.go", "go/lib/api.go")?, 2);
    assert_eq!(count("imports", "web/src/app.tsx", "web/src/helper.ts")?, 1);
    assert_eq!(count("imports", "web/index.html", "web/src/app.tsx")?, 1);
    assert_eq!(count("references", "web/src/app.tsx", "web/index.html")?, 1);
    assert!(count("styles", "web/src/app.tsx", "web/src/app.module.css")? >= 2);
    assert_eq!(count("documents", "web/src/app.tsx", "web/src/l10n.ts")?, 1);
    assert_eq!(
        count(
            "references",
            "web/src/app.module.css",
            "web/src/app.module.css"
        )?,
        1
    );
    assert!(count("part_of", "src/handler.rs", "src/handler.rs")? > 0);

    let mut search = Search::new(&store, None, &redactor)?;
    let query = "where does the validate_handler function check sentinelguard";
    let seeds = search.query(query, 6)?;
    assert_eq!(
        seeds.first().map(|seed| seed.role.as_str()),
        Some("production")
    );
    let related = search.related(query, &seeds, 6)?;
    assert!(!related.is_empty());
    assert_eq!(
        seeds
            .iter()
            .map(|s| s.hit.reference.clone())
            .collect::<Vec<_>>(),
        search
            .query(query, 6)?
            .into_iter()
            .map(|s| s.hit.reference)
            .collect::<Vec<_>>()
    );
    Ok(())
}
