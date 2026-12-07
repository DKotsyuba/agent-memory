//! Local project memory CLI.

mod build;
mod config;
mod presentation;
mod registry;
mod resident;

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
    graph,
    redact::Redactor,
    reference::{FileRef, Labels, Lines},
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
    /// Follow typed graph paths from a source or report reference.
    Trace {
        /// File, line range, chunk, or report reference.
        reference: String,
        /// Maximum number of graph hops.
        #[arg(long,default_value_t=4,value_parser=clap::value_parser!(u32).range(1..=6))]
        depth: u32,
        /// Query to guide path selection.
        #[arg(long, default_value = "")]
        query: String,
    },
    /// Pack query-focused source windows across one or more refs.
    Pack {
        /// Source refs or a copied chain.
        #[arg(required=true,num_args=1..)]
        refs: Vec<String>,
        /// Query to rank evidence windows.
        #[arg(long)]
        query: String,
        /// Shared UTF-8 byte budget.
        #[arg(long,default_value_t=8192,value_parser=clap::value_parser!(u32).range(128..=65536))]
        budget: u32,
        /// Resume after the last printed window.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Report graph nodes, edges, roles, and unresolved observations.
    GraphStats,
    /// Import the prototype's archived Run reports once in this workspace.
    ImportPrototype {
        /// Existing prototype flat SQLite index, opened read-only.
        database: PathBuf,
    },
    /// Permanently remove an archived Run or Pool record.
    Forget {
        /// External Run ID or displayed Pool record ID.
        id: String,
        /// Interpret the ID as an Agent Pool ID.
        #[arg(long)]
        pool: bool,
    },
    /// Serve configured workspaces over the local Unix socket.
    Serve {
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Additional workspace roots to serve.
        #[arg(long)]
        workspace_root: Vec<PathBuf>,
        /// Seconds between source checks.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        refresh_seconds: Option<u64>,
    },
    /// Expose read tools over MCP stdio.
    Mcp {
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Queue a refresh in the resident service.
    Refresh {
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chains: Vec<graph::Chain>,
}

/// Dispatch the CLI and handle errors at the terminal boundary.
fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = if matches!(
        cli.command,
        Operation::Serve { .. } | Operation::Mcp { .. } | Operation::Refresh { .. }
    ) {
        resident::run(cli)
    } else {
        run(cli, &mut io::stdout().lock())
    };
    match result {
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
    if let Operation::Forget { id, pool } = &cli.command {
        let mut conn = store::writable(&workspace.db)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        archive::preserve_legacy(&tx)?;
        let source = if *pool {
            RecordSource::Pool
        } else {
            RecordSource::from_reference(id)
        };
        let removed = archive::forget(&tx, source, id)?;
        store::remove_meta(&tx, "refresh_stamp")?;
        tx.commit()?;
        writeln!(out, "Forgot {removed} archived records for {id}")?;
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
                false,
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
                out.write_all(presentation::search(&result, false)?.as_bytes())?;
            }
        }
        Operation::ImportPrototype { database } => {
            let count = registry::import_prototype(&workspace, &database, &redactor)?;
            writeln!(out, "Imported {count} prototype reports")?;
        }
        Operation::Trace {
            reference,
            depth,
            query,
        } => {
            let conn = store::readable(&workspace.db)?;
            render_trace(out, &workspace, &conn, &redactor, &reference, &query, depth)?;
        }
        Operation::Pack {
            refs,
            query,
            budget,
            cursor,
        } => {
            let refs = graph::pack_refs(&refs);
            ensure!(!refs.is_empty(), "no usable evidence references");
            let conn = store::readable(&workspace.db)?;
            let sources = evidence_sources(&workspace, &conn, &redactor, &refs)?;
            let page = graph::evidence_pack(
                &conn,
                &sources,
                &redactor.text(&query),
                budget as usize,
                cursor.as_deref(),
            )?;
            out.write_all(page.text.as_bytes())?;
            if let Some(next) = page.next {
                writeln!(out, "Next cursor {next}")?;
            }
        }
        Operation::Show {
            reference,
            query,
            full,
            range,
        } => {
            let range = range.as_deref().map(str::parse::<Lines>).transpose()?;
            let index = store::readable(&workspace.db).ok();
            render_show(
                out,
                &workspace,
                index.as_ref(),
                &redactor,
                &reference,
                query.as_deref(),
                full,
                range,
            )?;
        }
        Operation::Init
        | Operation::Status
        | Operation::GraphStats
        | Operation::Forget { .. }
        | Operation::Serve { .. }
        | Operation::Mcp { .. }
        | Operation::Refresh { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

/// Render one exact source or archive reference for both CLI and MCP.
#[allow(
    clippy::too_many_arguments,
    reason = "The CLI and MCP share this rendering boundary"
)]
fn render_show(
    out: &mut impl Write,
    workspace: &config::Workspace,
    index: Option<&rusqlite::Connection>,
    redactor: &Redactor,
    reference: &str,
    query: Option<&str>,
    full: bool,
    range: Option<Lines>,
) -> Result<()> {
    ensure!(reference.len() <= 8192, "reference exceeds size limit");
    let labels = index
        .map(Labels::from_snapshot)
        .transpose()?
        .unwrap_or_default();
    let reference = labels.pin(reference);
    let mut location = None;
    if !reference.contains(':') {
        let conn = index.context("index unavailable")?;
        let archived = archive::get(conn, RecordSource::from_reference(&reference), &reference)?;
        if let Some(record) =
            archived.filter(|_| full || !reference.contains('#') || query.is_some())
        {
            writeln!(out, "{}  [{}]", record.title, record.state.as_str())?;
            writeln!(out, "Digest {} ({})", record.digest, record.digest_kind)?;
            if let Some(completed) = record.completed_at {
                writeln!(out, "Completion Unix seconds {completed}")?;
            }
            write_source(out, &record.body, query, range, full)?;
        } else {
            let hit = store::by_ref(conn, &reference)?.context("reference is not indexed")?;
            writeln!(out, "{}", hit.title)?;
            write_source(out, &hit.body, query, range, false)?;
        }
    } else {
        let parsed = FileRef::parse(&reference)?;
        let body = registry::show(workspace, &reference, redactor)?;
        let bounds = if full { None } else { range.or(parsed.lines) };
        write_source(out, &body, query, bounds, full)?;
        if let Some(conn) = index {
            let rev: Option<String> = if parsed.rev == "origin/main" {
                conn.query_row("SELECT rev FROM nodes WHERE repo=? AND path=? AND kind='file' ORDER BY id LIMIT 1",
                            [parsed.repo,parsed.path],|row|row.get(0)).ok()
            } else {
                Some(parsed.rev.into())
            };
            location = rev.map(|rev| (parsed.repo, rev, parsed.path));
        }
    }
    if let Some(conn) = index {
        let mut links = graph::show_links(
            conn,
            &reference,
            location
                .as_ref()
                .map(|(repo, rev, path)| (*repo, rev.as_str(), *path)),
        )?;
        if let Some(parent) = links.parent {
            writeln!(out, "\nParent {}", labels.display(&parent))?;
        }
        for link in &mut links.links {
            display_link(&labels, link);
        }
        if !links.links.is_empty() {
            writeln!(out, "\nLinks")?;
            if query.is_some() {
                write_query_links(out, &links.links)?;
            } else {
                for link in &links.links {
                    write_link(out, link)?;
                }
            }
        }
        for (kind, target, reason) in links.unresolved {
            writeln!(out, "  unresolved {kind} {target} ({reason})")?;
        }
    }
    Ok(())
}

/// Render typed paths using the same displayed ref syntax as search.
fn render_trace(
    out: &mut impl Write,
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    reference: &str,
    query: &str,
    depth: u32,
) -> Result<()> {
    let labels = Labels::from_snapshot(conn)?;
    let pinned = labels.pin(reference);
    let paths = graph::trace(conn, &[&pinned], &redactor.text(query), depth as usize)?;
    if paths.is_empty() {
        let source = evidence_source(workspace, conn, redactor, reference)?;
        let result = graph::Chain {
            root: labels.display(&source.reference),
            hops: Vec::new(),
            unresolved: Some("no indexed graph evidence for this ref".into()),
        };
        writeln!(out, "{}", result.render("trace:"))?;
    }
    for mut path in paths {
        display_chain(&labels, &mut path);
        writeln!(out, "{}", path.render("trace:"))?;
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
    let mut hits = search.query(query, limit)?;
    let mut related = if expand {
        search.related(query, &hits, limit.min(10))?
    } else {
        Vec::new()
    };
    let mut chains = if expand {
        search.chains(query, &hits)?
    } else {
        Vec::new()
    };
    let labels = search.labels();
    for seed in &mut hits {
        seed.hit.reference = labels.display(&seed.hit.reference);
        seed.parent = seed
            .parent
            .as_deref()
            .map(|reference| labels.display(reference));
    }
    for link in &mut related {
        display_link(labels, link);
    }
    for chain in &mut chains {
        display_chain(labels, chain);
    }
    Ok(QueryResult {
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        hits,
        related,
        chains,
    })
}

/// Keep internal exact refs available during retrieval and compact only the rendered link.
fn display_link(labels: &Labels, link: &mut graph::Related) {
    link.from = labels.display(&link.from);
    link.reference = labels.display(&link.reference);
    link.evidence = labels.evidence(&link.evidence);
}

/// Expose machine-parseable short refs for each traversed hop.
fn display_chain(labels: &Labels, chain: &mut graph::Chain) {
    chain.root = labels.display(&chain.root);
    for hop in &mut chain.hops {
        hop.target = labels.display(&hop.target);
        hop.evidence = labels.evidence(&hop.evidence);
    }
    chain.unresolved = chain
        .unresolved
        .as_deref()
        .map(|reason| labels.evidence(reason));
}

/// Load committed or archived text for a pack ref without reading a worktree file.
fn evidence_sources(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    references: &[String],
) -> Result<Vec<graph::EvidenceSource>> {
    let labels = Labels::from_snapshot(conn)?;
    let mut blobs = std::collections::BTreeMap::new();
    references
        .iter()
        .map(|reference| {
            evidence_with_labels(workspace, conn, redactor, reference, &labels, &mut blobs)
        })
        .collect()
}

fn evidence_source(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    reference: &str,
) -> Result<graph::EvidenceSource> {
    let labels = Labels::from_snapshot(conn)?;
    evidence_with_labels(
        workspace,
        conn,
        redactor,
        reference,
        &labels,
        &mut std::collections::BTreeMap::new(),
    )
}

/// Read each immutable source blob once per pack even when several hops share a file.
fn evidence_with_labels(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    reference: &str,
    labels: &Labels,
    blobs: &mut std::collections::BTreeMap<String, String>,
) -> Result<graph::EvidenceSource> {
    let pinned = labels.pin(reference);
    let (body, range) = if let Ok(parsed) = FileRef::parse(&pinned) {
        let key = FileRef {
            lines: None,
            part: None,
            ..parsed
        }
        .to_string();
        let body = match blobs.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let body = registry::show(workspace, entry.key(), redactor)?;
                entry.insert(body).clone()
            }
        };
        (body, parsed.lines)
    } else if let Some(record) =
        archive::get(conn, RecordSource::from_reference(reference), reference)?
    {
        (record.body.to_string(), None)
    } else {
        (
            store::by_ref(conn, reference)?
                .context("evidence ref is not indexed")?
                .body,
            None,
        )
    };
    Ok(graph::EvidenceSource {
        reference: labels.display(reference),
        body,
        range,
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

/// Keep source-query links grouped by direction and type, with cross-repo links first.
fn write_query_links(out: &mut impl Write, links: &[graph::Related]) -> Result<()> {
    let mut groups = std::collections::BTreeMap::<(bool, &str), Vec<&graph::Related>>::new();
    for link in links {
        let local = match (FileRef::parse(&link.from), FileRef::parse(&link.reference)) {
            (Ok(a), Ok(b)) => a.repo == b.repo,
            _ => true,
        };
        groups.entry((local, &link.edge)).or_default().push(link);
    }
    for ((_, edge), items) in groups {
        writeln!(out, "  {edge}")?;
        for link in items {
            let proof = link
                .evidence
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            writeln!(
                out,
                "    {} [{:.2}] {}",
                link.reference,
                link.confidence,
                agent_memory_core::chunk::prefix(&proof, 120)
            )?;
        }
    }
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
