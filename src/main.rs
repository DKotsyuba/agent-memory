//! Local project memory CLI.

mod agents;
mod brief;
mod build;
mod checkpoint;
mod config;
mod consolidation;
mod dupes;
mod duplicates;
mod eval;
mod follow;
mod history_cache;
mod human;
mod legacy_coverage;
mod limit_settings;
mod limit_usage;
mod local_changes;
mod notes;
mod nudge;
mod outdated;
mod presentation;
mod progress;
mod reclaim;
mod registration;
mod registry;
mod reply;
mod resident;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use duplicates::Mode;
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
    /// Require this workspace name, or assign it when initializing. Read commands and note
    /// writes reach a workspace the resident serves by this name from any directory.
    #[arg(long, global = true)]
    workspace: Option<String>,
    /// Service-level TOML defaults. Overrides AGENT_MEMORY_CONFIG.
    #[arg(long, global = true)]
    service_config: Option<PathBuf>,
    /// Print machine-readable JSON instead of text, for `build`, `status`, `mode`, `graph-stats`
    /// and `eval`. The JSON is the stable interface for scripts and the text may change.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Operation,
}

/// Whether a workspace may send redacted text to the embedding provider.
#[derive(Clone, Copy, clap::ValueEnum)]
enum Embeddings {
    /// Opt in: send redacted text to the service's embedding provider (unless the service
    /// forces lexical builds).
    On,
    /// Keep the workspace lexical: BM25 and graph only, no provider requests. The default
    /// for a new workspace.
    Off,
}

/// Agent-notes maintenance on the local private store.
#[derive(Subcommand)]
pub(crate) enum NotesCommand {
    /// Add a note through the running resident, like `memory_note_add`.
    ///
    /// When the workspace has embeddings on, the redacted title and the first 1800 bytes of
    /// the note are sent to the configured embedding provider; `agent-memory status` shows
    /// `Embeddings off (lexical search only)` when nothing is sent.
    Add(Box<notes::write_cli::AddArgs>),
    /// Revise a note through the running resident, like `memory_note_update`.
    Update(Box<notes::write_cli::UpdateArgs>),
    /// Replace a note with a new one through the running resident, like
    /// `memory_note_supersede`.
    Supersede(Box<notes::write_cli::SupersedeArgs>),
    /// List notes, newest change first (tasks: by priority unless `--sort` says otherwise).
    List {
        /// One category (fact, decision, convention, gotcha, howto, todo, task).
        #[arg(long)]
        category: Option<String>,
        /// active (default), unverified, stale, needs_recheck, superseded, forgotten or all.
        #[arg(long)]
        state: Option<String>,
        /// Status field of decisions, todos and tasks (tasks: backlog, open, in_progress, blocked, done, cancelled).
        #[arg(long)]
        status: Option<String>,
        /// One label.
        #[arg(long)]
        label: Option<String>,
        /// Full-text query within notes.
        #[arg(long)]
        query: Option<String>,
        /// Order of the page: updated, created, stale or priority (p0 to p3, then unset). The
        /// default is updated, or priority for `--category task`.
        #[arg(long, value_parser = ["updated", "created", "stale", "priority"])]
        sort: Option<String>,
        /// Page size, 1 through 20.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=20))]
        limit: u32,
        /// Continue from the cursor printed by an earlier page.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Record typed research dependencies and review invalidated results in the local store.
    Dependencies {
        #[command(subcommand)]
        action: DependencyAction,
    },
    /// Show journal entries, newest first.
    Journal {
        /// Only this batch (b-…).
        #[arg(long)]
        batch: Option<String>,
        /// Only this note (note-N).
        #[arg(long)]
        note: Option<String>,
        /// Maximum entries.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Revert a batch (b-…) or one journal entry (j-N). The undo is itself undoable.
    Undo {
        /// Batch id or journal entry.
        target: String,
    },
    /// Vacuum batches for the launcher, through the resident: `plan` reports whether a
    /// vacuum is due, `apply` also opens the batch and returns the agent brief and MCP args,
    /// `close` ends a batch and binds its Run execution.
    Vacuum {
        #[command(subcommand)]
        action: VacuumAction,
        /// Override the configured socket path.
        #[arg(long, global = true)]
        socket: Option<PathBuf>,
    },
    /// The unverified review queue as the notice contract for Agent Run, through the
    /// resident. `notify` says whether a notice is due; `--ack DIGEST` records its delivery.
    ReviewDigest {
        /// Record that the notice for this digest was delivered.
        #[arg(long)]
        ack: Option<String>,
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

/// Owner-local research dependency operations.
#[derive(Subcommand)]
pub(crate) enum DependencyAction {
    /// Declare provenance on one note revision.
    Link {
        /// Dependent note-N@REVISION.
        note: agent_memory_core::notes::dependencies::NoteVersion,
        /// uses_version, based_on, corrects or replaces.
        kind: agent_memory_core::notes::dependencies::Kind,
        /// note-N@REVISION, code:REPO@SHA:PATH[:FIRST-LAST], or data:ID@VERSION[:FIRST-LAST].
        target: agent_memory_core::notes::dependencies::Target,
        /// Remove an erroneous link that does not appear in a warning trace.
        #[arg(long)]
        remove: bool,
    },
    /// Register a defect or correction to a specific result, code version or dataset version.
    Issue {
        /// Exact affected target in the same format as link.
        target: agent_memory_core::notes::dependencies::Target,
        /// Explanation displayed on every affected result.
        #[arg(long)]
        reason: String,
    },
    /// Recheck, exclude, or reopen one cause on one revision.
    Review {
        /// Affected note-N@REVISION.
        note: agent_memory_core::notes::dependencies::NoteVersion,
        /// Numeric issue ID printed in the warning.
        issue: i64,
        /// Evidence note-N@REVISION for a recheck.
        #[arg(long, required_unless_present_any = ["exclude", "reopen"], conflicts_with_all = ["exclude", "reopen"])]
        evidence: Option<agent_memory_core::notes::dependencies::NoteVersion>,
        /// Record an evidence-backed exclusion in the reason.
        #[arg(long, conflicts_with = "reopen")]
        exclude: bool,
        /// Undo a prior clearance of this cause.
        #[arg(long)]
        reopen: bool,
        /// Describe the recheck, exclusion, or reason for reopening the warning.
        #[arg(long)]
        reason: String,
    },
    /// Withdraw a mistaken issue from all affected notes, or restore it.
    IssueStatus {
        /// Numeric issue ID printed in the warning.
        issue: i64,
        /// Restore a withdrawn issue.
        #[arg(long)]
        restore: bool,
        /// Explain the change.
        #[arg(long)]
        reason: String,
    },
    /// Rebuild the warning projection from stored links and issue registrations.
    Reconcile,
}

/// `notes vacuum` actions.
#[derive(Subcommand, Clone)]
pub(crate) enum VacuumAction {
    /// Report whether a vacuum is due and the work list, without opening a batch.
    Plan {
        /// Ignore `enabled` and `min_work`.
        #[arg(long)]
        force: bool,
    },
    /// Open a batch when due; prints the brief, model, budget and `mcp_args`.
    Apply {
        /// Ignore `enabled` and `min_work`.
        #[arg(long)]
        force: bool,
    },
    /// Close a batch and write its summary.
    Close {
        /// The batch (b-…).
        batch: String,
        /// The Run execution that ran it; its report is excluded from the Run source.
        #[arg(long)]
        execution: Option<String>,
        /// Why it closed (default `finished`).
        #[arg(long)]
        reason: Option<String>,
    },
}

/// Note tools offered by `agent-memory mcp`.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum NotesProfile {
    /// Read tools, note writes, review and undo.
    Default,
    /// A vacuum agent: read tools plus update, supersede, merge and triage in one batch.
    Vacuum,
}

/// Local workspace actions.
#[derive(Subcommand)]
enum Operation {
    /// Run a scoped conversation archive, hook or read-only client.
    Conversations {
        #[command(subcommand)]
        action: consolidation::service::Action,
    },
    /// Replay a bounded synthetic conversation fixture from stdin without accessing live stores.
    ConsolidationReplay {
        /// Offer read-only MCP tools on a single synthetic fixture instead of reading stdin.
        #[arg(long)]
        mcp_fixture: Option<PathBuf>,
        /// Include machine-readable pagination alongside compact text.
        #[arg(long, requires = "mcp_fixture")]
        structured: bool,
    },
    /// Detect member repositories and their bases, then register the project with the
    /// resident service when it lies under a configured register root; otherwise create a
    /// private local .agent-memory directory and config. Running it again adds new members.
    ///
    /// A new workspace is lexical (BM25 and graph, no external embedding requests) unless
    /// `--embeddings on` opts in. Running init again keeps the recorded choice unless
    /// `--embeddings` is given.
    Init {
        /// `on` opts in to embeddings (redacted text goes to the configured provider);
        /// `off` records a lexical-only workspace. Omit to keep an existing workspace's choice;
        /// a new workspace then starts `off`.
        #[arg(long, value_enum)]
        embeddings: Option<Embeddings>,
        /// Create local state owned by the caller even under a register root.
        #[arg(long)]
        local: bool,
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Return as soon as the project is registered instead of following the first build
        /// (a progress bar on a terminal, plain lines otherwise) until it finishes.
        #[arg(long)]
        no_follow: bool,
    },
    /// Stop the resident service from serving a registered project.
    Unregister {
        /// Also delete the project's .agent-memory index once its workers stop. Agent notes
        /// and task checkpoints are kept unless --include-notes is given.
        #[arg(long)]
        delete_index: bool,
        /// With --delete-index, delete the agent notes and task checkpoints too.
        #[arg(long, requires = "delete_index")]
        include_notes: bool,
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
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
        /// Add relation chains and related refs after the sources. The evidence page (the
        /// resident and `--evidence`) adds its short navigation without this flag.
        #[arg(long, conflicts_with = "no_graph")]
        graph: bool,
        /// Return flat seeds without a related block.
        #[arg(long)]
        no_graph: bool,
        /// Distinct subquery retrieved in the same call and reserved one seed (up to 3).
        #[arg(long = "facet", conflicts_with = "stdin")]
        facets: Vec<String>,
        /// Print the answer-ready evidence page that MCP search returns.
        #[arg(long, conflicts_with = "stdin")]
        evidence: bool,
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
    /// List agent notes, read their journal, or undo a journal batch or entry.
    Notes {
        #[command(subcommand)]
        command: NotesCommand,
    },
    /// Print the project memory brief for a session: conventions, top gotchas, tasks in
    /// progress, recent decisions and confirmed facts, within a byte budget. Prints nothing
    /// and exits 0 when there is no workspace or no notes. Reads the notes store only (no
    /// embedding calls), through the resident when the index is private. `--json` adds the
    /// digest and the included notes per section.
    Brief {
        /// A phrase naming the task: print the few relevant notes with their text.
        #[arg(conflicts_with = "counts")]
        query: Option<String>,
        /// A file of the task (repeatable): relative, `repo:path` or absolute.
        #[arg(long = "file", value_name = "PATH", conflicts_with = "counts")]
        files: Vec<String>,
        /// Task or experiment to brief: note-N or its external_id.
        #[arg(long, conflicts_with = "counts")]
        task: Option<String>,
        /// Member repository to focus.
        #[arg(long, conflicts_with = "counts")]
        repo: Option<String>,
        /// Repository-relative file or directory prefix to focus.
        #[arg(long, conflicts_with = "counts")]
        path: Option<String>,
        /// Directory whose repository scopes gotchas and facts (default: the working
        /// directory, or `--root`).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Maximum text size in bytes (default 1800, or 4000 with a phrase or files).
        #[arg(long, value_parser = clap::value_parser!(u32).range(256..=16384))]
        budget: Option<u32>,
        /// Print only the one-line task counts. Its digest names the workspace, so a hook
        /// that skips a digest it already showed prints the line once per session context.
        #[arg(long)]
        counts: bool,
    },
    /// Report duplicate code blocks across the files and repositories of the workspace:
    /// identical once comments and whitespace are removed, ranked by duplicated lines, with
    /// refs and a one-line hint. Changes nothing. Through the resident when the index is
    /// private. `--json` prints every group with all of its refs.
    Duplicates {
        /// Minimum lines of one duplicated block (default 6), or of one compared function
        /// in near mode (default 8).
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..=200))]
        min_lines: Option<u32>,
        /// Only blocks that appear in two or more repositories.
        #[arg(long)]
        cross_repo: bool,
        /// exact: lines equal once comments and whitespace are removed. renamed: also
        /// identifiers and literals (names read as placeholders). near: whole functions of
        /// code files that differ in a few lines (at least `--similarity` alike), without
        /// the pairs the exact and renamed groups already cover.
        #[arg(long, value_enum, default_value_t = Mode::Exact)]
        mode: Mode,
        /// Near mode only: likeness of two functions in percent, 50 through 100 (default 85).
        #[arg(long, value_parser = clap::value_parser!(u32).range(50..=100))]
        similarity: Option<u32>,
        /// Continue from the cursor printed by an earlier page.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Host hook entry points for Claude Code and Codex. They never fail the hook.
    Hook {
        #[command(subcommand)]
        command: brief::HookCommand,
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
        /// Explicitly bind conversation reads to a private archive client.
        #[arg(long)]
        conversations_config: Option<PathBuf>,
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Note tools to offer; `vacuum` needs `--batch` from `notes vacuum apply`.
        #[arg(long, value_enum, default_value_t = NotesProfile::Default)]
        notes_profile: NotesProfile,
        /// The open vacuum batch the vacuum profile joins.
        #[arg(long, required_if_eq("notes_profile", "vacuum"))]
        batch: Option<String>,
        /// Also send structured JSON results as MCP `structuredContent`. Off by default:
        /// Claude Code shows it to the model instead of the text.
        #[arg(long)]
        structured: bool,
        /// Offer only the structured v1 integration tools.
        #[arg(long, requires = "structured", conflicts_with_all = ["notes_profile", "batch"])]
        api_v1: bool,
    },
    /// Queue a refresh in the resident service.
    Refresh {
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Switch the note write mode of one workspace before and after a bulk write, or show it.
    ///
    /// `migration` suspends the hourly add, hourly change and daily add quotas for ordinary
    /// note writes, including MCP writes and batches, until `default` restores them. Writes
    /// made meanwhile are never charged to those quotas. Storage, size and validation limits,
    /// attribution and permissions stay unchanged. The mode persists across restarts and has
    /// no timeout. Uses the workspace containing the working directory unless `--workspace`
    /// names one. Requires the service owner or its Hub delegate. Starts no import.
    /// `--json` prints the settings page.
    Mode {
        /// migration, default or status.
        #[arg(value_enum)]
        action: resident::mode::Action,
        /// Override the configured socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Evaluate search and evidence quality on verified gold references.
    Eval {
        /// JSON development dataset.
        dataset: PathBuf,
        /// Run lexical-only evaluation.
        #[arg(long)]
        bm25: bool,
    },
    /// Show workspace coverage, snapshot revisions and on-disk index size. A workspace whose
    /// state only the resident service can read reports through the resident, including the
    /// progress of a running build. With `--follow`, a running build is followed until it
    /// finishes: one redrawn progress bar on a terminal, plain lines otherwise. Ctrl-C stops
    /// following only; the build continues in the resident.
    Status {
        /// Follow the running build to completion. Exits 1 when the build fails.
        #[arg(short = 'f', long)]
        follow: bool,
        /// Override the configured socket path when asking the resident.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

/// Timed response for one input line, excluding stdout and session initialization.
#[derive(Serialize)]
struct QueryResult {
    elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding_ms: Option<f64>,
    hits: Vec<search::RankedHit>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    dependency_warnings: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    related: Vec<graph::Related>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chains: Vec<graph::Chain>,
    /// Index into `hits` of each requested facet's reserved seed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    facets: Vec<Option<usize>>,
    /// Matches asked for; a result this long may have left others out.
    #[serde(skip)]
    limit: usize,
}

impl QueryResult {
    /// The refs of the shown hits.
    fn references(&self) -> impl Iterator<Item = &str> {
        self.hits.iter().map(|hit| hit.hit.reference.as_str())
    }

    /// Omit inactive recommendations before attaching live dependency warnings.
    fn annotate_dependencies(&mut self, notes: Option<&rusqlite::Connection>) -> Result<()> {
        agent_memory_core::search::retain_live_notes(
            notes,
            &mut self.hits,
            &mut self.facets,
            &mut self.related,
            &mut self.chains,
        )?;
        let Some(notes) = notes else {
            return Ok(());
        };
        use agent_memory_core::notes::{dependencies, document, parse_ref};
        for reference in self
            .hits
            .iter()
            .map(|seed| &seed.hit.reference)
            .chain(self.related.iter().map(|related| &related.reference))
        {
            if !reference.starts_with("note-") || self.dependency_warnings.contains_key(reference) {
                continue;
            }
            if let Some(id) = parse_ref(reference)
                .or_else(|| document::parse_section_ref(reference).map(|(id, _)| id))
            {
                let warnings = dependencies::warning_lines(notes, id)?;
                if !warnings.is_empty() {
                    self.dependency_warnings.insert(reference.clone(), warnings);
                }
            }
        }
        Ok(())
    }
}

/// Dispatch the CLI and handle errors at the terminal boundary.
fn main() -> ExitCode {
    let cli = Cli::parse();
    // Hooks run blindly: every outcome exits successfully.
    match &cli.command {
        Operation::Hook {
            command:
                brief::HookCommand::Context {
                    host,
                    task,
                    repo,
                    path,
                },
        } => {
            brief::hook(
                &cli,
                *host,
                agent_memory_mcp::BriefArgs {
                    task: task.clone(),
                    repo: repo.clone(),
                    path: path.clone(),
                    ..Default::default()
                },
            );
            return ExitCode::SUCCESS;
        }
        Operation::Hook {
            command: brief::HookCommand::Lifecycle { host },
        } => {
            consolidation::hook_dispatch::lifecycle(*host, brief::Select::of(&cli));
            return ExitCode::SUCCESS;
        }
        Operation::Hook {
            command: brief::HookCommand::Search { host },
        } => {
            nudge::hook(&cli, *host);
            return ExitCode::SUCCESS;
        }
        // A Bridge producer: its exit status tells Bridge whether a reply was written.
        Operation::Hook {
            command:
                brief::HookCommand::BridgePull {
                    host,
                    task,
                    repo,
                    path,
                    archive_restore_read,
                },
        } => {
            return brief::pull::serve(
                brief::Select::of(&cli),
                *host,
                agent_memory_mcp::BriefArgs {
                    task: task.clone(),
                    repo: repo.clone(),
                    path: path.clone(),
                    ..Default::default()
                },
                *archive_restore_read,
            );
        }
        _ => {}
    }
    // The async MCP writer must acquire stdout on its own thread.
    let result = match &cli.command {
        Operation::Conversations { action } => consolidation::service::run(action),
        Operation::ConsolidationReplay {
            mcp_fixture: Some(path),
            structured,
        } => consolidation::serve(path, *structured),
        Operation::Serve { .. }
        | Operation::Mcp { .. }
        | Operation::Refresh { .. }
        | Operation::Mode { .. }
        | Operation::Init { .. }
        | Operation::Unregister { .. }
        | Operation::Status { follow: true, .. }
        | Operation::Notes {
            command:
                NotesCommand::Vacuum { .. }
                | NotesCommand::ReviewDigest { .. }
                | NotesCommand::Add(_)
                | NotesCommand::Update(_)
                | NotesCommand::Supersede(_),
        } => resident::run(cli),
        _ => run(cli, &mut io::stdout().lock()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .map(io::Error::kind)
                .or_else(|| {
                    error
                        .downcast_ref::<serde_json::Error>()
                        .and_then(serde_json::Error::io_error_kind)
                })
                == Some(io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        // Following was stopped with Ctrl-C; the resume hint is already printed.
        Err(error) if error.downcast_ref::<follow::Interrupted>().is_some() => ExitCode::from(130),
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Open only the selected workspace and write command output to the caller's stream.
fn run(cli: Cli, out: &mut impl Write) -> Result<()> {
    if matches!(cli.command, Operation::ConsolidationReplay { .. }) {
        return consolidation::replay(io::stdin().lock(), out);
    }
    let root = cli.root.as_deref();
    let index = cli.index_dir.as_deref();
    let name = cli.workspace.as_deref();
    if let Operation::Brief {
        query,
        files,
        task,
        repo,
        path,
        cwd,
        budget,
        counts,
    } = &cli.command
    {
        let args = agent_memory_mcp::BriefArgs {
            budget: budget.map(u64::from),
            counts: Some(*counts),
            task: task.clone(),
            repo: repo.clone(),
            path: path.clone(),
            query: query.clone(),
            files: files.clone(),
            task_page: false,
        };
        return brief::cli(&cli, out, cwd.as_deref(), args);
    }
    if matches!(cli.command, Operation::Status { .. }) {
        let local = (|| -> Result<_> {
            let workspace = config::discover(root, index, name)?;
            let conn = store::readable(&workspace.db)?;
            let report = store::meta(&conn, "last_build")?.context("no completed build")?;
            Ok((report, fs::metadata(&workspace.db)?.len()))
        })();
        match local {
            Ok((report, size)) if cli.json => {
                write_report(out, serde_json::from_str(&report)?, size)?
            }
            Ok((report, size)) => {
                let report: serde_json::Value = serde_json::from_str(&report)?;
                let name = report["workspace"]
                    .as_str()
                    .unwrap_or("workspace")
                    .to_owned();
                out.write_all(
                    human::status(
                        &name,
                        Some((&report, size)),
                        &human::Service {
                            line: None,
                            progress: None,
                            notes: None,
                        },
                        now_unix(),
                        &chrono::Local,
                    )
                    .as_bytes(),
                )?;
            }
            Err(error) if index.is_none() => match resident::status(&cli)
                .with_context(|| format!("{error:#}; resident status failed"))?
            {
                Some(page) if cli.json => out.write_all(progress::strip(&page).as_bytes())?,
                Some(page) => {
                    out.write_all(human::status_page(&page, now_unix(), &chrono::Local).as_bytes())?
                }
                None if config::elsewhere(&error) => return Err(resident::unserved(&cli)),
                None => return Err(error),
            },
            Err(error) => return Err(error),
        }
        return Ok(());
    }
    let workspace = match config::discover(root, index, name) {
        Ok(workspace) => workspace,
        // The resident serves a private workspace, and a named one from any directory.
        Err(error)
            if index.is_none()
                && resident_read(&cli.command)
                && (error.downcast_ref::<config::PrivateState>().is_some()
                    || (name.is_some() && config::elsewhere(&error))) =>
        {
            return resident::read(&cli, out);
        }
        Err(error) if resident_read(&cli.command) && error.is::<config::NoWorkspace>() => {
            return Err(resident::unserved(&cli));
        }
        Err(error) => return Err(error),
    };
    // A readable config over an index only the service can read is served by the resident.
    if index.is_none()
        && resident_read(&cli.command)
        && (denied(&workspace.db)
            || (matches!(cli.command, Operation::Notes { .. })
                && denied(&agent_memory_core::notes::path_for(&workspace.db))))
    {
        return resident::read(&cli, out);
    }
    if matches!(
        cli.command,
        Operation::Notes { .. }
            | Operation::Search { .. }
            | Operation::Show { .. }
            | Operation::Trace { .. }
            | Operation::Pack { .. }
    ) {
        resident::verify_notes_workspace(&workspace)?;
    }
    if matches!(cli.command, Operation::GraphStats) {
        let conn = store::readable(&workspace.db)?;
        let stats = graph::stats(&conn)?;
        if cli.json {
            serde_json::to_writer_pretty(&mut *out, &stats)?;
            writeln!(out)?;
        } else {
            out.write_all(human::graph_stats(&stats).as_bytes())?;
        }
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
        store::mark_generation(&tx)?;
        tx.commit()?;
        writeln!(out, "Forgot {removed} archived records for {id}")?;
        return Ok(());
    }
    if let Operation::Notes { command } = &cli.command {
        return notes::cli(
            out,
            &workspace,
            command,
            cli.json,
            cli.service_config.as_deref(),
        );
    }
    if let Operation::Duplicates {
        min_lines,
        cross_repo,
        mode,
        similarity,
        cursor,
    } = &cli.command
    {
        return duplicates::cli(
            &cli,
            out,
            &workspace,
            &duplicates::args(*min_lines, *cross_repo, *mode, *similarity),
            cursor.as_deref(),
        );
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
            let client = registry::embedder(
                &embedding.provider,
                &redactor,
                bm25 || !workspace.embeddings,
            );
            let report = build::build(
                &workspace,
                &redactor,
                &embedding.provider,
                client.as_deref(),
                &registry::sources(&workspace)?,
                build::Options {
                    preserve_vectors: false,
                    progress: None,
                    notes: &config::notes_limits(&workspace, cli.service_config.as_deref())?,
                },
            )?;
            let size = fs::metadata(&workspace.db)?.len();
            if cli.json {
                write_report(out, serde_json::to_value(report)?, size)?;
            } else {
                out.write_all(
                    human::build(&serde_json::to_value(report)?, size, &chrono::Local).as_bytes(),
                )?;
            }
        }
        Operation::Search {
            query,
            stdin,
            limit,
            bm25,
            graph,
            no_graph,
            facets,
            evidence,
        } => {
            ensure!(
                facets.len() <= agent_memory_mcp::MAX_FACETS,
                "use at most {} facets",
                agent_memory_mcp::MAX_FACETS
            );
            let client = registry::embedder(
                &embedding.provider,
                &redactor,
                bm25 || !workspace.embeddings,
            );
            let mut conn = store::readable(&workspace.db)?;
            let db_snapshot = conn.transaction()?;
            let mut search = search::Search::new(&db_snapshot, client.as_deref(), &redactor)?;
            let own = std::env::current_dir()
                .ok()
                .and_then(|cwd| workspace.linked_branch(&cwd));
            search.prefer_branch(own.as_ref().map(|(repo, names)| (*repo, names.as_slice())));
            let note_store = agent_memory_core::notes::open_readable(
                &agent_memory_core::notes::path_for(&workspace.db),
            )?;
            let allow_note = |reference: &str| {
                agent_memory_core::notes::read::recommendable(note_store.as_ref(), reference, true)
            };
            if stdin {
                for line in io::stdin().lock().lines() {
                    let line = line?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let mut result = run_faceted_query(
                        &mut search,
                        &line,
                        &[],
                        limit as usize,
                        !no_graph,
                        None,
                        &allow_note,
                    )?;
                    result.annotate_dependencies(note_store.as_ref())?;
                    json_line(out, &result)?;
                    out.flush()?;
                }
            } else {
                let query = query.as_deref().context("missing search query")?;
                let facets: Vec<_> = facets
                    .into_iter()
                    .map(|query| search::Facet {
                        query,
                        ..search::Facet::default()
                    })
                    .collect();
                // The plain page lists sources only; relations are computed when asked for.
                let mut result = run_faceted_query(
                    &mut search,
                    query,
                    &facets,
                    limit as usize,
                    !no_graph && (graph || evidence),
                    None,
                    &allow_note,
                )?;
                result.annotate_dependencies(note_store.as_ref())?;
                if evidence {
                    let redacted: Vec<_> = facets
                        .iter()
                        .map(|facet| redactor.text(&facet.query))
                        .collect();
                    let views: Vec<_> = redacted
                        .iter()
                        .map(|query| presentation::FacetView {
                            query,
                            repo: None,
                            symbol: None,
                        })
                        .collect();
                    let mut blobs = SourceCache::default();
                    let mut page = presentation::evidence_search(
                        &db_snapshot,
                        &result,
                        &views,
                        &redactor.text(query),
                        search.labels(),
                        &mut |refs| {
                            load_sources(&workspace, &db_snapshot, &redactor, refs, &mut blobs)
                        },
                    )?;
                    outdated::Warnings::find(
                        note_store.as_ref(),
                        Some(&db_snapshot),
                        result.references(),
                    )
                    .insert(&mut page);
                    let page = presentation::cli_pointers(&page);
                    write_marked(out, &workspace, &db_snapshot, &page, &[])?;
                } else {
                    let mut page = presentation::search(&db_snapshot, &result, query, false)?;
                    outdated::Warnings::find(
                        note_store.as_ref(),
                        Some(&db_snapshot),
                        result.references(),
                    )
                    .insert(&mut page);
                    write_marked(out, &workspace, &db_snapshot, &page, &[])?;
                    if !page.is_empty() && !page.ends_with('\n') {
                        writeln!(out)?;
                    }
                }
            }
        }
        Operation::Eval { dataset, bm25 } => {
            let client = registry::embedder(
                &embedding.provider,
                &redactor,
                bm25 || !workspace.embeddings,
            );
            eval::run(
                out,
                &workspace,
                &redactor,
                client.as_deref(),
                &dataset,
                cli.json,
            )?;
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
            let hint = workspace.unknown_ref_repo(
                pack_reference_order(std::slice::from_ref(&reference))
                    .iter()
                    .map(String::as_str),
            );
            hinted(
                hint,
                render_trace(
                    out,
                    &workspace,
                    &conn,
                    &redactor,
                    &reference,
                    TraceOptions {
                        query: &query,
                        depth,
                        scope: None,
                    },
                ),
            )?;
        }
        Operation::Pack {
            refs,
            query,
            budget,
            cursor,
        } => {
            let refs = pack_reference_order(&refs);
            ensure!(!refs.is_empty(), "no usable evidence references");
            let conn = store::readable(&workspace.db)?;
            let refs = pack_sources(&conn, refs, &redactor.text(&query), false)?;
            let hint = workspace.unknown_ref_repo(refs.iter().map(String::as_str));
            let sources = hinted(hint, evidence_sources(&workspace, &conn, &redactor, &refs))?;
            let page = graph::evidence_pack(
                &conn,
                &sources,
                &redactor.text(&query),
                budget as usize,
                cursor.as_deref(),
            )?;
            let requested: Vec<&str> = refs.iter().map(String::as_str).collect();
            write_marked(out, &workspace, &conn, &page.text, &requested)?;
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
            let hint = workspace.unknown_ref_repo([reference.as_str()]);
            let mut shown = Vec::new();
            let copied = agent_memory_core::reference::normalize_copy(&reference);
            if index.is_none() && is_note_ref(&copied) {
                // Notes can be written before the first index build.
                let notes = agent_memory_core::notes::open_readable(
                    &agent_memory_core::notes::path_for(&workspace.db),
                )?;
                let mut page = Vec::new();
                render_note(&mut page, notes, &copied, &Labels::default())?;
                let page = String::from_utf8(page)?;
                out.write_all(presentation::cli_note_pointers(&page).as_bytes())?;
                return Ok(());
            }
            hinted(
                hint,
                render_show(
                    &mut shown,
                    index.as_ref(),
                    |r| SourceCache::default().load(&workspace, index.as_ref(), &redactor, r),
                    &reference,
                    ShowOptions {
                        query: query.as_deref(),
                        full,
                        range,
                        compact: false,
                        links: LinkMode::Verbose,
                    },
                ),
            )?;
            let mut shown = String::from_utf8(shown)?;
            // A note page points at its sections; file text is printed exactly.
            if is_note_ref(&copied) {
                shown = presentation::cli_note_pointers(&shown).into_owned();
            }
            match index.as_ref() {
                Some(conn) => write_marked(out, &workspace, conn, &shown, &[&reference])?,
                None => out.write_all(shown.as_bytes())?,
            }
        }
        Operation::Conversations { .. }
        | Operation::ConsolidationReplay { .. }
        | Operation::Init { .. }
        | Operation::Unregister { .. }
        | Operation::Status { .. }
        | Operation::GraphStats
        | Operation::Forget { .. }
        | Operation::Notes { .. }
        | Operation::Brief { .. }
        | Operation::Duplicates { .. }
        | Operation::Hook { .. }
        | Operation::Serve { .. }
        | Operation::Mcp { .. }
        | Operation::Refresh { .. }
        | Operation::Mode { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

/// Write an in-process read and report on stderr what the caller's checkout no longer
/// matches, so that stdout stays exactly the indexed evidence.
fn write_marked(
    out: &mut impl Write,
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    page: &str,
    requested: &[&str],
) -> Result<()> {
    if let Ok(cwd) = std::env::current_dir()
        && let Some(scan) = local_changes::Scan::new(page, requested, &cwd)
    {
        let facts = store::meta(conn, "last_build")?
            .and_then(|report| serde_json::from_str::<serde_json::Value>(&report).ok())
            .map(|mut report| {
                if let Some(repo) = workspace.repo_of(&cwd) {
                    report["repo"] = repo.into();
                }
                report
            });
        eprint!("{}", scan.finish(facts.as_ref()).lines(usize::MAX));
    }
    out.write_all(page.as_bytes())?;
    Ok(())
}

/// Render one exact source or archive reference for both CLI and MCP.
#[derive(Clone, Copy)]
struct ShowOptions<'a> {
    query: Option<&'a str>,
    full: bool,
    range: Option<Lines>,
    compact: bool,
    links: LinkMode,
}

/// Graph navigation printed after shown source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkMode {
    /// Every link with its proof, the CLI default.
    Verbose,
    /// At most three navigable links, the MCP default in every mode.
    Compact,
    /// One line per link grouped by edge, requested with MCP `links`.
    Listed,
}

/// The private store belongs to the same workspace as this index, even
/// when a copied reference came from another workspace.
fn index_notes(index: &rusqlite::Connection) -> Result<Option<rusqlite::Connection>> {
    let path = index
        .path()
        .filter(|path| !path.is_empty())
        .context("index path unknown")?;
    agent_memory_core::notes::open_readable(&agent_memory_core::notes::path_for(Path::new(path)))
}

/// Whether a reference names a note or one of its sections.
fn is_note_ref(reference: &str) -> bool {
    agent_memory_core::notes::parse_ref(reference).is_some()
        || agent_memory_core::notes::document::parse_section_ref(reference).is_some()
}

/// Write one note, or the section its reference names.
fn render_note(
    out: &mut impl Write,
    notes: Option<rusqlite::Connection>,
    reference: &str,
    labels: &Labels,
) -> Result<()> {
    let section = agent_memory_core::notes::document::parse_section_ref(reference);
    let id = agent_memory_core::notes::parse_ref(reference)
        .or(section.as_ref().map(|(id, _)| *id))
        .context("not a note reference")?;
    let notes = notes.with_context(|| format!("unknown note {reference}"))?;
    let text = match &section {
        Some((_, slug)) => agent_memory_core::notes::document::show_section(&notes, id, slug)?,
        None => agent_memory_core::notes::read::show(&notes, id, Some(labels))?,
    };
    out.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

fn render_show(
    out: &mut impl Write,
    index: Option<&rusqlite::Connection>,
    load: impl FnOnce(&str) -> Result<std::sync::Arc<str>>,
    reference: &str,
    options: ShowOptions<'_>,
) -> Result<()> {
    let ShowOptions {
        query,
        full,
        range,
        compact,
        links: mode,
    } = options;
    // MCP numbers full file reads so every line stays citable across pages.
    let numbered = mode != LinkMode::Verbose;
    let copied = agent_memory_core::reference::normalize_copy(reference);
    let reference = copied.as_ref();
    ensure!(reference.len() <= 8192, "reference exceeds size limit");
    // A full CLI dump stays the exact source.
    if !(full && mode == LinkMode::Verbose) {
        let mut warned = String::new();
        let notes = index.and_then(|conn| index_notes(conn).ok().flatten());
        outdated::Warnings::find(notes.as_ref(), index, [reference]).insert(&mut warned);
        out.write_all(warned.as_bytes())?;
    }
    let labels = index
        .map(Labels::from_snapshot)
        .transpose()?
        .unwrap_or_default();
    // Notes live in the private store next to the index, not in the archive.
    if is_note_ref(reference) {
        let notes = index_notes(index.context("index unavailable")?)?;
        return render_note(out, notes, reference, &labels);
    }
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
            write_show_source(out, &record.body, query, range, full, compact)?;
        } else {
            let hit = store::by_ref(conn, &reference)?.context("reference is not indexed")?;
            writeln!(out, "{}", hit.title)?;
            write_show_source(out, &hit.body, query, range, false, compact)?;
        }
    } else {
        let parsed = FileRef::parse(&reference)?;
        let body = load(&reference)?;
        let bounds = range.or_else(|| {
            if full {
                None
            } else {
                parsed.lines.map(|lines| {
                    // Very small indexed fragments need surrounding source context.
                    if query.is_some() && lines.last - lines.first < 3 {
                        Lines {
                            first: lines.first.saturating_sub(3).max(1),
                            last: lines.last.saturating_add(3),
                        }
                    } else {
                        lines
                    }
                })
            }
        });
        let bounds = if range.is_none() && query.is_some() && !full {
            index
                .map(|conn| graph::evidence_scope(conn, &reference, parsed.lines))
                .transpose()?
                .flatten()
                .or(bounds)
        } else {
            bounds
        };
        let focused_query =
            if range.is_none() && bounds.is_some_and(|lines| lines.last - lines.first < 25) {
                None
            } else {
                query
            };
        if compact || numbered {
            writeln!(out, "{}", labels.canonical(&reference))?;
        }
        if numbered && !compact && full && bounds.is_none() && focused_query.is_none() {
            for (i, line) in body.lines().enumerate() {
                writeln!(out, "{:>5}  {line}", i + 1)?;
            }
        } else {
            write_show_source(out, &body, focused_query, bounds, full, compact)?;
        }
        if let Some(conn) = index {
            let rev: Option<String> = if agent_memory_core::reference::valid_base(parsed.rev) {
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
        // Reverse edges can outlive a withdrawal until the next projection.
        // Keep the file and other links available if its notes store is offline.
        if links
            .links
            .iter()
            .any(|link| link.kind.starts_with("note:"))
        {
            let notes = index_notes(conn).ok().flatten();
            links.links.retain(|link| {
                agent_memory_core::notes::read::recommendable(notes.as_ref(), &link.reference, true)
                    .unwrap_or(false)
            });
        }
        if mode == LinkMode::Compact || (compact && mode == LinkMode::Verbose) {
            return presentation::show_navigation(out, &labels, links.links, links.unresolved);
        }
        if let Some(parent) = links.parent {
            writeln!(out, "\nParent {}", labels.display(&parent))?;
        }
        for link in &mut links.links {
            display_link(&labels, link);
        }
        if !links.links.is_empty() {
            writeln!(out, "\nLinks")?;
            if query.is_some() || mode == LinkMode::Listed {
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

/// Ranking and depth controls for a trace rooted at explicit refs.
struct TraceOptions<'a> {
    query: &'a str,
    depth: u32,
    scope: Option<&'a agent_memory_core::scope::Scope>,
}

/// Render typed paths, applying a soft scope preference when requested.
fn render_trace(
    out: &mut impl Write,
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    reference: &str,
    options: TraceOptions<'_>,
) -> Result<()> {
    let labels = Labels::from_snapshot(conn)?;
    let explicit = if FileRef::parse(reference).is_ok() {
        vec![reference.to_owned()]
    } else {
        graph::pack_refs(&[reference.to_owned()])
    };
    let pinned: Vec<_> = explicit
        .iter()
        .map(|reference| labels.pin(reference))
        .collect();
    let roots: Vec<_> = pinned.iter().map(String::as_str).collect();
    let paths = graph::trace_scoped(
        conn,
        &roots,
        &redactor.text(options.query),
        options.depth as usize,
        options.scope,
    )?;
    if paths.is_empty() {
        let reference = explicit.first().map_or(reference, String::as_str);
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
    run_faceted_query(search, query, &[], limit, expand, None, &|_| Ok(true))
}

/// Time faceted seeds and optional graph expansion with a shared location preference.
fn run_faceted_query(
    search: &mut search::Search<'_>,
    query: &str,
    facets: &[search::Facet],
    limit: usize,
    expand: bool,
    scope: Option<&agent_memory_core::scope::Scope>,
    allow_note: &dyn Fn(&str) -> Result<bool>,
) -> Result<QueryResult> {
    let started = Instant::now();
    let search::FacetedHits { mut hits, facets } =
        search.query_scoped_filtered(query, facets, limit, expand, scope, allow_note)?;
    let mut related = if expand {
        search.related_scoped(query, &hits, limit.min(10), scope)?
    } else {
        Vec::new()
    };
    let mut chains = if expand {
        search.chains_scoped(query, &hits, &related, scope)?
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
        embedding_ms: search.embedding_ms(),
        hits,
        dependency_warnings: BTreeMap::new(),
        related,
        chains,
        facets,
        limit,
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

/// Keep explicitly supplied refs ahead of candidates extracted from a copied chain.
fn pack_reference_order(values: &[String]) -> Vec<String> {
    let ordered: Vec<_> = values
        .iter()
        .filter(|value| !value.contains('⟨'))
        .chain(values.iter().filter(|value| value.contains('⟨')))
        .cloned()
        .collect();
    graph::pack_refs(&ordered)
}

/// Add high-confidence dependencies while retaining caller refs and the pack limit.
fn pack_sources(
    conn: &rusqlite::Connection,
    refs: Vec<String>,
    query: &str,
    include_predicates: bool,
) -> Result<Vec<String>> {
    if refs.len() >= 8 {
        return Ok(refs);
    }
    let labels = Labels::from_snapshot(conn)?;
    let pinned: Vec<_> = refs.iter().map(|reference| labels.pin(reference)).collect();
    let borrowed: Vec<_> = pinned.iter().map(String::as_str).collect();
    let dependencies = graph::evidence_dependencies(conn, &borrowed, query, include_predicates)?;
    let mut result = refs;
    for reference in dependencies {
        let shown = labels.display(&reference);
        if !result.contains(&shown) && !pinned.contains(&reference) {
            result.push(shown);
            if result.len() == 20 {
                break;
            }
        }
    }
    Ok(result)
}

/// Load answer-page sources in one batch, falling back to one read per ref so a single
/// unreadable ref cannot fail the whole page.
fn load_sources(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    references: &[String],
    blobs: &mut SourceCache,
) -> Result<Vec<Option<graph::EvidenceSource>>> {
    if let Ok(sources) = evidence_sources_cached(workspace, conn, redactor, references, blobs) {
        return Ok(sources.into_iter().map(Some).collect());
    }
    Ok(references
        .iter()
        .map(|reference| {
            evidence_sources_cached(
                workspace,
                conn,
                redactor,
                std::slice::from_ref(reference),
                blobs,
            )
            .ok()
            .and_then(|mut sources| sources.pop())
        })
        .collect())
}

/// A pack loads projected bodies, unlike an explicit historical note show.
/// Reject an inactive note just as if projection had already removed it.
fn check_pack_notes(notes: Option<&rusqlite::Connection>, references: &[String]) -> Result<()> {
    for reference in references {
        ensure!(
            agent_memory_core::notes::read::recommendable(notes, reference, true)?,
            "evidence ref is not indexed"
        );
    }
    Ok(())
}

/// Load committed or archived text for a pack ref without reading a worktree file.
fn evidence_sources(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    references: &[String],
) -> Result<Vec<graph::EvidenceSource>> {
    if references.iter().any(|r| r.starts_with("note-")) {
        check_pack_notes(index_notes(conn)?.as_ref(), references)?;
    }
    evidence_sources_cached(
        workspace,
        conn,
        redactor,
        references,
        &mut SourceCache::default(),
    )
}

/// Resolve pack references with a bounded cache of immutable source files.
fn evidence_sources_cached(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    references: &[String],
    blobs: &mut SourceCache,
) -> Result<Vec<graph::EvidenceSource>> {
    let labels = Labels::from_snapshot(conn)?;
    use rayon::prelude::*;

    let mut missing = std::collections::BTreeSet::new();
    let mut keys = std::collections::BTreeMap::new();
    let mut loaded = std::collections::BTreeMap::new();
    for reference in references {
        let pinned = labels.pin(reference);
        if let Ok(file) = FileRef::parse(&pinned) {
            let key = SourceCache::key(file);
            if !blobs.entries.iter().any(|(cached, _)| cached == &key) && !loaded.contains_key(&key)
            {
                if let Some(body) = store::snapshot_source(conn, &FileRef::parse(&key)?, redactor)?
                {
                    loaded.insert(key.clone(), std::sync::Arc::<str>::from(body));
                } else {
                    missing.insert(key.clone());
                }
            }
            keys.insert(reference.as_str(), key);
        }
    }
    // Git reads and redaction are independent across immutable files. A small
    // batch limits concurrent subprocesses even for a long evidence pack.
    for batch in missing.into_iter().collect::<Vec<_>>().chunks(4) {
        let files = batch
            .par_iter()
            .map(|key| {
                let body = registry::show(workspace, key, redactor)?;
                Ok::<_, anyhow::Error>((key.clone(), std::sync::Arc::<str>::from(body)))
            })
            .collect::<Result<Vec<_>>>()?;
        loaded.extend(files);
    }

    let mut sources = Vec::with_capacity(references.len());
    for reference in references {
        if let Some(key) = keys.get(reference.as_str())
            && let Some(body) = loaded.get(key)
        {
            sources.push(graph::EvidenceSource {
                reference: labels.display(reference),
                body: body.clone(),
                range: FileRef::parse(&labels.pin(reference))?.lines,
            });
        } else {
            sources.push(evidence_with_labels(
                workspace, conn, redactor, reference, &labels, blobs,
            )?);
        }
    }
    for (key, body) in loaded {
        if FileRef::parse(&key)?.rev.len() >= 40 {
            blobs.remember(key, body);
        }
    }
    Ok(sources)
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
        &mut SourceCache::default(),
    )
}

/// Bytes of source bodies one workspace reader retains.
const SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Source bodies one workspace reader retains.
const SOURCE_ENTRIES: usize = 64;

/// Share completed Git reads across evidence tools within a workspace reader.
#[derive(Default)]
struct SourceCache {
    entries: std::collections::VecDeque<(String, std::sync::Arc<str>)>,
    bytes: usize,
}

impl SourceCache {
    fn load(
        &mut self,
        workspace: &config::Workspace,
        index: Option<&rusqlite::Connection>,
        redactor: &Redactor,
        reference: &str,
    ) -> Result<std::sync::Arc<str>> {
        let parsed = FileRef::parse(reference)?;
        // A short hash can become ambiguous when the object store grows.
        if parsed.rev.len() < 40 {
            return Ok(registry::show(workspace, reference, redactor)?.into());
        }
        let key = Self::key(parsed);
        if let Some(at) = self.entries.iter().position(|(file, _)| file == &key)
            && let Some(entry) = self.entries.remove(at)
        {
            let body = entry.1.clone();
            self.entries.push_back(entry);
            return Ok(body);
        }
        let cached = index
            .map(|conn| store::snapshot_source(conn, &FileRef::parse(&key)?, redactor))
            .transpose()?
            .flatten();
        let body: std::sync::Arc<str> = cached
            .map_or_else(|| registry::show(workspace, &key, redactor), Ok)?
            .into();
        self.remember(key, body.clone());
        Ok(body)
    }

    fn key(file: FileRef<'_>) -> String {
        FileRef {
            lines: None,
            part: None,
            ..file
        }
        .to_string()
    }

    /// Retain a body within the byte budget, evicting the oldest entries first. A body
    /// larger than the whole budget is not retained; its caller still receives it.
    fn remember(&mut self, key: String, body: std::sync::Arc<str>) {
        if body.len() > SOURCE_BYTES {
            return;
        }
        while self.bytes + body.len() > SOURCE_BYTES || self.entries.len() >= SOURCE_ENTRIES {
            let Some((_, old)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= old.len();
        }
        self.bytes += body.len();
        self.entries.push_back((key, body));
    }
}

/// Read each immutable source blob once per pack even when several hops share a file.
fn evidence_with_labels(
    workspace: &config::Workspace,
    conn: &rusqlite::Connection,
    redactor: &Redactor,
    reference: &str,
    labels: &Labels,
    blobs: &mut SourceCache,
) -> Result<graph::EvidenceSource> {
    let pinned = labels.pin(reference);
    let (body, range) = if let Ok(parsed) = FileRef::parse(&pinned) {
        (
            blobs.load(workspace, Some(conn), redactor, &pinned)?,
            parsed.lines,
        )
    } else if let Some(record) =
        archive::get(conn, RecordSource::from_reference(reference), reference)?
    {
        (record.body, None)
    } else {
        (
            store::by_ref(conn, reference)?
                .context("evidence ref is not indexed")?
                .body
                .into(),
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

/// Preserve exact line numbers and disclose gaps in compact MCP evidence.
fn write_show_source(
    out: &mut impl Write,
    body: &str,
    query: Option<&str>,
    range: Option<Lines>,
    full: bool,
    compact: bool,
) -> Result<()> {
    if !compact {
        return write_source(out, body, query, range, full);
    }
    let count = body.lines().count();
    let first = range.map_or(1, |r| r.first);
    let last = range.map_or(count, |r| r.last.min(count));
    let selected = match query {
        Some(query) => graph::evidence_windows(body, query, range),
        None => body
            .lines()
            .enumerate()
            .skip(first.saturating_sub(1))
            .take(last.saturating_sub(first) + usize::from(last >= first))
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect(),
    };
    let mut buffer = String::new();
    let mut next = first;
    let mut cut = false;
    use std::fmt::Write as _;
    for (number, source) in selected {
        let snippet = graph::clip_line(&source, query.unwrap_or_default(), 180);
        if buffer.len() + snippet.len() + 80 > 2050 {
            break;
        }
        if number > next {
            writeln!(buffer, "      … lines {next}–{} omitted", number - 1)?;
        }
        cut |= snippet != source;
        writeln!(buffer, "{number:>5}  {snippet}")?;
        next = number + 1;
    }
    if next <= last {
        writeln!(buffer, "      … lines {next}–{last} omitted")?;
    }
    if cut {
        writeln!(buffer, "      {}", presentation::CUT_SHOW_HINT)?;
    }
    out.write_all(buffer.as_bytes())?;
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
/// Commands the resident can answer when the index is not readable by the caller.
/// Name an unknown repository ahead of the error it caused.
fn hinted<T>(hint: Option<String>, result: Result<T>) -> Result<T> {
    match hint {
        Some(hint) => result.context(hint),
        None => result,
    }
}

/// Whether the file exists but this user may not read it.
fn denied(path: &Path) -> bool {
    fs::File::open(path).is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
}

/// Commands the resident can answer for a caller without access to the store.
fn resident_read(command: &Operation) -> bool {
    matches!(
        command,
        Operation::Search { stdin: false, .. }
            | Operation::Show { .. }
            | Operation::Trace { .. }
            | Operation::Pack { .. }
            | Operation::Duplicates { .. }
            | Operation::Notes {
                command: NotesCommand::List { .. }
            }
    )
}

/// Seconds since the Unix epoch.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn write_report(out: &mut impl Write, mut report: serde_json::Value, size: u64) -> Result<()> {
    report["database_bytes"] = serde_json::Value::from(size);
    serde_json::to_writer_pretty(&mut *out, &report)?;
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod mcp_profile_tests {
    use super::*;

    /// The integration opt-in requires structured stdio and excludes other profiles.
    #[test]
    fn spaces_v1_cli_opt_in() -> Result<()> {
        let legacy = Cli::try_parse_from(["agent-memory", "mcp", "--structured"])?;
        assert!(matches!(
            legacy.command,
            Operation::Mcp { api_v1: false, .. }
        ));
        let integration = Cli::try_parse_from(["agent-memory", "mcp", "--structured", "--api-v1"])?;
        assert!(matches!(
            integration.command,
            Operation::Mcp { api_v1: true, .. }
        ));
        let archive = Cli::try_parse_from([
            "agent-memory",
            "mcp",
            "--structured",
            "--api-v1",
            "--conversations-config",
            "archive.toml",
        ])?;
        assert!(matches!(
            archive.command,
            Operation::Mcp { api_v1: true, conversations_config: Some(path), .. }
                if path == Path::new("archive.toml")
        ));
        for flags in [
            &["--api-v1"][..],
            &["--api-v1", "--conversations-config", "archive.toml"],
            &[
                "--structured",
                "--api-v1",
                "--notes-profile",
                "vacuum",
                "--batch",
                "b-1",
            ],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["agent-memory", "mcp"]
                        .into_iter()
                        .chain(flags.iter().copied())
                )
                .is_err()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod source_cache_tests {
    use super::{SOURCE_BYTES, SOURCE_ENTRIES, SourceCache};

    fn body(len: usize) -> std::sync::Arc<str> {
        "x".repeat(len).into()
    }

    /// An oversized body evicts nothing and is not retained.
    #[test]
    fn oversized_body_is_not_retained() {
        let mut cache = SourceCache::default();
        cache.remember("a".into(), body(16));
        cache.remember("huge".into(), body(SOURCE_BYTES + 1));
        cache.remember("b".into(), body(32));
        let keys: Vec<_> = cache.entries.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["a", "b"]);
        assert_eq!(cache.bytes, 48);
    }

    /// A body of exactly the budget replaces everything else and stays within the budget.
    #[test]
    fn full_budget_body_replaces_older_entries() {
        let mut cache = SourceCache::default();
        for at in 0..SOURCE_ENTRIES {
            cache.remember(format!("file-{at}"), body(8));
        }
        assert_eq!(cache.bytes, 8 * SOURCE_ENTRIES);
        cache.remember("full".into(), body(SOURCE_BYTES));
        let keys: Vec<_> = cache.entries.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["full"]);
        assert_eq!(cache.bytes, SOURCE_BYTES);
    }
}
