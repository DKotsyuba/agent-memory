//! Read completed, verified Agent Run reports through the local state and CLI.

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use agent_memory_core::{
    chunk::{Origin, chunks},
    redact::Redactor,
    source::{SourceBatch, SourcePlugin},
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_FILE: usize = 1_000_000;

/// Agent Run report source with a workspace-local provenance filter.
pub struct RunSource<'a> {
    /// Local Agent Run state directory.
    pub home: &'a Path,
    /// Agent Run executable with support for execution-pinned answers.
    pub binary: &'a Path,
    /// Additional workdir prefixes for current or historical agents.
    pub workdirs: &'a [PathBuf],
    /// Configured repository and worktree checkouts.
    pub checkout_dirs: Vec<PathBuf>,
    /// Benchmark and project-specific run IDs that must never be indexed.
    pub excluded: BTreeSet<String>,
}

impl SourcePlugin for RunSource<'_> {
    /// Filter report provenance before asking Agent Run to verify an answer.
    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch> {
        let mut snapshot = SourceBatch::default();
        let excluded = &self.excluded;
        let marker = Regex::new(
            r"(?i)TRIAL-RULES|measurement\s+trial|memtrial|blind\s+grader|failure\s+analysis|hard\s+cross-project\s+questions|^memory proto",
        )?;
        let id_pattern = Regex::new(r"^ag-[0-9]{8}-[0-9]{6}-[a-f0-9]{10}$")?;
        let allowed = report_dirs(self)?;
        let conn = Connection::open_with_flags(
            self.home.join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .context("open Agent Run report metadata")?;
        // The CLI answer view verifies completion and integrity. The metadata DB supplies the
        // full task because Run's listing view projects only a short task summary.
        let mut query = conn.prepare(
            "SELECT id, coalesce(display_name,id), task, workdir, date(finished_at,'unixepoch'), answer_sha256
             FROM agents WHERE finished_at IS NOT NULL AND answer_path IS NOT NULL ORDER BY id",
        )?;
        let mut rows = query.query([])?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let task: String = row.get(2)?;
            let workdir: String = row.get(3)?;
            let dir = Path::new(&workdir);
            if excluded.contains(&id)
                || !id_pattern.is_match(&id)
                || marker.is_match(name.trim())
                || marker.is_match(&task)
                || dir
                    .components()
                    .any(|part| matches!(part, Component::ParentDir))
                || !allowed.iter().any(|root| dir.starts_with(root))
            {
                continue;
            }
            candidates.push((
                id,
                name,
                task,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ));
        }
        drop(rows);
        drop(query);
        drop(conn);
        for (id, name, task, date, digest) in candidates {
            match answer(self, &id, digest.as_deref(), excluded) {
                Ok(Some(body)) => {
                    // Reports can contain copied benchmark material even when the task was generic.
                    if marker.is_match(&body) {
                        continue;
                    }
                    let content =
                        redactor.text(&format!("## Task\n{task}\n\n## Final answer\n{body}"));
                    snapshot.chunks.extend(chunks(
                        Origin::Report { id: &id },
                        date.as_deref(),
                        &redactor.text(&name),
                        &content,
                    ));
                    snapshot.reports += 1;
                }
                Ok(None) => snapshot.unavailable_reports += 1,
                Err(error) => {
                    snapshot.unavailable_reports += 1;
                    eprintln!("report {id} skipped: {error:#}");
                }
            }
        }
        Ok(snapshot)
    }
}

/// Family checkout directories and historical managed worktrees for report provenance.
fn report_dirs(config: &RunSource<'_>) -> Result<BTreeSet<std::path::PathBuf>> {
    let mut allowed = BTreeSet::new();
    for path in config.workdirs {
        // A report may outlive its worktree. Normalize the parent before matching
        // the workdir prefix recorded by Run.
        let normalized = if path.exists() {
            path.canonicalize()?
        } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            match parent.canonicalize() {
                Ok(parent) => parent.join(name),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        } else {
            continue;
        };
        allowed.insert(normalized);
    }
    for path in &config.checkout_dirs {
        allowed.insert(path.canonicalize()?);
    }
    Ok(allowed)
}

/// The verified-answer projection; absent answers carry no artifact.
#[derive(Deserialize)]
struct Answer {
    agent_id: String,
    available: bool,
    inline_complete: bool,
    content: Option<String>,
    relative_path: Option<String>,
    sha256: Option<String>,
}

/// Load an answer only after Run's verification, hashing any large on-disk artifact.
fn answer(
    config: &RunSource<'_>,
    id: &str,
    digest: Option<&str>,
    excluded: &BTreeSet<String>,
) -> Result<Option<String>> {
    let mut cli = Command::new(config.binary);
    let json = capture(
        cli.arg("answer")
            .arg("--home")
            .arg(config.home)
            .arg("--run-id")
            .arg(id)
            .arg(id),
        2 * MAX_FILE,
        "read verified Agent Run answer",
    )?;
    let result: Answer = serde_json::from_slice(&json)
        .map_err(|_| anyhow::anyhow!("invalid Agent Run answer projection"))?;
    if !result.available || excluded.contains(&result.agent_id) {
        return Ok(None);
    }
    if let Some(digest) = digest {
        ensure!(
            result.sha256.as_deref() == Some(digest),
            "Agent Run returned a different execution proof"
        );
    }
    let bytes = if result.inline_complete {
        result
            .content
            .context("missing inline report")?
            .into_bytes()
    } else {
        let rel = result
            .relative_path
            .as_deref()
            .map(Path::new)
            .context("missing report artifact path")?;
        ensure!(
            rel.components()
                .all(|part| matches!(part, Component::Normal(_))),
            "invalid report artifact path"
        );
        let root = config.home.join("agents").join(id).canonicalize()?;
        let path = root.join(rel).canonicalize()?;
        ensure!(
            path.starts_with(&root),
            "report artifact escaped its Run directory"
        );
        read_bounded(&path)?
    };
    ensure!(bytes.len() <= MAX_FILE, "report exceeds size limit");
    let digest = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        result.sha256.as_deref() == Some(&digest),
        "report failed integrity check"
    );
    Ok(text_file(bytes))
}
/// Fetch a bounded command result without exposing subprocess diagnostics or source bytes.
fn capture(command: &mut Command, limit: usize, operation: &str) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| operation.to_owned())?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .context("missing subprocess stdout")?
        .take(u64::try_from(limit)? + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() > limit {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result.with_context(|| operation.to_owned())?;
    ensure!(
        bytes.len() <= limit,
        "{operation}: output exceeds size limit"
    );
    ensure!(status.success(), "{operation}: {status}");
    Ok(bytes)
}

/// Read a local text candidate up to one byte beyond the accepted limit.
fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Ignore oversized, binary, and non-UTF-8 source files.
fn text_file(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() > MAX_FILE || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}
