//! MCP transport and the authenticated version-one Agent Memory socket contract.

mod checkpoint;
pub mod replay;
pub mod spaces_v1;

pub use checkpoint::{
    CheckpointDraft, CheckpointEvent, CheckpointGetArgs, CheckpointLink, CheckpointLinkKind,
    CheckpointRun, CheckpointSaveArgs, has_v1_checkpoint_fields,
};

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

/// Maximum bytes in one response frame, except extended detail reads.
pub const MAX_FRAME: usize = 65_536;
/// Maximum bytes in one request frame and in an extended detail response, allowing a full
/// 64 KiB Markdown body or a page of structured note details with JSON escaping. An older resident reads at most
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

/// A soft location preference shared by search, pack and trace.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeArgs {
    /// Exact workspace repository name.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<String>,
    /// A repository-relative path prefix or glob.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub path: Option<String>,
}

/// Permit omission through the field default while rejecting explicit null.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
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
    /// Prefer relevant evidence at this location across the whole question.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<ScopeArgs>,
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
/// Maximum refs rendered together under a single workspace snapshot.
pub const MAX_SHOW_BATCH_REFS: usize = 24;
/// Maximum text-only batch payload, with room for its summary and continuation.
pub const SHOW_BATCH_INLINE_BYTES: usize = MAX_TEXT - 512;
/// Maximum batch payload when the client supports structured content.
pub const SHOW_BATCH_MAX_BYTES: usize = 128 * 1024;

/// Ordered reference reads. A budget applies across all refs, in UTF-8 bytes.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShowBatchArgs {
    /// Note IDs, section refs and ordinary show refs in the desired order.
    pub refs: Vec<String>,
    /// Requested byte budget. The default is 6 KiB.
    pub budget: Option<u64>,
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
    /// Prefer relevant windows at this location.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<ScopeArgs>,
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
    /// Prefer paths that reach this location.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<ScopeArgs>,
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

/// One requested legacy note link. A link target uses the general-space rules.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "NoteLinkInput")]
pub struct NoteLink {
    /// Link kind from the category's vocabulary.
    pub kind: String,
    /// Memory ref of the target.
    pub target: String,
}

/// Preserve both legacy link representations and inspect object extensions before
/// the typed link discards them.
#[derive(Deserialize)]
#[serde(untagged)]
enum NoteLinkInput {
    Object {
        kind: String,
        target: String,
        #[serde(flatten)]
        extra: serde_json::Map<String, serde_json::Value>,
    },
    Positional(String, String),
}

impl TryFrom<NoteLinkInput> for NoteLink {
    type Error = &'static str;

    /// Reject v1 selectors on a legacy link, even when its surrounding note was
    /// decoded from a positional argument list.
    fn try_from(input: NoteLinkInput) -> Result<Self, Self::Error> {
        match input {
            NoteLinkInput::Object {
                kind,
                target,
                extra,
            } => {
                if has_space_selector(&serde_json::Value::Object(extra)) {
                    return Err("space selection requires the memory v1 integration tools");
                }
                Ok(Self { kind, target })
            }
            NoteLinkInput::Positional(kind, target) => Ok(Self { kind, target }),
        }
    }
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
    /// Note state: active (default), unverified, superseded, forgotten, live, needs_recheck or all.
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

/// A keyed item in a batch, carrying the ordinary add or update arguments.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "T: serde::de::DeserializeOwned")
)]
pub struct NoteBatchItem<T> {
    /// Caller-provided correlation key, unique in the batch.
    pub key: String,
    /// Single-note arguments. Workspace and attribution are batch-level only.
    #[serde(deserialize_with = "batch_item_note")]
    pub note: T,
}

/// Refuse per-item selection or authority on both MCP and raw socket requests.
fn batch_item_note<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if has_space_selection(&value)
        || ["workspace", "cwd", "cursor", "author"]
            .iter()
            .any(|field| value.get(*field).is_some())
    {
        return Err(serde::de::Error::custom(
            "batch item carries a selection, cursor or author",
        ));
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

/// One atomic workspace write, or its rollback-only preview.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(bound(deserialize = "T: serde::de::DeserializeOwned"))]
pub struct NoteBatchArgs<T> {
    /// Durable retry key scoped to the workspace and caller.
    pub idempotency_key: String,
    /// Preview validation and quota results without committing any notes or receipt.
    #[serde(default)]
    pub dry_run: bool,
    /// Ordered mutation inputs.
    pub items: Vec<NoteBatchItem<T>>,
    /// Attribution supplied by the MCP front end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorHint>,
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
    /// Exclude documents before counting and paging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_only: Option<bool>,
    /// Include structured details of each listed note. Does not expand document bodies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_detail: Option<bool>,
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
    /// `updated` (default), `created`, `stale` or `priority` (p0–p3 then unset, newest first;
    /// the default for `category: task`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Structured experiment selection and local comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<agent_memory_core::notes::experiment::Filter>,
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
    /// Read only the non-document queue for display. Cannot acknowledge a notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_only: Option<bool>,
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
    /// Explicit focus, within the selected workspace. A task may also reference an experiment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Member repository name to focus, independent of the caller's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Literal repository-relative file or directory prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Free phrase that names the task: the brief shows the notes relevant to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Files of the task: repository-relative, `repo:path` or absolute.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Answer a task focus with the page of that task. Set by the explicit front ends
    /// through [`BriefArgs::ask_task_page`]; hooks and Bridge pull leave it unset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub task_page: bool,
}

impl BriefArgs {
    /// Whether the brief is asked for a phrase or files.
    pub fn by_topic(&self) -> bool {
        self.query
            .as_deref()
            .is_some_and(|query| !query.trim().is_empty())
            || !self.files.is_empty()
    }

    /// Mark an explicit request that names a task and no phrase or files, so that it is
    /// answered with the page of that task.
    pub fn ask_task_page(&mut self) {
        self.task_page = self.task.is_some() && self.counts != Some(true) && !self.by_topic();
    }
}

/// Say plainly in the answer of an explicit brief when the requested focus did not reach it.
/// An older resident ignores argument fields it does not know and answers with the general
/// brief, so the client checks what came back. Automatic delivery does not use this.
pub fn state_focus(args: &BriefArgs, page: &mut Page) {
    let scoped = args.task.is_some() || args.repo.is_some() || args.path.is_some();
    if args.counts == Some(true) || !(args.by_topic() || scoped) {
        return;
    }
    if page.text.is_empty() {
        page.text = "No notes to brief here: none are recorded, or notes are disabled.\n".into();
        return;
    }
    let data = page.data.as_ref();
    if data.is_some_and(|data| data.get("focus").is_some_and(|focus| !focus.is_null())) {
        return;
    }
    let notice = if data.is_some_and(|data| data.get("overview").is_some()) {
        "Focus NOT applied: this directory spans several workspaces. Pass a workspace."
    } else if args.by_topic() {
        "Focus by phrase or files NOT applied: the memory service is older than this client \
         (restart it after an upgrade). The text below ignores them."
    } else if args.task_page {
        "Task brief NOT available: the memory service is older than this client (restart it \
         after an upgrade). The text below is its earlier answer."
    } else if data.is_some_and(|data| {
        ["Required context", "Task focus"]
            .iter()
            .any(|name| data["sections"].get(name).is_some())
    }) {
        return;
    } else {
        "No note matched the focus; this is the general brief."
    };
    page.text.insert_str(0, &format!("{notice}\n"));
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

/// A start may combine both sets. Candidate reads still require one set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DuplicateCheckCorpus {
    /// Production code only.
    #[default]
    Code,
    /// Documents only.
    Docs,
    /// One persisted check with separate code and document rubrics.
    All,
}

/// Arguments of the socket method `duplicate_check_start`: label the semantic candidates
/// with one Agent Run job. Not an MCP tool.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DuplicateCheckStartArgs {
    /// `code` (default), `docs` or `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus: Option<DuplicateCheckCorpus>,
    /// Candidate pairs per corpus to label, most similar first, 1 through 600 (default 300).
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
    /// Several full references in order under one response budget.
    ShowBatch(ShowBatchArgs),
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
    /// Add several notes atomically in one workspace.
    NoteAddBatch(NoteBatchArgs<NoteAddArgs>),
    /// Update several notes atomically with mandatory revision checks.
    NoteUpdateBatch(NoteBatchArgs<NoteUpdateArgs>),
    /// Replace a note with a new one.
    NoteSupersede(NoteSupersedeArgs),
    /// List notes.
    NoteList(NoteListArgs),
    /// The project memory brief. Reads `notes.sqlite` only.
    Brief(BriefArgs),
    /// [`Method::Brief`] without any write: a notes store of an older schema fails with
    /// [`ResidentError::NotesUpgrade`] instead of being upgraded. A separate method, so a
    /// resident that predates it refuses the request rather than answering with a possibly
    /// writing [`Method::Brief`]. Never exposed through MCP.
    BriefRead(BriefArgs),
    /// The workspace that serves the selected directory and the member repository containing
    /// it, as `data: {"workspace": name, "repo": name?}`. Answered from the served list
    /// without opening any store, so nothing is written: [`Method::Status`] may upgrade a
    /// notes store. A resident that predates it refuses the request. Never exposed through MCP.
    Locate,
    /// Restore one checkpoint with current workspace evidence.
    CheckpointGet(CheckpointGetArgs),
    /// Save a revision of a task checkpoint.
    CheckpointSave(CheckpointSaveArgs),
    /// Capture checkpoint metadata for the live socket peer. Hook-only.
    CheckpointLifecycle(CheckpointEvent),
    /// The `SessionStart` restore text of [`Method::CheckpointLifecycle`] without any write.
    /// A separate method, so a resident that predates it refuses the request rather than
    /// capturing observations. Hook-only.
    CheckpointRestore,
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
    /// Explicit integration operations, served only by the authenticated resident.
    SpacesV1(spaces_v1::Call),
}

impl Method {
    /// Checkpoint operations require the resident's authenticated peer.
    pub fn is_checkpoint_method(&self) -> bool {
        matches!(
            self,
            Self::CheckpointGet(_)
                | Self::CheckpointSave(_)
                | Self::CheckpointLifecycle(_)
                | Self::CheckpointRestore
        )
    }

    /// Whether the legacy method can change `notes.sqlite`. The legacy review digest and vacuum
    /// may close expired batches. The notes-only review digest is a pure read.
    pub fn writes_notes(&self) -> bool {
        matches!(
            self,
            Self::NoteAdd(_)
                | Self::NoteUpdate(_)
                | Self::NoteAddBatch(_)
                | Self::NoteUpdateBatch(_)
                | Self::NoteSupersede(_)
                | Self::NoteForget(_)
                | Self::NoteMerge(_)
                | Self::NoteTriage(_)
                | Self::NoteReview(_)
                | Self::NoteUndo(_)
                | Self::NoteVacuum(_)
        ) || matches!(self, Self::ReviewDigest(args) if args.notes_only != Some(true))
    }

    /// Whether the resident's notes lane answers the method.
    pub fn is_note_method(&self) -> bool {
        self.writes_notes()
            || matches!(
                self,
                Self::NoteList(_)
                    | Self::ReviewDigest(_)
                    | Self::Brief(_)
                    | Self::BriefRead(_)
                    | Self::DocumentList(_)
                    | Self::DocumentGet(_)
                    | Self::DocumentRevision(_)
            )
    }

    /// The largest reply frame of the method, reserving room for full bodies in detail reads.
    pub fn reply_limit(&self) -> usize {
        match self {
            Self::DocumentGet(_)
            | Self::DocumentRevision(_)
            | Self::ShowBatch(_)
            | Self::SpacesV1(_) => MAX_DOCUMENT_FRAME,
            Self::NoteList(args) if args.include_detail == Some(true) => MAX_DOCUMENT_FRAME,
            _ => MAX_FRAME,
        }
    }

    /// Attach the front end's attribution hint to a note write.
    pub fn set_author(&mut self, hint: AuthorHint) {
        match self {
            Self::NoteAdd(args) => args.author = Some(hint),
            Self::NoteUpdate(args) => args.author = Some(hint),
            Self::NoteAddBatch(args) => args.author = Some(hint),
            Self::NoteUpdateBatch(args) => args.author = Some(hint),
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

/// Detect reserved v1 selection keys in an object or its routing selection.
fn has_space_selector(value: &serde_json::Value) -> bool {
    let selected = |object: &serde_json::Value| {
        [
            "space",
            "space_id",
            "spaces",
            "include_closed",
            "source_space_id",
            "source_spaces",
            "target_space_id",
        ]
        .iter()
        .any(|field| object.get(*field).is_some())
            || object
                .get("source")
                .is_some_and(|source| source.get("space_id").is_some())
    };
    selected(value) || value.get("selection").is_some_and(selected)
}

/// Detect reserved v1 selection keys at the legacy routing, note, batch, and link
/// boundaries. Category fields and other content maps remain opaque.
pub fn has_space_selection(value: &serde_json::Value) -> bool {
    fn note_selected(value: &serde_json::Value) -> bool {
        has_space_selector(value)
            || ["links", "add_links"].into_iter().any(|field| {
                value
                    .get(field)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|links| links.iter().any(has_space_selector))
            })
    }

    note_selected(value)
        || value
            .get("items")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    has_space_selector(item)
                        || item
                            .get("note")
                            .or_else(|| item.get(1))
                            .is_some_and(note_selected)
                })
            })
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
    /// Invalid scope. Supply a workspace repository, a relative path prefix or glob, or both.
    Scope,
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
    /// The retained notes store is bound to another workspace label.
    NotesWorkspaceMismatch,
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
    /// A legacy note operation carried a v1 space selection.
    LegacySpaceSelection,
    /// The workspace settings revision changed before the mutation.
    SettingsConflict,
    /// Workspace settings could not be read or changed.
    SettingsUnavailable,
    /// A write-free read found a notes store of an older schema that only a write upgrades.
    NotesUpgrade,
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
            Self::Scope,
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
            Self::NotesWorkspaceMismatch,
            Self::NameConflict,
            Self::RootOverlap,
            Self::NotRegistered,
            Self::StaticWorkspace,
            Self::NotesUnavailable,
            Self::InvalidSettings,
            Self::LegacySpaceSelection,
            Self::SettingsConflict,
            Self::SettingsUnavailable,
            Self::NotesUpgrade,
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
            Self::Scope => (
                "invalid_scope",
                "Invalid scope. Supply repo (a workspace repository name, up to 128 bytes), path (a repository-relative prefix or valid glob, up to 256 bytes), or both.",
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
            Self::NotesWorkspaceMismatch => (
                "notes_workspace_mismatch",
                "The retained notes store belongs to a different workspace name.",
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
            Self::LegacySpaceSelection => (
                "invalid_space_selection",
                "Space selection requires the memory v1 integration tools.",
            ),
            Self::SettingsConflict => (
                "settings_conflict",
                "Workspace settings changed. Refresh the settings and retry.",
            ),
            Self::SettingsUnavailable => (
                "settings_unavailable",
                "Workspace settings are unavailable.",
            ),
            Self::NotesUpgrade => (
                "notes_upgrade_required",
                "The notes store needs a schema upgrade, which this write-free read does not perform.",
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

/// Blocking read-only transcript handler, bound by the caller.
///
/// Receives the tool name, validated replay filters and optional raw Codex turn metadata.
pub type ConversationHandler = Arc<
    dyn Fn(&str, serde_json::Value, Option<serde_json::Value>) -> anyhow::Result<String>
        + Send
        + Sync,
>;

const CODEX_TURN_METADATA: &str = "x-codex-turn-metadata";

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

/// Which tools an MCP front end exposes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Profile {
    /// Every client: read tools, note writes, review and undo.
    #[default]
    Default,
    /// The dedicated structured integration contract.
    ApiV1,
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
            Self::Default => !vacuum_only && spaces_v1::Operation::from_name(tool).is_none(),
            Self::ApiV1 => spaces_v1::Operation::from_name(tool).is_some(),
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
    conversations: Option<ConversationHandler>,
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
    let client = ctx.peer.peer_info().and_then(|info| {
        identity(Some(format!(
            "{}/{}",
            info.client_info.name, info.client_info.version
        )))
    });
    environment_author(client, None)
}

/// The attribution hint of a front end that writes a note for the calling process: the
/// agent identity found in its environment, the front end's `name/version` and, when the
/// caller names one, the model. The resident verifies what it can.
pub fn environment_author(client: Option<String>, model: Option<String>) -> AuthorHint {
    let env = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| identity(std::env::var(name).ok()))
    };
    AuthorHint {
        launch_id: env(&["AGENT_RUN_LAUNCH_ID"]),
        agent_id: env(&["AGENT_RUN_AGENT_ID", "AGENT_RUN_EXECUTION_ID"]),
        session_id: env(&[
            "AGENT_BRIDGE_SESSION_ID",
            "BRIDGE_SESSION_ID",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
        ]),
        client: identity(client),
        model: identity(model),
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
            if let Method::Brief(args) = &request.method {
                state_focus(args, &mut page);
            }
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
        "kind":{"type":"string"},
        "target":{"type":"string"}
    },"required":["kind","target"]}})
}

/// Shared note properties of add, update and supersede.
fn note_properties(categories: &[String], add: bool) -> serde_json::Value {
    use serde_json::json;
    let mut properties = json!({
        "category": category_schema(categories),
        "title":{"type":"string","maxLength":120},
        "body":{"type":"string"},
        "labels":{"type":"array","maxItems":8,"items":{"type":"string"}},
        "links": link_schema(),
        "fields":{"type":"object"},
        "state":{"type":"string","enum":["active","unverified"]},
        "repo":{"type":"string"},
        "external_id":{"type":"string"},
        "model":{"type":"string"}
    });
    if !add && let Some(map) = properties.as_object_mut() {
        map.remove("model");
    }
    properties
}

/// Properties common to single and batched note updates.
fn note_update_properties(categories: &[String]) -> serde_json::Value {
    use serde_json::json;
    let mut properties = note_properties(categories, false);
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
            json!({"type":"string","description":"Append a paragraph. Supply either body or append."}),
        );
        map.insert(
            "section".into(),
            json!({"type":"string","description":"Document heading slug. Replace section and subsections with body, or append at section end."}),
        );
        map.insert("reason".into(), json!({"type":"string"}));
        map.insert(
            "expect_revision".into(),
            json!({"type":"integer","minimum":1}),
        );
        map.remove("repo");
    }
    properties
}

/// Nested mutation schema, with one workspace selection and retry key for the whole call.
fn note_batch_properties(note: serde_json::Value, required: &[&str]) -> serde_json::Value {
    use agent_memory_core::notes::batch::{MAX_ITEMS, MAX_KEY_BYTES};
    use serde_json::json;
    let key = json!({"type":"string","minLength":1,"maxLength":MAX_KEY_BYTES,"pattern":"^[A-Za-z0-9._:-]+$"});
    json!({
        "idempotency_key":key,
        "dry_run":{"type":"boolean","default":false},
        "items":{"type":"array","minItems":1,"maxItems":MAX_ITEMS,"items":{
            "type":"object","additionalProperties":false,"required":["key","note"],
            "properties":{
                "key":key,
                "note":{"type":"object","additionalProperties":false,"properties":note,"required":required}
            }
        }}
    })
}

/// The common rules appear once in each profile, alongside the full category guide.
fn note_shape() -> String {
    format!(
        "Limits: {}. Category fields and links (kind(target types)): {}. \
         Target types: {}. {}. {}",
        agent_memory_core::notes::limits_help(),
        agent_memory_core::notes::shape_help().trim_end_matches('.'),
        agent_memory_core::notes::target_help(),
        agent_memory_core::notes::document_help(),
        agent_memory_core::notes::experiment::FIELD_HELP
    )
}

const NOTE_TRACKER_ID_HELP: &str = "external_id (e.g. AB-225 or !386, ≤64 bytes, no spaces) is unique among live workspace notes. Conflicts name the holder. Find it with memory_note_list.";

const NOTE_UPDATE_HELP: &str = "Revise the same claim. add_links with a current ref replaces a stale anchor of the same kind on that file or symbol. An empty external_id clears it. Supersede changed claims and accepted decisions.";

const NOTE_BATCH_HELP: &str = "Choose one workspace and unique item keys. Max 192 KiB. dry_run checks validity and quotas without writing. Retry identical inputs as the same caller with the same idempotency_key. Undo the committed batch with memory_note_undo.";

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

/// The common input contract for a whole-query evidence preference.
fn scope_schema() -> serde_json::Value {
    serde_json::json!({
        "type":"object",
        "description":"Prefer matches (AND), retain other evidence.",
        "minProperties":1,
        "additionalProperties":false,
        "properties":{
            "repo":{"type":"string","minLength":1,"maxLength":128},
            "path":{"type":"string","minLength":1,"maxLength":256,"description":"Repo-relative prefix or glob."}
        }
    })
}

impl Memory {
    /// Every tool of the profile with its description and schema.
    fn tools(&self) -> Vec<Tool> {
        use serde_json::json;

        if self.profile == Profile::ApiV1 {
            return spaces_v1::tools();
        }

        // Keep the full note guide on a tool offered by the current profile.
        let vacuum = matches!(&self.profile, Profile::Vacuum { .. });
        let note_guide = if vacuum {
            "memory_note_update"
        } else {
            "memory_note_add"
        };
        let shape = note_shape();
        let tools = vec![
            definition(
                "memory_search",
                "Find unknown locations, history and prior decisions. Known files need no discovery search; before changing them call memory_brief once with query or files. Searches workspace code, docs, commits, Run/Pool reports and notes. Pass the whole question and up to 3 facets with optional repo/symbol hints. Retry only missing facets. An exact external_id finds its note first. Returns the best few matches, not every occurrence; use exact text search for a full list. graph adds up to two related refs and one path after them; memory_trace lists chains. Read repo@commit:path:A-B snapshot refs (inclusive lines) with memory_show or memory_pack. Local files may differ.",
                &["query"],
                json!({
                    "query":{"type":"string"}, "k":{"type":"integer","minimum":1,"maximum":20,"default":5}, "graph":{"type":"boolean","default":true}, "scope":scope_schema(),
                    "facets":{"type":"array","maxItems":MAX_FACETS,"items":{"anyOf":[{"type":"string"},{"type":"object","properties":{"query":{"type":"string"},"repo":{"type":"string"},"symbol":{"type":"string"}},"required":["query"]}]}}
                }),
            ),
            definition(
                "memory_show",
                "Read repo@commit:path:A-B, note-N or note-N#slug. Shows focused lines by default. full pages the whole range, query shows matching lines, and links shows callers, callees, routes and tests.",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "full":{"type":"boolean","default":false}, "links":{"type":"boolean","default":false}
                }),
            ),
            definition(
                "memory_show_batch",
                "Read full refs, notes or document sections in order under one byte budget. Large budgets require structured output. Results include refs and applicable note revisions. Continue with the same refs and budget plus cursor. If a result changes, restart without cursor.",
                &["refs"],
                json!({
                    "refs":{"type":"array","minItems":1,"maxItems":MAX_SHOW_BATCH_REFS,"items":{"type":"string","maxLength":8192}},
                    "budget":{"type":"integer","minimum":128,"maximum":SHOW_BATCH_MAX_BYTES,"default":DEFAULT_PACK_BYTES}
                }),
            ),
            definition(
                "memory_pack",
                "Get decisive lines from outstanding refs for your query in one call. seen skips known ranges. Default 6144 bytes (3072 for one ref), max 8192. A paged reply ends in the line `Next cursor: <value>`: pass that value as cursor with the same arguments.",
                &["refs", "query"],
                json!({
                    "refs":{"type":"array","items":{"type":"string"}}, "query":{"type":"string"}, "budget":{"type":"integer","minimum":128,"default":DEFAULT_PACK_BYTES},
                    "seen":{"type":"array","items":{"type":"string"}}, "scope":scope_schema()
                }),
            ),
            definition(
                "memory_trace",
                "Trace cross-repo calls, HTTP, RPC, SQL, config and history from a ref. Depth limits hops.",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "depth":{"type":"integer","minimum":1,"maximum":6,"default":4}, "scope":scope_schema()
                }),
            ),
            definition(
                "memory_status",
                "Report workspace state, last build (contents, members, warnings) and note counts.",
                &[],
                json!({}),
            ),
            definition(
                "memory_brief",
                "Before changing code, call once with query (a phrase naming the task) or files: up to 5 relevant notes with their text, date and file, or a statement that none are recorded. After a context reset, call without arguments for the general brief of conventions, gotchas, tasks and decisions. counts returns only task counts. An unmatched repo or path focus says so and returns the general brief.",
                &[],
                json!({
                    "budget":{"type":"integer","minimum":256,"maximum":16384,"description":"Text bytes; 1800 when omitted, 4000 with query, files or task"},
                    "counts":{"type":"boolean","default":false},
                    "task":{"type":"string","description":"Task or experiment: note-N or its external_id. Alone, returns it with its latest entry and related notes"},
                    "repo":{"type":"string","description":"Member repository name"},
                    "path":{"type":"string","description":"Literal path relative to the focused repository or the caller's repository"},
                    "query":{"type":"string","description":"A phrase naming the task: returns the relevant notes with their text"},
                    "files":{"type":"array","items":{"type":"string"},"description":"Files of the task (relative, repo:path or absolute)"}
                }),
            ),
            definition(
                "memory_checkpoint_get",
                "Reconcile a task checkpoint with current evidence, read-only. The assigned worker supplies its exact execution ID or 'self'.",
                &["task"],
                json!({
                    "task":{"type":"string","maxLength":80},
                    "execution":{"type":"string","maxLength":128}
                }),
            ),
            definition(
                "memory_checkpoint_save",
                "Save shareable handoff facts and refs at milestones or before handoff. Owner-only creation and assignment. Assigned workers supply their exact execution ID or 'self'. expect_revision is 0 to create or the last read revision to replace.",
                &["task", "expect_revision", "checkpoint"],
                json!({
                    "task":{"type":"string","maxLength":80},
                    "expect_revision":{"type":"integer","minimum":0},
                    "execution":{"type":"string","maxLength":128},
                    "checkpoint":{
                        "type":"object","additionalProperties":false,
                        "required":["goal","assignee","stage"],
                        "properties":{
                            "goal":{"type":"string","maxLength":600},
                            "assignee":{"type":"string","maxLength":128},
                            "stage":{"type":"string","maxLength":240},
                            "runs":{"type":"array","maxItems":8,"items":{
                                "type":"object","additionalProperties":false,"required":["id"],
                                "properties":{"id":{"type":"string","maxLength":128},"review_required":{"type":"boolean"}}
                            }},
                            "experiments":{"type":"array","maxItems":8,"items":{"type":"string","maxLength":32}},
                            "links":{"type":"array","maxItems":8,"items":{
                                "type":"object","additionalProperties":false,"required":["kind","reference"],
                                "properties":{"kind":{"enum":["report","file","note"]},"reference":{"type":"string","maxLength":256}}
                            }},
                            "remaining_checks":{"type":"array","maxItems":8,"items":{"type":"string","maxLength":240}}
                        }
                    }
                }),
            ),
            definition(
                "memory_note_add",
                format!(
                    "Record one new reusable claim per note. Update existing tasks with memory_note_update. Link refs from memory_search. Secrets are redacted and exact duplicates merge. Use state unverified when unsure. Use todo for tech debt and task for work (backlog for wishes or ideas, open once decided). model names your model for attribution. {NOTE_TRACKER_ID_HELP} {shape}"
                ),
                &["category", "title", "body"],
                note_properties(&self.categories, true),
            ),
            definition(
                "memory_note_update",
                if vacuum {
                    format!("{NOTE_UPDATE_HELP} {NOTE_TRACKER_ID_HELP} {shape}")
                } else {
                    format!("{NOTE_UPDATE_HELP} See {note_guide} for fields, links and limits.")
                },
                &["id"],
                note_update_properties(&self.categories),
            ),
            definition(
                "memory_note_add_batch",
                format!(
                    "Add notes atomically with memory_note_add arguments in items[].note. Reports exact duplicates. {NOTE_BATCH_HELP}"
                ),
                &["idempotency_key", "items"],
                note_batch_properties(
                    note_properties(&self.categories, true),
                    &["category", "title", "body"],
                ),
            ),
            definition(
                "memory_note_update_batch",
                format!(
                    "Update distinct notes atomically with memory_note_update arguments in items[].note. See memory_note_add for fields and links. Supply each expect_revision. Any conflict rejects the batch. {NOTE_BATCH_HELP}"
                ),
                &["idempotency_key", "items"],
                note_batch_properties(
                    note_update_properties(&self.categories),
                    &["id", "expect_revision"],
                ),
            ),
            definition(
                "memory_note_supersede",
                format!(
                    "Replace a changed claim with a new note. The old note stays in history and leaves search. Category and external_id carry over by default. See {note_guide} for fields, links and limits."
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
                "List notes. state defaults to active, status filters decisions, todos or tasks, and ref matches file or span anchors. Set state to review stale, unverified or superseded experiments. A paged reply ends in the line `Next cursor: <value>`: pass that value as cursor with the same arguments.",
                &[],
                json!({
                    "category": category_schema(&self.categories),
                    "state":{"type":"string","enum":["active","unverified","stale","possibly_done","needs_recheck","superseded","forgotten","all"],"description":"possibly_done lists open tasks and todos whose work looks merged; verify before closing"},
                    "status":{"type":"string"}, "assignee":{"type":"string"}, "parent":{"type":"string"},
                    "label":{"type":"string"}, "author":{"type":"string"}, "repo":{"type":"string"},
                    "ref":{"type":"string"}, "query":{"type":"string"}, "since":{"type":"string","description":"YYYY-MM-DD"},
                    "external_id":{"type":"string","description":"Exact tracker id, case-insensitive."},
                    "sort":{"type":"string","enum":["updated","created","stale","priority"],"description":"Default updated; for category task, priority (p0, p1, p2, p3, then unset; newest change first within a level)."},
                    "experiment": {
                        "type":"object", "additionalProperties":false,
                        "properties":{
                            "subject":{"type":"string","description":"Exact stable subject."},
                            "market_regime":{"type":"string","description":"Exact market regime."},
                            "compare_to":{"type":"string","description":"Compare with experiment note-N in the same subject and repository."},
                            "metric":{
                                "type":"object","additionalProperties":false,"required":["name","unit"],
                                "properties":{
                                    "name":{"type":"string"}, "unit":{"type":"string"},
                                    "min_exclusive":{"type":"number","description":"Strict lower bound (0 for positive)."},
                                    "after_costs":{"type":"boolean","description":"Require an after-cost metric with a fee model."}
                                }
                            }
                        }
                    },
                    "limit":{"type":"integer","minimum":1,"maximum":20,"default":10}
                }),
            ),
            definition(
                "memory_note_forget",
                "Soft-delete a wrong or obsolete note with a reason. It stays in history and the owner can undo it.",
                &["id", "reason"],
                json!({"id":{"type":"string","description":"note-N"}, "reason":{"type":"string"}}),
            ),
            definition(
                "memory_note_review",
                "Record the owner's decision. confirm makes the note active and protects it from vacuum changes. fix revises then confirms. reject keeps it unverified and eligible for vacuum cleanup. delete forgets it. See memory_note_add for fields and links.",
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
        let mut tools: Vec<_> = tools
            .into_iter()
            .filter(|tool| self.profile.offers(&tool.name))
            .collect();
        if self.conversation_handler().is_some() {
            tools.extend(replay::tools());
        }
        tools
    }

    /// The standard profile can expose transcript tools when the caller provides a handler.
    fn conversation_handler(&self) -> Option<&ConversationHandler> {
        match self.profile {
            Profile::Default => self.conversations.as_ref(),
            Profile::ApiV1 | Profile::Vacuum { .. } => None,
        }
    }

    /// Dispatch a transcript request with metadata provided by the MCP transport.
    async fn call_conversation(
        &self,
        request: CallToolRequestParams,
        context_metadata: Option<&serde_json::Value>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let handler = self.conversation_handler().cloned().ok_or_else(|| {
            ErrorData::invalid_params("Conversation tools are unavailable.", None)
        })?;
        let request_metadata = request
            .meta
            .as_ref()
            .and_then(|meta| meta.0.0.get(CODEX_TURN_METADATA));
        if let (Some(context), Some(request)) = (context_metadata, request_metadata)
            && context != request
        {
            return Err(ErrorData::invalid_params(
                "Conflicting Codex turn metadata.",
                None,
            ));
        }
        let metadata = context_metadata.or(request_metadata).cloned();
        let arguments = request.arguments.unwrap_or_default();
        let handler_arguments = replay::handler_arguments(arguments.clone())?;
        let name = request.name;
        // A timed-out blocking read retains its permit until the transport returns.
        static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let Ok(permit) = READS.try_acquire() else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Conversation reads busy. Retry later.",
            )]));
        };
        let read = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            handler(&name, handler_arguments, metadata)
        });
        match tokio::time::timeout(Duration::from_secs(12), read).await {
            Ok(Ok(Ok(text))) => Ok(replay::handler_result(Ok(text), arguments, self.structured)),
            Err(_) => Ok(CallToolResult::error(vec![ContentBlock::text(
                "Conversation read timed out.",
            )])),
            _ => Ok(CallToolResult::error(vec![ContentBlock::text(
                "Conversation unavailable. Check session enrollment or --conversations-config.",
            )])),
        }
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
        if self.profile == Profile::ApiV1 {
            let operation = spaces_v1::Operation::from_name(&request.name).ok_or_else(|| {
                ErrorData::invalid_params(
                    "This memory tool is not offered by this MCP profile.",
                    None,
                )
            })?;
            return spaces_v1::invoke(
                &self.backend,
                operation,
                serde_json::Value::Object(request.arguments.unwrap_or_default()),
            )
            .await
            .map(Into::into);
        }
        if replay::is_tool(&request.name) {
            return self
                .call_conversation(request, ctx.meta.0.0.get(CODEX_TURN_METADATA))
                .await
                .map(Into::into);
        }
        if !self.profile.offers(&request.name) {
            return Err(ErrorData::invalid_params(
                "This memory tool is not offered by this MCP profile.",
                None,
            ));
        }
        let mut value = serde_json::Value::Object(request.arguments.unwrap_or_default());
        let note_tool = request.name.starts_with("memory_note_");
        if has_space_selection(&value) {
            return Err(ErrorData::invalid_params(
                "Space selection requires the memory v1 integration tools.",
                None,
            ));
        }
        if matches!(
            request.name.as_ref(),
            "memory_checkpoint_get" | "memory_checkpoint_save"
        ) && has_v1_checkpoint_fields(&value)
        {
            return Err(ErrorData::invalid_params(
                "Checkpoint generations require the memory v1 integration tools.",
                None,
            ));
        }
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
            "memory_show_batch" => &["refs"][..],
            "memory_note_add_batch" | "memory_note_update_batch" => {
                &["idempotency_key", "items"][..]
            }
            "memory_note_add" => &["category", "title", "body"][..],
            "memory_note_update" => &["id"][..],
            "memory_checkpoint_get" => &["task"][..],
            "memory_checkpoint_save" => &["task", "expect_revision", "checkpoint"][..],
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
            "memory_show_batch" => read!(ShowBatch, ShowBatchArgs),
            "memory_pack" => read!(Pack, PackArgs),
            "memory_trace" => read!(Trace, TraceArgs),
            "memory_status" => {
                let args: StatusArgs = serde_json::from_value(value).map_err(invalid)?;
                (args.selection, args.cursor, Method::Status)
            }
            "memory_note_add" => read!(NoteAdd, NoteAddArgs),
            "memory_note_update" => read!(NoteUpdate, NoteUpdateArgs),
            "memory_note_add_batch" => read!(NoteAddBatch, NoteBatchArgs<NoteAddArgs>),
            "memory_note_update_batch" => read!(NoteUpdateBatch, NoteBatchArgs<NoteUpdateArgs>),
            "memory_note_supersede" => read!(NoteSupersede, NoteSupersedeArgs),
            "memory_note_list" => read!(NoteList, NoteListArgs),
            "memory_brief" => read!(Brief, BriefArgs),
            "memory_checkpoint_get" => read!(CheckpointGet, CheckpointGetArgs),
            "memory_checkpoint_save" => read!(CheckpointSave, CheckpointSaveArgs),
            // `duplicates` stays a socket method of the CLI; no `memory_duplicates` tool.
            "memory_note_forget" => read!(NoteForget, NoteForgetArgs),
            "memory_note_review" => read!(NoteReview, NoteReviewArgs),
            "memory_note_undo" => read!(NoteUndo, NoteUndoArgs),
            "memory_note_merge" => read!(NoteMerge, NoteMergeArgs),
            "memory_note_triage" => read!(NoteTriage, NoteTriageArgs),
            _ => return Err(ErrorData::invalid_params("unknown memory tool", None)),
        };
        let mut method = method;
        if let Method::Brief(args) = &mut method {
            args.ask_task_page();
        }
        if let Method::ShowBatch(args) = &mut method
            && !self.structured
            && let Some(budget) = args.budget
        {
            args.budget = Some(budget.min(SHOW_BATCH_INLINE_BYTES as u64));
        }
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
        if self.profile == Profile::ApiV1 {
            return server.with_instructions(
                "Start with memory_v1_capabilities for the explicit workspace.",
            );
        }
        if matches!(self.profile, Profile::Vacuum { .. }) {
            return server.with_instructions(
                "Agent-memory vacuum profile: tidy the notes named in your brief with memory_note_merge, memory_note_triage, memory_note_update and memory_note_supersede. Every change needs a reason and counts against the batch budget. Check code with memory_show before re-anchoring. When in doubt, move the note to unverified with a reason.",
            );
        }
        server.with_instructions(
            "Agent-memory is the project's indexed memory: code of every repository, docs, commits, Agent Run/Pool work history and notes left by earlier agents (conventions, gotchas, decisions, tasks). Known files need no discovery search: read them, local changes and live state directly. Before changing them, call memory_brief once with the task phrase (query) or files, because decisions and pitfalls are not visible in code. Use memory_search for discovery, history and decisions. Answer from the shown lines, batch remaining refs in one memory_pack, use memory_trace for callers/callees and cross-repo links, and search again only for a missing facet. After a reset, reuse a current brief or request memory_brief. Update existing tasks for meaningful changes. Use memory_note_add for new durable findings. Skip routine steps. Select a workspace explicitly when you have multiple roots.",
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
    serve_with_conversations(backend, cwd, categories, profile, structured, None).await
}

/// Run MCP over stdio with the selected profile and optional read-only transcript tools.
/// A supplied handler runs on Tokio's blocking pool and is exposed by the default profile.
/// The v1 profile validates raw input before rmcp decodes its maps. A request over
/// 1 MiB including its terminating line feed closes the v1 input before dispatch.
pub async fn serve_with_conversations(
    backend: Backend,
    cwd: PathBuf,
    categories: Vec<String>,
    profile: Profile,
    structured: bool,
    conversations: Option<ConversationHandler>,
) -> Result<()> {
    let server = Memory {
        backend,
        cwd,
        categories,
        profile,
        structured,
        conversations,
    };
    if server.profile == Profile::ApiV1 {
        let (reader, writer) = tokio::io::duplex(MAX_DOCUMENT_FRAME);
        let ingest = tokio::spawn(spaces_v1::check_stdio(tokio::io::stdin(), writer));
        let result = async {
            server
                .serve((reader, tokio::io::stdout()))
                .await?
                .waiting()
                .await?;
            Ok(())
        }
        .await;
        ingest.abort();
        result
    } else {
        server
            .serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    fn memory_with_conversations(
        profile: Profile,
        structured: bool,
        conversations: Option<ConversationHandler>,
    ) -> Memory {
        Memory {
            backend: Arc::new(|_| unreachable!()),
            cwd: PathBuf::new(),
            categories: Vec::new(),
            profile,
            structured,
            conversations,
        }
    }

    /// Legacy discovery and batch arguments reject space selection. Field maps still
    /// accept arbitrary content keys for categories that support structured fields.
    #[test]
    fn legacy_space_selection_argument_shapes() {
        use serde_json::json;

        for args in [
            json!({"space":"general"}),
            json!({"space":null}),
            json!({"source_spaces":["work"]}),
            json!({"source":{"space_id":"work","note_id":"note-1","expect_revision":1}}),
            json!({"selection":{"source":{"space_id":"work"}}}),
            json!({"selection":{"space":"general"}}),
            json!({"items":[{"key":"1","space":"general"}]}),
            json!({"items":[{"key":"1","note":{"space":"general"}}]}),
            json!({"items":[["1",{"space_id":"general"}]]}),
            json!({"links":[{"kind":"see","target":"note-1","spaces":["general"]}]}),
            json!({"items":[["1",{"add_links":[{"kind":"see","target":"note-1","target_space_id":"general"}]}]]}),
        ] {
            assert!(has_space_selection(&args), "{args}");
        }
        let fields = json!({"metrics":{"space":"units","spaces":12,"links":[{"space_id":"lab"}],
                                      "source":{"space_id":"lab"},"source_spaces":["lab"]}});
        assert!(!has_space_selection(&json!({"fields":fields})));
        assert!(!has_space_selection(
            &json!({"items":[{"note":{"fields":fields}}]})
        ));
    }

    /// Legacy decoding still accepts ordinary positional items and link extensions,
    /// but refuses selectors at either typed boundary.
    #[test]
    fn legacy_space_selection_typed_note_inputs() -> Result<()> {
        use serde_json::json;

        for (method, ordinary) in [
            (
                "note_add_batch",
                json!({"category":"fact","title":"Claim","body":"Evidence"}),
            ),
            (
                "note_update_batch",
                json!({"id":"note-1","expect_revision":1,"title":"Updated"}),
            ),
        ] {
            let frame = |note| json!({"method":method,"arguments":{"idempotency_key":"old","items":[["1",note]]}});
            assert!(serde_json::from_value::<Method>(frame(ordinary.clone())).is_ok());
            let mut selected = ordinary;
            selected["space_id"] = "general".into();
            assert!(serde_json::from_value::<Method>(frame(selected)).is_err());
        }
        let link: NoteLink =
            serde_json::from_value(json!({"kind":"see","target":"note-1","extension":"value"}))?;
        let positional: NoteLink = serde_json::from_value(json!(["see", "note-1"]))?;
        assert_eq!(link, positional);
        assert!(
            serde_json::from_value::<NoteLink>(
                json!({"kind":"see","target":"note-1","selection":{"space_id":"general"}})
            )
            .is_err()
        );
        Ok(())
    }

    /// The default MCP profile rejects space selection before dispatch, including on
    /// tools that discover notes through the main index.
    #[tokio::test]
    async fn legacy_space_selection_mcp_wire() -> Result<()> {
        use serde_json::{Value, json};
        use tokio::io::AsyncWriteExt;

        let memory = memory_with_conversations(Profile::Default, false, None);
        let (server, client) = tokio::io::duplex(8192);
        let session = tokio::spawn(async move {
            memory.serve(server).await?.waiting().await?;
            Ok::<(), anyhow::Error>(())
        });
        let mut client = BufReader::new(client);
        client.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}
"#).await?;
        let read_reply = async |client: &mut BufReader<_>| -> Result<Value> {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line)).await??;
            Ok(serde_json::from_str(&line)?)
        };
        assert_eq!(read_reply(&mut client).await?["id"], 1);
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await?;

        for (index, (name, arguments)) in [
            ("memory_note_list", json!({"space":"general"})),
            ("memory_show", json!({"reference":"note-1","source_spaces":["work"]})),
            ("memory_note_add", json!({"category":"fact","title":"Claim","body":"Evidence",
                                     "source":{"space_id":"work","note_id":"note-1","expect_revision":1}})),
            (
                "memory_note_add_batch",
                json!({
                    "idempotency_key":"old", "items":[{"key":"1","note":{
                        "category":"fact", "title":"Claim", "body":"Evidence", "space":"general"
                    }}]
                }),
            ),
            (
                "memory_note_add_batch",
                json!({"idempotency_key":"old","items":[["1",{
                    "category":"fact","title":"Claim","body":"Evidence","space_id":"general"
                }]]}),
            ),
            (
                "memory_note_update_batch",
                json!({"idempotency_key":"old","items":[["1",{
                    "id":"note-1","expect_revision":1,"title":"Updated","space_id":"general"
                }]]}),
            ),
            (
                "memory_note_add",
                json!({"category":"fact","title":"Claim","body":"Evidence",
                       "links":[{"kind":"see","target":"note-1","space_id":"general"}]}),
            ),
            (
                "memory_note_update",
                json!({"id":"note-1","links":[{"kind":"see","target":"note-1","spaces":["general"]}]}),
            ),
            (
                "memory_note_update",
                json!({"id":"note-1","add_links":[{"kind":"see","target":"note-1",
                                                   "target_space_id":"general"}]}),
            ),
            ("memory_brief", json!({"space":"general"})),
            ("memory_search", json!({"query":"claim","space":"general"})),
            (
                "memory_pack",
                json!({"query":"claim","refs":["note-1"],"space":"general"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = index + 2;
            let wire = json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}
            });
            client.write_all(format!("{wire}\n").as_bytes()).await?;
            let reply = read_reply(&mut client).await?;
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], -32602, "{name}");
            assert_eq!(
                reply["error"]["message"],
                "Space selection requires the memory v1 integration tools."
            );
        }
        for (id, name, arguments) in [
            (
                100,
                "memory_checkpoint_get",
                json!({"task":"handoff","checkpoint_store_id":"cp_fixture"}),
            ),
            (
                101,
                "memory_checkpoint_save",
                json!({"task":"handoff","store_id":"db_fixture","expect_revision":0}),
            ),
        ] {
            let wire = json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}
            });
            client.write_all(format!("{wire}\n").as_bytes()).await?;
            let reply = read_reply(&mut client).await?;
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], -32602);
            assert_eq!(
                reply["error"]["message"],
                "Checkpoint generations require the memory v1 integration tools."
            );
        }
        drop(client);
        session.await??;
        Ok(())
    }

    /// Exercise the integration-only profile through the actual MCP JSON-RPC runtime.
    #[tokio::test]
    async fn spaces_v1_mcp_wire() -> Result<()> {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut memory = memory_with_conversations(Profile::ApiV1, true, None);
        memory.backend = Arc::new(|request| {
            Box::pin(async move {
                let compact = serde_json::to_vec(&request)?;
                let Method::SpacesV1(call) = request.method else {
                    anyhow::bail!("wrong resident dispatch");
                };
                if call.is_archive() {
                    use spaces_v1::Operation;
                    assert!(spaces_v1::valid_archive_arguments(
                        call.operation.name(),
                        &call.arguments
                    ));
                    assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                    return Ok(spaces_v1::page(match call.operation {
                        Operation::Capabilities => spaces_v1::failure("archive_disabled", false),
                        Operation::Sessions => spaces_v1::failure("forbidden", false),
                        Operation::Transcript => {
                            json!({"ok":true,"data":{"text":"legacy response"}})
                        }
                        Operation::Restore => anyhow::bail!("unknown archive backend"),
                        Operation::Recall => {
                            assert_eq!(
                                call.arguments,
                                json!({"workspace":"demo","session":"allowed","query":"literal"})
                            );
                            json!({"ok":true,"data":{
                                "items":[],"next_cursor":null,
                                "coverage":{"sources":[],"known_gaps":null,
                                            "order":"ingest_or_reconstructed","range":"authorized_scan"}
                            }})
                        }
                        _ => unreachable!("wrong archive method"),
                    }));
                }
                if call.is_checkpoint() {
                    use spaces_v1::Operation;
                    assert!(call.valid_checkpoint_arguments());
                    assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                    return Ok(spaces_v1::page(match call.operation {
                        Operation::Capabilities => spaces_v1::failure("result_unavailable", false),
                        Operation::CheckpointGet => {
                            assert_eq!(call.arguments["execution"], "self");
                            json!({"ok":true,"data":{"task":"handoff","revision":2,
                                "saved":{"goal":"Review the evidence","stage":"Verify",
                                         "assignee":"ag-fixture","runs":[],"experiments":[],"links":[],"remaining_checks":[]},
                                "current":{"checked_at_ms":42,"runs":[],"experiments":[],"links":[]}
                            }})
                        }
                        Operation::CheckpointSave => {
                            assert!(call.arguments.get("execution").is_none());
                            assert_eq!(call.arguments["expect_revision"], 0);
                            assert_eq!(call.arguments["draft"]["assignee"], "ag-fixture");
                            json!({"ok":true,"replayed":false,"data":{"task":"handoff","revision":1}})
                        }
                        _ => unreachable!("wrong checkpoint method"),
                    }));
                }
                if call.operation == spaces_v1::Operation::SpaceCreate {
                    assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                    assert_eq!(call.arguments["client_key"], "fixture");
                    assert_eq!(call.arguments["kind"], "work");
                    assert_eq!(
                        call.arguments["store_id"],
                        "db_00000000000000000000000000000001"
                    );
                    return Ok(spaces_v1::page(json!({
                        "ok":true,"replayed":false,
                        "data":{"space_id":"sp_00000000000000000000000000000002",
                                "client_key":"fixture","kind":"work","name":"Fixture","state":"open","revision":1}
                    })));
                }
                if call.operation == spaces_v1::Operation::NotePublish {
                    assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                    assert_eq!(call.arguments["source"]["expect_revision"], 3);
                    assert_eq!(call.arguments["content"]["title"], "Explicit publication");
                    assert!(call.arguments.get("verified").is_none());
                    assert!(call.arguments.get("target_note_id").is_none());
                    return Ok(spaces_v1::page(json!({
                        "ok":true,"replayed":false,
                        "data":{"space_id":call.arguments["target_space_id"],"note_id":"note-2","revision":1,
                                "deduplicated":false,"published_from":[{"space_id":call.arguments["source"]["space_id"],
                                                                       "note_id":"note-1","revision":3}]}
                    })));
                }
                if call.operation == spaces_v1::Operation::NoteWithdraw {
                    assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                    assert_eq!(call.arguments["note_id"], "note-2");
                    assert_eq!(call.arguments["expect_revision"], 1);
                    return Ok(spaces_v1::page(spaces_v1::failure("space_closed", false)));
                }
                if call.operation == spaces_v1::Operation::NoteAddBatch {
                    assert!(compact.len() < 100_000);
                    agent_memory_core::notes::spaces_v1::validate_arguments(
                        call.operation.name(),
                        &call.arguments,
                    )
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    let items = call.arguments["items"]
                        .as_array()
                        .context("missing batch items")?;
                    assert_eq!(items.len(), 2);
                    for item in items {
                        let body = item["note"]["body"]
                            .as_str()
                            .context("missing document body")?;
                        assert_eq!(body.chars().filter(|ch| *ch == '🦀').count(), 12_000);
                    }
                    return Ok(spaces_v1::page(json!({
                        "ok":true,"replayed":false,
                        "data":{"items":[
                            {"key":"first","space_id":call.arguments["space_id"],"note_id":"note-1","revision":1,"deduplicated":false},
                            {"key":"second","space_id":call.arguments["space_id"],"note_id":"note-2","revision":1,"deduplicated":false}
                        ]}
                    })));
                }
                assert_eq!(call.operation, spaces_v1::Operation::Capabilities);
                assert_eq!(call.arguments, json!({"workspace":"demo"}));
                Ok(spaces_v1::page(json!({
                    "ok":true,"data":{
                        "api_version":1,
                        "store_id":"db_00000000000000000000000000000001",
                        "general_space_id":"sp_00000000000000000000000000000001",
                        "methods":spaces_v1::Operation::NOTES.map(|operation| operation.name()),
                        "can_manage_spaces":false,"open_spaces_remaining":1024,
                        "limits":{"max_items":20,"max_bytes":196608,"title_max_chars":120,
                                  "body_max_bytes":4000,"document_body_max_bytes":65536,"field_max_bytes":512,
                                  "max_note_bytes":245760,"max_open_spaces":1024}
                    }
                })))
            })
        });

        let (server, client) = tokio::io::duplex(32 * 1024);
        let (input, output) = tokio::io::split(server);
        let (checked, sink) = tokio::io::duplex(8192);
        let ingress = tokio::spawn(spaces_v1::check_stdio(input, sink));
        let session = tokio::spawn(async move {
            memory.serve((checked, output)).await?.waiting().await?;
            Ok::<(), anyhow::Error>(())
        });
        let (read, mut write) = tokio::io::split(client);
        let mut responses = BufReader::new(read).lines();
        let receive = async |responses: &mut tokio::io::Lines<_>| -> Result<Value> {
            let line = tokio::time::timeout(Duration::from_secs(3), responses.next_line())
                .await??
                .context("MCP server closed")?;
            Ok(serde_json::from_str(&line)?)
        };

        write.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}
"#).await?;
        assert!(receive(&mut responses).await?["result"]["capabilities"]["tools"].is_object());
        write
            .write_all(
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#,
            )
            .await?;
        let listed = receive(&mut responses).await?;
        assert_eq!(
            listed["result"]["tools"]
                .as_array()
                .context("missing tools")?
                .len(),
            spaces_v1::Operation::catalog().count()
        );
        for (id, name, arguments, error) in [
            (
                "archive-scope",
                "memory_v1_capabilities",
                json!({"workspace":"demo","scope":"archive"}),
                Some("archive_disabled"),
            ),
            (
                "archive-sessions",
                "memory_v1_sessions",
                json!({"workspace":"demo"}),
                Some("forbidden"),
            ),
            (
                "archive-legacy",
                "memory_v1_transcript",
                json!({"workspace":"demo","session":"allowed"}),
                Some("result_unavailable"),
            ),
            (
                "archive-unknown",
                "memory_v1_restore",
                json!({"workspace":"demo","session":"allowed"}),
                Some("result_unavailable"),
            ),
            (
                "archive-invalid",
                "memory_v1_recall",
                json!({"workspace":"demo","session":"allowed","query":"é".repeat(257)}),
                Some("invalid_arguments"),
            ),
            (
                "archive-empty",
                "memory_v1_recall",
                json!({"workspace":"demo","session":"allowed","query":"literal"}),
                None,
            ),
        ] {
            let frame = json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                    "name":name,"arguments":arguments,
                    "_meta":{"x-codex-turn-metadata":{"thread_id":"untrusted-context"}}
                }
            });
            write.write_all(format!("{frame}\n").as_bytes()).await?;
            let response = receive(&mut responses).await?;
            assert_eq!(response["id"], id);
            let result: CallToolResult = serde_json::from_value(response["result"].clone())?;
            let data = result
                .structured_content
                .context("missing archive result")?;
            if let Some(error) = error {
                assert_eq!(result.is_error, Some(true));
                assert_eq!(data, spaces_v1::failure(error, false));
            } else {
                assert_eq!(result.is_error, Some(false));
                assert_eq!(data["data"]["items"], json!([]));
                assert_eq!(data["data"]["next_cursor"], Value::Null);
            }
        }
        let cp_args = json!({
            "workspace":"demo","store_id":"db_00000000000000000000000000000001",
            "checkpoint_store_id":"cp_00000000000000000000000000000002","task":"handoff"
        });
        let mut read_checkpoint = cp_args.clone();
        read_checkpoint["execution"] = json!("self");
        let mut save_checkpoint = cp_args;
        save_checkpoint["expect_revision"] = json!(0);
        save_checkpoint["idempotency_key"] = json!("20000000-0000-4000-8000-000000000004");
        save_checkpoint["draft"] =
            json!({"goal":"Review the evidence","stage":"Verify","assignee":"ag-fixture"});
        for (id, name, arguments, error) in [
            (
                "checkpoint-catalog",
                "memory_v1_capabilities",
                json!({
                    "workspace":"demo","scope":"checkpoints","store_id":read_checkpoint["store_id"]
                }),
                Some("result_unavailable"),
            ),
            (
                "checkpoint-get",
                "memory_v1_checkpoint_get",
                read_checkpoint.clone(),
                None,
            ),
            (
                "checkpoint-save",
                "memory_v1_checkpoint_save",
                save_checkpoint.clone(),
                None,
            ),
            (
                "checkpoint-catalog-short-store",
                "memory_v1_capabilities",
                json!({"workspace":"demo","scope":"checkpoints","store_id":"db_1"}),
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-get-uppercase-store",
                "memory_v1_checkpoint_get",
                {
                    let mut invalid = read_checkpoint.clone();
                    invalid["store_id"] = json!("db_0000000000000000000000000000000A");
                    invalid
                },
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-save-wrong-store-prefix",
                "memory_v1_checkpoint_save",
                {
                    let mut invalid = save_checkpoint.clone();
                    invalid["store_id"] = invalid["checkpoint_store_id"].clone();
                    invalid
                },
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-get-nonhex-generation",
                "memory_v1_checkpoint_get",
                {
                    read_checkpoint["checkpoint_store_id"] =
                        json!("cp_0000000000000000000000000000000g");
                    read_checkpoint
                },
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-unknown",
                "memory_v1_checkpoint_save",
                {
                    let mut invalid = save_checkpoint.clone();
                    invalid["draft"]["task"] = json!("other");
                    invalid
                },
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-null",
                "memory_v1_checkpoint_save",
                {
                    let mut invalid = save_checkpoint.clone();
                    invalid["execution"] = Value::Null;
                    invalid
                },
                Some("invalid_arguments"),
            ),
            (
                "checkpoint-positional",
                "memory_v1_checkpoint_save",
                {
                    save_checkpoint["draft"]["runs"] = json!([["ag-fixture", false]]);
                    save_checkpoint
                },
                Some("invalid_arguments"),
            ),
        ] {
            let frame = json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}
            });
            write.write_all(format!("{frame}\n").as_bytes()).await?;
            let response = receive(&mut responses).await?;
            assert_eq!(response["id"], id);
            let result: CallToolResult = serde_json::from_value(response["result"].clone())?;
            let data = result
                .structured_content
                .context("missing checkpoint result")?;
            if let Some(error) = error {
                assert_eq!(result.is_error, Some(true));
                assert_eq!(data, spaces_v1::failure(error, false));
            } else {
                assert_eq!(result.is_error, Some(false));
                assert_eq!(data["data"]["task"], "handoff");
                if name == "memory_v1_checkpoint_get" {
                    assert_eq!(data["data"]["current"]["checked_at_ms"], 42);
                    assert!(data.get("replayed").is_none());
                } else {
                    assert_eq!(data["replayed"], false);
                }
            }
        }
        write.write_all(br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"other","workspace":"demo"}}}
"#).await?;
        let rejected = receive(&mut responses).await?;
        assert_eq!(rejected["id"], 3);
        let rejected: CallToolResult = serde_json::from_value(rejected["result"].clone())?;
        assert_eq!(rejected.is_error, Some(true));
        assert_eq!(
            rejected.structured_content,
            Some(spaces_v1::failure("invalid_arguments", false))
        );
        write.write_all(br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"}}}
"#).await?;
        let successful = receive(&mut responses).await?;
        assert_eq!(successful["id"], 4);
        let successful: CallToolResult = serde_json::from_value(successful["result"].clone())?;
        assert_eq!(successful.is_error, Some(false));
        assert_eq!(
            successful
                .structured_content
                .context("missing success data")?["ok"],
            true
        );

        let create = json!({
            "jsonrpc":"2.0","id":"space-create","method":"tools/call",
            "params":{"name":"memory_v1_space_create","arguments":{
                "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                "client_key":"fixture","kind":"work","name":"Fixture",
                "idempotency_key":"20000000-0000-4000-8000-000000000001"
            }}
        });
        write.write_all(format!("{create}\n").as_bytes()).await?;
        let response = receive(&mut responses).await?;
        assert_eq!(response["id"], "space-create");
        let result: CallToolResult = serde_json::from_value(response["result"].clone())?;
        assert_eq!(result.is_error, Some(false));
        let created = result.structured_content.context("missing space receipt")?;
        assert_eq!(created["replayed"], false);
        assert_eq!(created["data"]["state"], "open");

        let publication = json!({
            "jsonrpc":"2.0","id":"publish","method":"tools/call",
            "params":{"name":"memory_v1_note_publish","arguments":{
                "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                "source":{"space_id":"sp_00000000000000000000000000000002","note_id":"note-1","expect_revision":3},
                "target_space_id":"sp_00000000000000000000000000000001",
                "content":{"category":"fact","title":"Explicit publication","body":"Selected evidence"},
                "idempotency_key":"20000000-0000-4000-8000-000000000002"
            }}
        });
        write
            .write_all(format!("{publication}\n").as_bytes())
            .await?;
        let response = receive(&mut responses).await?;
        assert_eq!(response["id"], "publish");
        let result: CallToolResult = serde_json::from_value(response["result"].clone())?;
        assert_eq!(result.is_error, Some(false));
        let published = result
            .structured_content
            .context("missing publication receipt")?;
        assert_eq!(published["data"]["published_from"][0]["revision"], 3);

        let withdraw = json!({
            "jsonrpc":"2.0","id":"withdraw","method":"tools/call",
            "params":{"name":"memory_v1_note_withdraw","arguments":{
                "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                "space_id":published["data"]["space_id"],"note_id":published["data"]["note_id"],
                "expect_revision":published["data"]["revision"],
                "idempotency_key":"20000000-0000-4000-8000-000000000003"
            }}
        });
        write.write_all(format!("{withdraw}\n").as_bytes()).await?;
        let response = receive(&mut responses).await?;
        assert_eq!(response["id"], "withdraw");
        let result: CallToolResult = serde_json::from_value(response["result"].clone())?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(spaces_v1::failure("space_closed", false))
        );

        for (id, params) in [
            (
                "extra",
                r#"{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"},"space_id":"ignored"}"#,
            ),
            (
                "array",
                r#"{"name":"memory_v1_capabilities","arguments":[]}"#,
            ),
            (
                "duplicate-publication-source",
                r#"{"name":"memory_v1_note_publish","arguments":{"workspace":"demo","source":{"space_id":"work","note_id":"note-1","note_id":"note-2","expect_revision":1}}}"#,
            ),
            (
                "duplicate-checkpoint-assignee",
                // Last-key-wins decoding would send the same valid save as the positive control.
                r#"{"name":"memory_v1_checkpoint_save","arguments":{"workspace":"demo","store_id":"db_00000000000000000000000000000001","checkpoint_store_id":"cp_00000000000000000000000000000002","task":"handoff","expect_revision":0,"idempotency_key":"20000000-0000-4000-8000-000000000004","draft":{"goal":"Review the evidence","stage":"Verify","assignee":"ag-other","assignee":"ag-fixture"}}}"#,
            ),
            (
                "duplicate-archive-session",
                r#"{"name":"memory_v1_recall","arguments":{"workspace":"demo","session":"foreign","session":"allowed","query":"literal"}}"#,
            ),
            (
                "over-u64-a",
                r#"{"name":"memory_v1_note_update_batch","arguments":{"workspace":"demo","items":[{"fields":{"parameters":{"seed":18446744073709551616}}}]}}"#,
            ),
            (
                "over-u64-b",
                r#"{"name":"memory_v1_note_update_batch","arguments":{"workspace":"demo","items":[{"fields":{"parameters":{"seed":18446744073709551617}}}]}}"#,
            ),
            (
                "under-i64",
                r#"{"name":"memory_v1_note_update_batch","arguments":{"workspace":"demo","items":[{"fields":{"parameters":{"seed":-9223372036854775809}}}]}}"#,
            ),
        ] {
            let frame = format!(
                r#"{{"jsonrpc":"2.0","id":"{id}","method":"tools/call","params":{params}}}"#
            );
            write.write_all(format!("{frame}\n").as_bytes()).await?;
            let reply = receive(&mut responses).await?;
            assert_eq!(reply["id"], id);
            let result: CallToolResult = serde_json::from_value(reply["result"].clone())?;
            assert_eq!(result.is_error, Some(true), "{id}");
            assert_eq!(
                result.structured_content,
                Some(spaces_v1::failure("invalid_arguments", false)),
                "{id}"
            );
        }

        let extras = json!({
            "jsonrpc":"2.0","id":"extraneous-root","method":"tools/call",
            "space_id":"ignored",
            "params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"}}
        });
        write.write_all(format!("{extras}\n").as_bytes()).await?;
        let reply = receive(&mut responses).await?;
        assert_eq!(reply["id"], "extraneous-root");
        let result: CallToolResult = serde_json::from_value(reply["result"].clone())?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(spaces_v1::failure("invalid_arguments", false))
        );

        let ascii = "a".repeat(60 * 1024);
        for (id, count, fits_socket) in [
            ("batch-only-limit", 4, true),
            ("batch-and-socket-limit", 5, false),
        ] {
            let items: Vec<_> = (0..count)
                .map(|key| {
                    json!({"key":format!("doc-{key}"),"note":{
                        "category":"document","title":format!("Document {key}"),
                        "body":ascii,"fields":{"doc_kind":"spec","summary":"ASCII document."}
                    }})
                })
                .collect();
            let arguments = json!({
                "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                "space_id":"sp_00000000000000000000000000000001",
                "idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9","items":items
            });
            let request = Request {
                version: VERSION,
                selection: Selection {
                    workspace: Some("demo".into()),
                    cwd: None,
                },
                cursor: None,
                client: Some(PACKAGE_VERSION.into()),
                method: Method::SpacesV1(spaces_v1::Call {
                    operation: spaces_v1::Operation::NoteAddBatch,
                    arguments: arguments.clone(),
                }),
            };
            assert!(serde_json::to_vec(&items)?.len() > agent_memory_core::notes::batch::MAX_BYTES);
            assert_eq!(
                serde_json::to_vec(&request)?.len() < MAX_DOCUMENT_FRAME,
                fits_socket
            );
            let wire = json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"memory_v1_note_add_batch","arguments":arguments}
            });
            let wire = format!("{wire}\n");
            assert!(wire.len() <= 1024 * 1024);
            write.write_all(wire.as_bytes()).await?;
            let reply = receive(&mut responses).await?;
            assert_eq!(reply["id"], id);
            let result: CallToolResult = serde_json::from_value(reply["result"].clone())?;
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content,
                Some(spaces_v1::failure("invalid_arguments", false))
            );
        }

        // A non-batch request can also exceed the socket limit through its envelope.
        let frame = json!({
            "jsonrpc":"2.0","id":"oversized-envelope","method":"tools/call",
            "params":{"name":"memory_v1_capabilities","arguments":{"workspace":"a".repeat(MAX_DOCUMENT_FRAME)}}
        });
        write.write_all(format!("{frame}\n").as_bytes()).await?;
        let reply = receive(&mut responses).await?;
        assert_eq!(reply["id"], "oversized-envelope");
        let result: CallToolResult = serde_json::from_value(reply["result"].clone())?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(spaces_v1::failure("invalid_arguments", false))
        );

        let emoji = "🦀".repeat(12_000);
        let document = |key| {
            json!({"key":key,"note":{
                "category":"document","title":format!("Document {key}"),
                "body":format!("# Document {key}\n\n{emoji}"),
                "fields":{"doc_kind":"spec","summary":"A document for the wire fixture."}
            }})
        };
        let mut frame = json!({
            "jsonrpc":"2.0","id":"escaped-batch","method":"tools/call","params":{
                "name":"memory_v1_note_add_batch",
                "_meta":{"progressToken":"batch-progress","fixture.example/numbers":[123,3.25,2e3,i64::MIN,u64::MAX]},
                "arguments":{
                    "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                    "space_id":"sp_00000000000000000000000000000001",
                    "idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9",
                    "items":[document("first"),document("second")]
                }
            }
        }).to_string().replace('🦀', r"\ud83e\udd80");
        frame.push('\n');
        assert!(frame.len() > 288_000);
        write.write_all(frame.as_bytes()).await?;
        let reply = receive(&mut responses).await?;
        assert_eq!(reply["id"], "escaped-batch");
        let result: CallToolResult = serde_json::from_value(reply["result"].clone())?;
        assert_eq!(result.is_error, Some(false));
        let data = result.structured_content.context("missing batch result")?;
        assert_eq!(data["ok"], true);
        assert_eq!(data["data"]["items"][1]["note_id"], "note-2");
        write.write_all(br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"memory_note_add","arguments":{"workspace":"demo"}}}
"#).await?;
        assert!(receive(&mut responses).await?["error"].is_object());
        drop(write);
        drop(responses);
        ingress.await??;
        session.await??;
        Ok(())
    }

    #[tokio::test]
    async fn conversation_tools_are_available_only_with_a_default_profile_handler() {
        let handler: ConversationHandler = Arc::new(|_, _, _| unreachable!());
        let mut default = memory_with_conversations(Profile::Default, false, None);
        let mut vacuum = memory_with_conversations(
            Profile::Vacuum {
                batch: "b-1".into(),
            },
            false,
            None,
        );
        let default_tools = default.tools();
        let vacuum_tools = vacuum.tools();
        vacuum.conversations = Some(Arc::clone(&handler));
        for server in [&default, &vacuum] {
            assert!(
                server
                    .tools()
                    .iter()
                    .all(|tool| !replay::is_tool(&tool.name))
            );
            assert!(
                server
                    .call_conversation(CallToolRequestParams::new("memory_sessions"), None)
                    .await
                    .is_err()
            );
        }
        default.conversations = Some(handler);
        let tools = default.tools();
        assert_eq!(
            tools[default_tools.len()..]
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "memory_sessions",
                "memory_transcript",
                "memory_decisions",
                "memory_recall",
                "memory_restore",
            ]
        );
        assert!(
            tools[..default_tools.len()]
                .iter()
                .map(|tool| &tool.name)
                .eq(default_tools.iter().map(|tool| &tool.name))
        );
        assert!(
            vacuum
                .tools()
                .iter()
                .map(|tool| &tool.name)
                .eq(vacuum_tools.iter().map(|tool| &tool.name))
        );
    }

    #[tokio::test]
    async fn conversation_calls_forward_cursor_and_transport_metadata() -> Result<()> {
        use serde_json::json;

        let executor_thread = std::thread::current().id();
        let metadata = json!({"turn": "example"});
        let expected_metadata = metadata.clone();
        let mut server = memory_with_conversations(
            Profile::Default,
            true,
            Some(Arc::new(move |name, arguments, metadata| {
                assert_ne!(std::thread::current().id(), executor_thread);
                assert_eq!(name, "memory_recall");
                assert_eq!(arguments, json!({"query": "term", "limit": 1, "offset": 5}));
                assert_eq!(metadata.as_ref(), Some(&expected_metadata));
                Ok("Page\n\nNext cursor: 10".into())
            })),
        );
        let request: CallToolRequestParams = serde_json::from_value(json!({
            "name": "memory_recall",
            "arguments": {"query": "term", "limit": 1, "cursor": "5"},
            "_meta": {"x-codex-turn-metadata": metadata}
        }))?;
        let mut context_only = request.clone();
        context_only.meta = None;
        for (request, context) in [
            (request.clone(), None),
            (request.clone(), Some(&metadata)),
            (context_only, Some(&metadata)),
        ] {
            let result = server.call_conversation(request, context).await?;
            assert_eq!(
                result.structured_content,
                Some(json!({
                    "text": "Page\n\nNext cursor: 10",
                    "cursor": "10",
                    "next_arguments": {"query": "term", "limit": 1, "cursor": "10"}
                }))
            );
        }
        server.structured = false;
        let result = serde_json::to_value(server.call_conversation(request, None).await?)?;
        assert_eq!(result["content"][0]["text"], "Page\n\nNext cursor: 10");
        assert!(result.get("structuredContent").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn conversation_calls_reject_invalid_arguments_and_conflicting_metadata() -> Result<()> {
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let server = memory_with_conversations(
            Profile::Default,
            true,
            Some(Arc::new(move |_, _, metadata| {
                handler_calls.fetch_add(1, Ordering::Relaxed);
                assert!(metadata.is_none());
                bail!("internal handler error");
            })),
        );
        for params in [
            json!({"name": "memory_sessions", "arguments": {"cursor": "invalid"}}),
            json!({"name": "memory_sessions", "arguments": {"x-codex-turn-metadata": "spoof"}}),
        ] {
            let request = serde_json::from_value(params)?;
            assert!(server.call_conversation(request, None).await.is_err());
        }
        let request = serde_json::from_value(json!({
            "name": "memory_sessions",
            "_meta": {"x-codex-turn-metadata": "request"}
        }))?;
        assert!(
            server
                .call_conversation(request, Some(&json!("context")))
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let response = serde_json::to_value(
            server
                .call_conversation(CallToolRequestParams::new("memory_sessions"), None)
                .await?,
        )?;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(response["isError"], true);
        assert_eq!(
            response["content"][0]["text"],
            "Conversation unavailable. Check session enrollment or --conversations-config."
        );
        Ok(())
    }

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

    /// Each tool advertises and round-trips the same optional scope for replay.
    #[test]
    fn scope_wire_shapes() -> Result<()> {
        use serde_json::json;
        let tools = Memory {
            cwd: PathBuf::new(),
            categories: Vec::new(),
            profile: Profile::Default,
            structured: false,
            conversations: None,
            backend: Arc::new(|_| unreachable!()),
        }
        .tools();
        for (method, arguments) in [
            ("search", json!({"query":"quota"})),
            ("pack", json!({"query":"quota","refs":["note-1"]})),
            ("trace", json!({"reference":"note-1"})),
        ] {
            let name = format!("memory_{method}");
            let tool = tools
                .iter()
                .find(|tool| tool.name == name.as_str())
                .context(name)?;
            assert_eq!(tool.input_schema["properties"]["scope"], scope_schema());
            let bare = json!({"method":method,"arguments":arguments});
            let plain: Method = serde_json::from_value(bare.clone())?;
            assert!(
                serde_json::to_value(plain)?["arguments"]
                    .get("scope")
                    .is_none()
            );
            let mut scoped = bare.clone();
            scoped["arguments"]["scope"] = json!({"repo":"demo","path":"src/**/*.rs"});
            let parsed: Method = serde_json::from_value(scoped.clone())?;
            assert_eq!(
                serde_json::to_value(parsed)?["arguments"]["scope"],
                scoped["arguments"]["scope"]
            );
            for scope in [
                json!(null),
                json!("demo"),
                json!({"repo":13}),
                json!({"repo":null}),
                json!({"paths":"src"}),
            ] {
                scoped["arguments"]["scope"] = scope;
                assert!(serde_json::from_value::<Method>(scoped.clone()).is_err());
            }
        }
        assert_eq!(
            ResidentError::from_code("invalid_scope").code(),
            "invalid_scope"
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

    /// Opt-in note projections keep the legacy frame and maintenance behavior of unflagged reads.
    #[test]
    fn notes_only_protocol_reads_are_opt_in() -> Result<()> {
        let list: Method = serde_json::from_value(serde_json::json!({
            "method": "note_list", "arguments": {"notes_only": true, "include_detail": true}
        }))?;
        assert_eq!(list.reply_limit(), MAX_DOCUMENT_FRAME);
        assert!(list.is_note_method() && !list.writes_notes());
        let ordinary_list = Method::NoteList(NoteListArgs::default());
        assert_eq!(ordinary_list.reply_limit(), MAX_FRAME);
        let digest: Method = serde_json::from_value(serde_json::json!({
            "method": "review_digest", "arguments": {"notes_only": true}
        }))?;
        assert!(digest.is_note_method() && !digest.writes_notes());
        let ordinary_digest = Method::ReviewDigest(ReviewDigestArgs::default());
        assert!(ordinary_digest.is_note_method() && ordinary_digest.writes_notes());
        Ok(())
    }

    /// The batch methods are offered only by the default MCP profile and share the socket types.
    #[test]
    fn note_batch_tools_use_the_default_profile() -> Result<()> {
        let default = memory_with_conversations(Profile::Default, false, None).tools();
        let vacuum = memory_with_conversations(
            Profile::Vacuum {
                batch: "b-1".into(),
            },
            false,
            None,
        )
        .tools();
        for name in [
            "memory_note_add_batch",
            "memory_note_update_batch",
            "memory_show_batch",
        ] {
            assert!(default.iter().any(|tool| tool.name == name));
            assert!(!vacuum.iter().any(|tool| tool.name == name));
        }
        for (single_name, batch_name, required) in [
            (
                "memory_note_add",
                "memory_note_add_batch",
                serde_json::json!(["category", "title", "body"]),
            ),
            (
                "memory_note_update",
                "memory_note_update_batch",
                serde_json::json!(["id", "expect_revision"]),
            ),
        ] {
            let single = default
                .iter()
                .find(|tool| tool.name == single_name)
                .context(single_name)?;
            let batch = default
                .iter()
                .find(|tool| tool.name == batch_name)
                .context(batch_name)?;
            let item = &batch.input_schema["properties"]["items"]["items"];
            assert_eq!(item["required"], serde_json::json!(["key", "note"]));
            let note = &item["properties"]["note"];
            assert_eq!(note["required"], required);
            assert_eq!(note["additionalProperties"], false);
            let mut expected = single.input_schema["properties"].clone();
            let properties = expected.as_object_mut().context("single note properties")?;
            for field in ["workspace", "cwd", "cursor"] {
                properties.remove(field);
            }
            assert_eq!(note["properties"], expected);
        }
        let mut update: Method = serde_json::from_value(serde_json::json!({
            "method":"note_update_batch",
            "arguments":{
                "idempotency_key":"batch-1",
                "items":[{"key":"one","note":{"id":"note-7","expect_revision":2,"body":"An updated claim."}}]
            }
        }))?;
        assert!(update.is_note_method() && update.writes_notes());
        update.set_author(AuthorHint {
            session_id: Some("session-1".into()),
            ..Default::default()
        });
        let wire = serde_json::to_value(update)?;
        assert_eq!(wire["arguments"]["author"]["session_id"], "session-1");
        assert_eq!(wire["arguments"]["items"][0]["note"]["expect_revision"], 2);
        let mut wrong_scope = wire;
        wrong_scope["arguments"]["items"][0]["note"]["workspace"] = "other".into();
        assert!(serde_json::from_value::<Method>(wrong_scope).is_err());
        let show: Method = serde_json::from_value(serde_json::json!({
            "method":"show_batch","arguments":{"refs":["note-7#methods","note-7#findings"]}
        }))?;
        assert!(!show.is_note_method() && !show.writes_notes());
        assert_eq!(show.reply_limit(), MAX_DOCUMENT_FRAME);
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
            Method::ReviewDigest(ReviewDigestArgs {
                ack: None,
                notes_only: None
            })
        ));
        Ok(())
    }

    /// Each profile exposes one complete guide derived from the writer's tables.
    /// Related tools point to it, and paged reads explain how to follow the cursor.
    #[test]
    fn note_tool_descriptions_name_limits_fields_links_and_cursor() -> Result<()> {
        let shape = note_shape();
        for part in [
            "Limits: title ≤120 chars, body ≤4000 bytes (task ≤16000, document ≤65536), labels ≤8, links ≤16.",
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
            "metrics maps names to {value: number, unit: string, source: memory ref",
            "An after_costs metric requires an explicit cost_model that includes fees",
        ] {
            assert!(shape.contains(part), "{part}\n{shape}");
        }
        let tools = Memory {
            cwd: PathBuf::new(),
            categories: agent_memory_core::notes::CATEGORIES
                .iter()
                .map(|category| category.name.to_owned())
                .collect(),
            profile: Profile::Default,
            structured: false,
            conversations: None,
            backend: Arc::new(|_| unreachable!()),
        }
        .tools();
        let description = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref().map(str::to_owned))
        };
        let guide = description("memory_note_add").context("add")?;
        assert!(guide.contains(&shape));
        assert_eq!(guide.matches("Limits:").count(), 1);
        assert!(guide.len() < 3600, "memory_note_add: {} bytes", guide.len());
        for name in [
            "memory_note_update",
            "memory_note_add_batch",
            "memory_note_update_batch",
            "memory_note_supersede",
            "memory_note_review",
        ] {
            let text = description(name).context(name)?;
            assert!(text.contains("memory_note_add"), "{name}: {text}");
            assert!(!text.contains("Limits:"), "{name}: {text}");
            assert!(text.len() < 3600, "{name}: {} bytes", text.len());
        }
        let vacuum = memory_with_conversations(
            Profile::Vacuum {
                batch: "b-1".into(),
            },
            false,
            None,
        )
        .tools();
        let vacuum_description = |name: &'static str| {
            vacuum
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref())
                .context(name)
        };
        let guide = vacuum_description("memory_note_update")?;
        assert!(guide.contains(&shape));
        assert_eq!(guide.matches("Limits:").count(), 1);
        assert!(
            guide.len() < 3600,
            "memory_note_update: {} bytes",
            guide.len()
        );
        let supersede = vacuum_description("memory_note_supersede")?;
        assert!(supersede.contains("memory_note_update"));
        assert!(!supersede.contains("Limits:"));
        // A schema default would be filled in by some clients and shrink a task brief.
        let brief_budget = tools
            .iter()
            .find(|tool| tool.name == "memory_brief")
            .map(|tool| tool.input_schema["properties"]["budget"].clone())
            .context("memory_brief budget")?;
        assert!(brief_budget.get("default").is_none(), "{brief_budget}");
        assert!(
            brief_budget["description"]
                .as_str()
                .is_some_and(|text| text.contains("1800") && text.contains("4000")),
            "{brief_budget}"
        );
        // Count every description and serialized schema for the default tool set.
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

    /// The write-free brief is its own read-only note-lane method with the brief's arguments
    /// and reply limit, and its refusal code round-trips.
    #[test]
    fn brief_read_wire_shape() -> Result<()> {
        let arguments = serde_json::json!({"budget": 900, "counts": true, "repo": "app"});
        let read: Method = serde_json::from_value(serde_json::json!({
            "method": "brief_read", "arguments": arguments
        }))?;
        assert!(!read.writes_notes() && read.is_note_method());
        assert_eq!(read.reply_limit(), MAX_FRAME);
        let Method::BriefRead(args) = &read else {
            anyhow::bail!("wrong method");
        };
        let brief: Method = serde_json::from_value(serde_json::json!({
            "method": "brief", "arguments": arguments
        }))?;
        assert!(matches!(&brief, Method::Brief(same) if same == args));
        assert_eq!(read.reply_limit(), brief.reply_limit());
        assert_eq!(
            serde_json::to_value(&read)?,
            serde_json::json!({"method": "brief_read", "arguments": arguments})
        );
        // The closed method set rejects a name it does not know at parse, which is how a
        // resident that predates `brief_read` refuses it.
        assert!(
            serde_json::from_value::<Method>(serde_json::json!({
                "method": "brief_read_next", "arguments": arguments
            }))
            .is_err()
        );
        let code = ResidentError::NotesUpgrade.code();
        assert_eq!(code, "notes_upgrade_required");
        assert_eq!(ResidentError::from_code(code).code(), code);
        Ok(())
    }

    /// `locate` takes no arguments and is neither a note nor a checkpoint method.
    #[test]
    fn locate_wire_shape() -> Result<()> {
        let wire = serde_json::json!({"method": "locate"});
        let locate: Method = serde_json::from_value(wire.clone())?;
        assert!(matches!(locate, Method::Locate));
        assert!(!locate.writes_notes() && !locate.is_note_method());
        assert!(!locate.is_checkpoint_method());
        assert_eq!(serde_json::to_value(&locate)?, wire);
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
                conversations: None,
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

    /// The retired Markdown migration method is no longer part of the closed method set.
    #[test]
    fn retired_markdown_migration_method_is_rejected() {
        for action in ["status", "scan", "apply", "reconcile_interrupted"] {
            let request = serde_json::json!({
                "version": VERSION,
                "method": "markdown_migration",
                "selection": {"workspace": "alpha"},
                "arguments": {"action": action},
            });
            assert!(
                serde_json::from_value::<Request>(request).is_err(),
                "{action}"
            );
        }
    }

    /// The restore read is its own wire method and stays on the authenticated resident.
    #[test]
    fn checkpoint_restore_is_a_checkpoint_method() -> anyhow::Result<()> {
        let method = Method::CheckpointRestore;
        assert!(method.is_checkpoint_method());
        assert!(!method.writes_notes());
        assert_eq!(
            serde_json::to_value(&method)?,
            serde_json::json!({"method": "checkpoint_restore"})
        );
        Ok(())
    }
}
