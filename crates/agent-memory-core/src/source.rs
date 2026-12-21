//! Snapshot contract shared by independently registered sources.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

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
    /// Snapshot base: `HEAD` or a remote-tracking branch such as `origin/master`.
    /// Omitted means [`DEFAULT_BASE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// Snapshot base of a member repository without an explicit `base`.
pub const DEFAULT_BASE: &str = "origin/main";

impl Repo {
    /// The configured snapshot base, which is also the ref alias for its pinned revision.
    pub fn base(&self) -> &str {
        self.base.as_deref().unwrap_or(DEFAULT_BASE)
    }

    /// The Git revision to resolve for the snapshot base: `HEAD` or `refs/remotes/<base>`.
    pub fn base_revision(&self) -> String {
        match self.base() {
            "HEAD" => "HEAD".to_owned(),
            remote => format!("refs/remotes/{remote}"),
        }
    }
}

/// Searchable material and coverage metadata supplied by one source.
#[derive(Default)]
pub struct SourceBatch {
    /// Redacted chunks ready for storage and embedding.
    pub chunks: Vec<Chunk>,
    /// Committed files available for language indexing.
    pub files: Vec<SnapshotFile>,
    /// Canonical file references whose searchable chunks are covered by migrated notes.
    pub suppressed_files: BTreeSet<String>,
    /// SHA-256 of exact pre-redaction bytes for requested canonical file references.
    pub raw_source_digests: BTreeMap<String, String>,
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
    /// Newly observed execution windows and committed transcript cursors.
    pub work_runs: Vec<crate::work::RunWindow>,
    /// Workspace memberships attested by Run admission.
    pub work_pool_bindings: Vec<crate::work::PoolBinding>,
    /// Observer-verified Pool seat and Run lineage links.
    pub work_members: Vec<crate::work::PoolMember>,
    /// Completed observer history cursors.
    pub work_pool_cursors: Vec<(String, u64)>,
    /// Observer-safe authorship by archived Pool post.
    pub work_pool_posts: Vec<crate::work::PoolPost>,
    /// Pool observer coverage for this collection, when the Pool source ran.
    pub work_pool_health: Option<crate::work::PoolHealth>,
    /// Complete conversation-owner observation for retention reconciliation.
    pub work_present: Option<(
        crate::archive::RecordSource,
        std::collections::BTreeSet<String>,
    )>,
    /// Detected benchmark lineage IDs, never eligible for archival.
    pub work_excluded: std::collections::BTreeSet<String>,
    /// Count of unavailable or incomplete transcript excerpts.
    pub work_gaps: usize,
    /// Number of verified report records indexed.
    pub reports: usize,
    /// Number of unavailable or unverifiable report records skipped.
    pub unavailable_reports: usize,
    /// Inputs skipped by this source, each naming the repository or path, the revision and the
    /// cause. A build with warnings still publishes.
    pub warnings: Vec<String>,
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

    /// Enrich normal collection with already known workspace execution provenance.
    fn collect_work(
        &self,
        redactor: &Redactor,
        _known: &crate::work::SourceState,
    ) -> Result<SourceBatch> {
        self.collect(redactor)
    }

    /// Match retained Git reflog evidence to execution windows.
    fn work_commits(
        &self,
        _runs: &[crate::work::RunWindow],
        _redactor: &Redactor,
    ) -> Result<Vec<crate::work::WorkCommit>> {
        Ok(Vec::new())
    }

    /// Read and redact a source's snapshot, or return an error for a required source failure.
    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch>;

    /// Collect a refresh with exact source SHA-256 digests for requested file paths.
    fn collect_with_source_digests(
        &self,
        redactor: &Redactor,
        known: &crate::work::SourceState,
        _wants_digest: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> Result<SourceBatch> {
        self.collect_work(redactor, known)
    }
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

/// Open a blocking Unix stream authenticated by the kernel's peer UID.
///
/// A service outside the client's PID namespace has no visible peer PID.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn connect_peer(path: &std::path::Path, uid: u32) -> Result<std::os::unix::net::UnixStream> {
    use std::{os::unix::net::UnixStream, sync::LazyLock};

    static IO: LazyLock<std::io::Result<tokio::runtime::Runtime>> = LazyLock::new(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
    });
    let runtime = IO
        .as_ref()
        .map_err(|error| anyhow::anyhow!("could not initialize Unix transport: {error}"))?;
    let stream = UnixStream::connect(path)?;
    stream.set_nonblocking(true)?;
    let _runtime = runtime.enter();
    let stream = tokio::net::UnixStream::from_std(stream)?;
    anyhow::ensure!(
        stream.peer_cred()?.uid() == uid,
        "Unix source peer UID mismatch"
    );
    let stream = stream.into_std()?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}
