//! Wire types for the small, task-scoped handoff store.

use serde::{Deserialize, Serialize};

/// Detect reserved v1 fields before a legacy checkpoint call can ignore them.
pub fn has_v1_checkpoint_fields(value: &serde_json::Value) -> bool {
    let has_reserved = |value: &serde_json::Value| {
        [
            "scope",
            "store_id",
            "checkpoint_store_id",
            "idempotency_key",
            "draft",
        ]
        .into_iter()
        .any(|field| value.get(field).is_some())
    };
    has_reserved(value) || value.get("selection").is_some_and(has_reserved)
}

/// Read and reconcile one checkpoint. A worker supplies its exact execution ID.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckpointGetArgs {
    /// Stable task key within the workspace.
    pub task: String,
    /// Optional worker identity claim, verified against the socket peer.
    pub execution: Option<String>,
}

/// Create or replace one task checkpoint under an optimistic revision check.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckpointSaveArgs {
    /// Stable task key within the workspace.
    pub task: String,
    /// Zero for creation, otherwise the revision returned by the last read.
    pub expect_revision: u64,
    /// Optional worker identity claim, verified against the socket peer.
    pub execution: Option<String>,
    /// Complete replacement for the authored checkpoint fields.
    pub checkpoint: CheckpointDraft,
}

/// Explicit handoff data. This type has no transcript, tool input or executable fields.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointDraft {
    /// Task objective already suitable for a handoff.
    pub goal: String,
    /// Exact Agent Run execution assigned to the task, set by the workspace owner.
    pub assignee: String,
    /// Current milestone, an outcome or handoff description.
    pub stage: String,
    /// Exact Run execution IDs and explicit review flags.
    #[serde(default)]
    pub runs: Vec<CheckpointRun>,
    /// Workspace-local experiment note IDs.
    #[serde(default)]
    pub experiments: Vec<String>,
    /// Workspace-local references to intermediate results.
    #[serde(default)]
    pub links: Vec<CheckpointLink>,
    /// Outstanding verification, in handoff order.
    #[serde(default)]
    pub remaining_checks: Vec<String>,
}

/// A Run execution referenced by the checkpoint author.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRun {
    /// Exact execution ID.
    pub id: String,
    /// A known need for review, independent of execution success.
    #[serde(default)]
    pub review_required: bool,
}

/// Kind of intermediate result reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointLinkKind {
    /// An indexed and verified Run report, by execution ID.
    Report,
    /// A pinned, indexed repository file.
    File,
    /// A workspace note.
    Note,
}

/// An intermediate result reference. Links are checked on each restore.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointLink {
    /// Evidence kind.
    pub kind: CheckpointLinkKind,
    /// Exact Memory reference, suitable for memory_show.
    pub reference: String,
}

/// A lifecycle hint with no task key, execution claim or payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointEvent {
    /// Native session began or resumed.
    SessionStart,
    /// An opportunistic periodic capture of observations.
    Periodic,
    /// Immediately before host compaction.
    PreCompact,
}
