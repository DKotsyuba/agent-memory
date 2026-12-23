//! CLI tests against isolated, real Git objects and SQLite.

#![cfg(feature = "source-git")]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use anyhow::{Result, ensure};
use rusqlite::Connection;

mod branches;
mod bridge;
mod brief;
mod duplicates;
mod freshness;
mod hooks_removed;
mod notes;
mod nudge;
mod overview;
mod reply;
mod write;

const BIN: &str = env!("CARGO_BIN_EXE_agent-memory");

/// The binary under test, isolated from the installed service: it reads no system config
/// and its default socket is unreachable, so a test can only reach a resident it started.
fn memory_bin() -> Command {
    let mut command = Command::new(BIN);
    command
        .env("AGENT_MEMORY_HERMETIC", "1")
        .env_remove("AGENT_MEMORY_CONFIG");
    command
}

/// Without a socket or service config the CLI reaches nothing outside the test: `init`
/// stays local and resident commands report that no resident runs.
#[test]
fn tests_cannot_reach_the_installed_service() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("project");
    fs::create_dir(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    let init = execute(memory_bin().current_dir(&root).arg("init"))?;
    let text = String::from_utf8_lossy(&init.stdout);
    assert!(text.contains("Workspace config:"), "{text}");
    assert!(!text.contains("Registered"), "{text}");
    let refresh = memory_bin().current_dir(&root).arg("refresh").output()?;
    assert!(!refresh.status.success());
    let message = String::from_utf8_lossy(&refresh.stderr);
    assert!(
        message.contains("/nonexistent/agent-memory-hermetic/memory.sock")
            || message.contains("resident"),
        "{message}"
    );
    assert!(!message.contains("/run/agent-memory"), "{message}");
    Ok(())
}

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

    execute(
        memory_bin()
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service)
            .arg("init"),
    )?;
    git(&root, &["check-ignore", "-q", ".agent-memory/config.toml"])?;
    assert!(!root.join(".gitignore").exists());
    let state = root.join(".agent-memory");
    let file = state.join("config.toml");
    let config = fs::read_to_string(&file)?
        .replace("path = \".\"", "path = \".\"\nworktrees = [\"../linked\"]");
    fs::write(&file, config)?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(root.join("docs"))
            .args(["--workspace", "family", "--service-config"])
            .arg(&service);
        command
    };
    // Text is the default; `--json` is the stable machine format.
    let human = String::from_utf8(execute(memory().args(["build", "--bm25"]))?.stdout)?;
    let squashed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        squashed(&human).starts_with("Workspace family Result Built full index in "),
        "{human}"
    );
    assert!(!human.contains('{'), "{human}");
    let output = execute(memory().args(["--json", "build", "--bm25"]))?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let unchanged: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "build", "--bm25"]))?.stdout)?;
    assert_eq!(unchanged["mode"], "unchanged");
    assert_eq!(
        report["revisions"]["family"].as_array().map(Vec::len),
        Some(2)
    );
    // `status` and `status --json` describe the same build.
    let status_json: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "status"]))?.stdout)?;
    assert_eq!(status_json["chunks"], report["chunks"]);
    assert!(
        status_json["database_bytes"]
            .as_u64()
            .is_some_and(|size| size > 0)
    );
    let status_text = String::from_utf8(execute(memory().arg("status"))?.stdout)?;
    let chunks = status_json["chunks"].as_u64().unwrap_or(0).to_string();
    let status_squashed = squashed(&status_text);
    assert!(
        status_squashed.starts_with("Workspace family State ready Last build "),
        "{status_text}"
    );
    assert!(
        status_squashed.contains("Embeddings off (lexical search only)"),
        "{status_text}"
    );
    assert!(
        status_squashed.contains(&format!("Contents {chunks} chunks")),
        "{status_text}"
    );
    assert!(!status_text.contains('{'), "{status_text}");
    let stats_json: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "graph-stats"]))?.stdout)?;
    let stats_text = String::from_utf8(execute(memory().arg("graph-stats"))?.stdout)?;
    assert!(stats_json["nodes"]["file"].as_u64().is_some_and(|n| n > 0));
    assert!(
        stats_text.starts_with("Nodes by kind\n  name"),
        "{stats_text}"
    );
    assert!(!stats_text.contains('{'), "{stats_text}");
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

/// Removing a configured linked worktree (with or without pruning) must not fail the
/// refresh: the build skips it with a warning naming the path, retires its content and
/// reports the warning in `status`.
#[test]
fn build_skips_removed_worktrees_and_reports_a_warning() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("family");
    let linked = temp.path().join("linked");
    let service = temp.path().join("service.toml");
    fs::create_dir_all(&root)?;
    fs::write(&service, "")?;
    fs::write(root.join("README.md"), "# Base\nbasecontent")?;
    git(&root, &["init", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-m", "Establish base"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let linked_text = linked
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test path"))?;
    git(&root, &["worktree", "add", "-b", "task", linked_text])?;
    fs::write(linked.join("extra.md"), "# Extra\nvanishingmarker")?;
    git(&linked, &["add", "extra.md"])?;
    git(&linked, &["commit", "-m", "Worktree only change"])?;
    execute(
        memory_bin()
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service)
            .arg("init"),
    )?;
    let file = root.join(".agent-memory/config.toml");
    let config = fs::read_to_string(&file)?
        .replace("path = \".\"", "path = \".\"\nworktrees = [\"../linked\"]");
    fs::write(&file, config)?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .args(["--workspace", "family", "--service-config"])
            .arg(&service);
        command
    };
    let found = |term: &str| -> Result<bool> {
        Ok(!execute(memory().args(["search", "--bm25", term]))?
            .stdout
            .is_empty())
    };
    let report: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "build", "--bm25"]))?.stdout)?;
    assert!(report.get("warnings").is_none(), "{report}");
    assert!(found("vanishingmarker")?);

    fs::remove_dir_all(&linked)?;
    git(&root, &["worktree", "prune"])?;
    let report: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "build", "--bm25"]))?.stdout)?;
    assert_ne!(
        report["mode"], "unchanged",
        "the vanished worktree must be noticed"
    );
    assert_eq!(
        report["revisions"]["family"].as_array().map(Vec::len),
        Some(1)
    );
    let warnings = report["warnings"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("warnings not recorded: {report}"))?;
    assert_eq!(warnings.len(), 1, "{report}");
    let warning = warnings[0].as_str().unwrap_or_default();
    assert!(warning.contains("family"), "{warning}");
    assert!(warning.contains("../linked"), "{warning}");
    assert!(!found("vanishingmarker")?, "retired content stays indexed");
    assert!(found("basecontent")?);
    let status = String::from_utf8(execute(memory().arg("status"))?.stdout)?;
    assert!(status.contains("Warnings"), "{status}");
    assert!(status.contains("../linked"), "{status}");
    // The next refresh finds nothing changed and keeps reporting the warning.
    let again: serde_json::Value =
        serde_json::from_slice(&execute(memory().args(["--json", "build", "--bm25"]))?.stdout)?;
    assert_eq!(again["mode"], "unchanged");
    assert_eq!(again["warnings"], report["warnings"]);
    Ok(())
}

/// The answer page shows numbered evidence, the constant its guard uses, a reserved facet
/// seed and the shown-evidence summary within the page budget.
#[cfg(feature = "lang-rust")]
#[test]
fn answer_page_attaches_definitions_and_facets() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("watch");
    let service = temp.path().join("service.toml");
    fs::create_dir_all(root.join("src"))?;
    fs::write(&service, "")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='watch'\nversion='0.1.0'\n",
    )?;
    fs::write(root.join("src/lib.rs"), "pub mod notice;\npub mod stall;\n")?;
    fs::write(
        root.join("src/stall.rs"),
        "/// Idle seconds before a chat counts as stalled.\nconst STALL_LIMIT: u64 = 1200;\n\n/// Reports whether an idle chat has stalled.\npub fn chat_stalled(idle: u64) -> bool {\n    if idle > STALL_LIMIT {\n        return true;\n    }\n    false\n}\n",
    )?;
    fs::write(
        root.join("src/notice.rs"),
        "/// Formats the automatic notice posted for a stalled chat.\npub fn notice_body(pool: &str, idle: u64) -> String {\n    format!(\"Automatic notice. {pool} idle for {idle} seconds.\")\n}\n",
    )?;
    git(&root, &["init", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-m", "Add stall fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let page = String::from_utf8(
        execute(memory().args([
            "search",
            "--bm25",
            "--evidence",
            "when does a chat count as stalled",
            "--facet",
            "automatic notice body",
        ]))?
        .stdout,
    )?;
    assert!(page.contains("if idle > STALL_LIMIT"), "{page}");
    assert!(page.contains("const STALL_LIMIT: u64 = 1200;"), "{page}");
    assert!(page.contains("[facet 1]"), "{page}");
    assert!(page.contains("Already shown:"), "{page}");
    assert!(page.len() <= 4608, "{page}");
    Ok(())
}

/// A search excerpt that does not fit its seed range adds one footer line: the nearby lines
/// are one `memory_show <ref> full=true` away, and that call shows them.
#[cfg(feature = "lang-rust")]
#[test]
fn a_truncated_search_excerpt_points_at_a_full_show() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("long");
    let service = temp.path().join("service.toml");
    fs::create_dir_all(root.join("src"))?;
    fs::write(&service, "")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='long'\nversion='0.1.0'\n",
    )?;
    fs::write(root.join("src/lib.rs"), "pub mod spindle;\n")?;
    let mut body = String::from(
        "/// Rotates the spindle through every configured gear.\npub fn rotate_spindle(gears: &mut [u64]) -> u64 {\n    let mut total = 0;\n",
    );
    for gear in 0..80 {
        body.push_str(&format!("    total += gears[{gear}] * {gear};\n"));
    }
    body.push_str("    total\n}\n");
    fs::write(root.join("src/spindle.rs"), body)?;
    git(&root, &["init", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-m", "Add long spindle"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let page = String::from_utf8(
        execute(memory().args(["search", "--bm25", "--evidence", "rotate spindle total"]))?.stdout,
    )?;
    assert!(
        page.contains("Already shown:") && page.contains("excerpts"),
        "{page}"
    );
    let hint = page
        .lines()
        .find(|line| line.starts_with("Nearby lines: agent-memory show "))
        .ok_or_else(|| anyhow::anyhow!("missing nearby hint: {page}"))?;
    let reference = hint
        .trim_start_matches("Nearby lines: agent-memory show '")
        .strip_suffix("' --full")
        .ok_or_else(|| anyhow::anyhow!("malformed hint: {hint}"))?;
    assert!(
        !page.contains("gears[79]"),
        "the excerpt is truncated: {page}"
    );
    let full = String::from_utf8(execute(memory().args(["show", reference, "--full"]))?.stdout)?;
    assert!(full.contains("gears[79]"), "{full}");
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
            source(
                "consumer",
                "src/wire.rs",
                r#"
struct Packet {
    #[serde(rename = "wire_status")]
    status: u8,
}
trait Decode { fn decode(&self) -> u8; }
macro_rules! identity { ($x:expr) => { $x } }
impl Decode for Packet {
    fn decode(&self) -> u8 { let status = self.status; identity!(status) }
}
fn number(packet: Packet) -> u8 { packet.status }
"#,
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
    assert_eq!(count("references", "src/wire.rs", "src/wire.rs")?, 2);
    assert_eq!(count("implements", "src/wire.rs", "src/wire.rs")?, 1);
    assert_eq!(count("expands", "src/wire.rs", "src/wire.rs")?, 1);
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

    let line = large
        .lines()
        .position(|line| line.contains("sentinelguard"))
        .ok_or_else(|| anyhow::anyhow!("fixture has no guard anchor"))?
        + 1;
    let guard = agent_memory_core::graph::EvidenceSource {
        reference: format!("consumer@{rev_a}:src/handler.rs:{line}-{line}"),
        body: large.clone().into(),
        range: Some(agent_memory_core::reference::Lines {
            first: line,
            last: line,
        }),
    };
    let packed =
        agent_memory_core::graph::evidence_pack(&store, &[guard], "sentinelguard", 512, None)?;
    assert!(packed.text.contains("if value < 0 {"));
    assert!(packed.text.contains("return -77"));
    assert!(packed.text.len() <= 512);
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

/// Resolve independent protocol plug-ins through typed, source-backed graph hops.
#[cfg(all(
    feature = "lang-rust",
    feature = "proto-rpc",
    feature = "proto-mcp",
    feature = "proto-sql",
    feature = "proto-config",
    feature = "proto-http"
))]
#[test]
fn contracts_trace_and_budgeted_pack() -> anyhow::Result<()> {
    use agent_memory_core::reference::Lines;
    use agent_memory_core::{
        classify::FileKind,
        graph,
        language::LanguagePlugin,
        protocol::ProtocolPlugin,
        redact::Redactor,
        source::{SnapshotFile, SourceBatch},
        store,
    };
    let temp = tempfile::tempdir()?;
    let mut conn = store::writable(&temp.path().join("contracts.sqlite"))?;
    let tx = store::rebuild(&mut conn)?;
    let redactor = Redactor::with_key(None)?;
    const REV_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REV_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let file = |repo: &str, path: &str, body: &str, kind| SnapshotFile {
        repo: repo.into(),
        rev: if repo == "client" { REV_A } else { REV_B }.into(),
        path: path.into(),
        kind,
        body: body.into(),
    };
    let client_source = "const METHOD: &str = \"inventory\";\nfn show_work() {\n    run_rpc(socket, METHOD);\n}\nfn unknown(METHOD: &str) { run_rpc(socket, METHOD); }\n";

    let mut batch = SourceBatch {
        revisions: [
            ("client".into(), vec![REV_A.into()]),
            ("agent-run".into(), vec![REV_B.into()]),
        ]
        .into_iter()
        .collect(),
        files: vec![
            file("client", "src/lib.rs", client_source, FileKind::Code),
            file(
                "client",
                "src/typed.rs",
                "use crate::one::Request as Selected;\nfn report() {\n    send(Selected::Ping { id: 1 });\n}",
                FileKind::Code,
            ),
            file(
                "client",
                "src/one.rs",
                "#[derive(Deserialize)]\n#[serde(tag = \"op\", rename_all = \"snake_case\")]\npub enum Request { Ping { id: u64 } }",
                FileKind::Code,
            ),
            file(
                "client",
                "src/two.rs",
                "#[derive(Deserialize)]\n#[serde(tag = \"op\", rename_all = \"snake_case\")]\npub enum Request { Ping { id: u64 } }",
                FileKind::Code,
            ),
            file(
                "client",
                "docs/tool.md",
                "Use mcp__agent_run__list_work for a work listing.\nMCP tool \x60list_work\x60 lists work.",
                FileKind::Doc,
            ),
            file(
                "agent-run",
                "schemas/tools.json",
                r#"{ "tools": [{"name": "list_work", "description": "Work", "inputSchema": {}}] }"#,
                FileKind::Schema,
            ),
            file(
                "agent-run",
                "src/dispatch.rs",
                "fn call(method: &str) {\n    match method {\n        \"inventory\" => read_rows(),\n        _ => (),\n    }\n}\nfn read_rows() {\n    conn.query_row(\"SELECT name FROM inventory\", f);\n}",
                FileKind::Code,
            ),
            file(
                "agent-run",
                "migrations/001.sql",
                "CREATE TABLE inventory (\n name TEXT NOT NULL,\n count INTEGER\n);",
                FileKind::Migration,
            ),
            file(
                "agent-run",
                "other.ts",
                "router.get('/internal/:id', handler);\nfetch('/internal/{entity}');",
                FileKind::Code,
            ),
        ],
        ..SourceBatch::default()
    };
    let languages: &[&dyn LanguagePlugin] = &[&agent_memory_lang_rust::Rust];
    let protocols: &[&dyn ProtocolPlugin] = &[
        &agent_memory_proto_rpc::Rpc,
        &agent_memory_proto_mcp::Mcp,
        &agent_memory_proto_http::Http,
        &agent_memory_proto_sql::Sql,
        &agent_memory_proto_config::Config,
    ];
    let bindings = graph::index_with_protocols(&tx, &mut batch, languages, protocols, &redactor)?;
    store::insert(&tx, &batch.chunks, None)?;
    bindings.attach(&tx)?;
    tx.commit()?;
    let matched = |protocol: &str| {
        conn.query_row(
        "SELECT count(*) FROM endpoints WHERE protocol=? AND role='consumer' AND resolution IS NULL",
        [protocol],|r|r.get::<_,i64>(0))
    };
    assert_eq!(matched("rpc")?, 1);
    assert_eq!(matched("mcp")?, 2);
    let selected:String=conn.query_row(
        "SELECT b.path FROM contract_hops h JOIN nodes b ON b.id=h.dst WHERE h.protocol='socket-op' AND h.key='op:ping'",
        [],|row|row.get(0))?;
    assert_eq!(selected, "src/one.rs");
    assert_eq!(matched("http")?, 1);
    assert!(matched("sql")? >= 2);
    let paths = graph::trace(
        &conn,
        &["client@origin/main:src/lib.rs:3-3"],
        "inventory RPC",
        2,
    )?;
    assert!(paths.iter().any(|path| {
        path.hops
            .first()
            .is_some_and(|hop| hop.kind == "serves rpc" && hop.target.starts_with("agent-run@"))
    }));
    let sources = [graph::EvidenceSource {
        reference: format!("client@{REV_A}:src/lib.rs:1-3"),
        body: client_source.into(),
        range: Some(Lines { first: 1, last: 3 }),
    }];
    let page = graph::evidence_pack(&conn, &sources, "inventory", 512, None)?;
    assert!(page.text.contains("run_rpc"));
    assert!(page.text.len() <= 512);
    Ok(())
}

/// A repeated staged refresh keeps node and span IDs and publishes nothing; after a change it
/// publishes the graph a fresh index of the new snapshot builds.
#[cfg(feature = "lang-rust")]
#[test]
fn staged_refresh_keeps_identities_and_matches_a_fresh_index() -> Result<()> {
    use agent_memory_core::{
        classify::FileKind,
        graph::{self, GraphDelta},
        language::LanguagePlugin,
        redact::Redactor,
        refresh,
        source::{SnapshotFile, SourceBatch},
        store,
    };
    let rev = "cccccccccccccccccccccccccccccccccccccccc";
    let snapshot = |extra: &str| SourceBatch {
        files: vec![
            SnapshotFile {
                repo: "ledger".into(),
                rev: rev.into(),
                path: "src/lib.rs".into(),
                kind: FileKind::Code,
                body: format!(
                    "/// Loads the ledger.\npub fn load() {{ parse(); }}\n\n/// Parses entries.\nfn parse() {{}}\n{extra}"
                ),
            },
            SnapshotFile {
                repo: "ledger".into(),
                rev: rev.into(),
                path: "src/main.rs".into(),
                kind: FileKind::Code,
                body: "use crate::load;\nfn main() { load(); missing(); }\n".into(),
            },
        ],
        revisions: [("ledger".into(), vec![rev.into()])].into_iter().collect(),
        ..SourceBatch::default()
    };
    let langs: &[&dyn LanguagePlugin] = &[&agent_memory_lang_rust::Rust];
    let redactor = Redactor::with_key(None)?;
    let refresh_once = |conn: &mut Connection, mut batch: SourceBatch| -> Result<GraphDelta> {
        let tx = refresh::begin(conn)?;
        let mut bindings = graph::index(&tx, &mut batch, langs, &redactor)?;
        refresh::stage(&tx, &batch.chunks, None)?;
        let delta = refresh::finish(&tx, None, &mut bindings)?;
        bindings.reconcile(&tx)?;
        tx.commit()?;
        Ok(delta)
    };
    let dump = |conn: &Connection, sql: &str| -> Result<Vec<String>> {
        let mut query = conn.prepare(sql)?;
        let columns = query.column_count();
        let rows = query.query_map([], |row| {
            (0..columns)
                .map(|at| Ok(format!("{:?}", row.get::<_, rusqlite::types::Value>(at)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(|values| values.join("|"))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    // Graph contents by ref, independent of row IDs.
    let graph_rows = |conn: &Connection| -> Result<Vec<Vec<String>>> {
        [
            "SELECT ref,kind,repo,rev,path,language,symbol_key,title,body FROM nodes ORDER BY ref",
            "SELECT n.ref,s.kind,s.first_line,s.last_line,s.first_byte,s.end_byte
             FROM spans s JOIN nodes n ON n.id=s.node_id ORDER BY 1,2,3,4,5,6",
            "SELECT n.ref,r.role FROM node_roles r JOIN nodes n ON n.id=r.node_id ORDER BY 1,2",
            "SELECT a.ref,e.type,b.ref,e.evidence,e.confidence FROM edges e
             JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst ORDER BY 1,2,3,4",
            "SELECT n.ref,u.type,u.target,u.evidence,u.reason FROM unresolved_links u
             JOIN nodes n ON n.id=u.owner ORDER BY 1,2,3,4",
            "SELECT c.ref,n.ref FROM chunk_nodes b JOIN chunks c ON c.id=b.chunk_id
             JOIN nodes n ON n.id=b.node_id ORDER BY 1,2",
        ]
        .into_iter()
        .map(|sql| dump(conn, sql))
        .collect()
    };
    let identities = |conn: &Connection| -> Result<Vec<String>> {
        dump(
            conn,
            "SELECT n.ref,n.id,s.id FROM nodes n LEFT JOIN spans s ON s.node_id=n.id ORDER BY 1,2,3",
        )
    };
    let temp = tempfile::tempdir()?;
    let mut conn = store::writable(&temp.path().join("refresh.sqlite"))?;
    assert_ne!(
        refresh_once(&mut conn, snapshot(""))?,
        GraphDelta::default()
    );
    let first = identities(&conn)?;
    assert_eq!(
        refresh_once(&mut conn, snapshot(""))?,
        GraphDelta::default()
    );
    assert_eq!(identities(&conn)?, first);

    let changed = "fn audit() { parse(); }";
    assert_ne!(
        refresh_once(&mut conn, snapshot(changed))?,
        GraphDelta::default()
    );
    let main_file = |rows: &[String]| -> Vec<String> {
        rows.iter()
            .filter(|row| row.contains("src/main.rs"))
            .cloned()
            .collect()
    };
    assert_eq!(main_file(&identities(&conn)?), main_file(&first));
    let mut fresh = store::writable(&temp.path().join("fresh.sqlite"))?;
    refresh_once(&mut fresh, snapshot(changed))?;
    assert_eq!(graph_rows(&conn)?, graph_rows(&fresh)?);
    Ok(())
}

/// Rank one primary symbol ahead of test matches and expand through its production calls.
#[cfg(feature = "lang-rust")]
#[test]
fn search_collapses_snapshot_and_symbol_families() -> Result<()> {
    use agent_memory_core::{
        classify::FileKind,
        graph,
        language::LanguagePlugin,
        redact::Redactor,
        refresh,
        search::Search,
        source::{SnapshotFile, SourceBatch},
        store,
    };
    let temp = tempfile::tempdir()?;
    let mut conn = store::writable(&temp.path().join("lookup.sqlite"))?;
    let main = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let work = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let path = "src/ledger.rs";
    let body = "/// Fetches ledgerproof for a request.\nfn fetch_ledger() { load_remote(); }";
    let file = |rev: &str, path: &str, body: &str| SnapshotFile {
        repo: "ledger".into(),
        rev: rev.into(),
        path: path.into(),
        kind: FileKind::Code,
        body: body.into(),
    };
    let mut data = SourceBatch {
        files: vec![
            file(main, path, &format!("{body}\nfn load_remote() {{}}")),
            file(
                work,
                path,
                &format!("{body}\nfn load_remote() {{}}\nconst EXPERIMENT: u32=42;"),
            ),
            file(
                main,
                "tests/ledger.rs",
                "#[test]\nfn ledgerproof() { let ledgerproof = \"ledgerproof\"; }",
            ),
        ],
        revisions: [("ledger".into(), vec![main.into(), work.into()])]
            .into_iter()
            .collect(),
        ..SourceBatch::default()
    };
    let redactor = Redactor::with_key(None)?;
    let tx = refresh::begin(&mut conn)?;
    let langs: &[&dyn LanguagePlugin] = &[&agent_memory_lang_rust::Rust];
    let mut bindings = graph::index(&tx, &mut data, langs, &redactor)?;
    refresh::stage(&tx, &data.chunks, None)?;
    store::set_meta(&tx,"last_build",&serde_json::json!({"revisions":{"ledger":[main,work]},"worktrees":{"ledger":{work:"experiment"}}}).to_string())?;
    refresh::finish(&tx, None, &mut bindings)?;
    bindings.reconcile(&tx)?;
    tx.commit()?;
    let query = "Where does the fetch_ledger function read ledgerproof?";
    let mut search = Search::new(&conn, None, &redactor)?;
    let hits = search.query(query, 10)?;
    assert_eq!(
        hits.first().map(|seed| seed.role.as_str()),
        Some("production")
    );
    let best = hits
        .iter()
        .find(|seed| seed.hit.title.contains("fetch_ledger"))
        .ok_or_else(|| anyhow::anyhow!("no fetch_ledger hit"))?;
    assert_eq!(best.role, "production");
    assert_eq!(best.kind.as_deref(), Some("symbol"));
    assert_eq!(
        search.labels().display(&best.hit.reference),
        "ledger@origin/main:src/ledger.rs:2-2"
    );
    assert_eq!(best.also_in, ["experiment"]);
    assert_eq!(
        hits.iter()
            .filter(|hit| hit.hit.title.contains("fetch_ledger"))
            .count(),
        1
    );
    let links = search.related(query, std::slice::from_ref(best), 5)?;
    assert!(links.iter().any(|link| link.edge == "calls"));
    assert!(
        links
            .iter()
            .all(|link| link.kind != "doc comment" && link.edge != "part_of")
    );
    let again = search.query(query, 10)?;
    assert_eq!(
        hits.iter()
            .map(|seed| &seed.hit.reference)
            .collect::<Vec<_>>(),
        again
            .iter()
            .map(|seed| &seed.hit.reference)
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// Exercise the tool wire contract against a real scratch index and resident.
#[test]
fn mcp_evidence_honors_budgets_ranges_and_typed_errors() -> Result<()> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::fs::PermissionsExt,
        process::{Child, Stdio},
        time::{Duration, Instant},
    };

    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("evidence");
    fs::create_dir(&root)?;
    let socket_dir = temp.path().join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = temp.path().join("config.toml");
    fs::write(&service, "")?;
    let mut body = (1..=149)
        .map(|i| format!("intro {i}\n"))
        .collect::<String>();
    body.push_str("explicit start\nother evidence\nother evidence\nrelevant marker\nother evidence\nexplicit end\n");
    body.push_str(&format!("pagination marker {}\n", "é".repeat(6100)));
    body.push_str("trailing evidence\n");
    fs::write(root.join("guide.md"), body)?;
    git(&root, &["init", "-b", "main"])?;
    git(&root, &["add", "guide.md"])?;
    git(&root, &["commit", "-m", "Build evidence fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;

    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let mut server = Process(memory().args(["serve", "--socket"]).arg(&socket).spawn()?);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "evidence resident did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut client = Process(
        memory()
            .args(["mcp", "--socket"])
            .arg(&socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut input = client
        .0
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing stdin"))?;
    let mut output = BufReader::new(
        client
            .0
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdout"))?,
    );
    let mut id = 0;
    let mut request = |method: &str, params: Value, respond: bool| -> Result<Value> {
        id += 1;
        let mut value = json!({"jsonrpc":"2.0","method":method,"params":params});
        if respond {
            value["id"] = id.into();
        }
        writeln!(input, "{value}")?;
        input.flush()?;
        if respond {
            let mut line = String::new();
            output.read_line(&mut line)?;
            let response: Value = serde_json::from_str(&line)?;
            assert_eq!(response["id"], id);
            Ok(response)
        } else {
            Ok(Value::Null)
        }
    };
    request(
        "initialize",
        json!({
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"memory-evidence-test","version":"1"}
        }),
        true,
    )?;
    request("notifications/initialized", json!({}), false)?;
    let mut tool = |name, arguments| {
        request(
            "tools/call",
            json!({"name":name,"arguments":arguments}),
            true,
        )
    };
    let read = |response: Value| -> Result<String> {
        ensure!(
            response["result"]["isError"] != true,
            "tool failed: {response}"
        );
        Ok(response["result"]["content"][0]["text"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing MCP result"))?
            .to_owned())
    };

    let file = "evidence@origin/main:guide.md";
    let shown = read(tool(
        "memory_show",
        json!({"reference":file,"query":"relevant marker","full":true}),
    )?)?;
    assert!(shown.contains("153  relevant marker"));
    assert!(!shown.contains("intro 1\n"));
    let ranged = read(tool(
        "memory_show",
        json!({"reference":format!("⟨{file}⟩ 150-155"),"full":true}),
    )?)?;
    assert!(ranged.contains("150  explicit start"));
    assert!(ranged.contains("155  explicit end"));
    assert!(!ranged.contains("149  intro 149"));
    assert!(!ranged.contains("156  pagination"));
    assert!(!ranged.contains("\nLinks"));
    let whole = read(tool("memory_show", json!({"reference":file,"full":true}))?)?;
    assert!(whole.contains("    1  intro 1\n"));
    let faceted = read(tool(
        "memory_search",
        json!({"query":"relevant marker","facets":["explicit start",{"query":"trailing evidence","symbol":"trailing"}]}),
    )?)?;
    assert!(faceted.contains("[facet"), "{faceted}");
    let skipped = read(tool(
        "memory_pack",
        json!({"refs":[file],"query":"explicit start","seen":[format!("{file}:150-155")]}),
    )?)?;
    assert!(!skipped.contains("150  explicit start"), "{skipped}");

    let mut args = json!({"refs":[file],"query":"pagination","budget":12000,"scope":{"repo":"evidence","path":"*.md"}});
    let mut previous = String::new();
    let mut collected = String::new();
    let mut finished = false;
    for i in 0..10 {
        let response = tool("memory_pack", args.clone())?;
        assert!(
            response["result"]["structuredContent"].is_null(),
            "the default server sends text only"
        );
        let page = read(response)?;
        assert!(page.len() <= agent_memory_mcp::MAX_TEXT);
        let Some((text, cursor)) = page.rsplit_once("\nNext cursor: ") else {
            assert!(i > 0, "oversized evidence did not paginate");
            collected.push_str(&page);
            finished = true;
            break;
        };
        let cursor = cursor.trim();
        assert_ne!(cursor, previous);
        collected.push_str(text);
        previous = cursor.to_owned();
        if i == 0 {
            let mut changed = args.clone();
            changed["scope"]["path"] = json!("guide.md");
            changed["cursor"] = json!(cursor);
            let failure = tool("memory_pack", changed)?;
            assert_eq!(failure["result"]["isError"], true, "{failure}");
            assert!(
                failure["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Invalid or expired cursor")),
                "{failure}"
            );
        }
        // Pagination works from the text alone: the same call plus the cursor.
        args["cursor"] = json!(cursor);
    }
    assert!(finished);
    assert_eq!(collected.matches('é').count(), 6100);

    for (name, args, expected) in [
        (
            "memory_pack",
            json!({"refs":[file],"query":"pagination","budget":40}),
            "Invalid budget",
        ),
        (
            "memory_pack",
            json!({"refs":[file],"query":"pagination","cursor":"wrong"}),
            "Invalid or expired cursor",
        ),
        (
            "memory_show",
            json!({"reference":"nonexistent"}),
            "Invalid or unavailable reference",
        ),
        (
            "memory_status",
            json!({"workspace":"does-not-exist"}),
            "Unknown workspace",
        ),
        (
            "memory_search",
            json!({"query":"marker","facets":[" "]}),
            "Invalid facets",
        ),
        (
            "memory_search",
            json!({"query":"marker","scope":{"repo":"missing-member"}}),
            "invalid_scope: Unknown repository `missing-member` in workspace evidence.",
        ),
        (
            "memory_pack",
            json!({"refs":[file],"query":"pagination","scope":{"path":"["}}),
            "Invalid scope",
        ),
        (
            "memory_trace",
            json!({"reference":file,"scope":{}}),
            "Invalid scope",
        ),
    ] {
        let failure = tool(name, args)?;
        assert_eq!(failure["result"]["isError"], true, "{failure}");
        assert!(
            failure["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains(expected)),
            "{failure}"
        );
    }
    let malformed = tool(
        "memory_pack",
        json!({"refs":[file],"query":"pagination","budget":"large"}),
    )?;
    assert!(
        malformed["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("Invalid budget")),
        "{malformed}"
    );
    Ok(())
}

/// Register a project through `init` with a private resident, follow its background build,
/// search it with its own base alias, add a member, survive a restart and unregister it.
#[test]
fn init_registers_projects_with_the_resident() -> Result<()> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, net::UnixStream},
        process::Child,
        time::{Duration, Instant},
    };

    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let projects = base.join("projects");
    let app = projects.join("app");
    let platform = app.join("platform");
    let docs = app.join("docs");
    for (repo, branch, text) in [
        (&platform, "master", "masteronlyplatform guide"),
        (&docs, "main", "localdocsnotes guide"),
    ] {
        fs::create_dir_all(repo)?;
        fs::write(repo.join("README.md"), format!("# Guide\n{text}\n"))?;
        git(repo, &["init", "-q", "-b", branch])?;
        git(repo, &["add", "."])?;
        git(repo, &["commit", "-q", "-m", "Add fixture"])?;
    }
    git(
        &platform,
        &["update-ref", "refs/remotes/origin/master", "HEAD"],
    )?;
    fs::create_dir_all(app.join("tmp"))?;
    let socket_dir = base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = base.join("service.toml");
    fs::write(
        &service,
        format!(
            "[service]\nregister_roots = [{:?}]\nstate_dir = {:?}\nbm25 = true\nrefresh_seconds = 3600\n",
            projects.to_str().unwrap_or_default(),
            base.join("state").to_str().unwrap_or_default()
        ),
    )?;
    let memory = |cwd: &Path| {
        let mut command = memory_bin();
        command
            .current_dir(cwd)
            .arg("--service-config")
            .arg(&service);
        command
    };
    let serve = || -> Result<Process> {
        let server = Process(
            memory(&base)
                .args(["serve", "--socket"])
                .arg(&socket)
                .spawn()?,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut server = server;
        while UnixStream::connect(&socket).is_err() {
            ensure!(
                Instant::now() < deadline && server.0.try_wait()?.is_none(),
                "registration resident did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(server)
    };
    let ask = |request: Value| -> Result<Value> {
        let mut stream = UnixStream::connect(&socket)?;
        writeln!(stream, "{request}")?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    };
    let status = |cwd: &Path| ask(json!({"version":1,"selection":{"cwd":cwd},"method":"status"}));
    let built = |needle: &str| -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let response = status(&platform)?;
            let text = response["result"]["text"].as_str().unwrap_or_default();
            if text.contains(needle) && text.contains("\"chunks\"") {
                return Ok(text.to_owned());
            }
            ensure!(
                Instant::now() < deadline,
                "build did not finish: {response}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let text = |output: Output| String::from_utf8_lossy(&output.stdout).into_owned();

    let server = serve()?;
    let registered = text(execute(
        memory(&app).args(["init", "--socket"]).arg(&socket),
    )?);
    assert!(
        registered.contains("Registered workspace app"),
        "{registered}"
    );
    assert!(
        registered.contains("platform  platform  base origin/master"),
        "{registered}"
    );
    assert!(registered.contains("docs  docs  base HEAD"), "{registered}");
    assert!(
        registered.contains("tmp (scratch directory)"),
        "{registered}"
    );
    assert!(registered.contains("Embeddings: off"), "{registered}");
    // Without a terminal, `init` follows the first build with plain lines and a summary.
    assert!(
        registered.contains("Follow it with `agent-memory status --follow`"),
        "{registered}"
    );
    assert!(
        !registered.contains('\x1b') && !registered.contains('\r'),
        "{registered:?}"
    );
    let progress_lines: Vec<_> = registered.lines().filter(|l| l.contains("%  ")).collect();
    assert!(
        progress_lines.iter().all(|l| l
            .split('%')
            .next()
            .is_some_and(|n| n.trim().parse::<u8>().is_ok())),
        "{registered}"
    );
    let summary = registered
        .lines()
        .find(|line| line.starts_with("Done: "))
        .unwrap_or_default();
    assert!(
        summary.contains(" chunks from ") && summary.contains(" files in "),
        "{registered}"
    );
    let page = built("refresh")?;
    // The socket page carries one structured line next to the 0.7.0 text.
    let line = page
        .lines()
        .find_map(|line| line.strip_prefix("Progress "))
        .unwrap_or_default();
    let reading: Value = serde_json::from_str(line)?;
    assert_eq!(reading["v"], 1, "{page}");
    assert_eq!(reading["running"], false, "{page}");
    assert_eq!(reading["failed"], false, "{page}");
    assert_eq!(reading["settled"], 1, "{page}");
    assert!(page.contains("Service "), "{page}");
    assert!(page.starts_with("Workspace app\n"), "{page}");
    git(&platform, &["check-ignore", "-q", ".agent-memory/x"])?;
    git(&docs, &["check-ignore", "-q", ".agent-memory/x"])?;

    let search = ask(json!({
        "version":1,"selection":{"cwd":docs},"method":"search",
        "arguments":{"query":"masteronlyplatform guide"}
    }))?;
    let found = search["result"]["text"].as_str().unwrap_or_default();
    assert!(found.contains("2  masteronlyplatform guide"), "{search}");
    // Each member's base alias opens its pinned snapshot.
    for (reference, marker) in [
        ("platform@origin/master:README.md", "masteronlyplatform"),
        ("docs@HEAD:README.md", "localdocsnotes"),
    ] {
        let shown = ask(json!({
            "version":1,"selection":{"cwd":app},"method":"show",
            "arguments":{"reference":reference,"full":true}
        }))?;
        assert!(
            shown["result"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(marker)),
            "{shown}"
        );
    }
    let cli = text(execute(
        memory(&platform)
            .args(["search", "--bm25", "masteronlyplatform"])
            .env("AGENT_MEMORY_CONFIG", &service),
    )?);
    assert!(cli.contains("platform@origin/master:README.md"), "{cli}");
    let config = app.join(".agent-memory/config.toml");
    let before = fs::read(&config)?;
    // A repeated plain init is a no-op: it neither rewrites the caller's custom
    // config nor changes the recorded lexical choice.
    let again = text(execute(
        memory(&platform).args(["init", "--socket"]).arg(&socket),
    )?);
    assert!(again.contains("Already registered"), "{again}");
    assert_eq!(
        fs::read(&config)?,
        before,
        "repeated init rewrote the config"
    );
    // A plain init preserves the explicit embedding choice and custom note limits.
    let custom = format!("{}\n[notes]\nmax_live = 4321\n", String::from_utf8(before)?);
    fs::write(&config, &custom)?;
    let opted = text(execute(
        memory(&app)
            .args(["init", "--embeddings", "on", "--socket"])
            .arg(&socket),
    )?);
    assert!(opted.contains("Updated workspace app"), "{opted}");
    assert!(
        fs::read_to_string(&config)?.contains("embeddings = true"),
        "{}",
        fs::read_to_string(&config)?
    );
    assert!(
        fs::read_to_string(&config)?.contains("max_live = 4321"),
        "the custom notes table was dropped"
    );
    let kept = text(execute(
        memory(&platform).args(["init", "--socket"]).arg(&socket),
    )?);
    assert!(kept.contains("Already registered"), "{kept}");
    assert!(
        fs::read_to_string(&config)?.contains("embeddings = true"),
        "a plain init changed the recorded choice"
    );
    // An explicit opt-out wins again and is kept across another plain init.
    let off = text(execute(
        memory(&app)
            .args(["init", "--embeddings", "off", "--socket"])
            .arg(&socket),
    )?);
    assert!(off.contains("Updated workspace app"), "{off}");
    let plain = text(execute(
        memory(&platform).args(["init", "--socket"]).arg(&socket),
    )?);
    assert!(plain.contains("Already registered"), "{plain}");
    let final_config = fs::read_to_string(&config)?;
    assert!(
        final_config.contains("embeddings = false"),
        "{final_config}"
    );
    assert!(final_config.contains("max_live = 4321"), "{final_config}");
    let nested = memory(&platform)
        .args(["init", "--root"])
        .arg(&platform)
        .arg("--socket")
        .arg(&socket)
        .output()?;
    assert!(
        String::from_utf8_lossy(&nested.stderr).contains("lies inside a workspace"),
        "{nested:?}"
    );

    // `--no-follow` registers and returns without waiting for the build.
    let lazy = projects.join("lazy");
    fs::create_dir_all(&lazy)?;
    fs::write(lazy.join("README.md"), "# Lazy\nlazynotes\n")?;
    git(&lazy, &["init", "-q", "-b", "main"])?;
    git(&lazy, &["add", "."])?;
    git(&lazy, &["commit", "-q", "-m", "Add lazy"])?;
    let quick = text(execute(
        memory(&lazy)
            .args(["init", "--no-follow", "--socket"])
            .arg(&socket),
    )?);
    assert!(quick.contains("Registered workspace lazy"), "{quick}");
    assert!(
        !quick.contains("Done: ") && !quick.contains("%  "),
        "{quick}"
    );
    // `status --follow` on a settled workspace prints the usual status page.
    let deadline = Instant::now() + Duration::from_secs(60);
    let idle = loop {
        let page = text(execute(
            memory(&lazy)
                .args(["status", "--follow", "--socket"])
                .arg(&socket),
        )?);
        if page.contains("\"chunks\"") {
            break page;
        }
        ensure!(
            Instant::now() < deadline,
            "lazy build did not finish: {page}"
        );
    };
    assert!(!idle.contains("Progress {"), "{idle}");
    // A failing first build is reported with its cause and leaves reads unavailable.
    let broken = projects.join("broken");
    let member = broken.join("member");
    fs::create_dir_all(&member)?;
    fs::write(member.join("a.md"), "broken\n")?;
    git(&member, &["init", "-q", "-b", "main"])?;
    git(&member, &["add", "."])?;
    git(&member, &["commit", "-q", "-m", "Add broken"])?;
    fs::create_dir(broken.join(".agent-memory"))?;
    fs::set_permissions(
        broken.join(".agent-memory"),
        fs::Permissions::from_mode(0o700),
    )?;
    fs::write(
        broken.join(".agent-memory/config.toml"),
        "name = \"broken\"\n[[repos]]\nname = \"member\"\npath = \"member\"\nbase = \"origin/gone\"\n",
    )?;
    fs::set_permissions(
        broken.join(".agent-memory/config.toml"),
        fs::Permissions::from_mode(0o600),
    )?;
    let failed = memory(&broken)
        .args(["init", "--socket"])
        .arg(&socket)
        .output()?;
    assert!(!failed.status.success(), "{failed:?}");
    let message = String::from_utf8_lossy(&failed.stderr);
    assert!(
        message.contains("build failed: first build failed"),
        "{message}"
    );
    assert!(message.contains("resolve base origin/gone"), "{message}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let page = status(&member)?["result"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if page.contains("first build failed") {
            assert!(page.contains("resolve base origin/gone"), "{page}");
            assert!(page.contains("No completed build yet."), "{page}");
            break;
        }
        ensure!(Instant::now() < deadline, "failure not reported: {page}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let unavailable = ask(json!({
        "version":1,"selection":{"workspace":"broken"},"method":"search",
        "arguments":{"query":"broken"}
    }))?;
    assert_eq!(unavailable["error"], "index_not_ready", "{unavailable}");
    execute(
        memory(&broken)
            .args(["unregister", "--delete-index", "--socket"])
            .arg(&socket),
    )?;

    let later = app.join("later");
    fs::create_dir_all(&later)?;
    fs::write(later.join("notes.md"), "laterrepositorymarker\n")?;
    git(&later, &["init", "-q", "-b", "main"])?;
    git(&later, &["add", "."])?;
    git(&later, &["commit", "-q", "-m", "Add later"])?;
    let updated = text(execute(
        memory(&app).args(["init", "--socket"]).arg(&socket),
    )?);
    assert!(updated.contains("Updated workspace app"), "{updated}");
    assert!(updated.contains("Added: later"), "{updated}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let response = ask(json!({
            "version":1,"selection":{"workspace":"app"},"method":"search",
            "arguments":{"query":"laterrepositorymarker"}
        }))?;
        if response["result"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("1  laterrepositorymarker"))
        {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "added member not indexed: {response}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    drop(server);
    let server = serve()?;
    let restarted = status(&app)?;
    assert!(
        restarted["result"]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Workspace app\n")),
        "{restarted}"
    );
    let state: Value = serde_json::from_slice(&fs::read(base.join("state/registrations.json"))?)?;
    assert_eq!(state["workspaces"][0]["root"], json!(app));

    // Hub discovery: a plain `init` under a register root is what makes the workspace
    // listable. The service UID may enumerate; another admitted reader may not.
    let list = || ask(json!({"version":1,"selection":{},"method":"workspace_list"}));
    let names = list()?["result"]["data"]["workspaces"].clone();
    assert_eq!(names, json!(["app", "lazy"]));
    // A private `--local` init inside the register root never reaches the registry.
    let isolated = projects.join("isolated");
    fs::create_dir_all(&isolated)?;
    fs::write(isolated.join("README.md"), "# Isolated\n")?;
    let private = text(execute(
        memory(&isolated)
            .args(["init", "--local", "--socket"])
            .arg(&socket),
    )?);
    assert!(private.contains("Workspace config:"), "{private}");
    assert!(!private.contains("Registered"), "{private}");
    assert_eq!(list()?["result"]["data"]["workspaces"], names);
    assert_eq!(
        status(&isolated)?["error"],
        "invalid_cwd",
        "a local workspace is not served"
    );
    let after: Value = serde_json::from_slice(&fs::read(base.join("state/registrations.json"))?)?;
    assert_eq!(after, state, "local init changed the registration store");

    let removed = text(execute(
        memory(&docs)
            .args(["unregister", "--delete-index", "--socket"])
            .arg(&socket),
    )?);
    assert!(removed.contains("Stopped serving"), "{removed}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.join(".agent-memory").exists() {
        ensure!(
            Instant::now() < deadline,
            "unregistered index was not deleted"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(status(&app)?["error"], "invalid_cwd");
    let missing = memory(&app)
        .args(["unregister", "--socket"])
        .arg(&socket)
        .output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no registered workspace"));

    let local = text(execute(
        memory(&base)
            .args(["init", "--embeddings", "off", "--socket"])
            .arg(&socket),
    )?);
    assert!(local.contains("Workspace config:"), "{local}");
    assert!(
        fs::read_to_string(base.join(".agent-memory/config.toml"))?.contains("embeddings = false")
    );
    drop(server);
    Ok(())
}

/// `search`, `show`, `trace` and `pack` run by a caller who cannot read `.agent-memory`
/// (another user's private index) go through the resident socket, with the caller's
/// options carried in the request and every page printed.
#[test]
fn read_commands_route_through_the_resident_when_the_index_is_private() -> Result<()> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    /// Restores the project's state directory so the temp dir can be removed.
    struct Unlock(std::path::PathBuf);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let project = base.join("project");
    fs::create_dir(&project)?;
    git(&project, &["init", "-q", "-b", "main"])?;
    let socket_dir = base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = base.join("service.toml");
    fs::write(
        &service,
        format!(
            "[service]\nsocket = {:?}\n",
            socket.to_str().unwrap_or_default()
        ),
    )?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&project)
            .arg("--service-config")
            .arg(&service);
        command
    };
    execute(memory().arg("init"))?;
    // The index is private: the caller cannot even look inside the state directory.
    let state = project.join(".agent-memory");
    let _unlock = Unlock(state.clone());
    fs::set_permissions(&state, fs::Permissions::from_mode(0o000))?;
    let direct = memory().args(["build", "--bm25"]).output()?;
    assert!(!direct.status.success());
    assert!(
        String::from_utf8_lossy(&direct.stderr).contains("private to another user"),
        "{direct:?}"
    );

    let listener = UnixListener::bind(&socket)?;
    let resident = std::thread::spawn(move || -> Result<Vec<Value>> {
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (stream, _) = listener.accept()?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            let request: Value = serde_json::from_str(&line)?;
            let (text, cursor) = match (request["method"].as_str(), request["cursor"].as_str()) {
                (Some("show"), None) => ("shown page one\n", Some("p2")),
                (Some("show"), Some(_)) => ("shown page two\n", None),
                (Some("pack"), _) => ("packed evidence\n", Some("c2")),
                // A pointer block split between two pages.
                (Some("search"), None) => (
                    "found evidence\nNearby lines: memory_show app@main:a.rs:1-3 full=true\n\nNext `memory_pack`\n\n",
                    Some("s2"),
                ),
                (Some("search"), Some(_)) => (
                    "- `query`: ` ledger proof `\n- `refs`: ` app@main:b.rs:4-9 `\n",
                    None,
                ),
                (Some(_), _) => ("traced path\n", None),
                _ => ("?", None),
            };
            seen.push(request);
            let mut stream = stream;
            writeln!(
                stream,
                "{}",
                json!({"version":1,"result":{"text":text,"cursor":cursor}})
            )?;
        }
        Ok(seen)
    });
    let run = |args: &[&str]| -> Result<String> {
        Ok(String::from_utf8(execute(memory().args(args))?.stdout)?)
    };
    assert_eq!(
        run(&[
            "search",
            "-k",
            "3",
            "ledger proof",
            "--facet",
            "notice body"
        ])?,
        "found evidence\n\
         Nearby lines: agent-memory show 'app@main:a.rs:1-3' --full\n\n\
         Next: agent-memory pack 'app@main:b.rs:4-9' --query 'ledger proof'\n"
    );
    assert_eq!(
        run(&["show", "--full", "app@main:a.rs:1-3"])?,
        "shown page one\nshown page two\n"
    );
    assert_eq!(
        run(&["trace", "--depth", "2", "app@main:a.rs:1-3"])?,
        "traced path\n"
    );
    let packed = run(&[
        "pack",
        "--query",
        "q",
        "--budget",
        "4096",
        "app@main:a.rs:1-3",
    ])?;
    assert_eq!(packed, "packed evidence\n\nNext cursor c2\n");
    let seen = resident
        .join()
        .map_err(|_| anyhow::anyhow!("fake resident panicked"))??;
    assert_eq!(seen[0]["method"], "search");
    assert_eq!(seen[0]["arguments"]["query"], "ledger proof");
    assert_eq!(seen[0]["arguments"]["k"], 3);
    assert_eq!(seen[0]["arguments"]["graph"], true);
    assert_eq!(seen[0]["arguments"]["facets"][0]["query"], "notice body");
    assert_eq!(seen[2]["arguments"]["reference"], "app@main:a.rs:1-3");
    assert_eq!(seen[2]["arguments"]["full"], true);
    assert_eq!(seen[4]["arguments"]["depth"], 2);
    assert_eq!(seen[1]["cursor"], "s2");
    assert_eq!(seen[3]["cursor"], "p2");
    assert_eq!(seen[5]["arguments"]["budget"], 4096);
    assert_eq!(
        seen[5]["selection"]["cwd"],
        project.to_str().unwrap_or_default()
    );
    Ok(())
}

/// Golden text of a plain CLI search: ranked refs with previews and a next step, ending in a
/// newline. Relations are absent without `--graph`, so the page names no commit hashes.
#[test]
fn search_text_matches_the_golden_page() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("ledger");
    fs::create_dir_all(root.join("docs"))?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("docs/ledger.md"),
        "# Ledger guide\n\nThe ledgerproof sentinel explains how a ledger entry is verified.\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        "/// Verifies a ledger entry against its ledgerproof.\npub fn verify_ledger(entry: u32) -> bool {\n    entry > 0\n}\n",
    )?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-q", "-m", "Add ledger fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let service = temp.path().join("service.toml");
    fs::write(&service, "")?;
    let memory = || {
        let mut command = memory_bin();
        command
            .current_dir(&root)
            .arg("--service-config")
            .arg(&service);
        command
    };
    execute(memory().arg("init"))?;
    execute(memory().args(["build", "--bm25"]))?;
    let page =
        String::from_utf8(execute(memory().args(["search", "--bm25", "ledgerproof"]))?.stdout)?;
    // Relations are opt-in on the plain page and follow the same ranked sources.
    let related = String::from_utf8(
        execute(memory().args(["search", "--bm25", "--graph", "ledgerproof"]))?.stdout,
    )?;
    let sources = page.split("Best matches only").next().unwrap_or_default();
    assert!(related.starts_with(sources), "{related}");
    assert!(related[sources.len()..].contains("Related\n"), "{related}");
    let golden = "\
1. [production] ledger@origin/main:src/lib.rs:1-1
   /// Verifies a ledger entry against its ledgerproof.
2. [doc] ledger@origin/main:docs/ledger.md:1-3
   The ledgerproof sentinel explains how a ledger entry is verified.
3. [production] ledger@origin/main:src/lib.rs:1-4
   /// Verifies a ledger entry against its ledgerproof.
   pub fn verify_ledger(entry: u32) -> bool {
Best matches only, not every occurrence; use rg for a complete list.
Next: agent-memory show 'ledger@origin/main:src/lib.rs:1-1' --query QUESTION
";
    assert_eq!(page, golden);
    Ok(())
}

/// A private resident with `fetch_seconds` fetches each remote-based member's base from a local
/// bare remote, refreshes its index when the base moves, reports per-repository results and
/// leaves checkouts and local branches alone. A member whose remote is unreachable shows an
/// error without breaking the others.
#[test]
fn resident_fetches_remote_bases_and_reports_them() -> Result<()> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, net::UnixStream},
        process::Child,
        time::{Duration, Instant},
    };

    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let rev = |path: &Path, name: &str| -> Result<String> {
        Ok(String::from_utf8(git(path, &["rev-parse", name])?.stdout)?
            .trim()
            .to_owned())
    };

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let projects = base.join("projects");
    let app = projects.join("app");
    let (remote, publisher) = (base.join("remote.git"), base.join("publisher"));
    let (platform, offline, local) = (app.join("platform"), app.join("offline"), app.join("local"));
    fs::create_dir_all(&app)?;
    fs::create_dir(&remote)?;
    git(&remote, &["init", "-q", "--bare", "-b", "main"])?;
    git(&base, &["clone", "-q", "remote.git", "publisher"])?;
    git(&publisher, &["checkout", "-q", "-B", "main"])?;
    fs::write(publisher.join("README.md"), "# Guide\nfirstremotetext\n")?;
    git(&publisher, &["add", "."])?;
    git(&publisher, &["commit", "-q", "-m", "First"])?;
    git(&publisher, &["push", "-q", "origin", "main"])?;
    let remote_path = remote.to_str().unwrap_or_default();
    git(&app, &["clone", "-q", remote_path, "platform"])?;
    for repo in [&offline, &local] {
        fs::create_dir_all(repo)?;
        fs::write(repo.join("README.md"), "# Other\nplainlocaltext\n")?;
        git(repo, &["init", "-q", "-b", "main"])?;
        git(repo, &["add", "."])?;
        git(repo, &["commit", "-q", "-m", "Add fixture"])?;
    }
    let missing = base.join("missing.git");
    git(
        &offline,
        &[
            "remote",
            "add",
            "origin",
            missing.to_str().unwrap_or_default(),
        ],
    )?;
    git(
        &offline,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    let head = rev(&platform, "HEAD")?;

    let socket_dir = base.join("socket");
    fs::create_dir(&socket_dir)?;
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    let socket = socket_dir.join("s");
    let service = base.join("service.toml");
    fs::write(
        &service,
        format!(
            "[service]\nregister_roots = [{:?}]\nstate_dir = {:?}\nbm25 = true\nrefresh_seconds = 3600\nfetch_seconds = 1\n",
            projects.to_str().unwrap_or_default(),
            base.join("state").to_str().unwrap_or_default()
        ),
    )?;
    let memory = || {
        let mut command = Command::new(BIN);
        command
            .current_dir(&base)
            .arg("--service-config")
            .arg(&service);
        command
    };
    let mut server = Process(memory().args(["serve", "--socket"]).arg(&socket).spawn()?);
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&socket).is_err() {
        ensure!(
            Instant::now() < deadline && server.0.try_wait()?.is_none(),
            "resident did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let ask = |request: Value| -> Result<String> {
        let mut stream = UnixStream::connect(&socket)?;
        writeln!(stream, "{request}")?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        let response: Value = serde_json::from_str(&line)?;
        Ok(response["result"]["text"]
            .as_str()
            .unwrap_or(&line)
            .to_owned())
    };
    let until = |what: &str, mut ready: Box<dyn FnMut() -> Result<Option<String>> + '_>| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(text) = ready()? {
                return Ok::<_, anyhow::Error>(text);
            }
            ensure!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    execute(
        memory()
            .current_dir(&app)
            .args(["init", "--socket"])
            .arg(&socket),
    )?;
    let status = until(
        "fetch results",
        Box::new(|| {
            let text = ask(json!({"version":1,"selection":{"cwd":&platform},"method":"status"}))?;
            Ok((text.contains("platform origin/main: unchanged")
                && text.contains("offline origin/main: failed")
                && text.contains("\"chunks\""))
            .then_some(text))
        }),
    )?;
    assert!(status.contains("Fetch every 1s"), "{status}");
    assert!(!status.contains("local origin"), "{status}");
    assert!(!status.contains("local HEAD"), "{status}");

    // Publish a commit; the next fetch moves origin/main and wakes an ordinary refresh,
    // although refresh_seconds is an hour.
    fs::write(publisher.join("README.md"), "# Guide\nfreshremotetext\n")?;
    git(&publisher, &["commit", "-q", "-a", "-m", "Second"])?;
    git(&publisher, &["push", "-q", "origin", "main"])?;
    let published = rev(&publisher, "HEAD")?;
    let found = until(
        "refresh after the fetch",
        Box::new(|| {
            let text = ask(json!({
                "version":1,"selection":{"cwd":&platform},"method":"search",
                "arguments":{"query":"freshremotetext"}
            }))?;
            Ok(text.contains("freshremotetext").then_some(text))
        }),
    )?;
    assert!(found.contains("platform@"), "{found}");
    assert_eq!(rev(&platform, "refs/remotes/origin/main")?, published);
    assert_eq!(rev(&platform, "HEAD")?, head);
    assert_eq!(rev(&platform, "main")?, head);
    assert!(
        fs::read_to_string(platform.join("README.md"))?.contains("firstremotetext"),
        "the working tree must not change"
    );
    let status = ask(json!({"version":1,"selection":{"cwd":&platform},"method":"status"}))?;
    assert!(
        status.contains("platform origin/main: updated")
            || status.contains("platform origin/main: unchanged"),
        "{status}"
    );
    assert!(status.contains("offline origin/main: failed"), "{status}");
    drop(server);
    Ok(())
}
