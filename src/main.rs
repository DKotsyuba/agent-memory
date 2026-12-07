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

use agent_memory_core::{chunk, redact::Redactor, search, store};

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
    },
    /// Show full committed source or the indexed prose for a search reference.
    Show { reference: String },
    /// Show workspace coverage, snapshot revisions and on-disk index size.
    Status,
}

/// Timed response for one input line, excluding stdout and session initialization.
#[derive(Serialize)]
struct QueryResult {
    elapsed_ms: f64,
    hits: Vec<search::RankedHit>,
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
                    let started = Instant::now();
                    let hits = search.query(&line, limit as usize)?;
                    json_line(
                        out,
                        &QueryResult {
                            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                            hits,
                        },
                    )?;
                    out.flush()?;
                }
            } else {
                for ranked in search.query(
                    query.as_deref().context("missing search query")?,
                    limit as usize,
                )? {
                    let hit = ranked.hit;
                    let preview = hit.body.trim();
                    let preview = chunk::prefix(preview, 420);
                    writeln!(
                        out,
                        "{}  {:.4}  {}\n{}\n{}",
                        hit.source, ranked.score, hit.reference, hit.title, preview
                    )?;
                    writeln!(out)?;
                }
            }
        }
        Operation::Show { reference } => {
            ensure!(reference.len() <= 8192, "reference exceeds size limit");
            if !reference.contains(':') {
                let conn = store::readable(&workspace.db)?;
                let hit = store::by_ref(&conn, &reference)?.context("reference is not indexed")?;
                writeln!(out, "{}", hit.title)?;
                out.write_all(hit.body.as_bytes())?;
            } else {
                out.write_all(registry::show(&workspace, &reference, &redactor)?.as_bytes())?;
            }
        }
        Operation::Init | Operation::Status => unreachable!(),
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
