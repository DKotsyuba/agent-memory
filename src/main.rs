//! Local project memory CLI.

mod build;
mod config;
mod registry;

use std::{
    fs,
    io::{self, BufRead, Write},
    path::PathBuf,
    process::ExitCode,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;

use agent_memory_core::{
    archive::{self, RecordSource},
    chunk, graph,
    redact::Redactor,
    reference::{FileRef, Lines},
    search, store,
};

/// Command-line workspace selection and operation.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Start workspace discovery here, or initialize this exact root.
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    /// Use a separate data directory for config and SQLite while keeping the logical project root.
    #[arg(long, global = true, requires = "root")]
    index_dir: Option<PathBuf>,
    /// Require this workspace name, or assign it when initializing.
    #[arg(long, global = true)]
    workspace: Option<String>,
    /// Service-level TOML defaults. Overrides AGENT_MEMORY_CONFIG.
    #[arg(long, global = true)]
    service_config: Option<PathBuf>,
    #[command(subcommand)]
    command: Operation,
}

/// Local workspace actions.
#[derive(Subcommand)]
enum Operation {
    /// Create a private .agent-memory directory and default workspace config.
    Init,
    /// Rebuild the index from the configured sources.
    Build {
        /// Skip OpenAI requests and build a lexical-only index.
        #[arg(long)]
        bm25: bool,
    },
    /// Retrieve relevant indexed chunks.
    Search {
        /// A question or keywords. Quote a multiword query.
        #[arg(required_unless_present = "stdin")]
        query: Option<String>,
        /// Read one query per line and write timed JSON results, sharing one search session.
        #[arg(long, conflicts_with = "query")]
        stdin: bool,
        /// Number of results.
        #[arg(short = 'k', long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// Bypass the embedding service and use BM25.
        #[arg(long)]
        bm25: bool,
        /// Include related graph results (the default).
        #[arg(long, conflicts_with = "no_graph")]
        graph: bool,
        /// Return flat seeds without a related block.
        #[arg(long)]
        no_graph: bool,
    },
    /// Show full committed source or the indexed prose for a search reference.
    Show {
        /// Stable search reference or a committed file reference.
        reference: String,
        /// Select source evidence relevant to a question.
        #[arg(long, conflicts_with = "full")]
        query: Option<String>,
        /// Display the complete committed file.
        #[arg(long, conflicts_with = "range")]
        full: bool,
        /// Optional one-based FIRST-LAST line selection.
        range: Option<String>,
    },
    /// Report graph nodes, edges, roles, and unresolved observations.
    GraphStats,
    /// Import the prototype's archived Run reports once in this workspace.
    ImportPrototype {
        /// Existing prototype flat SQLite index, opened read-only.
        database: PathBuf,
    },
    /// Permanently remove an archived Run report and suppress future imports of it.
    Forget {
        /// External Run execution or logical agent ID.
        id: String,
    },
    /// Show workspace coverage, snapshot revisions and on-disk index size.
    Status,
}

/// Timed response for one input line, excluding stdout and session initialization.
#[derive(Serialize)]
struct QueryResult {
    elapsed_ms: f64,
    hits: Vec<search::RankedHit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    related: Vec<graph::Related>,
}

/// Dispatch the CLI and handle errors at the terminal boundary.
fn main() -> ExitCode {
    match run(Cli::parse(), &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Open only the selected workspace and write command output to the caller's stream.
fn run(cli: Cli, out: &mut impl Write) -> Result<()> {
    let root = cli.root.as_deref();
    let index = cli.index_dir.as_deref();
    let name = cli.workspace.as_deref();
    if matches!(cli.command, Operation::Init) {
        let config = config::init(root, index, name)?;
        writeln!(out, "Workspace config: {}", config.display())?;
        return Ok(());
    }
    let workspace = config::discover(root, index, name)?;
    if matches!(cli.command, Operation::Status) {
        let conn = store::readable(&workspace.db)?;
        let report = store::meta(&conn, "last_build")?.context("no completed build")?;
        write_report(
            out,
            serde_json::from_str(&report)?,
            fs::metadata(&workspace.db)?.len(),
        )?;
        return Ok(());
    }
    if matches!(cli.command, Operation::GraphStats) {
        let conn = store::readable(&workspace.db)?;
        serde_json::to_writer_pretty(&mut *out, &graph::stats(&conn)?)?;
        writeln!(out)?;
        return Ok(());
    }
    if let Operation::Forget { id } = &cli.command {
        let mut conn = store::writable(&workspace.db)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        archive::preserve_legacy(&tx)?;
        let removed = archive::forget(&tx, RecordSource::Report, id)?;
        tx.commit()?;
        writeln!(out, "Forgot {removed} archived reports for {id}")?;
        return Ok(());
    }
    let state_dir = workspace
        .db
        .parent()
        .context("missing workspace state directory")?
        .canonicalize()?;
    let embedding = config::EmbeddingConfig::resolve(&workspace, cli.service_config.as_deref())?;
    let key = match embedding.read_key(&state_dir) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("embedding credential unavailable: {error:#}");
            None
        }
    };
    let redactor = Redactor::with_key(key)?;
    ensure!(
        agent_memory_core::redact::safe_identifier(&redactor, &embedding.provider.base_url)
            && agent_memory_core::redact::safe_identifier(&redactor, &embedding.provider.model),
        "embedding provider URL and model must not contain credentials"
    );
    match cli.command {
        Operation::Build { bm25 } => {
            let client = registry::embedder(&embedding.provider, &redactor, bm25);
            let report = build::build(
                &workspace,
                &redactor,
                &embedding.provider,
                client.as_deref(),
                &registry::sources(&workspace)?,
            )?;
            write_report(
                out,
                serde_json::to_value(report)?,
                fs::metadata(&workspace.db)?.len(),
            )?;
        }
        Operation::Search {
            query,
            stdin,
            limit,
            bm25,
            graph: _,
            no_graph,
        } => {
            let client = registry::embedder(&embedding.provider, &redactor, bm25);
            let mut conn = store::readable(&workspace.db)?;
            let db_snapshot = conn.transaction()?;
            let mut search = search::Search::new(&db_snapshot, client.as_deref(), &redactor)?;
            if stdin {
                for line in io::stdin().lock().lines() {
                    let line = line?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    json_line(
                        out,
                        &run_query(&mut search, &line, limit as usize, !no_graph)?,
                    )?;
                    out.flush()?;
                }
            } else {
                let result = run_query(
                    &mut search,
                    query.as_deref().context("missing search query")?,
                    limit as usize,
                    !no_graph,
                )?;
                for ranked in result.hits {
                    let hit = ranked.hit;
                    let preview = chunk::prefix(hit.body.trim(), 420);
                    writeln!(
                        out,
                        "{} {} {:.4} {}\n{}\n{}",
                        hit.source, ranked.role, ranked.score, hit.reference, hit.title, preview
                    )?;
                    if let Some(parent) = ranked.parent {
                        writeln!(
                            out,
                            "  {} {parent}",
                            if ranked.kind.as_deref() == Some("source span") {
                                "part_of"
                            } else {
                                "documents"
                            }
                        )?;
                    }
                    writeln!(out)?;
                }
                if !result.related.is_empty() {
                    writeln!(out, "Related")?;
                    for link in &result.related {
                        write_link(out, link)?;
                    }
                }
            }
        }
        Operation::ImportPrototype { database } => {
            let count = registry::import_prototype(&workspace, &database, &redactor)?;
            writeln!(out, "Imported {count} prototype reports")?;
        }
        Operation::Show {
            reference,
            query,
            full,
            range,
        } => {
            ensure!(reference.len() <= 8192, "reference exceeds size limit");
            let range = range.as_deref().map(str::parse::<Lines>).transpose()?;
            let index = store::readable(&workspace.db).ok();
            let mut location = None;
            if !reference.contains(':') {
                let conn = index.as_ref().context("index unavailable")?;
                let archived = archive::get(conn, RecordSource::Report, &reference)?;
                if let Some(record) =
                    archived.filter(|_| full || !reference.contains('#') || query.is_some())
                {
                    writeln!(out, "{}  [{}]", record.title, record.state.as_str())?;
                    writeln!(out, "Digest {} ({})", record.digest, record.digest_kind)?;
                    if let Some(completed) = record.completed_at {
                        writeln!(out, "Completion Unix seconds {completed}")?;
                    }
                    write_source(out, &record.body, query.as_deref(), range, full)?;
                } else {
                    let hit =
                        store::by_ref(conn, &reference)?.context("reference is not indexed")?;
                    writeln!(out, "{}", hit.title)?;
                    write_source(out, &hit.body, query.as_deref(), range, false)?;
                }
            } else {
                let parsed = FileRef::parse(&reference)?;
                let body = registry::show(&workspace, &reference, &redactor)?;
                let bounds = if full { None } else { range.or(parsed.lines) };
                write_source(out, &body, query.as_deref(), bounds, full)?;
                if let Some(conn) = &index {
                    let rev: Option<String> = if parsed.rev == "origin/main" {
                        conn.query_row("SELECT rev FROM nodes WHERE repo=? AND path=? AND kind='file' ORDER BY id LIMIT 1",
                            [parsed.repo,parsed.path],|row|row.get(0)).ok()
                    } else {
                        Some(parsed.rev.into())
                    };
                    location = rev.map(|rev| (parsed.repo, rev, parsed.path));
                }
            }
            if let Some(conn) = &index {
                let links = graph::show_links(
                    conn,
                    &reference,
                    location
                        .as_ref()
                        .map(|(repo, rev, path)| (*repo, rev.as_str(), *path)),
                )?;
                if let Some(parent) = links.parent {
                    writeln!(out, "\nParent {parent}")?;
                }
                if !links.links.is_empty() {
                    writeln!(out, "\nLinks")?;
                    for link in &links.links {
                        write_link(out, link)?;
                    }
                }
                for (kind, target, reason) in links.unresolved {
                    writeln!(out, "  unresolved {kind} {target} ({reason})")?;
                }
            }
        }
        Operation::Init | Operation::Status | Operation::GraphStats | Operation::Forget { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

/// Time flat seeds and optional graph expansion as one operation.
fn run_query(
    search: &mut search::Search<'_>,
    query: &str,
    limit: usize,
    expand: bool,
) -> Result<QueryResult> {
    let started = Instant::now();
    let hits = search.query(query, limit)?;
    let related = if expand {
        search.related(query, &hits, limit.min(10))?
    } else {
        Vec::new()
    };
    Ok(QueryResult {
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        hits,
        related,
    })
}

/// Render provenance one edge at a time without requiring the graph database in callers.
fn write_link(out: &mut impl Write, link: &graph::Related) -> Result<()> {
    writeln!(
        out,
        "  {}  {}  {}  ({:.2})",
        link.from, link.edge, link.reference, link.confidence
    )?;
    writeln!(out, "    {}", link.evidence)?;
    Ok(())
}

/// Render full text or bounded one-based source evidence.
fn write_source(
    out: &mut impl Write,
    body: &str,
    query: Option<&str>,
    range: Option<Lines>,
    full: bool,
) -> Result<()> {
    if let Some(query) = query {
        for (line, text) in graph::evidence_windows(body, query, range) {
            writeln!(out, "{line:>5}  {text}")?;
        }
    } else if let Some(range) = range {
        for (i, line) in body
            .lines()
            .enumerate()
            .skip(range.first - 1)
            .take(range.last - range.first + 1)
        {
            writeln!(out, "{:>5}  {line}", i + 1)?;
        }
    } else if full || body.lines().count() <= 120 {
        out.write_all(body.as_bytes())?;
    } else {
        for (i, line) in body.lines().take(120).enumerate() {
            writeln!(out, "{:>5}  {line}", i + 1)?;
        }
        writeln!(out, "… use --full to show the rest")?;
    }
    Ok(())
}

/// Write one complete JSON value and terminate it with a newline.
fn json_line(out: &mut impl Write, payload: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, payload)?;
    writeln!(out)?;
    Ok(())
}

/// Print the committed build summary and actual database size.
fn write_report(out: &mut impl Write, mut report: serde_json::Value, size: u64) -> Result<()> {
    report["database_bytes"] = serde_json::Value::from(size);
    serde_json::to_writer_pretty(&mut *out, &report)?;
    writeln!(out)?;
    Ok(())
}
