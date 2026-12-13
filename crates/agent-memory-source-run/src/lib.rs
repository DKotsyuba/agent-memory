//! Read completed, verified Agent Run reports through the local state and CLI.

mod conversation;

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use agent_memory_core::{
    archive::{Reconstruction, Record, RecordSource, RecordState, valid_id},
    redact::Redactor,
    source::{SourceBatch, SourcePlugin},
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_FILE: usize = 16 * 1024 * 1024;

/// Agent Run report source with a workspace-local provenance filter.
pub struct RunSource<'a> {
    /// Local Agent Run state directory.
    pub home: &'a Path,
    /// Agent Run executable with support for execution-pinned answers.
    pub binary: &'a Path,
    /// Optional owner-authorized operator endpoint for completion polling and verification.
    pub broker_socket: Option<&'a Path>,
    /// Additional workdir prefixes for current or historical agents.
    pub workdirs: &'a [PathBuf],
    /// Configured repository and worktree checkouts.
    pub checkout_dirs: Vec<PathBuf>,
    /// Configured repository identities for assigning report provenance.
    pub member_repos: &'a [agent_memory_core::source::Repo],
    /// Benchmark and project-specific run IDs that must never be indexed.
    pub excluded: BTreeSet<String>,
}

/// Checkpoint reconciliation reads only bounded execution metadata from the local database.
/// It does not invoke Agent Run, load report bodies, or resolve a lineage to a later run.
pub struct CheckpointRuns {
    conn: Connection,
    allowed: BTreeSet<PathBuf>,
    excluded: BTreeSet<String>,
}

/// The exact run row and its recorded and normalized workspace path.
pub struct CheckpointRunState {
    /// Agent Run's status string.
    pub status: String,
    /// Terminal time recorded by Agent Run.
    pub finished_at: Option<f64>,
    /// Original workdir in the execution row.
    pub recorded_workdir: PathBuf,
    /// Workdir normalized against the filesystem.
    pub workdir: PathBuf,
}

impl CheckpointRuns {
    /// Open the local read-only evidence source with the workspace provenance filter.
    pub fn open(source: &RunSource<'_>) -> Result<Self> {
        let conn = Connection::open_with_flags(
            source.home.join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(250))?;
        Ok(Self {
            conn,
            allowed: report_dirs(source),
            excluded: source.excluded.clone(),
        })
    }

    /// Return state and terminal time only for a visible exact execution.
    pub fn status(&self, id: &str) -> Result<Option<CheckpointRunState>> {
        if !valid_id(id) || self.excluded.contains(id) {
            return Ok(None);
        }
        let row: Option<(String, Option<f64>, PathBuf)> = self
            .conn
            .prepare_cached("SELECT status,finished_at,workdir FROM agents WHERE id=?")?
            .query_row([id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    PathBuf::from(row.get::<_, String>(2)?),
                ))
            })
            .optional()?;
        Ok(row.and_then(|(status, finished_at, dir)| {
            if !dir.is_absolute() || !in_report_dirs(&dir, &self.allowed) {
                return None;
            }
            let workdir = checkpoint_path(&dir).ok()?;
            in_report_dirs(&workdir, &self.allowed).then_some(CheckpointRunState {
                status,
                finished_at,
                recorded_workdir: dir,
                workdir,
            })
        }))
    }
}

impl SourcePlugin for RunSource<'_> {
    fn stamp(&self) -> Result<Option<String>> {
        let conn = Connection::open_with_flags(
            self.home.join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .context("open Agent Run refresh metadata")?;
        let allowed = report_dirs(self);
        let mut query = conn.prepare(
            "SELECT id,workdir,finished_at,answer_sha256,answer_bytes
             FROM agents WHERE finished_at IS NOT NULL ORDER BY id",
        )?;
        let mut rows = query.query([])?;
        let mut digest = Sha256::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let dir: String = row.get(1)?;
            if self.excluded.contains(&id) || !in_report_dirs(Path::new(&dir), &allowed) {
                continue;
            }
            digest.update(serde_json::to_vec(&(
                id,
                dir,
                row.get::<_, f64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))?);
        }
        if self.broker_socket.is_some() {
            digest.update(completions(self, &allowed)?);
        }
        Ok(Some(format!("{:x}", digest.finalize())))
    }

    fn collect_work(
        &self,
        redactor: &Redactor,
        known: &agent_memory_core::work::SourceState,
    ) -> Result<SourceBatch> {
        let mut batch = self.collect(redactor)?;
        conversation::collect(self, redactor, &known.runs, &mut batch)?;
        Ok(batch)
    }

    /// Filter report provenance before asking Agent Run to verify an answer.
    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch> {
        let mut snapshot = SourceBatch::default();
        let excluded = &self.excluded;
        let marker = Regex::new(
            r"(?i)TRIAL-RULES|measurement\s+trial|memtrial|blind\s+grader|failure\s+analysis|hard\s+cross-project\s+questions|^memory proto",
        )?;
        let id_pattern = Regex::new(r"^ag-[0-9]{8}-[0-9]{6}-[a-f0-9]{10}$")?;
        let (allowed, warnings) = report_dirs_checked(self);
        snapshot.warnings = warnings;
        let conn = Connection::open_with_flags(
            self.home.join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .context("open Agent Run report metadata")?;
        // The CLI answer view verifies completion and integrity. The metadata DB supplies the
        // full task because Run's listing view projects only a short task summary.
        let mut query = conn.prepare(
            "SELECT id, coalesce(display_name,id), task, workdir, finished_at, answer_sha256
             FROM agents WHERE finished_at IS NOT NULL AND answer_path IS NOT NULL ORDER BY id",
        )?;
        let mut rows = query.query([])?;
        let mut candidates: Vec<Candidate> = Vec::new();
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
                || !in_report_dirs(dir, &allowed)
            {
                continue;
            }
            candidates.push((
                id,
                name,
                task,
                row.get::<_, Option<f64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                report_repo(dir, self.member_repos),
            ));
        }
        drop(rows);
        drop(query);
        drop(conn);
        // Each answer is verified by its own Agent Run call; a few run at once and the
        // results are taken in candidate order.
        let answers: Vec<_> = {
            use rayon::prelude::*;
            let verify = |candidates: &[Candidate]| -> Vec<_> {
                candidates
                    .par_iter()
                    .map(|(id, _, _, _, digest, _)| answer(self, id, digest.as_deref(), excluded))
                    .collect()
            };
            match rayon::ThreadPoolBuilder::new()
                .num_threads(ANSWER_CALLS)
                .build()
            {
                Ok(pool) => pool.install(|| verify(&candidates)),
                Err(_) => verify(&candidates),
            }
        };
        let mut records = Vec::new();
        for ((id, name, task, completed_at, _, repo), verified) in
            candidates.into_iter().zip(answers)
        {
            match verified {
                Ok(Some(answer)) => {
                    if marker.is_match(&answer.body) {
                        continue;
                    }
                    let body = redactor.text(&format!(
                        "## Task\n{task}\n\n## Final answer\n{}",
                        answer.body
                    ));
                    records.push(Record {
                        source: RecordSource::Report,
                        id,
                        agent_id: Some(answer.agent_id),
                        kind: "run-answer".into(),
                        digest: answer.digest,
                        digest_kind: "answer-sha256",
                        completed_at,
                        title: redactor.text(&name),
                        body: std::sync::Arc::from(body),
                        repo,
                        state: RecordState::Live,
                    });
                    snapshot.reports += 1;
                }
                Ok(None) => snapshot.unavailable_reports += 1,
                Err(error) => {
                    snapshot.unavailable_reports += 1;
                    eprintln!("report {id} skipped: {error:#}");
                }
            }
        }
        snapshot.records = Some((RecordSource::Report, records));
        Ok(snapshot)
    }
}

/// Concurrent `agent-run answer` calls while verifying report answers.
const ANSWER_CALLS: usize = 6;

/// A finished report waiting for answer verification: ID, name, task, completion time,
/// recorded answer digest and member repository.
type Candidate = (
    String,
    String,
    String,
    Option<f64>,
    Option<String>,
    Option<String>,
);

/// Poll bounded operator listing pages and hash finished rows in this workspace.
fn completions(config: &RunSource<'_>, allowed: &BTreeSet<PathBuf>) -> Result<Vec<u8>> {
    let mut offset = 0;
    let mut candidates = std::collections::BTreeMap::new();
    for _ in 0..128 {
        let mut cli = Command::new(config.binary);
        cli.arg("agents")
            .arg("--home")
            .arg(config.home)
            .arg("--limit")
            .arg("100")
            .arg("--offset")
            .arg(offset.to_string());
        if let Some(socket) = config.broker_socket {
            cli.arg("--broker-socket").arg(socket);
        }
        let bytes = capture(&mut cli, 2 * MAX_FILE, "poll Agent Run completed reports")?;
        let page: CompletionPage = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Agent Run listing projection"))?;
        ensure!(page.offset == offset, "Agent Run listing cursor mismatch");
        for item in page.items {
            if let (Some(dir), Some(time), Some(digest)) =
                (item.workdir, item.finished_at, item.answer_sha256)
                && item.answer_available
                && valid_id(&item.agent_id)
                && !config.excluded.contains(&item.agent_id)
                && in_report_dirs(&dir, allowed)
            {
                candidates.insert(item.agent_id, (time, digest, item.answer_bytes));
            }
        }
        match page.next_offset {
            Some(next) if next > offset && !page.complete => offset = next,
            None if page.complete => return Ok(serde_json::to_vec(&candidates)?),
            _ => anyhow::bail!("invalid Agent Run listing continuation"),
        }
    }
    anyhow::bail!("Agent Run completion listing exceeded its page limit")
}

#[derive(Deserialize)]
struct CompletionPage {
    offset: u64,
    next_offset: Option<u64>,
    complete: bool,
    items: Vec<CompletionRow>,
}
#[derive(Deserialize)]
struct CompletionRow {
    agent_id: String,
    workdir: Option<PathBuf>,
    finished_at: Option<f64>,
    answer_available: bool,
    answer_sha256: Option<String>,
    answer_bytes: Option<u64>,
}

fn in_report_dirs(dir: &Path, allowed: &BTreeSet<PathBuf>) -> bool {
    !dir.components()
        .any(|part| matches!(part, Component::ParentDir))
        && allowed.iter().any(|root| dir.starts_with(root))
}

/// Assign a report to the deepest declared checkout, then to a named historical worktree.
fn report_repo(dir: &Path, repos: &[agent_memory_core::source::Repo]) -> Option<String> {
    repos
        .iter()
        .flat_map(|repo| {
            std::iter::once(&repo.path)
                .chain(repo.worktrees.iter())
                .filter(|path| dir.starts_with(path))
                .map(|path| (path.components().count(), &repo.name))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, name)| name.clone())
        .or_else(|| {
            let names = dir.components().map(|part| part.as_os_str());
            names.filter_map(|part| part.to_str()).find_map(|part| {
                repos
                    .iter()
                    .find(|repo| repo.name == part)
                    .map(|repo| repo.name.clone())
            })
        })
}

/// Family checkout directories and historical managed worktrees for report provenance.
fn report_dirs(config: &RunSource<'_>) -> BTreeSet<PathBuf> {
    report_dirs_checked(config).0
}

/// Like [`report_dirs`], with one warning per configured directory that cannot be used. A
/// vanished worktree is not an error: its reports still match by the recorded path prefix.
fn report_dirs_checked(config: &RunSource<'_>) -> (BTreeSet<PathBuf>, Vec<String>) {
    let mut allowed = BTreeSet::new();
    let mut warnings = Vec::new();
    for path in config.workdirs.iter().chain(&config.checkout_dirs) {
        match normalized(path) {
            Ok(Some(path)) => {
                allowed.insert(path);
            }
            Ok(None) => {}
            Err(error) => warnings.push(format!(
                "skipped Agent Run directory {}: {error}",
                path.display()
            )),
        }
    }
    (allowed, warnings)
}

/// Normalize a checkpoint provenance path. Missing historical segments may be retained
/// only when we can resolve an existing ancestor and verify every intervening component
/// really is absent. A dangling symlink or an inaccessible component is ambiguous.
pub fn checkpoint_path(path: &Path) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid checkpoint path",
        ));
    }
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(base) => {
                let tail = path.strip_prefix(ancestor).map_err(Error::other)?;
                return Ok(base.join(tail));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match ancestor.symlink_metadata() {
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                    Ok(_) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(Error::new(
        ErrorKind::NotFound,
        "checkpoint path has no resolvable ancestor",
    ))
}

/// A report may outlive its worktree. Normalize the parent of a missing directory before
/// matching the workdir prefix recorded by Run. `None` means the path has no parent to match.
fn normalized(path: &Path) -> std::io::Result<Option<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Ok(None);
            };
            match parent.canonicalize() {
                Ok(parent) => Ok(Some(parent.join(name))),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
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

/// Complete verified payload and original execution evidence.
struct VerifiedAnswer {
    agent_id: String,
    digest: String,
    body: String,
}

/// Load an answer only after Run's verification, hashing any large on-disk artifact.
fn answer(
    config: &RunSource<'_>,
    id: &str,
    digest: Option<&str>,
    excluded: &BTreeSet<String>,
) -> Result<Option<VerifiedAnswer>> {
    let mut cli = Command::new(config.binary);
    cli.arg("answer")
        .arg("--home")
        .arg(config.home)
        .arg("--run-id")
        .arg(id)
        .arg(id);
    if let Some(socket) = config.broker_socket {
        cli.arg("--broker-socket").arg(socket);
    }
    let json = capture(&mut cli, 2 * MAX_FILE, "read verified Agent Run answer")?;
    let result: Answer = serde_json::from_slice(&json)
        .map_err(|_| anyhow::anyhow!("invalid Agent Run answer projection"))?;
    if !result.available || excluded.contains(&result.agent_id) || !valid_id(&result.agent_id) {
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
    Ok(text_file(bytes).map(|body| VerifiedAnswer {
        agent_id: result.agent_id,
        digest,
        body,
    }))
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

/// Reconstruct the archived Run reports from a prototype flat index opened read-only.
pub fn prototype_records(
    path: &Path,
    redactor: &Redactor,
    excluded: &BTreeSet<String>,
) -> Result<Vec<Record>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open prototype report index read-only")?;
    let mut statement = conn.prepare(
        "SELECT ref,title,body,unixepoch(date) FROM chunks WHERE source='run' ORDER BY id",
    )?;
    let mut cursor = statement.query([])?;
    let mut records = std::collections::BTreeMap::<String, Reconstruction>::new();
    let id_pattern = Regex::new(r"^ag-[0-9]{8}-[0-9]{6}-[a-f0-9]{10}$")?;
    while let Some(row) = cursor.next()? {
        let reference: String = row.get(0)?;
        let Some((id, _)) = reference.split_once('#') else {
            continue;
        };
        if excluded.contains(id) || !id_pattern.is_match(id) {
            continue;
        }
        let title = redactor.text(&row.get::<_, String>(1)?);
        let body = redactor.text(&row.get::<_, String>(2)?);
        records
            .entry(id.into())
            .or_default()
            .append(&title, &body, row.get(3)?, None);
    }
    Ok(records
        .into_iter()
        .map(|(id, record)| record.into_record(id, RecordState::ImportedPrototype))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removed worktrees and workdirs must not abort the Run source: reports under a missing
    /// directory still match by prefix, and an unusable entry becomes a warning.
    #[test]
    fn missing_directories_are_skipped_with_warnings() -> Result<()> {
        let base = std::env::temp_dir().join(format!("agent-memory-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let live = base.join("worktrees");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&live)?;
        let state = Connection::open(home.join("state.db"))?;
        state.execute_batch(
            "CREATE TABLE agents(id TEXT, display_name TEXT, task TEXT, workdir TEXT,
             finished_at REAL, answer_path TEXT, answer_sha256 TEXT, answer_bytes INTEGER);",
        )?;
        drop(state);
        let removed = live.join("removed-task");
        let missing_parent = base.join("never-existed").join("task");
        let source = RunSource {
            home: &home,
            binary: Path::new("/nonexistent/agent-run"),
            broker_socket: None,
            workdirs: &[removed.clone(), missing_parent.clone()],
            checkout_dirs: vec![live.join("linked-gone"), base.clone()],
            member_repos: &[],
            excluded: BTreeSet::new(),
        };
        let allowed = report_dirs(&source);
        assert!(allowed.contains(&base.canonicalize()?.join("worktrees/removed-task")));
        assert!(allowed.contains(&base.canonicalize()?.join("worktrees/linked-gone")));
        assert!(
            !allowed
                .iter()
                .any(|path| path.ends_with("never-existed/task"))
        );
        assert!(source.stamp()?.is_some());
        let batch = source.collect(&Redactor::with_key(None)?)?;
        assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
        assert!(
            batch.warnings[0].contains(&missing_parent.display().to_string()),
            "{:?}",
            batch.warnings
        );
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }
}
