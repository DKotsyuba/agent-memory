//! Snapshot contract shared by independently registered sources.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{chunk::Chunk, redact::Redactor};

/// One member repository and explicitly selected linked worktrees.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// Stable workspace-local repository name.
    pub name: String,
    /// Repository path, resolved against the project root for use by a source.
    pub path: PathBuf,
    /// Configured checkout paths resolved against the same root.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<PathBuf>,
}

/// Searchable material and coverage metadata supplied by one source.
#[derive(Default)]
pub struct SourceBatch {
    /// Redacted chunks ready for storage and embedding.
    pub chunks: Vec<Chunk>,
    /// Committed files available for language indexing.
    pub files: Vec<SnapshotFile>,
    /// Verified file and hunk observations from committed history.
    pub changes: Vec<Change>,
    /// Immutable commits whose source changes can be collected separately.
    pub commits: Vec<CommitSource>,
    /// Verified, full-text records from a successfully collected durable source.
    pub records: Option<(crate::archive::RecordSource, Vec<crate::archive::Record>)>,
    /// Immutable snapshot revisions by workspace-local repository name.
    pub revisions: BTreeMap<String, Vec<String>>,
    /// Configured checkout names by repository and selected exact revision.
    pub worktrees: BTreeMap<String, BTreeMap<String, String>>,
    /// Number of verified report records indexed.
    pub reports: usize,
    /// Number of unavailable or unverifiable report records skipped.
    pub unavailable_reports: usize,
}

/// Collect immutable or verified source data for one local workspace.
pub trait SourcePlugin: Sync {
    /// Cheap immutable source identity used to admit an unchanged refresh.
    fn stamp(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Collect source reachability evidence after the snapshot contents are available.
    fn history(&self, _commits: &[CommitSource], _redactor: &Redactor) -> Result<Vec<Change>> {
        Ok(Vec::new())
    }

    /// Read and redact a source's snapshot, or return an error for a required source failure.
    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch>;
}

/// Tracked source file at an immutable snapshot, before language indexing.
pub struct SnapshotFile {
    /// Workspace member display name.
    pub repo: String,
    /// Selected revision.
    pub rev: String,
    /// Repository-relative path.
    pub path: String,
    /// Configured file category.
    pub kind: crate::classify::FileKind,
    /// Redacted snapshot contents.
    pub body: String,
}

/// First-parent diff evidence with the exact source whose lines the hunk describes.
pub struct Change {
    /// Workspace member name.
    pub repo: String,
    /// Commit introducing the change.
    pub commit: String,
    /// Revision containing the changed lines (parent for deletion-only hunks).
    pub rev: String,
    /// Repository-relative path.
    pub path: String,
    /// Real changed coordinates; empty when only the path can be verified.
    pub ranges: Vec<crate::reference::Lines>,
    /// Redacted historical blob, when locally available.
    pub body: Option<std::sync::Arc<str>>,
    /// Cached declaration evidence when this source has already been parsed.
    pub projection: Option<HistoryProjection>,
}

/// Source identity and exact syntax matches for immutable historical hunks.
#[derive(Serialize, Deserialize)]
pub struct HistoryProjection {
    /// Digest of the redacted historical blob.
    pub digest: [u8; 32],
    /// Matches ordered by hunk and then declaration ordinal.
    pub matches: Vec<HistoryMatch>,
}

/// A syntax declaration directly intersecting a historical hunk.
#[derive(Serialize, Deserialize)]
pub struct HistoryMatch {
    /// Declaration ordinal at the historical revision.
    pub ordinal: usize,
    /// Original diff coordinates.
    pub hunk: crate::reference::Lines,
    /// Declaration coordinates.
    pub site: crate::language::Site,
    /// Source name at this revision.
    pub name: String,
    /// Redacted declaration excerpt.
    pub preview: String,
    /// Explicit test declaration.
    pub test: bool,
}

/// Verified commit identity passed to a source's historical evidence reader.
pub struct CommitSource {
    /// Workspace member name.
    pub repo: String,
    /// Full commit object ID.
    pub rev: String,
    /// First parent, when present.
    pub parent: Option<String>,
}
