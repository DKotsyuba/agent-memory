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
    /// Immutable snapshot revisions by workspace-local repository name.
    pub revisions: BTreeMap<String, Vec<String>>,
    /// Number of verified report records indexed.
    pub reports: usize,
    /// Number of unavailable or unverifiable report records skipped.
    pub unavailable_reports: usize,
}

/// Collect immutable or verified source data for one local workspace.
pub trait SourcePlugin {
    /// Read and redact a source's snapshot, or return an error for a required source failure.
    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch>;
}
