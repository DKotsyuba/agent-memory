//! MCP transport and the authenticated version-one Agent Memory socket contract.

pub mod replay;

use agent_memory_core::duplicates::Mode as DuplicateMode;
use anyhow::{Result, bail, ensure};
use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

/// Maximum bytes in one response frame, except document reads.
pub const MAX_FRAME: usize = 65_536;
/// Maximum bytes in one request frame and in a document read response: a 64 KB Markdown
/// body with JSON escaping and metadata. An older resident reads at most
/// [`MAX_FRAME`] and refuses a larger request.
pub const MAX_DOCUMENT_FRAME: usize = 262_144;
/// Socket protocol implemented by both peers.
///
/// Wire compatibility rules within one protocol version (any pair of releases may meet, for
/// example a long-lived MCP process after the resident was upgraded):
///
/// - Fields are only added, always optional, and only where every released receiver ignores
///   unknown fields: request objects and method arguments (read by the resident) and result
///   pages (read by clients). An older resident therefore drops an argument it does not know,
///   and an older client ignores a page field it does not know.
/// - [`Response`] rejects unknown fields in every released client, so it never gains a field.
/// - Version handshake (0.8.11): a client sends its package version as [`Request::client`];
///   a resident returns its own beside each result page ([`ResultPage::service`]). The MCP
///   front end compares the two and names a mismatch in every reply ([`Mismatch`]) instead of
///   degrading silently. A page without `service` comes from a resident older than 0.8.11.
/// - An incompatible change takes a new protocol version. A client that receives another
///   version refuses the exchange with [`Mismatch::Protocol`].
pub const VERSION: u32 = 1;
/// This build's package version, exchanged in the version handshake.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The family MCP text ceiling, including continuation instructions.
pub const MAX_TEXT: usize = agent_mcp_presentation::MAX_TEXT_BYTES;

/// Default budget for a focused multi-source evidence page.
pub const DEFAULT_PACK_BYTES: usize = 6 * 1024;
/// Default first-page budget when a pack names a single ref.
pub const SINGLE_PACK_BYTES: usize = 3 * 1024;

/// Index selection by configured workspace name or caller directory.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Selection {
    /// Explicit configured workspace name.
    pub workspace: Option<String>,
    /// Absolute caller working directory, if known.
    pub cwd: Option<PathBuf>,
}

/// Maximum facets accepted by one search.
pub const MAX_FACETS: usize = 3;

/// One distinct aspect of a search question, retrieved in the same call.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(from = "FacetInput")]
pub struct Facet {
    /// Short subquery naming a component, producer, consumer or behavior.
    pub query: String,
    /// Repository expected to hold the evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Exact identifier expected in the evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
}

/// Accept a bare subquery string or an object with optional hints.
#[derive(Deserialize)]
#[serde(untagged)]
enum FacetInput {
    Text(String),
    Spec {
        query: String,
        #[serde(default)]
        repo: Option<String>,
        #[serde(default)]
        symbol: Option<String>,
    },
}

impl From<FacetInput> for Facet {
    fn from(input: FacetInput) -> Self {
        match input {
            FacetInput::Text(query) => Self {
                query,
                repo: None,
                symbol: None,
            },
            FacetInput::Spec {
                query,
                repo,
                symbol,
            } => Self {
                query,
                repo,
                symbol,
            },
        }
    }
}

/// Search options shared by MCP and the socket API.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SearchArgs {
    /// Natural language lookup.
    pub query: String,
    /// Number of primary hits, 1 through 20.
    pub k: Option<u32>,
    /// Omit to include related results and chains.
    pub graph: Option<bool>,
    /// Up to three distinct subqueries, each reserved one seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Vec<Facet>>,
}
/// Exact evidence lookup.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShowArgs {
    /// Source, commit, or archived report reference.
    pub reference: String,
    /// Select query-focused evidence.
    pub query: Option<String>,
    /// Show the complete requested range page by page, or search it fully with a query.
    pub full: Option<bool>,
    /// List all graph links instead of at most three navigable ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<bool>,
}
/// Query-focused evidence across several references.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackArgs {
    /// References or a copied chain.
    pub refs: Vec<String>,
    /// Evidence query.
    pub query: String,
    /// Text byte budget. Larger requests are capped to the MCP limit and continued.
    pub budget: Option<u64>,
    /// Refs with line ranges already displayed. Matching lines are skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Vec<String>>,
}
/// Typed graph walk rooted in one reference.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraceArgs {
    /// Root evidence ref, comma-separated refs, or a copied chain.
    pub reference: String,
    /// Maximum graph depth, 1 through 6.
    pub depth: Option<u32>,
    /// Query to guide path selection.
    pub query: Option<String>,
}

/// Ask the resident to serve a project root, creating its private state as the service user.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RegisterArgs {
    /// Canonical absolute project root.
    pub root: PathBuf,
    /// Workspace name for a new registration; defaults to the root's directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `Some(false)` records a lexical-only workspace; `None` follows the service config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embeddings: Option<bool>,
}

/// One requested note link.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NoteLink {
    /// Link kind from the category's vocabulary.
    pub kind: String,
    /// Memory ref of the target.
    pub target: String,
}

/// Attribution hint attached by the MCP front end; never taken from tool arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AuthorHint {
    /// `AGENT_RUN_LAUNCH_ID` of the calling agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    /// Run agent or execution id from the environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Bridge or Claude Code session id from the environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// MCP clientInfo `name/version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Model named by the tool call's `model` argument.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Vacuum batch of an MCP started with `--notes-profile vacuum --batch <id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
}

/// `memory_note_add` arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteAddArgs {
    /// Category name.
    pub category: String,
    /// One-line claim.
    pub title: String,
    /// Atomic body.
    pub body: String,
    /// Free-form labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Links to code, commits, records or notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<NoteLink>>,
    /// Category-specific fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Map<String, serde_json::Value>>,
    /// `active` (default) or `unverified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Member repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Tracker id such as `AB-225` or `!386` (0.8.11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Author model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_update` arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteUpdateArgs {
    /// `note-N`.
    pub id: String,
    /// New title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// New body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// A paragraph to append to the body, separated by a blank line. Not with `body`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append: Option<String>,
    /// Replace all labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Add labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_labels: Option<Vec<String>>,
    /// Replace all links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<NoteLink>>,
    /// Add links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_links: Option<Vec<NoteLink>>,
    /// Remove links by target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_links: Option<Vec<String>>,
    /// Set fields; null clears one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Map<String, serde_json::Value>>,
    /// Move to another category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// `active` or `unverified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Why it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Revision last read, for optimistic concurrency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<i64>,
    /// Set the tracker id; an empty string clears it (0.8.11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Document section slug: `body` replaces its text, `append` adds to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Author model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// Socket method `document_list` (for the Hub; not an MCP tool): documents, most recently
/// changed first. The cursor of the reply's `data.cursor` continues the list.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DocumentListArgs {
    /// `doc_kind`: plan, research, analysis, review or spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `status`: draft, current or superseded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// One label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Note state: active (default), unverified, superseded, forgotten, live or all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Page size 1–100 (default 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Socket method `document_get` (for the Hub; not an MCP tool): one whole document.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DocumentGetArgs {
    /// `note-N`.
    pub id: String,
}

/// Socket method `document_revision` (for the Hub; not an MCP tool): one stored revision.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DocumentRevisionArgs {
    /// `note-N`.
    pub id: String,
    /// Revision number.
    pub revision: i64,
}

/// `memory_note_supersede` arguments: a new note replacing `id`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteSupersedeArgs {
    /// The note being replaced.
    pub id: String,
    /// The replacement; `category` defaults to the old note's.
    #[serde(flatten)]
    pub note: NoteSupersedeBody,
    /// Why the claim changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Replacement note of a supersede; like [`NoteAddArgs`] with an optional category.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteSupersedeBody {
    /// Category; defaults to the replaced note's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// One-line claim.
    pub title: String,
    /// Atomic body.
    pub body: String,
    /// Labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<NoteLink>>,
    /// Category fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Map<String, serde_json::Value>>,
    /// `active` or `unverified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Member repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Tracker id; defaults to the replaced note's (0.8.11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Author model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_list` filters.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteListArgs {
    /// Category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// State filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Status field (decision, todo, task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task assignee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Parent task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Author id, kind or model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Member repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Notes anchored in a file or span.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Full-text query within notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Tracker id, matched exactly (0.8.11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Changed on or after `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// `updated`, `created` or `stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Page size 1–20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// `memory_note_forget` arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteForgetArgs {
    /// `note-N`.
    pub id: String,
    /// Why it is forgotten.
    pub reason: String,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_merge` arguments (vacuum profile).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteMergeArgs {
    /// The note that stays (`note-N`).
    pub survivor: String,
    /// Notes merged into the survivor.
    pub ids: Vec<String>,
    /// Survivor title after the merge.
    pub title: String,
    /// Survivor body after the merge.
    pub body: String,
    /// Why they are one note.
    pub reason: String,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_triage` arguments (vacuum profile).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteTriageArgs {
    /// `note-N`.
    pub id: String,
    /// `move_unverified`, `reanchor`, `unstale` or `forget`.
    pub action: String,
    /// Why.
    pub reason: String,
    /// `reanchor`: target of the link to replace; default the first broken anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// `reanchor`: the current ref.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_review` arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteReviewArgs {
    /// `note-N`.
    pub id: String,
    /// `confirm`, `fix`, `reject` or `delete`.
    pub action: String,
    /// `fix`: new title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `fix`: new body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `fix`: add labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_labels: Option<Vec<String>>,
    /// `fix`: add links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_links: Option<Vec<NoteLink>>,
    /// `fix`: remove links by target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_links: Option<Vec<String>>,
    /// `fix`: set fields; null clears one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Map<String, serde_json::Value>>,
    /// Why; required for `reject` and `delete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// `memory_note_undo` arguments: one of `batch` or `journal_id`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteUndoArgs {
    /// Batch id `b-…`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// One journal entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_id: Option<i64>,
    /// Attribution set by the front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
}

/// Vacuum batch lifecycle for the launcher. A socket method, never an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NoteVacuumArgs {
    /// `plan` (read-only), `apply` (create the batch when due), `bind` (record the Run
    /// execution that runs the batch) or `close`.
    pub action: String,
    /// Plan even when disabled or below `min_work`.
    #[serde(default)]
    pub force: bool,
    /// `bind`, `close`: the batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// `bind`, `close`: the Run execution that runs it, excluded from the Run source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<String>,
    /// `close`: why (`finished` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Review queue digest for the Run maintenance notice. A socket method, never an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ReviewDigestArgs {
    /// Record that a notice for this digest was delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<String>,
}

/// `memory_brief`: the compact project memory brief. The workspace and directory come from
/// the request's selection.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct BriefArgs {
    /// Text byte budget (default 1800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    /// Only the one-line counts summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<bool>,
}

/// Arguments of the socket method `duplicates` (the CLI's `agent-memory duplicates`). Not an
/// MCP tool: duplicate search is CLI-only, so agents do not carry it in their context.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicatesArgs {
    /// Minimum lines of one duplicated block, 2 through 200 (default 6; in `near` mode the
    /// smallest compared function, default 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_lines: Option<u64>,
    /// Only blocks that appear in two or more repositories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_repo: Option<bool>,
    /// How far two blocks may differ: `exact` (default), `renamed` (identifiers and
    /// literals read as placeholders) or `near` (whole functions that differ in a few
    /// lines, without the pairs exact and renamed groups already cover).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<DuplicateMode>,
    /// Near mode only: likeness of two functions in percent, 50 through 100 (default 85).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<u64>,
}

/// Arguments of the socket method `duplicate_summary`: the exact, renamed and near counts
/// the resident cached at its latest index refresh, with their history. Not an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicateSummaryArgs {
    /// History entries, newest first, 0 through 100 (default 30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<u64>,
}

/// What semantic duplicate candidates compare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DuplicateCorpus {
    /// Whole functions and methods of production code.
    #[default]
    Code,
    /// Documentation sections and agent notes.
    Docs,
}

/// Arguments of the socket method `duplicate_candidates`: pairs of whole functions (or
/// documentation chunks) whose stored embeddings are alike. Not an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicateCandidatesArgs {
    /// `code` (default) or `docs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus: Option<DuplicateCorpus>,
    /// Pairs, most similar first, 1 through 1000 (default 300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// Arguments of the socket method `duplicate_check_start`: label the semantic candidates
/// with one Agent Run job. Not an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicateCheckStartArgs {
    /// `code` (default) or `docs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus: Option<DuplicateCorpus>,
    /// Candidate pairs to label, most similar first, 1 through 600 (default 300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// Arguments of the socket method `duplicate_check`: the latest semantic check, its status
/// and labelled pairs. Not an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicateCheckArgs {
    /// Only pairs with this label (`same_logic_rewrite`, `near_copy`, `template_fork`,
    /// `wrapper_or_stub`, `same_topic_only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Stop serving a registered project.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UnregisterArgs {
    /// Canonical absolute path at or inside the registered project root.
    pub root: PathBuf,
    /// Also delete the project's `.agent-memory` state once its workers stop.
    #[serde(default)]
    pub delete_index: bool,
    /// With `delete_index`, also delete `notes.sqlite`; otherwise the notes are kept.
    #[serde(default)]
    pub include_notes: bool,
}

/// The closed resident method set. MCP only exposes the read variants.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "method", content = "arguments", rename_all = "snake_case")]
pub enum Method {
    /// Hybrid retrieval with optional expansion.
    Search(SearchArgs),
    /// Committed or archived evidence.
    Show(ShowArgs),
    /// Budgeted evidence pack.
    Pack(PackArgs),
    /// Typed paths from a reference.
    Trace(TraceArgs),
    /// Snapshot and ingestion status.
    Status,
    /// Explicitly refresh one workspace.
    Refresh,
    /// Register a project root with the resident. Never exposed through MCP.
    Register(RegisterArgs),
    /// Stop serving a registered project root. Never exposed through MCP.
    Unregister(UnregisterArgs),
    /// Create a note.
    NoteAdd(NoteAddArgs),
    /// Refine a note (new revision).
    NoteUpdate(NoteUpdateArgs),
    /// Replace a note with a new one.
    NoteSupersede(NoteSupersedeArgs),
    /// List notes.
    NoteList(NoteListArgs),
    /// The project memory brief. Reads `notes.sqlite` only.
    Brief(BriefArgs),
    /// Duplicate code blocks across files and repositories. Report only; the CLI's tool, not
    /// offered through MCP.
    Duplicates(DuplicatesArgs),
    /// The cached duplicate counts and their history. Never exposed through MCP.
    DuplicateSummary(DuplicateSummaryArgs),
    /// Semantic duplicate candidates from stored embeddings. Never exposed through MCP.
    DuplicateCandidates(DuplicateCandidatesArgs),
    /// Start the semantic check (one Agent Run job). Never exposed through MCP.
    DuplicateCheckStart(DuplicateCheckStartArgs),
    /// The latest semantic check and its labels. Never exposed through MCP.
    DuplicateCheck(DuplicateCheckArgs),
    /// Soft-delete a note.
    NoteForget(NoteForgetArgs),
    /// Merge near duplicates (vacuum).
    NoteMerge(NoteMergeArgs),
    /// Triage one note (vacuum).
    NoteTriage(NoteTriageArgs),
    /// Owner review decision.
    NoteReview(NoteReviewArgs),
    /// Revert a batch or journal entry.
    NoteUndo(NoteUndoArgs),
    /// Vacuum plan, batch creation and close. Never exposed through MCP.
    NoteVacuum(NoteVacuumArgs),
    /// Review queue digest and notice acknowledgement. Never exposed through MCP.
    ReviewDigest(ReviewDigestArgs),
    /// List documents. A Hub read, never exposed through MCP.
    DocumentList(DocumentListArgs),
    /// One document with outline, backlinks and revisions. A Hub read, never exposed
    /// through MCP; its reply may use [`MAX_DOCUMENT_FRAME`].
    DocumentGet(DocumentGetArgs),
    /// One stored revision of a document. A Hub read like [`Method::DocumentGet`].
    DocumentRevision(DocumentRevisionArgs),
    /// The names of every workspace the resident serves, configured and registered at run
    /// time, sorted and deduplicated. A Hub socket method, never exposed through MCP: only
    /// the service UID and the delegated Hub UID may call it. It takes no arguments and
    /// ignores the selection; the request is
    /// `{"version":1,"method":"workspace_list","selection":{}}` and the page carries
    /// `data: {"workspaces": [name, ...]}` with names only, never roots, cwd or paths.
    WorkspaceList,
    /// Read or change note limits for a named workspace. This admin socket method is
    /// available to the service owner and delegated Hub UID and has no MCP tool. It
    /// requires `selection.workspace` and action-specific arguments. Mutations require
    /// the revision from the current settings page.
    WorkspaceSettings(serde_json::Value),
}

impl Method {
    /// Whether the method changes `notes.sqlite`. Vacuum and digest calls may close
    /// expired batches, so they count as writes.
    pub fn writes_notes(&self) -> bool {
        matches!(
            self,
            Self::NoteAdd(_)
                | Self::NoteUpdate(_)
                | Self::NoteSupersede(_)
                | Self::NoteForget(_)
                | Self::NoteMerge(_)
                | Self::NoteTriage(_)
                | Self::NoteReview(_)
                | Self::NoteUndo(_)
                | Self::NoteVacuum(_)
                | Self::ReviewDigest(_)
        )
    }

    /// Whether the resident's notes lane answers the method.
    pub fn is_note_method(&self) -> bool {
        self.writes_notes()
            || matches!(
                self,
                Self::NoteList(_)
                    | Self::Brief(_)
                    | Self::DocumentList(_)
                    | Self::DocumentGet(_)
                    | Self::DocumentRevision(_)
            )
    }

    /// The largest reply frame of the method: document reads carry a whole Markdown body.
    pub fn reply_limit(&self) -> usize {
        match self {
            Self::DocumentGet(_) | Self::DocumentRevision(_) => MAX_DOCUMENT_FRAME,
            _ => MAX_FRAME,
        }
    }

    /// Attach the front end's attribution hint to a note write.
    pub fn set_author(&mut self, hint: AuthorHint) {
        match self {
            Self::NoteAdd(args) => args.author = Some(hint),
            Self::NoteUpdate(args) => args.author = Some(hint),
            Self::NoteSupersede(args) => args.note.author = Some(hint),
            Self::NoteForget(args) => args.author = Some(hint),
            Self::NoteMerge(args) => args.author = Some(hint),
            Self::NoteTriage(args) => args.author = Some(hint),
            Self::NoteReview(args) => args.author = Some(hint),
            Self::NoteUndo(args) => args.author = Some(hint),
            _ => {}
        }
    }
}

/// One bounded socket request.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Request {
    /// Protocol version.
    pub version: u32,
    /// Workdir/workspace scope.
    #[serde(default)]
    pub selection: Selection,
    /// Opaque continuation from an earlier response.
    pub cursor: Option<String>,
    /// The client's package version ([`PACKAGE_VERSION`]); absent from clients older than
    /// 0.8.11.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Method and method-specific arguments.
    #[serde(flatten)]
    pub method: Method,
}

/// One response page. Cursor information is emitted as plain text in MCP.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Page {
    /// Human-readable evidence.
    pub text: String,
    /// Opaque next page cursor.
    pub cursor: Option<String>,
    /// Structured result for MCP `structuredContent`; an `error` member marks a failed call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl Page {
    /// Put a notice line first, trimming whole trailing lines of the text when the page
    /// would otherwise exceed the text budget. The cursor line stays last.
    pub fn with_notice(mut self, notice: &str) -> Self {
        let notice = notice.trim_end();
        if notice.is_empty() {
            return self;
        }
        let cursor = self
            .cursor
            .as_ref()
            .map_or(0, |cursor| NEXT_CURSOR.len() + cursor.len() + 2);
        let room = MAX_TEXT.saturating_sub(notice.len() + 1 + cursor);
        let mut text = std::mem::take(&mut self.text);
        while text.len() > room {
            let cut = text
                .trim_end_matches('\n')
                .rfind('\n')
                .map_or(0, |at| at + 1);
            text.truncate(cut);
        }
        self.text = format!("{notice}\n{text}");
        self
    }

    /// Render evidence and its continuation within the family text budget.
    pub fn render(self) -> Result<String> {
        let mut text = self.text;
        if let Some(cursor) = self.cursor {
            // The stable last line: `Next cursor: <value>`, after a blank separator line.
            text.push('\n');
            text.push_str(NEXT_CURSOR);
            text.push_str(&cursor);
            text.push('\n');
        }
        ensure!(text.len() <= MAX_TEXT, "response exceeded the text budget");
        Ok(text)
    }
}

/// Start of the last text line of a reply that has a next page; the cursor value follows.
pub const NEXT_CURSOR: &str = "Next cursor: ";

/// A result page on the wire: the page fields plus the resident's package version. Released
/// clients read it as a [`Page`] and ignore `service`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ResultPage {
    /// The page.
    #[serde(flatten)]
    pub page: Page,
    /// The resident's package version ([`PACKAGE_VERSION`]); absent from residents older than
    /// 0.8.11.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

/// A response carries one result or one safe error. Released clients reject unknown fields
/// here, so it never gains one (see [`VERSION`]).
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// Protocol version.
    pub version: u32,
    /// Result when the call succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ResultPage>,
    /// Safe failure code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Distinguish an absent endpoint from authorization and protocol failures.
#[derive(Debug)]
pub enum ExchangeError {
    /// No resident is listening at the configured path.
    Absent,
    /// A configured resident failed authentication or request processing.
    Failed(anyhow::Error),
}

/// Read one bounded, terminated frame.
pub async fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut reader = BufReader::new(stream).take((MAX_DOCUMENT_FRAME + 1) as u64);
    reader.read_until(b'\n', &mut buffer).await?;
    ensure!(
        buffer.len() <= MAX_DOCUMENT_FRAME && buffer.last() == Some(&b'\n'),
        "invalid socket frame"
    );
    Ok(buffer)
}

/// Safe failures from the authenticated resident or local request handling.
#[derive(Clone, Copy, Debug)]
pub enum ResidentError {
    /// Agent Memory resident is unavailable. Access to the private index requires the resident service.
    Unavailable,
    /// Agent Memory resident denied access. Check the socket group and UID allowlist.
    Unauthorized,
    /// Unknown workspace. Set workspace to a registered name or omit it and provide a project cwd.
    Workspace,
    /// Invalid cwd. Use an existing absolute path inside a registered workspace.
    Cwd,
    /// Select a registered workspace by name or provide its absolute cwd.
    Selection,
    /// Invalid or unavailable reference. Copy an exact reference from memory_search, including its revision and any line range.
    Reference,
    /// Invalid refs. Provide 1–24 reference strings or a copied chain, using exact memory_search references.
    References,
    /// Invalid query. Provide text of at most 4096 UTF-8 bytes and use a nonempty query for search or pack.
    Query,
    /// Invalid facets. Provide at most 3 short subqueries with optional repo and symbol hints.
    Facets,
    /// Invalid k. Choose an integer from 1 through 20.
    Limit,
    /// Invalid depth. Choose an integer from 1 through 6.
    Depth,
    /// Invalid budget. Request at least 128 bytes. Larger budgets are capped and continued automatically.
    Budget,
    /// Invalid or expired cursor. Start without cursor, then repeat the same request with the returned Next cursor.
    Cursor,
    /// The workspace index is unavailable. Run agent-memory build for this workspace and retry.
    NotReady,
    /// The Agent Memory read workers are busy. Retry the request.
    Busy,
    /// Agent Memory could not complete the request. Check memory_status and retry, or check the resident logs if it persists.
    RequestFailed,
    /// The workspace's first index is still being built. Check memory_status for progress and retry.
    Building,
    /// Registration is disabled. The service config lists no register_roots.
    RegistrationDisabled,
    /// The root is not an existing directory strictly inside a configured register root.
    RootOutside,
    /// The caller neither owns nor can write the project root.
    RootDenied,
    /// The service user cannot create or read state inside the project root.
    ServiceAccess,
    /// The project's .agent-memory belongs to another user and the service cannot use it.
    StateConflict,
    /// Another served workspace already uses this name.
    NameConflict,
    /// The root contains, or lies inside, another served workspace's root.
    RootOverlap,
    /// The root is not registered with the resident.
    NotRegistered,
    /// The workspace is configured in the service config and cannot be unregistered.
    StaticWorkspace,
    /// Note writes need a running resident of version 0.8.0 or newer.
    NotesUnavailable,
    /// The workspace settings request has invalid selection, continuation or arguments.
    InvalidSettings,
    /// The workspace settings revision changed before the mutation.
    SettingsConflict,
    /// Workspace settings could not be read or changed.
    SettingsUnavailable,
}

impl ResidentError {
    /// Stable error code on the Unix socket, with a matching safe client message.
    pub fn code(self) -> &'static str {
        self.description().0
    }

    fn from_code(code: &str) -> Self {
        [
            Self::Unavailable,
            Self::Unauthorized,
            Self::Workspace,
            Self::Cwd,
            Self::Selection,
            Self::Reference,
            Self::References,
            Self::Query,
            Self::Facets,
            Self::Limit,
            Self::Depth,
            Self::Budget,
            Self::Cursor,
            Self::NotReady,
            Self::Busy,
            Self::RequestFailed,
            Self::Building,
            Self::RegistrationDisabled,
            Self::RootOutside,
            Self::RootDenied,
            Self::ServiceAccess,
            Self::StateConflict,
            Self::NameConflict,
            Self::RootOverlap,
            Self::NotRegistered,
            Self::StaticWorkspace,
            Self::NotesUnavailable,
            Self::InvalidSettings,
            Self::SettingsConflict,
            Self::SettingsUnavailable,
        ]
        .into_iter()
        .find(|error| error.code() == code)
        .unwrap_or(Self::RequestFailed)
    }

    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Unavailable => (
                "resident_unavailable",
                "Agent Memory resident is unavailable. Access to the private index requires the resident service.",
            ),
            Self::Unauthorized => (
                "unauthorized",
                "Agent Memory resident denied access. Check the socket group and UID allowlist.",
            ),
            Self::Workspace => (
                "invalid_workspace",
                "Unknown workspace. Set workspace to a registered name or omit it and provide a project cwd.",
            ),
            Self::Cwd => (
                "invalid_cwd",
                "Invalid cwd. Use an existing absolute path inside a registered workspace.",
            ),
            Self::Selection => (
                "missing_selection",
                "Select a registered workspace by name or provide its absolute cwd.",
            ),
            Self::Reference => (
                "invalid_reference",
                "Invalid or unavailable reference. Copy an exact reference from memory_search, including its revision and any line range.",
            ),
            Self::References => (
                "invalid_references",
                "Invalid refs. Provide 1–24 reference strings or a copied chain, using exact memory_search references.",
            ),
            Self::Query => (
                "invalid_query",
                "Invalid query. Provide text of at most 4096 UTF-8 bytes and use a nonempty query for search or pack.",
            ),
            Self::Facets => (
                "invalid_facets",
                "Invalid facets. Provide at most 3 short subqueries (1–256 bytes each) as strings or {query, repo, symbol} objects.",
            ),
            Self::Limit => (
                "invalid_k",
                "Invalid k. Choose an integer from 1 through 20.",
            ),
            Self::Depth => (
                "invalid_depth",
                "Invalid depth. Choose an integer from 1 through 6.",
            ),
            Self::Budget => (
                "invalid_budget",
                "Invalid budget. Request at least 128 bytes. Larger budgets are capped and continued automatically.",
            ),
            Self::Cursor => (
                "invalid_cursor",
                "Invalid or expired cursor. Start without cursor, then repeat the same request with the value of the reply's last line `Next cursor: <value>` as cursor.",
            ),
            Self::NotReady => (
                "index_not_ready",
                "The workspace index is unavailable. Run agent-memory build for this workspace and retry.",
            ),
            Self::Busy => (
                "resident_busy",
                "The Agent Memory read workers are busy. Retry the request.",
            ),
            Self::RequestFailed => (
                "request_unavailable",
                "Agent Memory could not complete the request. Check memory_status and retry, or check the resident logs if it persists.",
            ),
            Self::Building => (
                "index_building",
                "The workspace's first index is still being built. Check memory_status for progress and retry.",
            ),
            Self::RegistrationDisabled => (
                "registration_disabled",
                "Project registration is disabled. Add register_roots to the [service] section of the service config.",
            ),
            Self::RootOutside => (
                "root_outside",
                "The project root must be an existing directory strictly inside a configured register root, without symlinks leading outside it.",
            ),
            Self::RootDenied => (
                "root_denied",
                "Only the owner of the project root, or a user who can write to it, can register or unregister it.",
            ),
            Self::ServiceAccess => (
                "service_access",
                "The Agent Memory service user cannot create or read .agent-memory in the project root. Give the service group read, write and search access to the root.",
            ),
            Self::StateConflict => (
                "state_conflict",
                "The project's .agent-memory belongs to another user, so the service cannot use it. Remove it and register again.",
            ),
            Self::NameConflict => (
                "name_conflict",
                "Another served workspace already uses this name. Choose a different name with --workspace.",
            ),
            Self::RootOverlap => (
                "root_overlap",
                "The root contains or lies inside a workspace that is already served. Run init in that workspace's root instead.",
            ),
            Self::NotRegistered => (
                "not_registered",
                "No registered workspace contains this path.",
            ),
            Self::StaticWorkspace => (
                "static_workspace",
                "This workspace is listed in the service config's workspaces and cannot be unregistered. Remove it there and restart the service.",
            ),
            Self::NotesUnavailable => (
                "notes_unavailable",
                "Note writes need the agent-memory resident, and this MCP could not reach it, so it answers from its in-process read-only fallback. Start the resident (or wait for its restart) and retry; if the resident is running, restart the MCP server or the session.",
            ),
            Self::InvalidSettings => ("invalid_settings", "Invalid workspace settings request."),
            Self::SettingsConflict => (
                "settings_conflict",
                "Workspace settings changed. Refresh the settings and retry.",
            ),
            Self::SettingsUnavailable => (
                "settings_unavailable",
                "Workspace settings are unavailable.",
            ),
        }
    }
}

impl std::fmt::Display for ResidentError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.description().1)
    }
}

impl std::error::Error for ResidentError {}

/// The MCP front end and the resident are different builds. Displayed as the one line an
/// agent needs: which side is outdated and what to restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mismatch {
    /// Package versions differ under the same socket protocol. `service` is `None` for a
    /// resident older than 0.8.11, which does not report its version.
    Package {
        /// The MCP front end's version.
        client: String,
        /// The resident's version.
        service: Option<String>,
    },
    /// The resident answered with another socket protocol version.
    Protocol {
        /// This client's protocol.
        client: u32,
        /// The resident's protocol.
        service: u32,
    },
}

impl Mismatch {
    /// Compare this build with the version a resident reported; `None` when they match.
    pub fn check(client: &str, service: Option<&str>) -> Option<Self> {
        (service != Some(client)).then(|| Self::Package {
            client: client.to_owned(),
            service: service.map(str::to_owned),
        })
    }

    /// Whether the MCP front end is the older side (restart it rather than the service).
    pub fn client_outdated(&self) -> bool {
        match self {
            Self::Package {
                client,
                service: Some(service),
            } => match (release(client), release(service)) {
                (Some(client), Some(service)) => client < service,
                _ => true,
            },
            Self::Package { service: None, .. } => false,
            Self::Protocol { client, service } => client < service,
        }
    }
}

/// `major.minor.patch` of a package version, ignoring any pre-release suffix.
fn release(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version
        .split(['-', '+'])
        .next()?
        .split('.')
        .map(|part| part.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (client, service) = match self {
            Self::Package { client, service } => (
                client.clone(),
                service
                    .clone()
                    .unwrap_or_else(|| "older than 0.8.11".into()),
            ),
            Self::Protocol { client, service } => {
                (format!("protocol {client}"), format!("protocol {service}"))
            }
        };
        if self.client_outdated() {
            write!(
                out,
                "agent-memory MCP is outdated (client {client}, service {service}): restart the MCP server or the session"
            )
        } else {
            write!(
                out,
                "agent-memory service is outdated (client {client}, service {service}): restart the agent-memory service, then retry"
            )
        }
    }
}

impl std::error::Error for Mismatch {}

/// A line an MCP reply must start with, attached as error context by the backend: a version
/// mismatch or the reason for a read-only fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice(pub String);

impl std::fmt::Display for Notice {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for Notice {}

/// Call a resident, checking its kernel UID before sending any request bytes.
pub async fn exchange(
    socket: &Path,
    expected_uid: u32,
    request: &Request,
) -> std::result::Result<Page, ExchangeError> {
    exchange_page(socket, expected_uid, request)
        .await
        .map(|result| result.page)
}

/// [`exchange`] that also returns the resident's package version.
pub async fn exchange_page(
    socket: &Path,
    expected_uid: u32,
    request: &Request,
) -> std::result::Result<ResultPage, ExchangeError> {
    let mut stream = match UnixStream::connect(socket).await {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ExchangeError::Absent);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ExchangeError::Failed(ResidentError::Unauthorized.into()));
        }
        Err(error) => return Err(ExchangeError::Failed(error.into())),
    };
    let run = async {
        ensure!(
            stream.peer_cred()?.uid() == expected_uid,
            "resident peer UID mismatch"
        );
        let mut data = serde_json::to_vec(request)?;
        ensure!(data.len() < MAX_DOCUMENT_FRAME, "request too large");
        data.push(b'\n');
        stream.write_all(&data).await?;
        let response: Response = serde_json::from_slice(&read_frame(&mut stream).await?)?;
        if response.version != VERSION {
            return Err(Mismatch::Protocol {
                client: VERSION,
                service: response.version,
            }
            .into());
        }
        match (response.result, response.error) {
            (Some(page), None) => Ok(page),
            (None, Some(error)) => Err(ResidentError::from_code(&error).into()),
            _ => bail!("invalid resident response"),
        }
    };
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .map_err(|error| {
            ExchangeError::Failed(anyhow::Error::from(error).context("resident response deadline"))
        })?
        .map_err(ExchangeError::Failed)
}

/// Asynchronous read backend bound at startup by the product binary.
pub type Backend =
    Arc<dyn Fn(Request) -> Pin<Box<dyn Future<Output = Result<Page>> + Send>> + Send + Sync>;

#[derive(Deserialize)]
struct ToolArgs<T> {
    #[serde(flatten)]
    request: T,
    #[serde(flatten)]
    selection: Selection,
    cursor: Option<String>,
}
#[derive(Deserialize)]
struct StatusArgs {
    #[serde(flatten)]
    selection: Selection,
    cursor: Option<String>,
}

/// Which note tools an MCP front end offers (design §5.2, §10.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Profile {
    /// Every client: read tools, note writes, review and undo.
    #[default]
    Default,
    /// A vacuum agent: read tools plus update, supersede, merge and triage, all joined to
    /// the batch.
    Vacuum {
        /// The open vacuum batch.
        batch: String,
    },
}

impl Profile {
    /// Whether the profile offers the tool.
    pub fn offers(&self, tool: &str) -> bool {
        let vacuum_only = matches!(tool, "memory_note_merge" | "memory_note_triage");
        match self {
            Self::Default => !vacuum_only,
            Self::Vacuum { .. } => {
                vacuum_only
                    || matches!(
                        tool,
                        "memory_search"
                            | "memory_show"
                            | "memory_pack"
                            | "memory_trace"
                            | "memory_status"
                            | "memory_note_list"
                            | "memory_note_update"
                            | "memory_note_supersede"
                    )
            }
        }
    }
}

struct Memory {
    backend: Backend,
    cwd: PathBuf,
    categories: Vec<String>,
    profile: Profile,
    /// Also send each result's data as MCP `structuredContent`. Hosts such as Claude Code show
    /// it to the model instead of the text, so it is off unless a tool or test asks for it.
    structured: bool,
}

/// Bounded attribution value from the environment or client info.
fn identity(value: Option<String>) -> Option<String> {
    value.map(|value| value.trim().to_owned()).filter(|value| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/@+-".contains(&b))
    })
}

/// Build the attribution hint from the process environment and MCP clientInfo.
fn author_hint(ctx: &RequestContext<RoleServer>) -> AuthorHint {
    let env = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| identity(std::env::var(name).ok()))
    };
    let client = ctx.peer.peer_info().and_then(|info| {
        identity(Some(format!(
            "{}/{}",
            info.client_info.name, info.client_info.version
        )))
    });
    AuthorHint {
        launch_id: env(&["AGENT_RUN_LAUNCH_ID"]),
        agent_id: env(&["AGENT_RUN_AGENT_ID", "AGENT_RUN_EXECUTION_ID"]),
        session_id: env(&[
            "AGENT_BRIDGE_SESSION_ID",
            "BRIDGE_SESSION_ID",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
        ]),
        client,
        model: None,
        batch: None,
    }
}

impl Memory {
    /// Prefer an explicit selection, then one unambiguous local root, then startup cwd.
    #[expect(
        deprecated,
        reason = "Honor roots for existing clients that negotiate root support"
    )]
    async fn dispatch(
        &self,
        ctx: RequestContext<RoleServer>,
        mut selection: Selection,
        cursor: Option<String>,
        method: Method,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if selection.workspace.is_none() && selection.cwd.is_none() {
            if ctx
                .peer
                .peer_info()
                .is_some_and(|p| p.capabilities.roots.is_some())
            {
                let roots =
                    tokio::time::timeout(Duration::from_millis(150), ctx.peer.list_roots()).await;
                if let Ok(Ok(response)) = roots {
                    let mut paths = response
                        .roots
                        .into_iter()
                        .filter_map(|root| url::Url::parse(&root.uri).ok())
                        .filter_map(|url| url.to_file_path().ok());
                    if let Some(first) = paths.next() {
                        if paths.next().is_some() {
                            return Err(ErrorData::invalid_params(
                                "multiple roots require an explicit workspace or cwd",
                                None,
                            ));
                        }
                        selection.cwd = Some(first);
                    }
                }
            }
            if selection.cwd.is_none() {
                selection.cwd = Some(self.cwd.clone());
            }
        }
        let request = Request {
            version: VERSION,
            selection,
            cursor,
            client: Some(PACKAGE_VERSION.into()),
            method,
        };
        let result = (self.backend)(request.clone()).await.and_then(|mut page| {
            let data = page.data.take();
            let failed = data
                .as_ref()
                .is_some_and(|data| data.get("error").is_some());
            let continuation = page
                .cursor
                .clone()
                .map(|cursor| {
                    let mut next = serde_json::to_value(&request.method)?;
                    let mut arguments = next
                        .get_mut("arguments")
                        .map(serde_json::Value::take)
                        .unwrap_or_else(|| serde_json::json!({}));
                    if let Some(fields) = arguments.as_object_mut() {
                        fields.retain(|_, value| !value.is_null());
                    }
                    arguments["cursor"] = cursor.into();
                    // Reuse the resolved workspace selection and every original tool argument.
                    if let Some(workspace) = &request.selection.workspace {
                        arguments["workspace"] = workspace.clone().into();
                    } else if let Some(cwd) = &request.selection.cwd {
                        arguments["cwd"] = serde_json::to_value(cwd)?;
                    }
                    Ok::<_, serde_json::Error>(arguments)
                })
                .transpose()?;
            let structured = match (data, continuation) {
                (None, None) => None,
                (data, next) => {
                    let mut value = match data {
                        Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map),
                        Some(other) => serde_json::json!({ "result": other }),
                        None => serde_json::json!({}),
                    };
                    if let Some(next) = next {
                        value["next_arguments"] = next;
                    }
                    Some(value)
                }
            };
            Ok((page.render()?, structured, failed))
        });
        Ok(match result {
            Ok((text, structured, failed)) => {
                let mut result = if failed {
                    CallToolResult::error(vec![ContentBlock::text(text)])
                } else {
                    CallToolResult::success(vec![ContentBlock::text(text)])
                };
                if self.structured {
                    result.structured_content = structured;
                }
                result
            }
            Err(error) => {
                eprintln!("agent-memory MCP request failed: {error:#}");
                CallToolResult::error(vec![ContentBlock::text(error_text(&error))])
            }
        })
    }
}

/// The safe text of a failed call: any [`Notice`] or [`Mismatch`] line first, then the
/// resident error's message.
pub fn error_text(error: &anyhow::Error) -> String {
    // `anyhow` downcasts reach context values and the wrapped error alike.
    let mut lines: Vec<String> = Vec::new();
    if let Some(notice) = error.downcast_ref::<Notice>() {
        lines.push(notice.to_string());
    }
    if let Some(mismatch) = error.downcast_ref::<Mismatch>() {
        lines.push(mismatch.to_string());
    }
    lines.dedup();
    match error.downcast_ref::<ResidentError>() {
        Some(resident) => lines.push(resident.to_string()),
        None if lines.is_empty() => lines.push(ResidentError::RequestFailed.to_string()),
        None => {}
    }
    lines.join("\n")
}

/// Check one facet's wire shape: a string or an object with a string query and optional
/// string hints.
fn valid_facet(item: &serde_json::Value) -> bool {
    match item {
        serde_json::Value::String(_) => true,
        serde_json::Value::Object(fields) => {
            fields
                .get("query")
                .is_some_and(serde_json::Value::is_string)
                && fields.iter().all(|(name, value)| {
                    matches!(name.as_str(), "query" | "repo" | "symbol")
                        && (value.is_string() || (name != "query" && value.is_null()))
                })
        }
        _ => false,
    }
}

fn category_schema(categories: &[String]) -> serde_json::Value {
    if categories.is_empty() {
        serde_json::json!({"type":"string"})
    } else {
        serde_json::json!({"type":"string","enum":categories})
    }
}

fn link_schema() -> serde_json::Value {
    serde_json::json!({"type":"array","maxItems":16,"items":{"type":"object","properties":{
        "kind":{"type":"string","description":"A kind the note's category accepts; see the tool description."},
        "target":{"type":"string","description":"repo@rev:path:A-B, repo@rev:path, symbol:<key>, repo@<sha>, repo:<glob>, ag-…, pool-… or note-N"}
    },"required":["kind","target"]}})
}

/// The `external_id` argument of the note write tools.
const EXTERNAL_ID_HELP: &str = "Tracker id of the issue or merge request the note records, such as AB-225 or !386 (≤64 bytes, no spaces). At most one live note of the workspace holds an id: a second is refused with the holder's note-N. memory_note_list external_id finds it exactly; update with an empty string clears it; supersede keeps it unless you pass another.";

/// Shared note properties of add, update and supersede.
fn note_properties(categories: &[String], add: bool) -> serde_json::Value {
    use serde_json::json;
    let mut properties = json!({
        "category": category_schema(categories),
        "title":{"type":"string","maxLength":120},
        "body":{"type":"string","description":"At most 4000 bytes, one claim per note; a document: Markdown up to 64 KB."},
        "labels":{"type":"array","maxItems":8,"items":{"type":"string"}},
        "links": link_schema(),
        "fields":{"type":"object","description":"Category fields. decision: status accepted|rejected|proposed, decided_by, decided_at, rationale, alternatives. convention: strength must|should. gotcha: symptom, trigger, workaround, severity low|med|high. howto: command, verified_at, verified_by, prereqs. todo (tech debt only; wishes and ideas are task/backlog): status open|done. task: status backlog|open|in_progress|blocked|done|cancelled (backlog = recorded idea or owner wish not yet decided; open = decided, waiting in the queue), priority p0-p3, assignee, parent (note-N of a task). fact: source_hint. document: doc_kind plan|research|analysis|review|spec, status draft|current|superseded, summary (≤300 chars)."},
        "state":{"type":"string","enum":["active","unverified"]},
        "repo":{"type":"string"},
        "external_id":{"type":"string","description":EXTERNAL_ID_HELP},
        "model":{"type":"string","description":"Your model name, for attribution."}
    });
    if !add && let Some(map) = properties.as_object_mut() {
        map.remove("model");
    }
    properties
}

/// The size limits, category fields and link kinds of a note, derived from the writer's
/// validation tables. One text for the add, update and supersede tools.
fn note_shape() -> String {
    format!(
        "Limits: {}. Category fields and link kinds (link kind: accepted target types): {}. \
         Target types: {}. {}.",
        agent_memory_core::notes::limits_help(),
        agent_memory_core::notes::shape_help().trim_end_matches('.'),
        agent_memory_core::notes::target_help(),
        agent_memory_core::notes::document_help()
    )
}

/// Construct the common selection schema and method-specific properties.
fn definition(
    name: &'static str,
    description: impl Into<Cow<'static, str>>,
    required: &[&str],
    extra: serde_json::Value,
) -> Tool {
    let mut properties = serde_json::Map::new();
    for field in ["workspace", "cwd", "cursor"] {
        properties.insert(field.into(), serde_json::json!({"type":"string"}));
    }
    if let serde_json::Value::Object(extra) = extra {
        properties.extend(extra);
    }
    let schema = serde_json::Map::from_iter([
        ("type".into(), serde_json::json!("object")),
        ("properties".into(), serde_json::Value::Object(properties)),
        ("required".into(), serde_json::json!(required)),
    ]);
    Tool::new(name, description, Arc::new(schema))
}

impl Memory {
    /// Every tool of the profile with its description and schema.
    fn tools(&self) -> Vec<Tool> {
        use serde_json::json;
        let tools = vec![
            definition(
                "memory_search",
                "Use this FIRST for any question about this project's code, docs, history or past decisions, before grep/rg or opening files: one call searches every repository of the workspace (code, docs, commits, Agent Run/Pool reports and agent notes) and returns the exact numbered source lines of the best matches plus the definitions of referenced constants and callees, usually enough to answer without reading files. Pass the whole question; add up to 3 facets naming its distinct parts (component, producer/consumer, exact symbol; optional repo/symbol hints). Notes from earlier agents (gotchas, conventions, decisions) appear among the results; a query that is exactly a tracker id (external_id such as AB-225) names the note holding it first. Search again only for a facet reported missing. Ref format repo@commit:path:A-B: repository, git commit of the indexed snapshot (short hash or base branch), file path from the repo root, lines A-B inclusive; the local file may differ, so read refs with memory_show/memory_pack, not as file paths.",
                &["query"],
                json!({
                    "query":{"type":"string"}, "k":{"type":"integer","minimum":1,"maximum":20,"default":5}, "graph":{"type":"boolean","default":true},
                    "facets":{"type":"array","maxItems":MAX_FACETS,"items":{"anyOf":[{"type":"string"},{"type":"object","properties":{"query":{"type":"string"},"repo":{"type":"string"},"symbol":{"type":"string"}},"required":["query"]}]}}
                }),
            ),
            definition(
                "memory_show",
                "Read one ref from a search result (repo@commit:path:A-B, note-N or a document section note-N#slug) instead of opening the file: default shows the focused evidence lines; full: the complete range (paged); query: only the matching lines inside it; links: the graph links of that code (callers, callees, routes, tests).",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "full":{"type":"boolean","default":false}, "links":{"type":"boolean","default":false}
                }),
            ),
            definition(
                "memory_pack",
                "Read several refs in ONE call instead of opening many files: pass every outstanding ref from search results with your query; it returns the decisive lines of each within a byte budget (default 6144, 3072 for one ref, max 8192). seen: ranges you already have are skipped. A reply with more pages ends in the line `Next cursor: <value>`: pass that value as cursor with the same arguments.",
                &["refs", "query"],
                json!({
                    "refs":{"type":"array","items":{"type":"string"}}, "query":{"type":"string"}, "budget":{"type":"integer","minimum":128,"default":DEFAULT_PACK_BYTES},
                    "seen":{"type":"array","items":{"type":"string"}}
                }),
            ),
            definition(
                "memory_trace",
                "Follow how code connects across files and repositories from a ref: who calls a function and what it calls, HTTP route to handler, RPC/MCP request to implementation, SQL to migration, config key to its readers, commit or agent report to the code it changed. Use it to answer \"where is this used / what does this reach\" without grepping; depth limits the hops.",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "depth":{"type":"integer","minimum":1,"maximum":6,"default":4}
                }),
            ),
            definition(
                "memory_status",
                "Report the workspace state, last build (contents, members, warnings) and note counts as compact text.",
                &[],
                json!({}),
            ),
            definition(
                "memory_brief",
                "Compact project memory brief for this session: all active conventions, top gotchas, tasks in progress and urgent open tasks, recent decisions, confirmed facts and the review queue size, within a byte budget (default 1800). Read it after a context reset or compaction. counts: true returns only the one-line task and review counts. Empty when the workspace has no notes.",
                &[],
                json!({
                    "budget":{"type":"integer","minimum":256,"maximum":16384,"default":1800},
                    "counts":{"type":"boolean","default":false}
                }),
            ),
            definition(
                "memory_note_add",
                format!(
                    "Save what the next agent would otherwise rediscover. Call it when you find non-obvious behaviour or a trap (gotcha), learn a fact about the project, make or receive a decision, follow a project rule (convention), verify a procedure (howto), notice tech debt (todo), record an owner wish or idea as a task with status backlog, or take on a work item (task, status open once decided) — and before you finish a task. One atomic claim per note; link the code with refs copied from memory_search. Secrets are redacted; exact duplicates are merged. Use state unverified when unsure. {shape}",
                    shape = note_shape()
                ),
                &["category", "title", "body"],
                note_properties(&self.categories, true),
            ),
            definition(
                "memory_note_update",
                format!(
                    "Refine the same claim of a note (wording, fields, labels, links, task status) as a new revision. Pass append to add a paragraph to the body without rewriting it (not with body). Re-anchor a STALE note by passing the current code ref in add_links: it replaces the broken link of the same kind on that file or symbol. Documents: section edits one heading's section. Use memory_note_supersede when the claim itself changed; accepted decisions must be superseded. {shape}",
                    shape = note_shape()
                ),
                &["id"],
                {
                    let mut properties = note_properties(&self.categories, false);
                    if let Some(map) = properties.as_object_mut() {
                        map.insert("id".into(), json!({"type":"string","description":"note-N"}));
                        for field in ["add_labels", "remove_links"] {
                            map.insert(
                                field.into(),
                                json!({"type":"array","items":{"type":"string"}}),
                            );
                        }
                        map.insert("add_links".into(), link_schema());
                        map.insert(
                            "append".into(),
                            json!({"type":"string","description":"A paragraph appended to the body after a blank line; the body must stay within 4000 bytes. Not with body."}),
                        );
                        map.insert(
                            "section".into(),
                            json!({"type":"string","description":"Document heading slug: body replaces that section's text (subsections included), append adds to its end."}),
                        );
                        map.insert("reason".into(), json!({"type":"string"}));
                        map.insert(
                            "expect_revision".into(),
                            json!({"type":"integer","minimum":1}),
                        );
                        map.remove("repo");
                    }
                    properties
                },
            ),
            definition(
                "memory_note_supersede",
                format!(
                    "Replace a note whose claim changed: creates a new note and marks the old one superseded (kept for history, out of search). {shape}",
                    shape = note_shape()
                ),
                &["id", "title", "body"],
                {
                    let mut properties = note_properties(&self.categories, false);
                    if let Some(map) = properties.as_object_mut() {
                        map.insert(
                            "id".into(),
                            json!({"type":"string","description":"note-N being replaced"}),
                        );
                        map.insert("reason".into(), json!({"type":"string"}));
                    }
                    properties
                },
            ),
            definition(
                "memory_note_list",
                "List notes of one category or all (limit 1–20 per page): filter by state (active default, unverified, stale, superseded, forgotten, all), status (decision/todo/task), assignee, parent task, label, author, repo, ref (anchored in a file or span), external_id (exact tracker id such as AB-225) or query. A reply with more pages ends in the line `Next cursor: <value>`: pass that value as cursor with the same arguments.",
                &[],
                json!({
                    "category": category_schema(&self.categories),
                    "state":{"type":"string","enum":["active","unverified","stale","superseded","forgotten","all"]},
                    "status":{"type":"string"}, "assignee":{"type":"string"}, "parent":{"type":"string"},
                    "label":{"type":"string"}, "author":{"type":"string"}, "repo":{"type":"string"},
                    "ref":{"type":"string"}, "query":{"type":"string"}, "since":{"type":"string","description":"YYYY-MM-DD"},
                    "external_id":{"type":"string","description":"Exact tracker id such as AB-225 (case-insensitive)."},
                    "sort":{"type":"string","enum":["updated","created","stale"]},
                    "limit":{"type":"integer","minimum":1,"maximum":20,"default":10}
                }),
            ),
            definition(
                "memory_note_forget",
                "Soft-delete a wrong or obsolete note with a reason. It leaves search and lists but stays in history; the owner can undo it.",
                &["id", "reason"],
                json!({"id":{"type":"string","description":"note-N"}, "reason":{"type":"string"}}),
            ),
            definition(
                "memory_note_review",
                "Record the owner's decision on a note, usually from the unverified queue: confirm (active and protected from vacuum changes), fix (new revision with title/body/fields/links, then confirm), reject (stays unverified with your reason; the vacuum may forget it) or delete (forget). Use only with the owner's decision.",
                &["id", "action"],
                json!({
                    "id":{"type":"string","description":"note-N"},
                    "action":{"type":"string","enum":["confirm","fix","reject","delete"]},
                    "title":{"type":"string","maxLength":120}, "body":{"type":"string"},
                    "fields":{"type":"object"}, "add_labels":{"type":"array","items":{"type":"string"}},
                    "add_links": link_schema(), "remove_links":{"type":"array","items":{"type":"string"}},
                    "reason":{"type":"string","description":"Required for reject and delete."}
                }),
            ),
            definition(
                "memory_note_undo",
                "Revert a batch (b-… from a write, vacuum or review result or the journal) or one journal entry. Entries changed later are skipped and reported. The undo is itself a batch and can be undone.",
                &[],
                json!({"batch":{"type":"string","description":"b-…"}, "journal_id":{"type":"integer","minimum":1}}),
            ),
            definition(
                "memory_note_merge",
                "Merge near-duplicate notes of one category into the survivor: it gets the given title and body plus the union of labels and links; the others become superseded by it. Confirmed notes cannot be merged.",
                &["survivor", "ids", "title", "body", "reason"],
                json!({
                    "survivor":{"type":"string","description":"note-N that stays"},
                    "ids":{"type":"array","minItems":1,"maxItems":10,"items":{"type":"string"}},
                    "title":{"type":"string","maxLength":120}, "body":{"type":"string"},
                    "reason":{"type":"string"}
                }),
            ),
            definition(
                "memory_note_triage",
                "Triage one note: move_unverified (doubtful: code contradicts it or provenance is thin), reanchor (replace a broken anchor with the current ref after checking the code), unstale (the code change does not affect the claim), forget (only exact duplicates, old superseded notes, old done todos, or notes rejected by a review).",
                &["id", "action", "reason"],
                json!({
                    "id":{"type":"string","description":"note-N"},
                    "action":{"type":"string","enum":["move_unverified","reanchor","unstale","forget"]},
                    "reason":{"type":"string"},
                    "link":{"type":"string","description":"reanchor: target of the link to replace; default the first broken anchor"},
                    "ref":{"type":"string","description":"reanchor: the current ref from memory_search or memory_show"}
                }),
            ),
        ];
        tools
            .into_iter()
            .filter(|tool| self.profile.offers(&tool.name))
            .collect()
    }
}

impl ServerHandler for Memory {
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        if !self.profile.offers(&request.name) {
            return Err(ErrorData::invalid_params(
                "This memory tool is not offered by this MCP profile.",
                None,
            ));
        }
        let mut value = serde_json::Value::Object(request.arguments.unwrap_or_default());
        let note_tool = request.name.starts_with("memory_note_");
        if note_tool && let Some(map) = value.as_object_mut() {
            // Attribution comes from the front end only.
            map.remove("author");
        }
        // Check wire shapes without including untrusted field contents in the error.
        for (field, kind) in [
            ("workspace", "string"),
            ("cwd", "string"),
            ("cursor", "string"),
            ("query", "string"),
            ("reference", "string"),
            ("full", "boolean"),
            ("counts", "boolean"),
            ("graph", "boolean"),
            ("cross_repo", "boolean"),
            ("links", "boolean"),
            ("refs", "array of strings"),
            ("seen", "array of strings"),
            (
                "facets",
                "list of at most 3 strings or {query, repo, symbol} objects",
            ),
            ("k", "nonnegative integer"),
            ("budget", "nonnegative integer"),
            ("depth", "nonnegative integer"),
        ] {
            if note_tool && !matches!(field, "workspace" | "cwd" | "cursor" | "query") {
                continue;
            }
            let Some(value) = value.get(field).filter(|value| !value.is_null()) else {
                continue;
            };
            let valid = match kind {
                "string" => value.is_string(),
                "boolean" => value.is_boolean(),
                "array of strings" => value
                    .as_array()
                    .is_some_and(|values| values.iter().all(serde_json::Value::is_string)),
                _ if field == "facets" => value.as_array().is_some_and(|items| {
                    items.len() <= MAX_FACETS && items.iter().all(valid_facet)
                }),
                _ if field == "budget" => value.as_u64().is_some(),
                _ => value.as_u64().is_some_and(|n| u32::try_from(n).is_ok()),
            };
            if !valid {
                return Err(ErrorData::invalid_params(
                    format!("Invalid {field}. Expected a {kind}."),
                    None,
                ));
            }
        }
        if request.name == "memory_note_list"
            && let Some(limit) = value.get("limit").filter(|item| !item.is_null())
            && !limit.as_u64().is_some_and(|n| (1..=20).contains(&n))
        {
            return Err(ErrorData::invalid_params(
                "Invalid limit. Choose 1 through 20 and use the next cursor with the same filters.",
                None,
            ));
        }
        let required = match request.name.as_ref() {
            "memory_search" => &["query"][..],
            "memory_show" | "memory_trace" => &["reference"][..],
            "memory_pack" => &["refs", "query"][..],
            "memory_note_add" => &["category", "title", "body"][..],
            "memory_note_update" => &["id"][..],
            "memory_note_supersede" => &["id", "title", "body"][..],
            "memory_note_forget" => &["id", "reason"][..],
            "memory_note_review" => &["id", "action"][..],
            "memory_note_merge" => &["survivor", "ids", "title", "body", "reason"][..],
            "memory_note_triage" => &["id", "action", "reason"][..],
            _ => &[][..],
        };
        if let Some(field) = required
            .iter()
            .find(|field| value.get(**field).is_none_or(serde_json::Value::is_null))
        {
            return Err(ErrorData::invalid_params(
                format!("Missing {field}. Supply it in the tool arguments."),
                None,
            ));
        }
        let invalid = |_| {
            ErrorData::invalid_params(
                "Arguments must match the memory tool schema. Use the field names listed by tools/list.",
                None,
            )
        };
        macro_rules! read {
            ($kind:ident,$args:ty) => {{
                let args: ToolArgs<$args> = serde_json::from_value(value).map_err(invalid)?;
                (args.selection, args.cursor, Method::$kind(args.request))
            }};
        }
        let (selection, cursor, method) = match request.name.as_ref() {
            "memory_search" => read!(Search, SearchArgs),
            "memory_show" => read!(Show, ShowArgs),
            "memory_pack" => read!(Pack, PackArgs),
            "memory_trace" => read!(Trace, TraceArgs),
            "memory_status" => {
                let args: StatusArgs = serde_json::from_value(value).map_err(invalid)?;
                (args.selection, args.cursor, Method::Status)
            }
            "memory_note_add" => read!(NoteAdd, NoteAddArgs),
            "memory_note_update" => read!(NoteUpdate, NoteUpdateArgs),
            "memory_note_supersede" => read!(NoteSupersede, NoteSupersedeArgs),
            "memory_note_list" => read!(NoteList, NoteListArgs),
            "memory_brief" => read!(Brief, BriefArgs),
            // `duplicates` stays a socket method of the CLI; no `memory_duplicates` tool.
            "memory_note_forget" => read!(NoteForget, NoteForgetArgs),
            "memory_note_review" => read!(NoteReview, NoteReviewArgs),
            "memory_note_undo" => read!(NoteUndo, NoteUndoArgs),
            "memory_note_merge" => read!(NoteMerge, NoteMergeArgs),
            "memory_note_triage" => read!(NoteTriage, NoteTriageArgs),
            _ => return Err(ErrorData::invalid_params("unknown memory tool", None)),
        };
        let mut method = method;
        if method.writes_notes() {
            let mut hint = author_hint(&ctx);
            if let Method::NoteAdd(NoteAddArgs { model, .. })
            | Method::NoteUpdate(NoteUpdateArgs { model, .. })
            | Method::NoteSupersede(NoteSupersedeArgs {
                note: NoteSupersedeBody { model, .. },
                ..
            }) = &method
            {
                hint.model = identity(model.clone());
            }
            if let Profile::Vacuum { batch } = &self.profile {
                hint.batch = Some(batch.clone());
            }
            method.set_author(hint);
        }
        self.dispatch(ctx, selection, cursor, method)
            .await
            .map(Into::into)
    }

    fn get_info(&self) -> ServerConfig {
        let server = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        if matches!(self.profile, Profile::Vacuum { .. }) {
            return server.with_instructions(
                "Agent-memory vacuum profile: tidy the notes named in your brief with memory_note_merge, memory_note_triage, memory_note_update and memory_note_supersede. Every change needs a reason and counts against the batch budget. Check code with memory_show before re-anchoring. When in doubt, move the note to unverified with a reason.",
            );
        }
        server.with_instructions(
            "Agent-memory is the project's indexed memory: code of every repository, docs, commits, Agent Run/Pool work history and notes left by earlier agents (conventions, gotchas, decisions, tasks). Start every question about the project with memory_search before grep/rg or reading files: it is faster, spans all repositories and shows the exact lines. Answer from the shown lines, batch remaining refs in one memory_pack, use memory_trace for callers/callees and cross-repo links, and search again only for a missing facet. After a context reset read memory_brief. Record what you learn (gotchas, facts, decisions, conventions, todos, tasks) with memory_note_add before finishing. Select a workspace explicitly when you have multiple roots.",
        )
    }
}

/// Run MCP over stdio with protocol-only stdout.
pub async fn serve(backend: Backend, cwd: PathBuf) -> Result<()> {
    serve_with_categories(backend, cwd, Vec::new()).await
}

/// Run MCP over stdio, advertising the note categories in the tool schemas.
pub async fn serve_with_categories(
    backend: Backend,
    cwd: PathBuf,
    categories: Vec<String>,
) -> Result<()> {
    serve_with_profile(backend, cwd, categories, Profile::Default, false).await
}

/// Run MCP over stdio with the note tools of `profile`. Replies are text only unless
/// `structured` also asks for `structuredContent`.
pub async fn serve_with_profile(
    backend: Backend,
    cwd: PathBuf,
    categories: Vec<String>,
    profile: Profile,
    structured: bool,
) -> Result<()> {
    let server = Memory {
        backend,
        cwd,
        categories,
        profile,
        structured,
    }
    .serve(rmcp::transport::stdio())
    .await?;
    server.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    /// The cursor line is separate, last and stable whatever the text ends with.
    #[test]
    fn next_cursor_line_is_separate_and_last() -> Result<()> {
        for text in ["Notes · 1-2 of 3 · ws", "Notes · 1-2 of 3 · ws\n", ""] {
            let page = Page {
                text: text.into(),
                cursor: Some("o2".into()),
                data: None,
            }
            .render()?;
            assert!(page.ends_with("\nNext cursor: o2\n"), "{page:?}");
            let lines: Vec<&str> = page.lines().collect();
            assert_eq!(lines.last(), Some(&"Next cursor: o2"));
            assert_eq!(lines.iter().filter(|l| **l == "Next cursor: o2").count(), 1);
        }
        let last = Page {
            text: "Notes · 3-3 of 3 · ws\n".into(),
            cursor: None,
            data: None,
        }
        .render()?;
        assert_eq!(last, "Notes · 3-3 of 3 · ws\n");
        Ok(())
    }

    /// The version handshake stays wire compatible both ways: an old client reads a new
    /// result page (unknown `service` ignored) and a new client reads an old one; an old
    /// request without `client` parses; `Response` itself still rejects unknown fields.
    #[test]
    fn version_handshake_is_wire_compatible() -> Result<()> {
        #[derive(Deserialize)]
        struct OldPage {
            text: String,
            #[allow(dead_code)]
            cursor: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct OldResponse {
            #[allow(dead_code)]
            version: u32,
            result: Option<OldPage>,
            #[allow(dead_code)]
            error: Option<String>,
        }
        let new = Response {
            version: VERSION,
            result: Some(ResultPage {
                page: Page {
                    text: "ok\n".into(),
                    cursor: None,
                    data: Some(serde_json::json!({"n": 1})),
                },
                service: Some(PACKAGE_VERSION.into()),
            }),
            error: None,
        };
        let wire = serde_json::to_string(&new)?;
        assert!(
            wire.contains(&format!("\"service\":\"{PACKAGE_VERSION}\"")),
            "{wire}"
        );
        let old: OldResponse = serde_json::from_str(&wire)?;
        assert_eq!(old.result.map(|page| page.text).as_deref(), Some("ok\n"));
        let from_old: Response =
            serde_json::from_str(r#"{"version":1,"result":{"text":"ok","cursor":null}}"#)?;
        let page = from_old.result.context("result")?;
        assert_eq!((page.page.text.as_str(), page.service), ("ok", None));
        assert!(
            serde_json::from_str::<Response>(r#"{"version":1,"error":"x","extra":1}"#).is_err()
        );
        let old_request: Request = serde_json::from_str(
            r#"{"version":1,"selection":{},"cursor":null,"method":"status"}"#,
        )?;
        assert_eq!(old_request.client, None);
        let request = Request {
            version: VERSION,
            selection: Selection::default(),
            cursor: None,
            client: Some(PACKAGE_VERSION.into()),
            method: Method::Status,
        };
        let wire = serde_json::to_value(&request)?;
        assert_eq!(wire["client"], PACKAGE_VERSION);
        assert_eq!(wire["method"], "status");
        // A note write with the new argument still parses as the old shape would.
        let add: Method = serde_json::from_value(serde_json::json!({
            "method": "note_add",
            "arguments": {"category": "task", "title": "t", "body": "b", "external_id": "AB-225"}
        }))?;
        let Method::NoteAdd(args) = add else {
            anyhow::bail!("wrong method");
        };
        assert_eq!(args.external_id.as_deref(), Some("AB-225"));
        Ok(())
    }

    /// A mismatch names the outdated side and what to restart; equal versions say nothing.
    #[test]
    fn mismatch_notices_name_the_outdated_side() -> Result<()> {
        assert_eq!(Mismatch::check("0.8.11", Some("0.8.11")), None);
        let old_client = Mismatch::check("0.8.11", Some("0.8.12")).context("mismatch")?;
        assert_eq!(
            old_client.to_string(),
            "agent-memory MCP is outdated (client 0.8.11, service 0.8.12): restart the MCP server or the session"
        );
        let old_service = Mismatch::check("0.8.12", Some("0.8.11")).context("mismatch")?;
        assert_eq!(
            old_service.to_string(),
            "agent-memory service is outdated (client 0.8.12, service 0.8.11): restart the agent-memory service, then retry"
        );
        let unknown = Mismatch::check("0.8.11", None).context("mismatch")?;
        assert!(unknown.to_string().contains("service older than 0.8.11"));
        assert!(Mismatch::check("0.8.9", Some("0.8.10")).is_some_and(|m| m.client_outdated()));
        let protocol = Mismatch::Protocol {
            client: 1,
            service: 2,
        };
        assert!(
            protocol.to_string().starts_with(
                "agent-memory MCP is outdated (client protocol 1, service protocol 2)"
            )
        );
        // Errors carry the notice before the resident's message.
        let error = anyhow::Error::from(ResidentError::NotesUnavailable)
            .context(Notice("Read-only fallback: socket unreachable".into()));
        let text = error_text(&error);
        assert!(
            text.starts_with("Read-only fallback: socket unreachable\nNote writes need"),
            "{text}"
        );
        let error = anyhow::Error::from(ResidentError::Busy).context(old_client.clone());
        assert_eq!(
            error_text(&error),
            format!("{old_client}\n{}", ResidentError::Busy)
        );
        assert_eq!(
            error_text(&anyhow::anyhow!("boom")),
            ResidentError::RequestFailed.to_string()
        );
        Ok(())
    }

    /// A notice goes first and the page stays within the budget with its cursor line last.
    #[test]
    fn notices_fit_the_text_budget() -> Result<()> {
        let page = Page {
            text: "a\nb\n".into(),
            cursor: None,
            data: None,
        }
        .with_notice("NOTICE\n");
        assert_eq!(page.text, "NOTICE\na\nb\n");
        let line = format!("{}\n", "x".repeat(99));
        let full = Page {
            text: line.repeat(MAX_TEXT / 100),
            cursor: Some("o9".into()),
            data: None,
        }
        .with_notice("agent-memory MCP is outdated (client 0.8.11, service 0.8.12): restart the MCP server or the session")
        .render()?;
        assert!(full.len() <= MAX_TEXT, "{}", full.len());
        assert!(full.starts_with("agent-memory MCP is outdated"));
        assert!(full.ends_with("\nNext cursor: o9\n"));
        Ok(())
    }

    /// Facets accept a bare string or an object with hints, and reject other shapes.
    #[test]
    fn facet_wire_shapes() -> Result<()> {
        let args: SearchArgs = serde_json::from_value(serde_json::json!({
            "query": "Why does the pool stall?",
            "facets": ["stall threshold", {"query": "outbox tick", "repo": "agent-pool"}]
        }))?;
        let facets = args.facets.unwrap_or_default();
        assert_eq!(facets[0].query, "stall threshold");
        assert_eq!(facets[1].repo.as_deref(), Some("agent-pool"));
        assert!(valid_facet(
            &serde_json::json!({"query": "x", "symbol": "LIMIT"})
        ));
        assert!(!valid_facet(&serde_json::json!({"repo": "agent-pool"})));
        assert!(!valid_facet(&serde_json::json!({"query": "x", "extra": 1})));
        assert!(!valid_facet(&serde_json::json!(3)));
        let round_trip = serde_json::to_value(&facets[1])?;
        assert_eq!(
            round_trip,
            serde_json::json!({"query": "outbox tick", "repo": "agent-pool"})
        );
        Ok(())
    }
    /// Note methods travel as tagged resident methods; supersede flattens the replacement,
    /// and only the front end's hint becomes the author.
    #[test]
    fn note_method_wire_shapes() -> Result<()> {
        let mut method: Method = serde_json::from_value(serde_json::json!({
            "method": "note_supersede",
            "arguments": {"id": "note-3", "title": "New claim", "body": "Why it changed.",
                          "reason": "measured", "fields": {"status": "accepted"}}
        }))?;
        assert!(method.writes_notes());
        method.set_author(AuthorHint {
            session_id: Some("s-1".into()),
            ..AuthorHint::default()
        });
        let Method::NoteSupersede(args) = &method else {
            anyhow::bail!("wrong method");
        };
        assert_eq!(args.id, "note-3");
        assert_eq!(args.note.title, "New claim");
        assert_eq!(args.reason.as_deref(), Some("measured"));
        assert_eq!(
            args.note
                .author
                .as_ref()
                .and_then(|a| a.session_id.as_deref()),
            Some("s-1")
        );
        let wire = serde_json::to_value(&method)?;
        assert_eq!(wire["method"], "note_supersede");
        assert_eq!(wire["arguments"]["title"], "New claim");
        let list: Method = serde_json::from_value(serde_json::json!({
            "method": "note_list", "arguments": {"category": "task", "status": "blocked", "ref": "r@main:a.rs"}
        }))?;
        let Method::NoteList(filters) = &list else {
            anyhow::bail!("wrong method");
        };
        assert!(!list.writes_notes());
        assert_eq!(filters.reference.as_deref(), Some("r@main:a.rs"));
        assert_eq!(filters.status.as_deref(), Some("blocked"));
        Ok(())
    }

    /// Vacuum tools exist only in the vacuum profile; review and undo only outside it.
    /// Curation methods carry the hint, and the CLI-only methods are note writes.
    #[test]
    fn profiles_and_curation_wire_shapes() -> Result<()> {
        let vacuum = Profile::Vacuum {
            batch: "b-1".into(),
        };
        for tool in ["memory_note_merge", "memory_note_triage"] {
            assert!(vacuum.offers(tool) && !Profile::Default.offers(tool));
        }
        for tool in [
            "memory_note_add",
            "memory_note_forget",
            "memory_note_undo",
            "memory_note_review",
        ] {
            assert!(!vacuum.offers(tool) && Profile::Default.offers(tool));
        }
        assert!(vacuum.offers("memory_note_update") && vacuum.offers("memory_search"));
        let mut triage: Method = serde_json::from_value(serde_json::json!({
            "method": "note_triage",
            "arguments": {"id": "note-4", "action": "reanchor", "reason": "moved", "ref": "r@main:a.rs:1-4"}
        }))?;
        triage.set_author(AuthorHint {
            batch: Some("b-1".into()),
            ..AuthorHint::default()
        });
        let Method::NoteTriage(args) = &triage else {
            anyhow::bail!("wrong method");
        };
        assert_eq!(args.reference.as_deref(), Some("r@main:a.rs:1-4"));
        assert_eq!(
            args.author.as_ref().and_then(|a| a.batch.as_deref()),
            Some("b-1")
        );
        let wire = serde_json::to_value(&triage)?;
        assert_eq!(wire["arguments"]["ref"], "r@main:a.rs:1-4");
        assert_eq!(wire["arguments"]["author"]["batch"], "b-1");
        let vacuum: Method = serde_json::from_value(serde_json::json!({
            "method": "note_vacuum", "arguments": {"action": "apply"}
        }))?;
        assert!(vacuum.writes_notes() && vacuum.is_note_method());
        let digest: Method = serde_json::from_value(
            serde_json::json!({"method": "review_digest", "arguments": {}}),
        )?;
        assert!(matches!(
            digest,
            Method::ReviewDigest(ReviewDigestArgs { ack: None })
        ));
        Ok(())
    }

    /// The note tools derive their limits, fields and link kinds from the writer's tables,
    /// state them once, and tell the model how to follow the cursor line.
    #[test]
    fn note_tool_descriptions_name_limits_fields_links_and_cursor() -> Result<()> {
        let shape = note_shape();
        for part in [
            "Limits: title ≤120 chars, body ≤4000 bytes (document ≤65536), labels ≤8, links ≤16.",
            "document: doc_kind=plan|research|analysis|review|spec (required)",
            "summary (required, ≤300 chars)",
            "[text](mem:note-N), mem:note-N#section",
            "Section slug: heading lowercased, spaces to -, punctuation dropped.",
            "decided_by=owner|orchestrator|agent",
            "severity=low|med|high",
            "priority=p0|p1|p2|p3",
            "links triggered_by(code|symbol) fixed_by(commit) seen_in(report) see(note|code|file)",
            "decided_in(report|pool|code|file)",
            "see(note|code|file). Target types: code repo@rev:path:A-B · file repo@rev:path",
        ] {
            assert!(shape.contains(part), "{part}\n{shape}");
        }
        let tools = Memory {
            cwd: PathBuf::new(),
            categories: Vec::new(),
            profile: Profile::Default,
            structured: false,
            backend: Arc::new(|_| unreachable!()),
        }
        .tools();
        let description = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref().map(str::to_owned))
        };
        for name in [
            "memory_note_add",
            "memory_note_update",
            "memory_note_supersede",
        ] {
            let text = description(name).context(name)?;
            assert!(text.contains(&shape), "{name}: {text}");
            assert_eq!(text.matches("Limits:").count(), 1, "{name}: {text}");
            assert!(text.len() < 3600, "{name}: {} bytes", text.len());
        }
        // Agents pay for every word: the whole note tool set stays within a budget.
        let total: usize = tools
            .iter()
            .map(|tool| {
                tool.description.as_deref().map_or(0, str::len)
                    + serde_json::to_string(&tool.input_schema).map_or(0, |s| s.len())
            })
            .sum();
        assert!(total < 22_000, "all tools: {total} bytes");
        assert!(
            tools.iter().all(|tool| !tool.name.contains("document")),
            "no new tools for documents"
        );
        let update = tools
            .iter()
            .find(|tool| tool.name == "memory_note_update")
            .context("update")?;
        assert!(
            update.input_schema["properties"]["section"]["description"]
                .as_str()
                .is_some_and(|text| text.contains("heading slug")),
            "section argument"
        );
        assert!(
            description("memory_show")
                .context("show")?
                .contains("note-N#slug")
        );
        assert!(
            !description("memory_note_list")
                .context("list")?
                .contains("Limits:")
        );
        for name in ["memory_note_list", "memory_pack"] {
            assert!(
                description(name)
                    .context(name)?
                    .contains("ends in the line `Next cursor: <value>`: pass that value as cursor"),
                "{name}"
            );
        }
        Ok(())
    }

    /// Document reads are read-only note-lane socket methods with a larger reply frame;
    /// they are not MCP tools. `memory_note_update` carries `section`.
    #[test]
    fn document_wire_shapes() -> Result<()> {
        for (wire, limit) in [
            (
                serde_json::json!({"method": "document_list", "arguments": {"kind": "plan", "label": "x"}}),
                MAX_FRAME,
            ),
            (
                serde_json::json!({"method": "document_get", "arguments": {"id": "note-3"}}),
                MAX_DOCUMENT_FRAME,
            ),
            (
                serde_json::json!({"method": "document_revision", "arguments": {"id": "note-3", "revision": 2}}),
                MAX_DOCUMENT_FRAME,
            ),
        ] {
            let method: Method = serde_json::from_value(wire.clone())?;
            assert!(method.is_note_method() && !method.writes_notes(), "{wire}");
            assert_eq!(method.reply_limit(), limit);
            assert_eq!(serde_json::to_value(&method)?, wire);
        }
        let update: Method = serde_json::from_value(serde_json::json!({
            "method": "note_update", "arguments": {"id": "note-3", "section": "risks", "append": "x"}
        }))?;
        let Method::NoteUpdate(args) = update else {
            anyhow::bail!("wrong method");
        };
        assert_eq!(args.section.as_deref(), Some("risks"));
        Ok(())
    }

    /// The brief is a read-only note-lane method with optional budget and counts.
    #[test]
    fn brief_wire_shape() -> Result<()> {
        let brief: Method = serde_json::from_value(serde_json::json!({
            "method": "brief", "arguments": {"budget": 900, "counts": true}
        }))?;
        assert!(!brief.writes_notes() && brief.is_note_method());
        assert_eq!(
            serde_json::to_value(&brief)?,
            serde_json::json!({"method":"brief","arguments":{"budget":900,"counts":true}})
        );
        let bare: Method =
            serde_json::from_value(serde_json::json!({"method": "brief", "arguments": {}}))?;
        let Method::Brief(args) = bare else {
            anyhow::bail!("wrong method");
        };
        assert_eq!(args, BriefArgs::default());
        assert!(Profile::Default.offers("memory_brief"));
        Ok(())
    }

    /// The duplicates report is a read method of the index lane, not a note method.
    #[test]
    fn duplicates_wire_shape() -> Result<()> {
        let method: Method = serde_json::from_value(serde_json::json!({
            "method": "duplicates", "arguments": {"min_lines": 12, "cross_repo": true}
        }))?;
        assert!(!method.writes_notes() && !method.is_note_method());
        assert_eq!(
            serde_json::to_value(&method)?,
            serde_json::json!({"method":"duplicates","arguments":{"min_lines":12,"cross_repo":true}})
        );
        let bare: Method =
            serde_json::from_value(serde_json::json!({"method": "duplicates", "arguments": {}}))?;
        assert!(matches!(bare, Method::Duplicates(_)));
        Ok(())
    }

    /// The Hub's duplicate methods are socket methods of the read lane, never note methods.
    #[test]
    fn duplicate_view_wire_shapes() -> Result<()> {
        for (wire, expected) in [
            (
                serde_json::json!({"method": "duplicate_summary", "arguments": {"history": 10}}),
                "summary",
            ),
            (
                serde_json::json!({"method": "duplicate_candidates", "arguments": {"corpus": "docs", "limit": 50}}),
                "candidates",
            ),
            (
                serde_json::json!({"method": "duplicate_check_start", "arguments": {"corpus": "code"}}),
                "start",
            ),
            (
                serde_json::json!({"method": "duplicate_check", "arguments": {"label": "near_copy"}}),
                "check",
            ),
        ] {
            let method: Method = serde_json::from_value(wire.clone())?;
            assert!(!method.writes_notes() && !method.is_note_method());
            let kind = match &method {
                Method::DuplicateSummary(args) => {
                    assert_eq!(args.history, Some(10));
                    "summary"
                }
                Method::DuplicateCandidates(args) => {
                    assert_eq!(args.corpus, Some(DuplicateCorpus::Docs));
                    "candidates"
                }
                Method::DuplicateCheckStart(_) => "start",
                Method::DuplicateCheck(args) => {
                    assert_eq!(args.label.as_deref(), Some("near_copy"));
                    "check"
                }
                _ => "other",
            };
            assert_eq!(kind, expected);
            assert_eq!(serde_json::to_value(&method)?, wire);
        }
        assert!(
            serde_json::from_value::<Method>(serde_json::json!({
                "method": "duplicate_candidates", "arguments": {"corpus": "sql"}
            }))
            .is_err()
        );
        Ok(())
    }

    /// The Hub's workspace list is an argument-free socket method of the index lane with
    /// the exact v1 request shape, and no MCP tool or profile offers it.
    #[test]
    fn workspace_list_wire_shape() -> Result<()> {
        let wire = serde_json::json!({"version": 1, "method": "workspace_list", "selection": {}});
        let request: Request = serde_json::from_value(wire)?;
        assert_eq!(request.version, VERSION);
        assert!(matches!(request.method, Method::WorkspaceList));
        assert!(request.cursor.is_none() && request.client.is_none());
        assert!(request.selection.workspace.is_none() && request.selection.cwd.is_none());
        let method = &request.method;
        assert!(!method.writes_notes() && !method.is_note_method());
        assert_eq!(method.reply_limit(), MAX_FRAME);
        assert_eq!(
            serde_json::to_value(method)?,
            serde_json::json!({"method": "workspace_list"})
        );
        // A selection is optional on the wire.
        let bare: Request =
            serde_json::from_value(serde_json::json!({"version": 1, "method": "workspace_list"}))?;
        assert!(matches!(bare.method, Method::WorkspaceList));
        // No MCP tool lists workspaces or manages their settings, whatever the profile.
        for profile in [
            Profile::Default,
            Profile::Vacuum {
                batch: "b-1".into(),
            },
        ] {
            let tools = Memory {
                cwd: PathBuf::new(),
                categories: Vec::new(),
                profile,
                structured: false,
                backend: Arc::new(|_| unreachable!()),
            }
            .tools();
            assert!(!tools.is_empty());
            assert!(
                tools.iter().all(|tool| !tool.name.contains("workspace")),
                "{:?}",
                tools.iter().map(|tool| &tool.name).collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    /// The Hub transports settings arguments on the v1 socket and can decode safe errors.
    #[test]
    fn workspace_settings_wire_shape() -> Result<()> {
        let arguments = serde_json::json!({"action": "migrate", "revision": "2", "hours": 24});
        let request: Request = serde_json::from_value(serde_json::json!({
            "version": VERSION,
            "method": "workspace_settings",
            "selection": {"workspace": "alpha"},
            "arguments": arguments,
        }))?;
        assert_eq!(request.selection.workspace.as_deref(), Some("alpha"));
        assert!(request.selection.cwd.is_none());
        assert!(matches!(&request.method, Method::WorkspaceSettings(args) if args == &arguments));
        assert!(!request.method.is_note_method());
        assert_eq!(request.method.reply_limit(), MAX_FRAME);
        assert_eq!(
            serde_json::to_value(&request.method)?,
            serde_json::json!({"method": "workspace_settings", "arguments": arguments})
        );
        for code in [
            "invalid_settings",
            "settings_conflict",
            "settings_unavailable",
        ] {
            assert_eq!(ResidentError::from_code(code).code(), code);
        }
        Ok(())
    }
}
