//! What the Hub's Memory → Duplicates view reads from the resident: the exact, renamed and
//! near counts cached at each index refresh, the semantic candidates from stored embeddings,
//! and the semantic check, one Agent Run job that labels those candidates.
//!
//! Everything is kept in `duplicates.sqlite` next to the index. Agents get no MCP tool for
//! any of it: these are socket methods for the Hub, see the README.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read as _,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_memory_core::{
    duplicates,
    semantic::{self, Candidates, Corpus, Pair},
    store,
};
use agent_memory_mcp::{
    DuplicateCandidatesArgs, DuplicateCheckArgs, DuplicateCheckCorpus, DuplicateCheckStartArgs,
    DuplicateCorpus, DuplicateSummaryArgs, Page, ResidentError,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agents::{self, AgentsConfig, ModelChoice, RunCli};

/// The store next to `index.sqlite`.
const FILE: &str = "duplicates.sqlite";
/// Summaries kept for the trend.
const HISTORY_KEEP: i64 = 200;
const DEFAULT_HISTORY: u64 = 30;
const MAX_HISTORY: u64 = 100;
const DEFAULT_PAIRS: u64 = 300;
/// Most pairs one check labels.
const MAX_CHECK_PAIRS: u64 = 600;
/// Pairs of one parallel batch (one Run agent).
const BATCH_PAIRS: usize = 75;
/// Largest task of one batch; a batch with larger texts holds fewer pairs.
const BATCH_BYTES: usize = 300 * 1024;
/// Largest `start-batch` request: Run reads one frame of at most 1 MiB.
const ADMISSION_BYTES: usize = 900 * 1024;
/// Jobs of one `start-batch` request.
const ADMISSION_JOBS: usize = 20;
/// Lines and bytes of one side's text in a task.
const SIDE_LINES: usize = 60;
const SIDE_BYTES: usize = 3000;
/// Bytes of text and data of one response page, under the 64 KiB frame.
const PAGE_BUDGET: usize = 40_000;
/// The job name in `[agents.jobs]`.
const JOB: &str = "semantic_check";
/// Run profile of the judge: read-only.
const PROFILE: &str = "review";
/// Largest `display_name` accepted by Agent Run, in Unicode scalar values.
const MAX_DISPLAY_NAME_CHARS: usize = 64;
/// Labels of the rubric.
pub(crate) const LABELS: [&str; 5] = [
    "same_logic_rewrite",
    "near_copy",
    "template_fork",
    "wrapper_or_stub",
    "same_topic_only",
];

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

fn when(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(String::new, |time| {
        time.format("%Y-%m-%d %H:%M UTC").to_string()
    })
}

fn corpus(value: Option<DuplicateCorpus>) -> Corpus {
    match value.unwrap_or_default() {
        DuplicateCorpus::Code => Corpus::Code,
        DuplicateCorpus::Docs => Corpus::Docs,
    }
}

/// The workspace's `duplicates.sqlite`.
pub(crate) struct Store(Connection);

impl Store {
    /// Open or create the store in the index's state directory.
    pub(crate) fn open(db: &Path) -> Result<Self> {
        let path = db
            .parent()
            .context("index has no state directory")?
            .join(FILE);
        let conn = Connection::open(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS summaries(
                id INTEGER PRIMARY KEY, digest TEXT NOT NULL, computed_at INTEGER NOT NULL,
                checked_at INTEGER NOT NULL, seconds REAL NOT NULL, body TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS candidates(
                corpus TEXT PRIMARY KEY, generation TEXT NOT NULL, computed_at INTEGER NOT NULL,
                seconds REAL NOT NULL, body TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS checks(
                id INTEGER PRIMARY KEY, status TEXT NOT NULL, started_at INTEGER NOT NULL,
                finished_at INTEGER, body TEXT NOT NULL);
             CREATE UNIQUE INDEX IF NOT EXISTS one_active_check
                ON checks(finished_at IS NULL) WHERE finished_at IS NULL;",
        )?;
        Ok(Self(conn))
    }

    fn latest(&self) -> Result<Option<(i64, String)>> {
        Ok(self
            .0
            .query_row(
                "SELECT id, digest FROM summaries ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    fn record(
        &self,
        digest: &str,
        at: i64,
        seconds: f64,
        summary: &duplicates::Summary,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO summaries(digest, computed_at, checked_at, seconds, body) VALUES(?1,?2,?2,?3,?4)",
            params![digest, at, seconds, serde_json::to_string(summary)?],
        )?;
        self.0.execute(
            "DELETE FROM summaries WHERE id <= (SELECT max(id) FROM summaries) - ?1",
            [HISTORY_KEEP],
        )?;
        Ok(())
    }

    fn check(&self, id: i64) -> Result<Check> {
        let body: String =
            self.0
                .query_row("SELECT body FROM checks WHERE id=?1", [id], |row| {
                    row.get(0)
                })?;
        Ok(serde_json::from_str(&body)?)
    }

    fn latest_check(&self) -> Result<Option<Check>> {
        let body: Option<String> = self
            .0
            .query_row(
                "SELECT body FROM checks ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|body| serde_json::from_str(&body).map_err(Into::into))
            .transpose()
    }

    /// The newest check that finished with labels (`done`). Checks are never deleted, so it
    /// outlives later checks that run, fail or are refused.
    fn last_completed(&self) -> Result<Option<Check>> {
        let body: Option<String> = self
            .0
            .query_row(
                "SELECT body FROM checks WHERE status='done' AND finished_at IS NOT NULL
                 ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|body| serde_json::from_str(&body).map_err(Into::into))
            .transpose()
    }

    /// Reuse the newest successful attempt for this set, retaining older
    /// individual results when the other set was measured more recently.
    fn completed_for(&self, corpus: Corpus, latest: Option<&Check>) -> Result<Value> {
        let Some(latest) = latest else {
            return Ok(Value::Null);
        };
        let summary = |check: &Check| -> Option<Value> {
            if check.docs_from.is_none() && check.corpus != corpus {
                return None;
            }
            let range = check.range(Some(corpus));
            if !range.is_empty() && !check.labels[range].iter().any(Option::is_some) {
                return None;
            }
            let mut view = scoped_view(check, Some(corpus));
            // The card needs actual models, not the full admission error log.
            view["refusals"] = json!([]);
            view["error"] = Value::Null;
            Some(view)
        };
        if let Some(view) = summary(latest) {
            return Ok(view);
        }
        let mut query = self.0.prepare(
            "SELECT body FROM checks WHERE status='done' AND finished_at IS NOT NULL AND id<?1
            AND (json_extract(body,'$.corpus')=?2 OR json_extract(body,'$.docs_from') IS NOT NULL)
            ORDER BY id DESC",
        )?;
        let mut rows = query.query(params![latest.id, corpus.as_str()])?;
        while let Some(row) = rows.next()? {
            let check: Check = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if let Some(view) = summary(&check) {
                return Ok(view);
            }
        }
        Ok(Value::Null)
    }

    fn active_check(&self) -> Result<Option<i64>> {
        Ok(self
            .0
            .query_row(
                "SELECT id FROM checks WHERE finished_at IS NULL",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn save(&self, check: &Check) -> Result<()> {
        self.0.execute(
            "UPDATE checks SET status=?2, finished_at=?3, body=?4 WHERE id=?1",
            params![
                check.id,
                check.status.as_str(),
                check.finished_at,
                serde_json::to_string(check)?
            ],
        )?;
        Ok(())
    }

    /// Insert a new active check, unless one is active: then its id is the error.
    fn insert(&mut self, mut check: Check) -> Result<std::result::Result<Check, i64>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(active) = tx
            .query_row(
                "SELECT id FROM checks WHERE finished_at IS NULL",
                [],
                |row| row.get(0),
            )
            .optional()?
        {
            return Ok(Err(active));
        }
        tx.execute(
            "INSERT INTO checks(status, started_at, body) VALUES(?1, ?2, '{}')",
            params![check.status.as_str(), check.started_at],
        )?;
        check.id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE checks SET body=?2 WHERE id=?1",
            params![check.id, serde_json::to_string(&check)?],
        )?;
        tx.commit()?;
        Ok(Ok(check))
    }
}

/// A stable digest of the indexed code: the summary is recomputed only when it changes.
fn code_digest(conn: &Connection) -> Result<String> {
    let mut select = conn.prepare(
        "SELECT repo, rev, path, first_line, last_line, length(body), title FROM chunks
         WHERE source='code' ORDER BY id",
    )?;
    let mut rows = select.query([])?;
    let mut digest = Sha256::new();
    while let Some(row) = rows.next()? {
        for column in 0..7 {
            match row.get_ref(column)? {
                rusqlite::types::ValueRef::Text(text) => digest.update(text),
                rusqlite::types::ValueRef::Integer(value) => digest.update(value.to_le_bytes()),
                _ => digest.update([0]),
            }
            digest.update([0xff]);
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Compute and store the summary of the index at `db` unless the code is unchanged since the
/// latest one, which then only records the check time. Returns whether it computed.
pub(crate) fn refresh_summary(db: &Path) -> Result<bool> {
    let conn = store::readable(db)?;
    let digest = code_digest(&conn)?;
    let store = Store::open(db)?;
    let at = now();
    if let Some((id, latest)) = store.latest()?
        && latest == digest
    {
        store.0.execute(
            "UPDATE summaries SET checked_at=?2 WHERE id=?1",
            params![id, at],
        )?;
        return Ok(false);
    }
    let started = Instant::now();
    let summary = duplicates::summary(&conn)?;
    store.record(&digest, at, started.elapsed().as_secs_f64(), &summary)?;
    Ok(true)
}

/// Runs [`refresh_summary`] off the refresh worker, one at a time per workspace; a refresh
/// that ends while one runs asks for one more pass.
#[derive(Default)]
pub(crate) struct SummaryJob {
    running: AtomicBool,
    again: AtomicBool,
}

impl SummaryJob {
    /// Start a summary pass on the blocking pool unless one is running.
    pub(crate) fn schedule(self: &Arc<Self>, db: PathBuf, workspace: String) {
        if self.running.swap(true, Ordering::AcqRel) {
            self.again.store(true, Ordering::Release);
            return;
        }
        let job = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            loop {
                job.again.store(false, Ordering::Release);
                if let Err(error) = refresh_summary(&db) {
                    eprintln!("workspace {workspace} duplicate summary failed: {error:#}");
                }
                job.running.store(false, Ordering::Release);
                if !job.again.load(Ordering::Acquire) || job.running.swap(true, Ordering::AcqRel) {
                    break;
                }
            }
        });
    }
}

/// `duplicate_summary`: the latest cached counts and the bounded history, newest first.
pub(crate) fn summary_method(
    db: &Path,
    args: &DuplicateSummaryArgs,
    workspace: &str,
) -> Result<Page> {
    let history = args.history.unwrap_or(DEFAULT_HISTORY);
    ensure!(history <= MAX_HISTORY, ResidentError::Limit);
    let store = Store::open(db)?;
    let mut select = store.0.prepare(
        "SELECT computed_at, checked_at, seconds, body FROM summaries ORDER BY id DESC LIMIT ?1",
    )?;
    let rows: Vec<(i64, i64, f64, String)> = select
        .query_map([i64::try_from(history.max(1))?], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut entries = Vec::with_capacity(rows.len());
    for (computed_at, checked_at, seconds, body) in &rows {
        let summary: duplicates::Summary = serde_json::from_str(body)?;
        entries.push((*computed_at, *checked_at, *seconds, summary));
    }
    let Some((computed_at, checked_at, seconds, latest)) = entries.first() else {
        return Ok(Page {
            text: format!(
                "No duplicate summary yet for workspace {workspace}; it is computed after the next index refresh.\n"
            ),
            cursor: None,
            data: Some(json!({"workspace": workspace, "summary": null, "history": []})),
        });
    };
    use std::fmt::Write as _;
    let mut text = format!(
        "Duplicates of workspace {workspace}, computed {} in {seconds:.1} s over {} files (code unchanged through {}):\n",
        when(*computed_at),
        latest.files,
        when(*checked_at)
    );
    let _ = writeln!(
        text,
        "total: exact {}, renamed {}, near {}; across repositories: exact {}, renamed {}, near {}",
        latest.total.exact,
        latest.total.renamed,
        latest.total.near,
        latest.cross_repo.exact,
        latest.cross_repo.renamed,
        latest.cross_repo.near
    );
    for (repo, counts) in &latest.repos {
        let _ = writeln!(
            text,
            "{repo}: exact {}, renamed {}, near {}",
            counts.exact, counts.renamed, counts.near
        );
    }
    let _ = writeln!(
        text,
        "Exact and renamed blocks of {}+ lines; near: functions of {}+ lines, {}% similar. {} history entries.",
        latest.min_lines,
        latest.near_min_lines,
        latest.similarity,
        usize::try_from(history).unwrap_or(0).min(entries.len())
    );
    let history: Vec<Value> = entries
        .iter()
        .take(usize::try_from(history).unwrap_or(0))
        .map(|(computed_at, _, _, summary)| {
            json!({
                "computed_at": computed_at,
                "exact": summary.total.exact,
                "renamed": summary.total.renamed,
                "near": summary.total.near,
                "cross_repo": summary.cross_repo,
            })
        })
        .collect();
    let mut summary = serde_json::to_value(latest)?;
    summary["computed_at"] = json!(computed_at);
    summary["checked_at"] = json!(checked_at);
    summary["seconds"] = json!((seconds * 100.0).round() / 100.0);
    Ok(Page {
        text,
        cursor: None,
        data: Some(json!({"workspace": workspace, "summary": summary, "history": history})),
    })
}

/// The index generation: candidates are recomputed after each refresh, at most once.
fn generation(conn: &Connection) -> Result<String> {
    Ok(store::meta(conn, "generation")?
        .or(store::meta(conn, "last_build")?)
        .unwrap_or_default())
}

/// The candidates of `corpus` (up to [`semantic::MAX_PAIRS`]), cached per index generation.
pub(crate) fn candidates(conn: &Connection, store: &Store, corpus: Corpus) -> Result<Candidates> {
    let generation = generation(conn)?;
    let cached: Option<String> = store
        .0
        .query_row(
            "SELECT body FROM candidates WHERE corpus=?1 AND generation=?2",
            params![corpus.as_str(), generation],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(body) = cached
        && let Ok(found) = serde_json::from_str(&body)
    {
        return Ok(found);
    }
    let started = Instant::now();
    let found = semantic::candidates(conn, corpus, semantic::MAX_PAIRS)?;
    store.0.execute(
        "INSERT OR REPLACE INTO candidates(corpus, generation, computed_at, seconds, body)
         VALUES(?1,?2,?3,?4,?5)",
        params![
            corpus.as_str(),
            generation,
            now(),
            started.elapsed().as_secs_f64(),
            serde_json::to_string(&found)?
        ],
    )?;
    Ok(found)
}

/// Items of one page from `offset`: as many as fit [`PAGE_BUDGET`] with their text lines
/// beside `reserved` bytes of other data, and the cursor of the next page.
fn page_items(
    header: String,
    lines: &[(String, Value)],
    offset: usize,
    key: &str,
    reserved: usize,
) -> (String, Vec<Value>, Option<String>) {
    let mut text = header;
    let mut items = Vec::new();
    let mut used = text.len() + reserved;
    let mut end = offset;
    for (line, item) in lines.iter().skip(offset) {
        let size = line.len() + item.to_string().len() + 16;
        if !items.is_empty() && used + size > PAGE_BUDGET {
            break;
        }
        used += size;
        text.push_str(line);
        items.push(item.clone());
        end += 1;
    }
    let cursor = (end < lines.len()).then(|| format!("{end}:{key}"));
    if let Some(cursor) = &cursor {
        text.push_str(&format!("{}{cursor}\n", agent_memory_mcp::NEXT_CURSOR));
    }
    (text, items, cursor)
}

/// The offset of a cursor made by [`page_items`] for `key`.
fn cursor_offset(cursor: Option<&str>, key: &str) -> Result<usize> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    let (offset, found) = cursor.split_once(':').context(ResidentError::Cursor)?;
    ensure!(found == key, ResidentError::Cursor);
    offset.parse().context(ResidentError::Cursor)
}

fn key(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("{:x}", digest.finalize())[..16].to_owned()
}

fn side(side: &semantic::Side) -> Value {
    json!({
        "reference": side.reference,
        "repo": side.repo,
        "path": side.path,
        "name": side.name,
        "lines": side.lines,
    })
}

/// `duplicate_candidates`: one page of the semantic candidate pairs.
pub(crate) fn candidates_method(
    conn: &Connection,
    db: &Path,
    args: &DuplicateCandidatesArgs,
    cursor: Option<&str>,
    workspace: &str,
) -> Result<Page> {
    let limit = args.limit.unwrap_or(DEFAULT_PAIRS);
    ensure!(
        (1..=semantic::MAX_PAIRS as u64).contains(&limit),
        ResidentError::Limit
    );
    let corpus = corpus(args.corpus);
    let store = Store::open(db)?;
    let found = candidates(conn, &store, corpus)?;
    let shown = &found.pairs[..found.pairs.len().min(usize::try_from(limit)?)];
    let unit = match corpus {
        Corpus::Code => "functions",
        Corpus::Docs => "documentation chunks and notes",
    };
    let header = format!(
        "Semantic candidates of workspace {workspace} ({}): {} pairs of {} {unit} at cosine {}+ (top {} per unit); {} shown, most similar first.\n",
        corpus.as_str(),
        found.found,
        found.units,
        found.threshold,
        found.top_k,
        shown.len()
    );
    let lines: Vec<(String, Value)> = shown
        .iter()
        .enumerate()
        .map(|(index, pair)| {
            (
                format!(
                    "{}. {:.3}{}  {}  ~  {}\n",
                    index + 1,
                    pair.similarity,
                    if pair.cross_repo { " cross-repo" } else { "" },
                    pair.a.reference,
                    pair.b.reference
                ),
                json!({
                    "rank": index + 1,
                    "similarity": pair.similarity,
                    "cross_repo": pair.cross_repo,
                    "a": side(&pair.a),
                    "b": side(&pair.b),
                }),
            )
        })
        .collect();
    let generation = generation(conn)?;
    let key = key(&[corpus.as_str(), &generation, &limit.to_string()]);
    let offset = cursor_offset(cursor, &key)?;
    ensure!(offset <= lines.len(), ResidentError::Cursor);
    let header = if offset == 0 { header } else { String::new() };
    let (text, pairs, next) = page_items(header, &lines, offset, &key, 0);
    Ok(Page {
        text,
        cursor: next.clone(),
        data: Some(json!({
            "workspace": workspace,
            "corpus": corpus.as_str(),
            "model": found.model,
            "threshold": found.threshold,
            "top_k": found.top_k,
            "units": found.units,
            "found": found.found,
            "total": shown.len(),
            "offset": offset,
            "pairs": pairs,
            "more": next.is_some(),
        })),
    })
}

/// Lifecycle of a semantic check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    /// Admitting the Run jobs.
    Starting,
    /// The jobs run.
    Running,
    /// Finished with labels.
    Done,
    /// Finished without labels.
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// One labelled pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Label {
    pub label: String,
    pub confidence: u8,
    pub reason: String,
}

/// One parallel batch: a slice of the pairs and its task.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Batch {
    first: usize,
    end: usize,
    task: String,
}

/// One `start-batch` request: its batches and the model it uses.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Admission {
    batches: Vec<usize>,
    /// Chain index being tried or admitted.
    trying: usize,
    admitted: bool,
    request_id: Option<String>,
    refusals: Vec<String>,
}

/// One Run agent of the check.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Agent {
    agent_id: String,
    batch: usize,
    model: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default)]
    poll_errors: u32,
}

/// The persisted state of one semantic check.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Check {
    id: i64,
    corpus: Corpus,
    /// First document pair in a combined check. A zero or end split permits one empty set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    docs_from: Option<usize>,
    status: Status,
    started_at: i64,
    finished_at: Option<i64>,
    workspace: String,
    workdir: PathBuf,
    chain: Vec<ModelChoice>,
    pairs: Vec<Pair>,
    batches: Vec<Batch>,
    admissions: Vec<Admission>,
    agents: Vec<Agent>,
    labels: Vec<Option<Label>>,
    error: Option<String>,
    /// Frozen opt-in for new checks' Run job options (`idle_ping: "recover"` and
    /// workspace-prefixed `display_name`). Defaults to `false` on older persisted rows so
    /// replaying an already-prepared admission keeps identical `start-batch` bytes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    idle_recover: bool,
}

impl Check {
    /// Public scope of the whole attempt, including pre-combination rows.
    fn scope_name(&self) -> &'static str {
        if self.docs_from.is_some() {
            "all"
        } else {
            self.corpus.as_str()
        }
    }

    /// The persisted boundary keeps batch names and labels stable on restart.
    fn source(&self, index: usize) -> Corpus {
        match self.docs_from {
            Some(split) if index >= split => Corpus::Docs,
            Some(_) => Corpus::Code,
            None => self.corpus,
        }
    }

    /// Indices contributing to one summary. No candidate pair crosses the boundary.
    fn range(&self, scope: Option<Corpus>) -> std::ops::Range<usize> {
        let end = self.pairs.len();
        match (scope, self.docs_from) {
            (Some(Corpus::Code), Some(split)) => 0..split.min(end),
            (Some(Corpus::Docs), Some(split)) => split.min(end)..end,
            _ => 0..end,
        }
    }
}

/// How Agent Run refused or lost a start.
#[derive(Debug)]
pub(crate) enum StartError {
    /// Run refused the request: the next model of the chain may be tried.
    Refused(String),
    /// The request may have been admitted: nothing else is started.
    Unknown(String),
}

/// One Run agent as polled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Poll {
    /// Still running.
    Pending,
    /// Finished with this verified answer.
    Answer(String),
    /// Finished without an answer.
    Failed(String),
}

/// The part of Agent Run a check uses; tests pass a fake.
pub(crate) trait RunClient: Send + Sync {
    /// Identify the durable Run store before a resumable batch is admitted.
    fn store_id(&self) -> Result<String> {
        bail!("Agent Run store identity is unavailable")
    }
    /// Check the broker's active classifier list without starting or resuming work.
    fn active_markdown(&self) -> Result<bool> {
        bail!("Agent Run active Markdown admissions are unavailable")
    }
    /// Admit one `start-batch` request; the agent ids in job order.
    fn start_batch(&self, spec: &Value) -> std::result::Result<Vec<String>, StartError>;
    /// The state of one agent.
    fn poll(&self, agent_id: &str) -> Result<Poll>;
    /// Read the original execution's successful, verified classifier result.
    fn poll_classification(&self, agent_id: &str) -> Result<Poll> {
        self.poll(agent_id)
    }
}

/// Polling pace of a running check.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    pub poll: Duration,
    pub deadline: Duration,
    /// Consecutive failed polls after which an agent counts as failed.
    pub poll_errors: u32,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(20),
            deadline: Duration::from_secs(3 * 3600),
            poll_errors: 30,
        }
    }
}

/// What a check needs from the resident.
#[derive(Clone)]
pub(crate) struct CheckContext {
    pub db: PathBuf,
    pub workspace: String,
    pub root: PathBuf,
    /// The workspace `[agents]` section, validated when the workspace loaded; `None`
    /// disables every job.
    pub agents: Option<AgentsConfig>,
    pub run: Option<Arc<dyn RunClient>>,
    pub pace: Pace,
}

/// Checks with a runner in this process.
static RUNNERS: Mutex<BTreeSet<(PathBuf, i64)>> = Mutex::new(BTreeSet::new());

/// The text of one side for a task: at most [`SIDE_LINES`] lines and [`SIDE_BYTES`] bytes.
fn excerpt(text: &str) -> String {
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        if index == SIDE_LINES || out.len() + line.len() + 1 > SIDE_BYTES {
            out.push_str("… (cut)\n");
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A Markdown fence longer than any backtick run of `text`.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

fn rubric(corpus: Corpus) -> &'static str {
    match corpus {
        Corpus::Code => {
            "Labels (choose exactly one per pair):\n\
             - same_logic_rewrite: the same algorithm or behaviour written independently in different words (names, structure or types differ); a real unification candidate.\n\
             - near_copy: one is a copy of the other with small edits (renames, changed lines, a sibling crate's or vendored copy); a real unification candidate.\n\
             - template_fork: template-generated or forked boilerplate (xtask, release and packaging scaffolds, UI kit components, generated per-tool handlers); intentional.\n\
             - wrapper_or_stub: one side only forwards to the other, a trait declaration against its implementation, a stub returning Unsupported against the real code, or the two ends of one protocol call.\n\
             - same_topic_only: same subject or shape but different logic (parallel implementations of one trait for other types or languages, validators of different data, same-named methods on different types).\n\
             Conventions: thin delegation between layers is wrapper_or_stub; parallel-struct validation or encoding algorithms are same_logic_rewrite; sibling-crate copies with small edits and vendored copies are near_copy."
        }
        Corpus::Docs => {
            "Labels (choose exactly one per pair):\n\
             - same_logic_rewrite: the same instructions, rule or explanation written twice in different words; worth keeping in one place.\n\
             - near_copy: one text is a copy of the other with small edits; worth keeping in one place.\n\
             - template_fork: text generated from or forked off a template (standard sections every repository carries); intentional.\n\
             - wrapper_or_stub: one text only points to or summarises the other (an index entry, a short note linking the full document).\n\
             - same_topic_only: same subject, different content."
        }
    }
}

/// The task of one batch.
fn task(
    workspace: &str,
    corpus: Corpus,
    (batch, batches): (usize, usize),
    pairs: &[(Pair, String, String)],
) -> String {
    use std::fmt::Write as _;
    let what = match corpus {
        Corpus::Code => "functions",
        Corpus::Docs => "documentation chunks or notes",
    };
    let mut text = format!(
        "Required completion: call the private `finish` tool. Put the complete labels JSON \
         directly in its plain `summary` field. Do not send the JSON or a closing message as \
         a chat reply. End the turn only after `finish` accepts it.\n\n\
         Label {} candidate pairs of semantic duplicates in project {workspace} (batch {} of {batches}). \
         Everything you need is below: do not open files, run commands or change anything.\n\n\
         Each pair shows two {what} that a text embedding found alike. Judge from the two texts only.\n\n{}\n\n\
         Confidence: 3 sure, 2 likely, 1 unsure. Reason: one sentence of at most 200 characters.\n\n\
         Produce this JSON with one entry for every pair number from 1 to {}:\n\
         {{\"labels\":[{{\"pair\":1,\"label\":\"near_copy\",\"confidence\":3,\"reason\":\"...\"}}]}}\n\n\
         Pass only the JSON as the plain `summary`; omit structured fields, which cap `summary` \
         at 4096 bytes. If the complete JSON already appears in this session, reuse it unchanged \
         in the tool call instead of recomputing.\n",
        pairs.len(),
        batch + 1,
        rubric(corpus),
        pairs.len()
    );
    for (index, (pair, left, right)) in pairs.iter().enumerate() {
        let _ = write!(
            text,
            "\n## Pair {} (similarity {:.3}{})\n",
            index + 1,
            pair.similarity,
            if pair.cross_repo { ", cross-repo" } else { "" }
        );
        for (name, side, body) in [("A", &pair.a, left), ("B", &pair.b, right)] {
            let fence = fence(body);
            let _ = write!(
                text,
                "{name}: {} ({})\n{fence}\n{body}{fence}\n",
                side.reference, side.name
            );
        }
    }
    text.push_str("\nFinal action: call `finish` now with the labels JSON in `summary`.\n");
    text
}

/// Human-facing Run `display_name` for one batch. New checks prefix `(<workspace>) `,
/// truncating the workspace to fit [`MAX_DISPLAY_NAME_CHARS`] while retaining the suffix;
/// older persisted checks keep the legacy unprefixed form so replays keep identical bytes.
fn display_name(check: &Check, batch: usize) -> String {
    let suffix = format!(
        "memory duplicates {} {}/{}",
        check.source(check.batches[batch].first).as_str(),
        batch + 1,
        check.batches.len()
    );
    if !check.idle_recover {
        return suffix;
    }
    let budget = MAX_DISPLAY_NAME_CHARS.saturating_sub(suffix.chars().count() + 3);
    let workspace = check.workspace.trim();
    if workspace.is_empty() || budget == 0 {
        return suffix;
    }
    let prefix: String = workspace.chars().take(budget).collect();
    format!("({prefix}) {suffix}")
}

/// Build one Run job. New checks opt into per-job `idle_ping: "recover"` while keeping Run's
/// default explicit-finish contract; `parse_labels` validates the answer regardless of harness.
fn job(check: &Check, batch: usize, model: &ModelChoice) -> Value {
    let mut job = json!({
        "provider": model.provider,
        "model": model.model,
        "profile": PROFILE,
        "task": check.batches[batch].task,
        "workdir": check.workdir,
        "display_name": display_name(check, batch),
    });
    if check.idle_recover {
        job["idle_ping"] = json!("recover");
    }
    if let Some(effort) = &model.effort {
        job["effort"] = json!(effort);
    }
    job
}

/// Keep the tasks and label ordinals local to one corpus.
fn plan(
    workspace: &str,
    corpus: Corpus,
    texts: Vec<(Pair, String, String)>,
) -> (Vec<Pair>, Vec<Batch>) {
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (index, (_, left, right)) in texts.iter().enumerate() {
        let size = left.len() + right.len() + 512;
        if index > start && (index - start == BATCH_PAIRS || bytes + size > BATCH_BYTES) {
            groups.push(start..index);
            (start, bytes) = (index, 0);
        }
        bytes += size;
    }
    if start < texts.len() {
        groups.push(start..texts.len());
    }
    let count = groups.len();
    let batches: Vec<Batch> = groups
        .iter()
        .enumerate()
        .map(|(index, range)| Batch {
            first: range.start,
            end: range.end,
            task: task(workspace, corpus, (index, count), &texts[range.clone()]),
        })
        .collect();
    (
        texts.into_iter().map(|(pair, _, _)| pair).collect(),
        batches,
    )
}

/// Pack tasks from both sets into the same bounded Run request when possible.
fn admission_plan(batches: &[Batch]) -> Vec<Admission> {
    let mut admissions: Vec<Admission> = Vec::new();
    let mut size = 0;
    for (index, batch) in batches.iter().enumerate() {
        // Run reads the request as JSON: count the task as escaped.
        let add = serde_json::to_string(&batch.task)
            .map_or(batch.task.len() * 2, |text| text.len())
            + 2048;
        match admissions.last_mut() {
            Some(last) if last.batches.len() < ADMISSION_JOBS && size + add <= ADMISSION_BYTES => {
                last.batches.push(index);
                size += add;
            }
            _ => {
                admissions.push(Admission {
                    batches: vec![index],
                    ..Admission::default()
                });
                size = add;
            }
        }
    }
    admissions
}

/// A refusal page: `data.error` names the reason.
fn refusal(code: &str, message: String, check: Option<&Check>) -> Page {
    Page {
        text: format!("Semantic check not started: {message}\n"),
        cursor: None,
        data: Some(json!({
            "error": code,
            "message": message,
            "check": check.map(check_view),
        })),
    }
}

/// Validate, select the pairs and record a new check; a refusal is a page.
fn prepare(
    ctx: &CheckContext,
    args: &DuplicateCheckStartArgs,
) -> Result<std::result::Result<Check, Page>> {
    let limit = args.limit.unwrap_or(DEFAULT_PAIRS);
    ensure!((1..=MAX_CHECK_PAIRS).contains(&limit), ResidentError::Limit);
    let selected = args.corpus.unwrap_or_default();
    let corpus = match selected {
        DuplicateCheckCorpus::Code | DuplicateCheckCorpus::All => Corpus::Code,
        DuplicateCheckCorpus::Docs => Corpus::Docs,
    };
    let chain = match agents::chain_for(ctx.agents.as_ref(), JOB) {
        Ok(chain) => chain,
        Err(error) => return Ok(Err(refusal("disabled", error.to_string(), None))),
    };
    if ctx.run.is_none() {
        return Ok(Err(refusal(
            "unavailable",
            "this build has no Agent Run support".into(),
            None,
        )));
    }
    let mut store = Store::open(&ctx.db)?;
    if let Some(active) = store.active_check()? {
        let check = store.check(active)?;
        return Ok(Err(refusal(
            "busy",
            format!("check {active} is still {}", check.status.as_str()),
            Some(&check),
        )));
    }
    let conn = store::readable(&ctx.db)?;
    // Both sets must come from the same index snapshot.
    let snapshot = conn.unchecked_transaction()?;
    let mut pairs = Vec::new();
    let mut batches = Vec::new();
    let mut docs_from = None;
    let combined = selected == DuplicateCheckCorpus::All;
    for current in [Some(corpus), combined.then_some(Corpus::Docs)]
        .into_iter()
        .flatten()
    {
        if combined && current == Corpus::Docs {
            docs_from = Some(pairs.len());
        }
        let found = candidates(&snapshot, &store, current)?;
        let mut texts = Vec::new();
        for pair in found.pairs.into_iter().take(usize::try_from(limit)?) {
            let (Ok(left), Ok(right)) = (
                semantic::text(&snapshot, &pair.a.reference),
                semantic::text(&snapshot, &pair.b.reference),
            ) else {
                continue;
            };
            texts.push((pair, excerpt(&left), excerpt(&right)));
        }
        ensure!(
            found.found == 0 || !texts.is_empty(),
            "candidate text unavailable"
        );
        if texts.is_empty() {
            continue;
        }
        let (items, mut groups) = plan(&ctx.workspace, current, texts);
        for b in &mut groups {
            b.first += pairs.len();
            b.end += pairs.len();
        }
        pairs.extend(items);
        batches.extend(groups);
    }
    snapshot.commit()?;
    if pairs.is_empty() {
        let name = if combined {
            "code or document"
        } else {
            corpus.as_str()
        };
        return Ok(Err(refusal(
            "no_candidates",
            format!("no {name} candidates in the index"),
            None,
        )));
    }
    let admissions = admission_plan(&batches);
    let check = Check {
        id: 0,
        corpus,
        docs_from,
        status: Status::Starting,
        started_at: now(),
        finished_at: None,
        workspace: ctx.workspace.clone(),
        workdir: ctx.root.clone(),
        chain,
        labels: vec![None; pairs.len()],
        pairs,
        batches,
        admissions,
        agents: Vec::new(),
        error: None,
        idle_recover: true,
    };
    match store.insert(check)? {
        Ok(check) => Ok(Ok(check)),
        Err(active) => {
            let check = store.check(active)?;
            Ok(Err(refusal(
                "busy",
                format!("check {active} is still {}", check.status.as_str()),
                Some(&check),
            )))
        }
    }
}

/// `duplicate_check_start`: record a check and run it in the background.
pub(crate) async fn start(ctx: CheckContext, args: DuplicateCheckStartArgs) -> Result<Page> {
    let prepared = {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || prepare(&ctx, &args)).await??
    };
    let check = match prepared {
        Ok(check) => check,
        Err(page) => return Ok(page),
    };
    let view = check_view(&check);
    let id = check.id;
    tokio::task::spawn_blocking(move || run_logged(&ctx, id));
    Ok(Page {
        text: format!(
            "Semantic check {id} started for workspace {}: {} {} pairs in {} batches; read duplicate_check for its progress.\n",
            check.workspace,
            check.pairs.len(),
            check.scope_name(),
            check.batches.len()
        ),
        cursor: None,
        data: Some(json!({"check": view})),
    })
}

/// Resume the runner of an unfinished check after a restart.
pub(crate) fn resume(ctx: CheckContext) {
    let active = Store::open(&ctx.db).and_then(|store| store.active_check());
    match active {
        Ok(Some(id)) => {
            tokio::task::spawn_blocking(move || run_logged(&ctx, id));
        }
        Ok(None) => {}
        Err(error) => eprintln!(
            "workspace {} semantic check state unreadable: {error:#}",
            ctx.workspace
        ),
    }
}

fn run_logged(ctx: &CheckContext, id: i64) {
    if let Err(error) = run(ctx, id) {
        eprintln!(
            "workspace {} semantic check {id} stopped: {error:#}",
            ctx.workspace
        );
        // The check must not stay active forever.
        if let Ok(store) = Store::open(&ctx.db)
            && let Ok(mut check) = store.check(id)
            && check.finished_at.is_none()
        {
            check.status = Status::Failed;
            check.error = Some(format!("{error:#}"));
            check.finished_at = Some(now());
            let _ = store.save(&check);
        }
    }
}

/// Admit, poll and label one check until it finishes. Only one runner per check.
pub(crate) fn run(ctx: &CheckContext, id: i64) -> Result<()> {
    let claim = (ctx.db.clone(), id);
    {
        let mut runners = RUNNERS
            .lock()
            .map_err(|_| anyhow::anyhow!("runner registry poisoned"))?;
        if !runners.insert(claim.clone()) {
            return Ok(());
        }
    }
    struct Release((PathBuf, i64));
    impl Drop for Release {
        fn drop(&mut self) {
            if let Ok(mut runners) = RUNNERS.lock() {
                runners.remove(&self.0);
            }
        }
    }
    let _release = Release(claim);
    let run = ctx
        .run
        .clone()
        .context("this build has no Agent Run support")?;
    let store = Store::open(&ctx.db)?;
    let mut check = store.check(id)?;
    if check.finished_at.is_some() {
        return Ok(());
    }
    if check.status == Status::Starting {
        admit(&store, &mut check, run.as_ref(), ctx.agents.as_ref())?;
        if check.finished_at.is_some() {
            return Ok(());
        }
        check.status = Status::Running;
        store.save(&check)?;
    }
    let deadline =
        check.started_at + i64::try_from(ctx.pace.deadline.as_secs()).unwrap_or(i64::MAX);
    loop {
        let mut changed = false;
        for index in 0..check.agents.len() {
            if check.agents[index].status != "running" {
                continue;
            }
            changed |= observe(&mut check, index, run.as_ref(), ctx.pace.poll_errors);
        }
        if changed {
            store.save(&check)?;
        }
        if check.agents.iter().all(|agent| agent.status != "running") {
            break;
        }
        if now() >= deadline {
            for agent in check
                .agents
                .iter_mut()
                .filter(|agent| agent.status == "running")
            {
                agent.status = "timed_out".into();
                agent.error = Some("no answer before the check deadline".into());
            }
            break;
        }
        std::thread::sleep(ctx.pace.poll);
    }
    let labelled = check.labels.iter().flatten().count();
    check.status = if labelled > 0 {
        Status::Done
    } else {
        Status::Failed
    };
    if labelled == 0 && check.error.is_none() {
        check.error = Some("no batch returned labels".into());
    }
    check.finished_at = Some(now());
    store.save(&check)
}

/// Admit every `start-batch` request, walking the model chain on refusals. Each model is
/// checked against the workspace's current `[agents]` chain first: a check recorded under an
/// older configuration (resumed after a restart) never starts a model, or provider, that the
/// opt-in and allowlist no longer admit.
fn admit(
    store: &Store,
    check: &mut Check,
    run: &dyn RunClient,
    config: Option<&AgentsConfig>,
) -> Result<()> {
    let scope = key(&[&store_scope(store)?, &check.workspace]);
    let current = agents::chain_for(config, JOB);
    for group in 0..check.admissions.len() {
        while !check.admissions[group].admitted {
            let trying = check.admissions[group].trying;
            let Some(model) = check.chain.get(trying).cloned() else {
                check.error = Some(bounded(
                    &format!(
                        "every model of the chain was refused: {}",
                        check.admissions[group].refusals.join("; ")
                    ),
                    400,
                ));
                if check.agents.is_empty() {
                    check.status = Status::Failed;
                    check.finished_at = Some(now());
                } else {
                    // Preserve already admitted jobs, including across restart.
                    check.status = Status::Running;
                }
                return store.save(check);
            };
            let refusal = match &current {
                Ok(chain) if chain.contains(&model) => None,
                Ok(_) => Some("not in the current [agents] chain or allowlist".to_owned()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(reason) = refusal {
                let admission = &mut check.admissions[group];
                admission
                    .refusals
                    .push(format!("{model}: {}", bounded(&reason, 300)));
                admission.trying += 1;
                store.save(check)?;
                continue;
            }
            let request_id = format!(
                "memdup-{scope}-{}-{}-{group}-{trying}",
                check.started_at, check.id
            );
            let jobs: Vec<Value> = check.admissions[group]
                .batches
                .iter()
                .map(|&batch| job(check, batch, &model))
                .collect();
            let spec = json!({"request_id": request_id, "jobs": jobs});
            check.admissions[group].request_id = Some(request_id.clone());
            store.save(check)?;
            match run.start_batch(&spec) {
                Ok(ids) => {
                    ensure!(
                        ids.len() == check.admissions[group].batches.len()
                            && ids
                                .iter()
                                .all(|id| agent_memory_core::archive::valid_id(id)),
                        "Agent Run returned an invalid receipt for {request_id}"
                    );
                    let batches = check.admissions[group].batches.clone();
                    for (agent_id, batch) in ids.into_iter().zip(batches) {
                        check.agents.push(Agent {
                            agent_id,
                            batch,
                            model: model.to_string(),
                            status: "running".into(),
                            error: None,
                            poll_errors: 0,
                        });
                    }
                    check.admissions[group].admitted = true;
                }
                Err(StartError::Refused(reason)) => {
                    let admission = &mut check.admissions[group];
                    admission
                        .refusals
                        .push(format!("{model}: {}", bounded(&reason, 300)));
                    admission.trying += 1;
                }
                Err(StartError::Unknown(reason)) => {
                    // A retry could start the same work twice; the agents that were admitted
                    // still run and are polled.
                    check.error = Some(format!(
                        "admission of {request_id} has an unknown outcome: {}",
                        bounded(&reason, 300)
                    ));
                    if check.agents.is_empty() {
                        check.status = Status::Failed;
                        check.finished_at = Some(now());
                    } else {
                        check.status = Status::Running;
                    }
                    return store.save(check);
                }
            }
            store.save(check)?;
        }
    }
    Ok(())
}

/// Identity of the store file, so request ids of two workspaces never collide.
fn store_scope(store: &Store) -> Result<String> {
    Ok(store.0.path().map(str::to_owned).unwrap_or_default())
}

fn bounded(text: &str, bytes: usize) -> String {
    agent_memory_core::chunk::prefix(text.trim(), bytes).to_owned()
}

/// Poll one agent; record its labels when it finished. Returns whether the check changed.
fn observe(check: &mut Check, index: usize, run: &dyn RunClient, max_errors: u32) -> bool {
    let agent_id = check.agents[index].agent_id.clone();
    match run.poll(&agent_id) {
        Ok(Poll::Pending) => {
            let changed = check.agents[index].poll_errors > 0;
            check.agents[index].poll_errors = 0;
            changed
        }
        Ok(Poll::Answer(text)) => {
            let batch = check.batches[check.agents[index].batch].clone();
            match parse_labels(&text, batch.end - batch.first) {
                Ok(labels) => {
                    for (pair, label) in labels {
                        check.labels[batch.first + pair] = Some(label);
                    }
                    check.agents[index].status = "succeeded".into();
                }
                Err(error) => {
                    check.agents[index].status = "invalid".into();
                    check.agents[index].error = Some(format!("{error:#}"));
                }
            }
            true
        }
        Ok(Poll::Failed(reason)) => {
            check.agents[index].status = "failed".into();
            check.agents[index].error = Some(bounded(&reason, 300));
            true
        }
        Err(error) => {
            let agent = &mut check.agents[index];
            agent.poll_errors += 1;
            if agent.poll_errors >= max_errors {
                agent.status = "failed".into();
                agent.error = Some(bounded(&format!("cannot read the agent: {error:#}"), 300));
            }
            true
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    labels: Vec<AnswerLabel>,
}

#[derive(Deserialize)]
struct AnswerLabel {
    pair: usize,
    label: String,
    #[serde(default)]
    confidence: Option<u8>,
    #[serde(default)]
    reason: Option<String>,
}

/// The labels of a judge's answer: `(index in the batch, label)`. The JSON may stand alone,
/// sit in a code fence or follow other text; unknown labels and pair numbers are dropped.
pub(crate) fn parse_labels(text: &str, pairs: usize) -> Result<Vec<(usize, Label)>> {
    let answer = std::iter::once(0)
        .chain(text.match_indices('{').map(|(at, _)| at))
        .find_map(|at| {
            serde_json::Deserializer::from_str(&text[at..])
                .into_iter::<Answer>()
                .next()
                .and_then(std::result::Result::ok)
        })
        .context("the answer holds no labels JSON")?;
    let mut seen = BTreeMap::new();
    for entry in answer.labels {
        if entry.pair == 0 || entry.pair > pairs || !LABELS.contains(&entry.label.as_str()) {
            continue;
        }
        seen.entry(entry.pair - 1).or_insert(Label {
            label: entry.label,
            confidence: entry.confidence.unwrap_or(2).clamp(1, 3),
            reason: bounded(entry.reason.as_deref().unwrap_or(""), 300),
        });
    }
    if seen.is_empty() {
        bail!("the answer labels no pair of the batch");
    }
    Ok(seen.into_iter().collect())
}

/// Counts per label and the precision `(same_logic_rewrite + near_copy) / labelled`.
fn tally(labels: &[Option<Label>]) -> (BTreeMap<&'static str, usize>, Option<f64>) {
    let mut counts: BTreeMap<&'static str, usize> =
        LABELS.iter().map(|label| (*label, 0)).collect();
    for label in labels.iter().flatten() {
        if let Some(count) = LABELS
            .iter()
            .find(|known| **known == label.label)
            .and_then(|known| counts.get_mut(known))
        {
            *count += 1;
        }
    }
    let labelled: usize = counts.values().sum();
    let precision = (labelled > 0).then(|| {
        let real = counts["same_logic_rewrite"] + counts["near_copy"];
        ((real as f64 / labelled as f64) * 1000.0).round() / 1000.0
    });
    (counts, precision)
}

/// The check as the Hub reads it, without tasks and results.
fn check_view(check: &Check) -> Value {
    scoped_view(check, None)
}

/// Build aggregate or per-corpus statistics without cloning the underlying task texts.
fn scoped_view(check: &Check, scope: Option<Corpus>) -> Value {
    let range = check.range(scope);
    let labels = &check.labels[range.clone()];
    let (counts, precision) = tally(labels);
    let covers = |batch: &Batch| range.contains(&batch.first);
    let mut view = json!({
        "id": check.id,
        "corpus": scope.map_or_else(||check.scope_name(),Corpus::as_str),
        "status": check.status.as_str(),
        "started_at": check.started_at,
        "finished_at": check.finished_at,
        "models": check.chain.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "pairs": range.len(),
        "batches": check.batches.iter().filter(|batch|covers(batch)).count(),
        "labelled": labels.iter().flatten().count(),
        "counts": counts,
        "precision": precision,
        "agents": check.agents.iter().filter(|agent|covers(&check.batches[agent.batch])).map(|agent| json!({
            "agent_id": agent.agent_id,
            "batch": agent.batch + 1,
            "pairs": check.batches[agent.batch].end - check.batches[agent.batch].first,
            "model": agent.model,
            "status": agent.status,
            "error": agent.error,
        })).collect::<Vec<_>>(),
        "refusals": check.admissions.iter().filter(|a|a.batches.iter().any(|i|covers(&check.batches[*i]))).flat_map(|admission| admission.refusals.clone()).collect::<Vec<_>>(),
        "error": check.error,
    });
    // Four views can travel on a single page. Count escaped JSON bytes, not
    // characters: error text can be mostly six-byte JSON control escapes.
    const SUMMARY_BYTES: usize = 8_000;
    if view.to_string().len() > SUMMARY_BYTES {
        view["refusals"] = json!([]);
        if check.error.is_some() {
            view["error"] = json!("Check diagnostics truncated");
        }
        if let Some(agents) = view["agents"].as_array_mut() {
            for agent in agents {
                if !agent["error"].is_null() {
                    agent["error"] = json!("Agent failed");
                }
            }
        }
        while view.to_string().len() > SUMMARY_BYTES {
            if view["agents"].as_array_mut().and_then(Vec::pop).is_none() {
                view["models"] = json!([]);
                break;
            }
        }
    }
    view
}

/// Whether a new check would be admitted now: Run support, the workspace's opt-in and
/// allowlist leave a chain, and no check is active. The caller's authorization is separate.
fn startable(ctx: &CheckContext, store: &Store) -> Result<bool> {
    Ok(ctx.run.is_some()
        && agents::chain_for(ctx.agents.as_ref(), JOB).is_ok()
        && store.active_check()?.is_none())
}

/// `duplicate_check` without a caller: `data.can_start` is `false`.
pub(crate) fn check_method(
    db: &Path,
    args: &DuplicateCheckArgs,
    cursor: Option<&str>,
    workspace: &str,
) -> Result<Page> {
    check_page(db, args, cursor, workspace, None)
}

/// `duplicate_check` for a socket peer; `authorized` is its right to start a check.
/// `data.can_start` is true only when it is authorized and [`startable`] holds. Read-only:
/// it never records or starts a check.
pub(crate) fn check_method_for(
    ctx: &CheckContext,
    authorized: bool,
    args: &DuplicateCheckArgs,
    cursor: Option<&str>,
) -> Result<Page> {
    check_page(
        &ctx.db,
        args,
        cursor,
        &ctx.workspace,
        authorized.then_some(ctx),
    )
}

/// `duplicate_check`: the latest check and one page of its labelled pairs, the newest
/// completed check (`last_completed`, possibly the latest itself) and `can_start`.
fn check_page(
    db: &Path,
    args: &DuplicateCheckArgs,
    cursor: Option<&str>,
    workspace: &str,
    starter: Option<&CheckContext>,
) -> Result<Page> {
    if let Some(label) = &args.label {
        ensure!(LABELS.contains(&label.as_str()), ResidentError::Query);
    }
    let store = Store::open(db)?;
    // Keep availability, the latest attempt and per-corpus results on one read snapshot.
    let _snapshot = store.0.unchecked_transaction()?;
    let can_start = match starter {
        Some(ctx) => startable(ctx, &store)?,
        None => false,
    };
    let Some(check) = store.latest_check()? else {
        return Ok(Page {
            text: format!("No semantic check yet for workspace {workspace}.\n"),
            cursor: None,
            data: Some(json!({
                "workspace": workspace,
                "check": null,
                "results": [],
                "more": false,
                "can_start": can_start,
                "last_completed": null,
                "supports_combined":true,
                "completed_by_corpus":{"code":null,"docs":null},
            })),
        });
    };
    let completed = store.last_completed()?;
    let view = check_view(&check);
    let lines: Vec<(String, Value)> = check
        .pairs
        .iter()
        .zip(&check.labels)
        .enumerate()
        .filter_map(|(index, (pair, label))| {
            let label = label.as_ref()?;
            if args
                .label
                .as_ref()
                .is_some_and(|wanted| *wanted != label.label)
            {
                return None;
            }
            Some((
                format!(
                    "{}. {} ({}) {:.3}  {}  ~  {}: {}\n",
                    index + 1,
                    label.label,
                    label.confidence,
                    pair.similarity,
                    pair.a.reference,
                    pair.b.reference,
                    label.reason
                ),
                json!({
                    "rank": index + 1,
                    "corpus":check.source(index).as_str(),
                    "similarity": pair.similarity,
                    "cross_repo": pair.cross_repo,
                    "a": side(&pair.a),
                    "b": side(&pair.b),
                    "label": label.label,
                    "confidence": label.confidence,
                    "reason": label.reason,
                }),
            ))
        })
        .collect();
    let labelled = check.labels.iter().flatten().count();
    let key = key(&[
        &check.id.to_string(),
        &labelled.to_string(),
        args.label.as_deref().unwrap_or(""),
    ]);
    let offset = cursor_offset(cursor, &key)?;
    ensure!(offset <= lines.len(), ResidentError::Cursor);
    let header = if offset == 0 {
        let counts = view["counts"]
            .as_object()
            .map(|counts| {
                counts
                    .iter()
                    .map(|(label, count)| format!("{label} {count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        format!(
            "Semantic check {} of workspace {workspace} ({}): {}, started {}{}; {} of {} pairs labelled; {counts}{}\n{}",
            check.id,
            check.scope_name(),
            check.status.as_str(),
            when(check.started_at),
            check
                .finished_at
                .map(|at| format!(", finished {}", when(at)))
                .unwrap_or_default(),
            labelled,
            check.pairs.len(),
            view["precision"]
                .as_f64()
                .map(|precision| format!("; precision {precision}"))
                .unwrap_or_default(),
            check
                .error
                .as_ref()
                .map(|error| format!("Error: {error}\n"))
                .unwrap_or_default()
        ) + &completed
            .as_ref()
            .filter(|completed| completed.id != check.id)
            .map(|completed| {
                format!(
                    "Last completed check {} ({}), finished {}: {} of {} pairs labelled.\n",
                    completed.id,
                    completed.scope_name(),
                    completed.finished_at.map(when).unwrap_or_default(),
                    completed.labels.iter().flatten().count(),
                    completed.pairs.len()
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let history = json!({
        "code":store.completed_for(Corpus::Code,completed.as_ref())?,
        "docs":store.completed_for(Corpus::Docs,completed.as_ref())?
    });
    let completed = completed.as_ref().map(check_view);
    // All summary views travel in `data` beside the results: keep them inside the page budget.
    let reserved = history.to_string().len()
        + view.to_string().len()
        + completed
            .as_ref()
            .map_or(4, |completed| completed.to_string().len());
    let (text, results, next) = page_items(header, &lines, offset, &key, reserved);
    Ok(Page {
        text,
        cursor: next.clone(),
        data: Some(json!({
            "workspace": workspace,
            "check": view,
            "total": lines.len(),
            "offset": offset,
            "results": results,
            "more": next.is_some(),
            "can_start": can_start,
            "last_completed": completed,
            "supports_combined":true,
            "completed_by_corpus":history,
        })),
    })
}

/// Largest answer read from Agent Run.
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
/// Longest one `agent-run start-batch` or `answer` call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Agent Run error types after which a `start-batch` may have been admitted. Any other
/// typed error is a refusal: nothing was admitted and the next model may be tried.
const UNCERTAIN: &[&str] = &[
    "BatchOutcomeUnknown",
    "RuntimeError",
    "IOError",
    "StorageError",
];

/// How a failed `start-batch` call reads: a typed Run refusal, or an unknown outcome.
fn start_failure(output: &agents::Output) -> StartError {
    #[derive(Deserialize)]
    struct Failure {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        message: Option<String>,
    }
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    match serde_json::from_slice::<Failure>(output.stderr.trim_ascii()) {
        Ok(failure) if !UNCERTAIN.contains(&failure.error.kind.as_str()) => {
            StartError::Refused(bounded(
                &format!(
                    "{}: {}",
                    failure.error.kind,
                    failure.error.message.unwrap_or_default()
                ),
                600,
            ))
        }
        _ => StartError::Unknown(bounded(&text, 600)),
    }
}

/// The verified answer file of an agent whose answer is not inline: it must stay inside
/// the agent's Run directory, fit [`MAX_OUTPUT`] and match the digest Run reported.
fn answer_file(
    home: &Path,
    agent_id: &str,
    relative: &str,
    sha256: Option<&str>,
) -> Result<String> {
    let relative = Path::new(relative);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "invalid answer path"
    );
    let root = home.join("agents").join(agent_id).canonicalize()?;
    let path = root.join(relative).canonicalize()?;
    ensure!(path.starts_with(&root), "answer escaped its Run directory");
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_OUTPUT, "answer exceeds its size limit");
    ensure!(
        sha256 == Some(format!("{:x}", Sha256::digest(&bytes)).as_str()),
        "answer failed its integrity check"
    );
    Ok(String::from_utf8(bytes)?)
}

/// Agent Run through the shared CLI client (the workspace's `[run]` binary, home and
/// broker socket): `start-batch --spec -` and `answer`.
impl RunClient for RunCli {
    fn store_id(&self) -> Result<String> {
        let mut command = self.command("capabilities");
        command.arg("--include-store-id");
        let output = agents::run(&mut command, None, CALL_TIMEOUT)?
            .context("agent-run capabilities timed out")?;
        ensure!(output.status.success(), "agent-run capabilities failed");
        let capabilities: Value = serde_json::from_slice(&output.stdout)?;
        capabilities["store_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .map(str::to_owned)
            .context("agent-run capabilities did not identify its store")
    }

    fn active_markdown(&self) -> Result<bool> {
        let mut command = self.command("agents");
        command.args(["--active", "--limit", "200"]);
        let output = agents::run(&mut command, None, CALL_TIMEOUT)?
            .context("agent-run active listing timed out")?;
        ensure!(output.status.success(), "agent-run active listing failed");
        active_markdown_reply(&output.stdout)
    }

    fn start_batch(&self, spec: &Value) -> std::result::Result<Vec<String>, StartError> {
        let mut command = self.command("start-batch");
        command.arg("--spec").arg("-");
        let body = spec.to_string();
        let output = match agents::run(&mut command, Some(body.as_bytes()), CALL_TIMEOUT) {
            Ok(Some(output)) => output,
            // Spawn failed: nothing reached Run.
            Err(error) => {
                return Err(StartError::Refused(format!(
                    "cannot run agent-run: {error:#}"
                )));
            }
            Ok(None) => {
                return Err(StartError::Unknown(
                    "agent-run start-batch timed out".into(),
                ));
            }
        };
        if !output.status.success() {
            return Err(start_failure(&output));
        }
        let value: Value = serde_json::from_slice(output.stdout.trim_ascii())
            .map_err(|_| StartError::Unknown("unreadable start-batch receipt".into()))?;
        let receipt = value.get("receipt").unwrap_or(&value);
        receipt["jobs"]
            .as_array()
            .map(|jobs| {
                jobs.iter()
                    .filter_map(|job| job["agent_id"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .filter(|ids| !ids.is_empty())
            .ok_or_else(|| StartError::Unknown("start-batch receipt lists no agents".into()))
    }

    fn poll(&self, agent_id: &str) -> Result<Poll> {
        self.poll_answer(agent_id, false)
    }

    fn poll_classification(&self, agent_id: &str) -> Result<Poll> {
        self.poll_answer(agent_id, true)
    }
}

/// A legacy request has no workdir or receipt in Memory. Treat any active
/// classifier in the same Run store as unresolved and require a complete page.
fn active_markdown_reply(bytes: &[u8]) -> Result<bool> {
    #[derive(Deserialize)]
    struct Active {
        name: Option<String>,
        task_summary: String,
    }
    #[derive(Deserialize)]
    struct Page {
        items: Vec<Active>,
        total: usize,
        offset: usize,
        complete: bool,
        next_offset: Option<usize>,
    }

    let page: Page = serde_json::from_slice(bytes).context("invalid Agent Run active listing")?;
    ensure!(
        page.complete
            && page.offset == 0
            && page.next_offset.is_none()
            && page.items.len() == page.total,
        "Agent Run active listing is incomplete"
    );
    Ok(page.items.iter().any(|row| {
        row.name
            .as_deref()
            .is_some_and(|name| name.starts_with("memory markdown migration "))
            || row
                .task_summary
                .starts_with("Markdown migration classification, rubric ")
    }))
}

impl RunCli {
    /// Restrict classifier reads to the execution admitted by start-batch. An
    /// answer read by the stable agent ID alone would follow unrelated resumes.
    fn poll_answer(&self, agent_id: &str, exact: bool) -> Result<Poll> {
        ensure!(
            agent_memory_core::archive::valid_id(agent_id),
            "invalid agent id"
        );
        let mut command = self.command("answer");
        command.arg(agent_id);
        if exact {
            command.arg("--run-id").arg(agent_id);
        }
        let output =
            agents::run(&mut command, None, CALL_TIMEOUT)?.context("agent-run answer timed out")?;
        ensure!(
            output.status.success(),
            "agent-run answer failed: {}",
            bounded(&String::from_utf8_lossy(&output.stderr), 300)
        );
        let answer = serde_json::from_slice(&output.stdout)?;
        answer_poll(&self.home, agent_id, exact, &answer)
    }
}

fn answer_poll(home: &Path, agent_id: &str, exact: bool, answer: &Value) -> Result<Poll> {
    let status = answer["status"].as_str().unwrap_or("");
    if exact {
        ensure!(
            answer["agent_id"].as_str() == Some(agent_id),
            "Run answer identity mismatch"
        );
        let run = &answer["run_id"];
        ensure!(
            run.is_null() || run.as_str() == Some(agent_id),
            "Run answer execution mismatch"
        );
    }
    if matches!(status, "created" | "starting" | "running" | "cancelling") {
        return Ok(Poll::Pending);
    }
    if exact && status != "succeeded" {
        ensure!(
            matches!(status, "failed" | "timed_out" | "cancelled" | "lost"),
            "unknown Run answer status"
        );
        return Ok(Poll::Failed(format!("agent {status}")));
    }
    if answer["available"] != true {
        return Ok(Poll::Failed(if status == "succeeded" {
            "finished without an answer".into()
        } else {
            format!("agent {status}")
        }));
    }
    let text = if answer["inline_complete"] == true {
        answer["content"]
            .as_str()
            .context("missing inline answer")?
            .to_owned()
    } else {
        answer_file(
            home,
            agent_id,
            answer["relative_path"]
                .as_str()
                .context("missing answer path")?,
            answer["sha256"].as_str(),
        )?
    };
    if exact {
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let verified = answer["kind"] == "agent_answer"
            && answer["proof_version"] == 2
            && answer["sha256"].as_str() == Some(digest.as_str())
            && answer["size_bytes"].as_u64() == Some(text.len() as u64);
        if !verified {
            return Ok(Poll::Failed(
                "Run did not verify the classifier answer".into(),
            ));
        }
    }
    Ok(Poll::Answer(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_core::{chunk, classify::FileKind, reference::Lines};
    use agent_memory_mcp::{MAX_FRAME, ResultPage};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn legacy_reconciliation_requires_a_complete_broker_listing() -> Result<()> {
        let mut page = json!({
            "items": [{"name": "review notes", "task_summary": "An unrelated session"}],
            "total": 1, "offset": 0, "complete": true, "next_offset": null,
        });
        let read = |page: &Value| active_markdown_reply(page.to_string().as_bytes());
        assert!(!read(&page)?);
        page["items"][0]["name"] = json!("memory markdown migration 1");
        assert!(read(&page)?);
        page["items"][0]["name"] = Value::Null;
        page["items"][0]["task_summary"] = json!("Markdown migration classification, rubric v1.");
        assert!(read(&page)?);
        page["complete"] = json!(false);
        assert!(read(&page).is_err());
        page["complete"] = json!(true);
        page["total"] = json!(2);
        assert!(read(&page).is_err());
        Ok(())
    }

    #[test]
    fn classifier_reads_only_the_verified_successful_execution() -> Result<()> {
        let content = "classification";
        let mut answer = json!({
            "agent_id": "ag-fixture", "status": "succeeded", "available": true,
            "kind": "agent_answer", "proof_version": 2, "inline_complete": true,
            "size_bytes": content.len(), "content": content,
            "sha256": format!("{:x}", Sha256::digest(content.as_bytes())),
        });
        let read = |answer: &Value| answer_poll(Path::new("/fixture"), "ag-fixture", true, answer);
        assert_eq!(read(&answer)?, Poll::Answer(content.into()));
        answer["run_id"] = json!("ag-another-run");
        assert!(read(&answer).is_err());
        answer["run_id"] = Value::Null;
        answer["status"] = json!("failed");
        assert!(matches!(read(&answer)?, Poll::Failed(_)));
        answer["status"] = json!("succeeded");
        answer["content"] = json!("stale classification");
        assert!(matches!(read(&answer)?, Poll::Failed(_)));
        answer["agent_id"] = json!("ag-another-agent");
        assert!(read(&answer).is_err());
        Ok(())
    }

    /// A function of `lines` lines whose body differs by `seed`.
    fn function(name: &str, seed: usize) -> String {
        let mut body = format!("pub fn {name}(input: &[u64]) -> u64 {{\n");
        for line in 0..10 {
            body.push_str(&format!(
                "    let step_{line} = input.iter().map(|x| x * {}).sum::<u64>() + {line};\n",
                seed * 31 + line
            ));
        }
        body.push_str("    step_0\n}\n");
        body
    }

    /// A compact stored vector (inverse norm, then signed bytes) along `direction`.
    fn vector(direction: &[f32]) -> Vec<u8> {
        let peak = direction.iter().fold(0.0_f32, |peak, v| peak.max(v.abs()));
        let values: Vec<i8> = direction
            .iter()
            .map(|v| ((v / peak) * 127.0).round() as i8)
            .collect();
        let squared: i32 = values.iter().map(|v| i32::from(*v).pow(2)).sum();
        let mut bytes = (1.0 / (squared as f32).sqrt()).to_le_bytes().to_vec();
        bytes.extend(values.iter().map(|v| *v as u8));
        bytes
    }

    /// An index of `count` functions in distinct files and two repositories, each with its
    /// file chunk, symbol chunk and a vector close to all others.
    fn index(dir: &Path, count: usize) -> Result<PathBuf> {
        let path = dir.join("index.sqlite");
        let mut conn = store::writable(&path)?;
        let tx = store::rebuild(&mut conn)?;
        let mut chunks = Vec::new();
        for at in 0..count {
            let repo = if at % 2 == 0 { "alpha" } else { "beta" };
            let file = format!("src/module_{at}.rs");
            let name = format!("compute_{at}");
            let body = function(&name, at);
            chunks.extend(chunk::chunks(
                chunk::Origin::GitFile {
                    repo,
                    rev: "HEAD",
                    path: &file,
                    kind: FileKind::Code,
                },
                None,
                "",
                &body,
            ));
            let last = body.lines().count();
            chunks.push(chunk::Chunk {
                reference: format!("{repo}@HEAD:{file}:1-{last}#100000"),
                source: chunk::Source::Code,
                file_kind: Some(FileKind::Code),
                record_id: None,
                repo: Some(repo.into()),
                rev: Some("HEAD".into()),
                path: Some(file.clone()),
                lines: Lines { first: 1, last },
                role: "production",
                date: None,
                title: format!("{repo} {file} {name} (function)"),
                body,
            });
        }
        store::insert(&tx, &chunks, None)?;
        store::set_meta(&tx, "generation", "g1")?;
        tx.commit()?;
        let ids: Vec<(i64, String)> = conn
            .prepare("SELECT id, title FROM chunks WHERE title LIKE '% (function)'")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, title) in ids {
            let at: f32 = title
                .split("compute_")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .and_then(|n| n.parse::<f32>().ok())
                .unwrap_or(0.0);
            let mut direction = vec![1.0_f32; 16];
            direction[(at as usize) % 16] += 0.2;
            conn.execute(
                "INSERT INTO embeddings(chunk_id, model_id, dimensions, vector) VALUES(?1,'m',16,?2)",
                params![id, vector(&direction)],
            )?;
        }
        Ok(path)
    }

    fn fits(page: &Page) -> Result<()> {
        let frame = serde_json::to_vec(&ResultPage {
            page: page.clone(),
            service: Some("test".into()),
        })?;
        ensure!(frame.len() < MAX_FRAME, "{} bytes", frame.len());
        Ok(())
    }

    /// The summary is computed once per code state; the history lists every state.
    #[test]
    fn summary_is_cached_until_the_code_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let empty = summary_method(&db, &DuplicateSummaryArgs::default(), "ws")?;
        assert_eq!(
            empty.data.as_ref().map(|data| data["summary"].is_null()),
            Some(true)
        );
        assert!(refresh_summary(&db)?, "the first pass computes");
        assert!(!refresh_summary(&db)?, "unchanged code is not recomputed");
        let page = summary_method(&db, &DuplicateSummaryArgs::default(), "ws")?;
        fits(&page)?;
        let data = page.data.clone().context("data")?;
        assert_eq!(data["history"].as_array().map(Vec::len), Some(1));
        assert_eq!(data["summary"]["files"], 6);
        assert!(data["summary"]["computed_at"].as_i64().is_some());
        assert!(data["summary"]["repos"].is_object());
        assert!(
            page.text
                .starts_with("Duplicates of workspace ws, computed"),
            "{}",
            page.text
        );
        // New code: one more history entry, newest first.
        {
            let mut conn = store::writable(&db)?;
            let tx = conn.transaction()?;
            store::insert(
                &tx,
                &chunk::chunks(
                    chunk::Origin::GitFile {
                        repo: "beta",
                        rev: "HEAD",
                        path: "src/extra.rs",
                        kind: FileKind::Code,
                    },
                    None,
                    "",
                    &function("extra", 0),
                ),
                None,
            )?;
            tx.commit()?;
        }
        assert!(refresh_summary(&db)?);
        let page = summary_method(&db, &DuplicateSummaryArgs { history: Some(5) }, "ws")?;
        let data = page.data.context("data")?;
        let history = data["history"].as_array().context("history")?;
        assert_eq!(history.len(), 2);
        assert!(history[0]["computed_at"].as_i64() >= history[1]["computed_at"].as_i64());
        assert_eq!(data["summary"]["files"], 7);
        assert_eq!(
            history[0]["exact"].as_u64(),
            Some(1),
            "the new file copies module_0: {data}"
        );
        assert!(summary_method(&db, &DuplicateSummaryArgs { history: Some(101) }, "ws").is_err());
        Ok(())
    }

    /// Pages of candidates fit a frame and the cursor walks every pair once.
    #[test]
    fn candidate_pages_fit_and_walk() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 40)?;
        let conn = store::readable(&db)?;
        let args = DuplicateCandidatesArgs {
            corpus: None,
            limit: Some(1000),
        };
        let (mut cursor, mut seen, mut pages) = (None, Vec::new(), 0);
        loop {
            let page = candidates_method(&conn, &db, &args, cursor.as_deref(), "ws")?;
            fits(&page)?;
            pages += 1;
            let data = page.data.context("data")?;
            for pair in data["pairs"].as_array().context("pairs")? {
                seen.push(pair["rank"].as_u64().context("rank")?);
            }
            assert_eq!(data["corpus"], "code");
            match page.cursor {
                Some(next) => cursor = Some(next),
                None => {
                    assert_eq!(data["total"].as_u64(), Some(seen.len() as u64));
                    break;
                }
            }
        }
        assert!(pages > 1, "{pages} pages for {} pairs", seen.len());
        assert_eq!(seen, (1..=seen.len() as u64).collect::<Vec<_>>());
        let cached: i64 = Store::open(&db)?.0.query_row(
            "SELECT count(*) FROM candidates WHERE corpus='code' AND generation='g1'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(cached, 1, "computed once and cached for the generation");
        assert!(candidates_method(&conn, &db, &args, Some("1:wrong"), "ws").is_err());
        let limited = candidates_method(
            &conn,
            &db,
            &DuplicateCandidatesArgs {
                corpus: Some(DuplicateCorpus::Code),
                limit: Some(3),
            },
            None,
            "ws",
        )?;
        assert_eq!(
            limited.data.context("data")?["pairs"]
                .as_array()
                .map(Vec::len),
            Some(3)
        );
        let docs = candidates_method(
            &conn,
            &db,
            &DuplicateCandidatesArgs {
                corpus: Some(DuplicateCorpus::Docs),
                limit: None,
            },
            None,
            "ws",
        )?;
        assert_eq!(docs.data.context("data")?["found"], 0);
        Ok(())
    }

    /// A fake Agent Run: refuses the models named in `refuse`, admits the others, reports
    /// every agent pending once and then answers with labels for every pair.
    #[derive(Default)]
    struct FakeRun {
        refuse: Vec<String>,
        unknown: bool,
        specs: Mutex<Vec<Value>>,
        polls: AtomicUsize,
        agents: Mutex<BTreeMap<String, usize>>,
    }

    impl RunClient for FakeRun {
        fn start_batch(&self, spec: &Value) -> std::result::Result<Vec<String>, StartError> {
            self.specs
                .lock()
                .map_err(|_| StartError::Unknown("lock".into()))?
                .push(spec.clone());
            if self.unknown {
                return Err(StartError::Unknown("connection lost".into()));
            }
            let jobs = spec["jobs"].as_array().cloned().unwrap_or_default();
            if jobs.iter().any(|job| {
                self.refuse
                    .iter()
                    .any(|model| job["model"] == model.as_str())
            }) {
                return Err(StartError::Refused("ProviderUnavailable".into()));
            }
            let mut agents = self
                .agents
                .lock()
                .map_err(|_| StartError::Unknown("lock".into()))?;
            Ok(jobs
                .iter()
                .map(|job| {
                    let id = format!("ag-fake-{}", agents.len() + 1);
                    let task = job["task"].as_str().unwrap_or("");
                    agents.insert(id.clone(), task.matches("\n## Pair ").count());
                    id
                })
                .collect())
        }

        fn poll(&self, agent_id: &str) -> Result<Poll> {
            if self.polls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                return Ok(Poll::Pending);
            }
            let pairs = *self
                .agents
                .lock()
                .map_err(|_| anyhow::anyhow!("lock"))?
                .get(agent_id)
                .context("unknown agent")?;
            let labels: Vec<Value> = (1..=pairs)
                .map(|pair| {
                    json!({
                        "pair": pair,
                        "label": LABELS[pair % LABELS.len()],
                        "confidence": 3,
                        "reason": format!("pair {pair}"),
                    })
                })
                .collect();
            Ok(Poll::Answer(format!(
                "Done.\n```json\n{}\n```\n",
                json!({ "labels": labels })
            )))
        }
    }

    fn context(db: &Path, agents: Option<&str>, run: Arc<FakeRun>) -> Result<CheckContext> {
        Ok(CheckContext {
            db: db.to_owned(),
            workspace: "ws".into(),
            root: db.parent().context("root")?.to_owned(),
            agents: agents
                .map(|text| -> Result<AgentsConfig> {
                    let config: AgentsConfig = toml::from_str(text)?;
                    config.validate()?;
                    Ok(config)
                })
                .transpose()?,
            run: Some(run),
            pace: Pace {
                poll: Duration::from_millis(1),
                deadline: Duration::from_secs(600),
                poll_errors: 2,
            },
        })
    }

    const ENABLED: &str = "[jobs.semantic_check]\nenabled = true\n";

    /// A refused model hands over to the next one; the batches run in parallel agents and
    /// their labels are stored and read back page by page.
    #[test]
    fn check_walks_the_chain_and_stores_labels() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 40)?;
        let run = Arc::new(FakeRun {
            refuse: vec!["deepseek-v4.1-flash".into()],
            ..FakeRun::default()
        });
        let ctx = context(&db, Some(ENABLED), Arc::clone(&run))?;
        let check = match prepare(&ctx, &DuplicateCheckStartArgs::default())? {
            Ok(check) => check,
            Err(page) => bail!("refused: {}", page.text),
        };
        assert!(
            check.pairs.len() > BATCH_PAIRS,
            "{} pairs",
            check.pairs.len()
        );
        assert_eq!(check.batches.len(), check.pairs.len().div_ceil(BATCH_PAIRS));
        assert!(
            check
                .batches
                .iter()
                .all(|batch| batch.end - batch.first <= BATCH_PAIRS),
            "batches of at most 75 pairs"
        );
        // A second start while the first is active is refused.
        let busy = match prepare(&ctx, &DuplicateCheckStartArgs::default())? {
            Ok(_) => bail!("a second check started"),
            Err(page) => page,
        };
        assert_eq!(busy.data.context("data")?["error"], "busy");
        run_logged(&ctx, check.id);
        let specs = run
            .specs
            .lock()
            .map_err(|_| anyhow::anyhow!("lock"))?
            .clone();
        assert_eq!(specs.len(), 2, "one refused and one admitted request");
        let first = &specs[0]["jobs"][0];
        assert_eq!(
            (
                first["provider"].as_str(),
                first["model"].as_str(),
                first["effort"].as_str()
            ),
            (
                Some("opencode-go"),
                Some("deepseek-v4.1-flash"),
                Some("max")
            )
        );
        let second = &specs[1]["jobs"][0];
        assert_eq!(
            (
                second["provider"].as_str(),
                second["model"].as_str(),
                second["effort"].as_str()
            ),
            (Some("glm"), Some("glm-5.4"), Some("low"))
        );
        assert_eq!(second["profile"], PROFILE);
        assert_eq!(second["idle_ping"], "recover");
        assert_eq!(
            second["display_name"],
            format!("(ws) memory duplicates code 1/{}", check.batches.len())
        );
        assert!(specs.iter().all(|spec| {
            spec["jobs"][0].get("output_schema").is_none()
                && spec["jobs"][0].get("explicit_finish").is_none()
                && spec["jobs"][0]["idle_ping"] == "recover"
        }));
        assert_ne!(specs[0]["request_id"], specs[1]["request_id"]);
        assert!(second["task"].as_str().is_some_and(|task| {
            task.contains("same_logic_rewrite")
                && task.contains("Pair 1 (similarity")
                && task.starts_with("Required completion: call the private `finish` tool.")
                && task.contains("reuse it unchanged")
                && task.ends_with(
                    "Final action: call `finish` now with the labels JSON in `summary`.\n",
                )
        }));
        let page = check_method(&db, &DuplicateCheckArgs::default(), None, "ws")?;
        fits(&page)?;
        let data = page.data.clone().context("data")?;
        assert_eq!(data["check"]["status"], "done");
        assert_eq!(data["check"]["labelled"], check.pairs.len());
        assert_eq!(
            data["check"]["agents"].as_array().map(Vec::len),
            Some(check.batches.len())
        );
        assert_eq!(data["check"]["agents"][0]["model"], "glm/glm-5.4:low");
        assert_eq!(data["check"]["refusals"].as_array().map(Vec::len), Some(1));
        assert!(data["check"]["precision"].as_f64().is_some());
        let mut cursor = page.cursor.clone();
        let mut results = data["results"].as_array().map_or(0, Vec::len);
        while let Some(next) = cursor {
            let page = check_method(&db, &DuplicateCheckArgs::default(), Some(&next), "ws")?;
            fits(&page)?;
            results += page.data.context("data")?["results"]
                .as_array()
                .map_or(0, Vec::len);
            cursor = page.cursor;
        }
        assert_eq!(results, check.pairs.len());
        let near = check_method(
            &db,
            &DuplicateCheckArgs {
                label: Some("near_copy".into()),
            },
            None,
            "ws",
        )?;
        let data = near.data.context("data")?;
        assert!(
            data["results"]
                .as_array()
                .is_some_and(|results| results.iter().all(|result| result["label"] == "near_copy"))
        );
        assert!(
            check_method(
                &db,
                &DuplicateCheckArgs {
                    label: Some("x".into())
                },
                None,
                "ws"
            )
            .is_err()
        );
        // The finished check no longer blocks a new one.
        assert!(prepare(&ctx, &DuplicateCheckStartArgs::default())?.is_ok());
        Ok(())
    }

    /// Without the opt-in, with nothing allowed or without Run, no check starts.
    #[test]
    fn check_refuses_disabled_and_disallowed_jobs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let refused = |agents: Option<&str>| -> Result<Value> {
            match prepare(
                &context(&db, agents, Arc::default())?,
                &DuplicateCheckStartArgs::default(),
            )? {
                Ok(_) => bail!("started"),
                Err(page) => page.data.context("data"),
            }
        };
        let data = refused(None)?;
        assert_eq!(data["error"], "disabled");
        assert_eq!(
            data["message"],
            "job semantic_check is disabled: the workspace config has no [agents] section"
        );
        assert_eq!(
            refused(Some("models = [\"glm/glm-5.4\"]\n"))?["error"],
            "disabled"
        );
        let data = refused(Some(&format!("allowed = [\"local/*\"]\n{ENABLED}")))?;
        assert!(
            data["message"]
                .as_str()
                .is_some_and(|text| text.contains("allowed")),
            "{data}"
        );
        let mut ctx = context(&db, Some(ENABLED), Arc::default())?;
        ctx.run = None;
        match prepare(&ctx, &DuplicateCheckStartArgs::default())? {
            Ok(_) => bail!("started without Run"),
            Err(page) => assert_eq!(page.data.context("data")?["error"], "unavailable"),
        }
        assert!(
            prepare(
                &context(&db, Some(ENABLED), Arc::default())?,
                &DuplicateCheckStartArgs {
                    corpus: None,
                    limit: Some(601)
                }
            )
            .is_err()
        );
        assert_eq!(
            Store::open(&db)?.latest_check()?.map(|check| check.id),
            None,
            "nothing was recorded"
        );
        Ok(())
    }

    /// Every model refused fails the check; an unknown admission outcome stops without
    /// trying another model.
    #[test]
    fn failed_admissions_finish_the_check() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let all = Arc::new(FakeRun {
            refuse: vec!["deepseek-v4.1-flash".into(), "glm-5.4".into()],
            ..FakeRun::default()
        });
        let ctx = context(&db, Some(ENABLED), Arc::clone(&all))?;
        let Ok(check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        run_logged(&ctx, check.id);
        let data = check_method(&db, &DuplicateCheckArgs::default(), None, "ws")?
            .data
            .context("data")?;
        assert_eq!(data["check"]["status"], "failed");
        assert!(
            data["check"]["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("every model of the chain was refused"))
        );
        let unknown = Arc::new(FakeRun {
            unknown: true,
            ..FakeRun::default()
        });
        let ctx = context(&db, Some(ENABLED), Arc::clone(&unknown))?;
        let Ok(check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        run_logged(&ctx, check.id);
        assert_eq!(
            unknown
                .specs
                .lock()
                .map_err(|_| anyhow::anyhow!("lock"))?
                .len(),
            1
        );
        let data = check_method(&db, &DuplicateCheckArgs::default(), None, "ws")?
            .data
            .context("data")?;
        assert_eq!(data["check"]["status"], "failed");
        assert!(
            data["check"]["error"]
                .as_str()
                .is_some_and(|error| error.contains("unknown outcome"))
        );
        Ok(())
    }

    /// Recorded checks, whatever their status.
    fn recorded(db: &Path) -> Result<i64> {
        Ok(Store::open(db)?
            .0
            .query_row("SELECT count(*) FROM checks", [], |row| row.get(0))?)
    }

    fn specs(run: &FakeRun) -> Result<Vec<Value>> {
        Ok(run
            .specs
            .lock()
            .map_err(|_| anyhow::anyhow!("lock"))?
            .clone())
    }

    /// A later refusal cannot discard the already accepted agents' labels.
    #[test]
    fn partial_admission_preserves_work_and_bounds_failure_metadata() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let fake = Arc::new(FakeRun::default());
        let ctx = context(&db, Some(ENABLED), Arc::clone(&fake))?;
        let Ok(mut check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused")
        };
        let store = Store::open(&db)?;
        check.admissions.push(Admission {
            trying: check.chain.len(),
            refusals: vec!["quota".into()],
            ..Admission::default()
        });
        store.save(&check)?;
        run(&ctx, check.id)?;
        let mut done = store.check(check.id)?;
        assert_eq!(done.status, Status::Done);
        assert!(done.labels.iter().all(Option::is_some));
        assert_eq!(specs(&fake)?.len(), 1);
        let mut failure = done.agents[0].clone();
        failure.error = Some("\u{1}".repeat(300));
        done.agents.extend(vec![failure; 30]);
        store.save(&done)?;
        let result = read_as(&ctx, true)?;
        assert_eq!(result["check"]["labelled"], done.labels.len());
        Ok(())
    }

    /// One durable check must recover the correct rubrics, labels and two independent histories.
    #[test]
    fn combined_scan_restarts_and_keeps_each_success() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let conn = store::writable(&db)?;
        for name in ["intro", "guide"] {
            conn.execute("INSERT INTO chunks(ref,source,file_kind,role,repo,rev,path,first_line,last_line,title,body)
                VALUES(?1,'doc','doc','doc','alpha','HEAD',?2,1,20,?2,?3)",
                params![format!("alpha@HEAD:{name}.md:1-20"),format!("{name}.md"),format!("{name} ").repeat(150)])?;
            conn.execute(
                "INSERT INTO embeddings(chunk_id,model_id,dimensions,vector) VALUES(?1,'m',16,?2)",
                params![conn.last_insert_rowid(), vector(&[1.0; 16])],
            )?;
        }
        drop(conn);
        let fake = Arc::new(FakeRun::default());
        let ctx = context(&db, Some(ENABLED), Arc::clone(&fake))?;
        let initial = read_as(&ctx, true)?;
        assert_eq!(initial["supports_combined"], true);
        let start = |corpus| -> Result<Check> {
            prepare(
                &ctx,
                &DuplicateCheckStartArgs {
                    corpus: Some(corpus),
                    limit: Some(2),
                },
            )?
            .map_err(|page| anyhow::anyhow!("{}", page.text))
        };
        let code = start(DuplicateCheckCorpus::Code)?;
        assert!(serde_json::to_value(&code)?.get("docs_from").is_none());
        run_logged(&ctx, code.id);
        let docs = start(DuplicateCheckCorpus::Docs)?;
        run_logged(&ctx, docs.id);
        let old = read_as(&ctx, true)?["completed_by_corpus"].clone();
        assert_eq!(old["code"]["id"], code.id);
        assert_eq!(old["docs"]["id"], docs.id);
        let both = start(DuplicateCheckCorpus::All)?;
        assert!(prepare(&ctx, &DuplicateCheckStartArgs::default())?.is_err());
        let stored = Store::open(&db)?.check(both.id)?;
        assert_eq!(stored.docs_from, Some(2));
        assert_eq!(stored.batches.len(), 2);
        assert_eq!(stored.admissions.len(), 1);
        assert!(stored.batches[0].task.contains("two functions"));
        assert!(stored.batches[1].task.contains("two documentation chunks"));
        assert_eq!(read_as(&ctx, true)?["completed_by_corpus"], old);
        run_logged(&ctx, both.id);
        let data = read_as(&ctx, true)?;
        assert_eq!(data["check"]["corpus"], "all");
        assert_eq!(data["check"]["labelled"], 3);
        assert_eq!(data["results"][2]["corpus"], "docs");
        let done = &data["completed_by_corpus"];
        for (name, n) in [("code", 2), ("docs", 1)] {
            assert_eq!(done[name]["corpus"], name);
            assert_eq!(done[name]["labelled"], n);
            assert_eq!(done[name]["agents"].as_array().context("agents")?.len(), 1);
        }
        let again = start(DuplicateCheckCorpus::Code)?;
        run_logged(&ctx, again.id);
        let reversed = read_as(&ctx, true)?;
        assert_eq!(reversed["completed_by_corpus"]["docs"], done["docs"]);
        assert_eq!(reversed["completed_by_corpus"]["code"]["id"], again.id);
        Ok(())
    }

    /// Missing document candidates must not block code, or receive code labels.
    #[test]
    fn combined_scan_empty_documents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 4)?;
        let ctx = context(&db, Some(ENABLED), Arc::new(FakeRun::default()))?;
        let Ok(check) = prepare(
            &ctx,
            &DuplicateCheckStartArgs {
                corpus: Some(DuplicateCheckCorpus::All),
                limit: None,
            },
        )?
        else {
            bail!("refused")
        };
        run_logged(&ctx, check.id);
        let data = read_as(&ctx, true)?;
        assert_eq!(data["check"]["corpus"], "all");
        assert_eq!(data["completed_by_corpus"]["docs"]["pairs"], 0);
        assert_eq!(data["completed_by_corpus"]["docs"]["agents"], json!([]));
        assert_eq!(
            data["completed_by_corpus"]["code"]["labelled"],
            data["check"]["labelled"]
        );
        Ok(())
    }

    fn read_as(ctx: &CheckContext, authorized: bool) -> Result<Value> {
        let page = check_method_for(ctx, authorized, &DuplicateCheckArgs::default(), None)?;
        fits(&page)?;
        page.data.context("data")
    }

    /// `can_start` needs the caller's authorization, the job's opt-in and allowlist, Run
    /// support and no active check; reading never records or starts a check.
    #[test]
    fn check_reads_report_can_start_and_never_start() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let run = Arc::new(FakeRun::default());
        let ctx = context(&db, Some(ENABLED), Arc::clone(&run))?;
        let data = read_as(&ctx, true)?;
        assert_eq!(data["check"], Value::Null);
        assert_eq!(data["last_completed"], Value::Null);
        assert_eq!(data["can_start"], true);
        assert_eq!(data["results"], json!([]));
        // A read-only peer and the caller-less read never may.
        assert_eq!(read_as(&ctx, false)?["can_start"], false);
        assert_eq!(
            check_method(&db, &DuplicateCheckArgs::default(), None, "ws")?
                .data
                .context("data")?["can_start"],
            false
        );
        // Disabled, disallowed or without Run: no one may.
        for agents in [
            None,
            Some("models = [\"glm/glm-5.4\"]\n".to_owned()),
            Some(format!("allowed = [\"local/*\"]\n{ENABLED}")),
        ] {
            let ctx = context(&db, agents.as_deref(), Arc::clone(&run))?;
            assert_eq!(read_as(&ctx, true)?["can_start"], false, "{agents:?}");
        }
        let mut without_run = context(&db, Some(ENABLED), Arc::clone(&run))?;
        without_run.run = None;
        assert_eq!(read_as(&without_run, true)?["can_start"], false);
        assert_eq!(recorded(&db)?, 0, "reads record nothing");
        assert!(specs(&run)?.is_empty(), "reads start nothing");
        // An active check makes it busy for everyone.
        let Ok(check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        let data = read_as(&ctx, true)?;
        assert_eq!(data["can_start"], false);
        assert_eq!(data["check"]["id"], check.id);
        assert_eq!(data["check"]["status"], "starting");
        assert_eq!(recorded(&db)?, 1);
        assert!(
            specs(&run)?.is_empty(),
            "a read does not admit the recorded check"
        );
        Ok(())
    }

    /// The newest completed check stays readable as `last_completed` while a retry runs,
    /// after a refused start and after a failed retry; `check` is always the newest.
    #[test]
    fn last_completed_survives_retries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let ok = Arc::new(FakeRun::default());
        let ctx = context(&db, Some(ENABLED), Arc::clone(&ok))?;
        let Ok(first) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        run_logged(&ctx, first.id);
        let data = read_as(&ctx, true)?;
        assert_eq!(data["check"]["status"], "done");
        assert_eq!(
            data["last_completed"], data["check"],
            "the latest is the completed one"
        );
        assert_eq!(data["can_start"], true);
        let done = data["last_completed"].clone();

        // A retry that is still running (recorded, not yet admitted).
        let Ok(retry) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        let data = read_as(&ctx, true)?;
        assert_eq!(data["check"]["id"], retry.id);
        assert_eq!(data["check"]["status"], "starting");
        assert_eq!(data["last_completed"], done);
        assert_eq!(data["can_start"], false);
        // A refused start (busy) changes nothing.
        let Err(busy) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("a second check started");
        };
        assert_eq!(busy.data.context("data")?["error"], "busy");
        assert_eq!(read_as(&ctx, true)?["last_completed"], done);

        // The retry fails: every model is refused.
        let refusing = Arc::new(FakeRun {
            refuse: vec!["deepseek-v4.1-flash".into(), "glm-5.4".into()],
            ..FakeRun::default()
        });
        run_logged(
            &context(&db, Some(ENABLED), Arc::clone(&refusing))?,
            retry.id,
        );
        let page = check_method_for(&ctx, true, &DuplicateCheckArgs::default(), None)?;
        assert!(
            page.text
                .contains(&format!("Last completed check {}", first.id))
        );
        let data = page.data.context("data")?;
        assert_eq!(data["check"]["id"], retry.id);
        assert_eq!(data["check"]["status"], "failed");
        assert_eq!(data["last_completed"], done);
        assert_eq!(data["results"], json!([]), "results stay those of `check`");
        assert_eq!(data["can_start"], true);
        // A restart reopens the same store and still finds it.
        assert_eq!(
            Store::open(&db)?.last_completed()?.map(|check| check.id),
            Some(first.id)
        );
        Ok(())
    }

    /// A workspace allowed only `claude/*` with an exact Haiku chain admits only that model;
    /// other providers in its chain are filtered, and a check recorded under an older chain
    /// is refused at admission instead of starting another provider.
    #[test]
    fn claude_only_workspace_never_starts_another_provider() -> Result<()> {
        const CLAUDE_ONLY: &str = "allowed = [\"claude/*\"]\n\
            [jobs.semantic_check]\nenabled = true\nmodels = [\"claude/claude-haiku-5-5\"]\n";
        let haiku = ModelChoice::parse("claude/claude-haiku-5-5")?;
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;

        let run = Arc::new(FakeRun::default());
        let ctx = context(&db, Some(CLAUDE_ONLY), Arc::clone(&run))?;
        assert_eq!(
            agents::chain_for(ctx.agents.as_ref(), JOB)?.as_slice(),
            std::slice::from_ref(&haiku)
        );
        let Ok(check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        assert_eq!(check.chain.as_slice(), std::slice::from_ref(&haiku));
        run_logged(&ctx, check.id);
        let started = specs(&run)?;
        assert!(!started.is_empty());
        for spec in &started {
            for job in spec["jobs"].as_array().context("jobs")? {
                assert_eq!(
                    (job["provider"].as_str(), job["model"].as_str()),
                    (Some("claude"), Some("claude-haiku-5-5"))
                );
                assert!(job.get("effort").is_none());
            }
        }

        // Other providers named in the chain are dropped by the allowlist.
        let mixed = context(
            &db,
            Some(
                "allowed = [\"claude/*\"]\n[jobs.semantic_check]\nenabled = true\n\
                 models = [\"glm/glm-5.4\", \"claude/claude-haiku-5-5\", \"opencode-go/x\"]\n",
            ),
            Arc::default(),
        )?;
        assert_eq!(agents::chain_for(mixed.agents.as_ref(), JOB)?, [haiku]);

        // A check recorded under the default chain, resumed after the config became
        // Claude-only, starts nothing and fails.
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let before = context(&db, Some(ENABLED), Arc::default())?;
        let Ok(stale) = prepare(&before, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        assert!(stale.chain.iter().all(|model| model.provider != "claude"));
        let run = Arc::new(FakeRun::default());
        run_logged(
            &context(&db, Some(CLAUDE_ONLY), Arc::clone(&run))?,
            stale.id,
        );
        assert!(specs(&run)?.is_empty(), "no other provider was started");
        let data = check_method(&db, &DuplicateCheckArgs::default(), None, "ws")?
            .data
            .context("data")?;
        assert_eq!(data["check"]["status"], "failed");
        assert!(
            data["check"]["refusals"]
                .as_array()
                .is_some_and(|refusals| refusals.len() == stale.chain.len()),
            "{data}"
        );
        // Likewise when the job was disabled meanwhile.
        let Ok(again) = prepare(&before, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        run_logged(&context(&db, None, Arc::clone(&run))?, again.id);
        assert!(specs(&run)?.is_empty());
        assert_eq!(Store::open(&db)?.check(again.id)?.status, Status::Failed);
        Ok(())
    }

    /// Labels are read from fenced or surrounded JSON; unknown labels and pairs are dropped.
    #[test]
    fn answers_parse_leniently() -> Result<()> {
        let labels = parse_labels(
            "Here you go:\n```json\n{\"labels\":[{\"pair\":2,\"label\":\"near_copy\",\"confidence\":9,\"reason\":\"same\"},\
             {\"pair\":1,\"label\":\"bogus\",\"confidence\":1,\"reason\":\"x\"},\
             {\"pair\":7,\"label\":\"near_copy\",\"confidence\":1,\"reason\":\"x\"}]}\n```",
            3,
        )?;
        assert_eq!(
            labels,
            [(
                1,
                Label {
                    label: "near_copy".into(),
                    confidence: 3,
                    reason: "same".into()
                }
            )]
        );
        assert!(parse_labels("no json here {", 3).is_err());
        assert!(parse_labels("{\"labels\":[]}", 3).is_err());
        Ok(())
    }

    /// The CLI client speaks `start-batch --spec -` and `answer` to the configured binary.
    #[test]
    fn cli_client_reads_receipts_and_answers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let binary = temp.path().join("agent-run");
        fs::write(
            &binary,
            "#!/bin/sh\ncase \"$1\" in\n\
             start-batch) cat > \"$(dirname \"$0\")/spec.json\"; echo '{\"receipt\":{\"jobs\":[{\"agent_id\":\"ag-1\"},{\"agent_id\":\"ag-2\"}]}}';;\n\
             answer) if [ \"$4\" = ag-1 ]; then echo '{\"status\":\"succeeded\",\"available\":true,\"inline_complete\":true,\"content\":\"{}\"}'; \
             else echo '{\"status\":\"running\",\"available\":false}'; fi;;\n\
             *) echo refused >&2; exit 3;;\nesac\n",
        )?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        let client = RunCli {
            binary: binary.clone(),
            home: temp.path().to_owned(),
            broker_socket: None,
        };
        let ids = client
            .start_batch(&json!({"request_id": "r", "jobs": []}))
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(ids, ["ag-1", "ag-2"]);
        let spec: Value =
            serde_json::from_str(&fs::read_to_string(temp.path().join("spec.json"))?)?;
        assert_eq!(spec["request_id"], "r");
        assert_eq!(client.poll("ag-1")?, Poll::Answer("{}".into()));
        assert_eq!(client.poll("ag-2")?, Poll::Pending);
        let refusing = RunCli {
            binary: temp.path().join("missing"),
            home: temp.path().to_owned(),
            broker_socket: None,
        };
        assert!(matches!(
            refusing.start_batch(&json!({})),
            Err(StartError::Refused(_))
        ));
        Ok(())
    }

    /// A typed Run refusal lets the next model try; an uncertain or unreadable failure
    /// stops the chain, because the batch may have been admitted.
    #[test]
    fn start_failures_split_refusals_from_unknown_outcomes() {
        use std::os::unix::process::ExitStatusExt as _;
        let failed = |stderr: &str| agents::Output {
            status: std::process::ExitStatus::from_raw(2 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        for kind in [
            "quota_exhausted",
            "binding_cooldown",
            "ValidationError",
            "Unsupported",
        ] {
            let stderr = format!("{{\"error\":{{\"type\":\"{kind}\",\"message\":\"no\"}}}}\n");
            assert!(
                matches!(start_failure(&failed(&stderr)), StartError::Refused(ref text) if text.starts_with(kind)),
                "{kind}"
            );
        }
        for stderr in [
            "{\"error\":{\"type\":\"BatchOutcomeUnknown\",\"message\":\"reconcile\"}}",
            "{\"error\":{\"type\":\"StorageError\"}}",
            "thread main panicked",
        ] {
            assert!(
                matches!(start_failure(&failed(stderr)), StartError::Unknown(_)),
                "{stderr}"
            );
        }
    }

    /// Older persisted checks without `idle_recover` deserialize with it off and replay exact
    /// legacy `start-batch` job bytes (no `idle_ping`, unprefixed `display_name`, frozen task)
    /// under the same `request_id`.
    #[test]
    fn legacy_persisted_check_replays_original_admission_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let before = context(&db, Some(ENABLED), Arc::default())?;
        let Ok(prepared) = prepare(&before, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        assert!(prepared.idle_recover);
        let store = Store::open(&db)?;
        let scope = key(&[&store_scope(&store)?, &prepared.workspace]);
        let expected_request_id =
            format!("memdup-{scope}-{}-{}-0-0", prepared.started_at, prepared.id);

        let mut legacy = serde_json::to_value(&prepared)?;
        legacy
            .as_object_mut()
            .context("check object")?
            .remove("idle_recover");
        legacy["batches"][0]["task"] = json!("legacy frozen task\n## Pair 1 (similarity 0.990)\n");
        legacy["admissions"][0]["request_id"] = json!(expected_request_id);
        store.0.execute(
            "UPDATE checks SET body=?2 WHERE id=?1",
            params![prepared.id, serde_json::to_string(&legacy)?],
        )?;

        let loaded = store.check(prepared.id)?;
        assert!(!loaded.idle_recover);
        assert!(serde_json::to_value(&loaded)?.get("idle_recover").is_none());

        let run = Arc::new(FakeRun::default());
        run_logged(&context(&db, Some(ENABLED), Arc::clone(&run))?, prepared.id);
        let replayed = specs(&run)?;
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["request_id"], expected_request_id);
        let replayed_job = &replayed[0]["jobs"][0];
        assert!(replayed_job.get("idle_ping").is_none());
        assert!(replayed_job.get("explicit_finish").is_none());
        assert_eq!(replayed_job["display_name"], "memory duplicates code 1/1");
        assert_eq!(
            replayed_job["task"],
            "legacy frozen task\n## Pair 1 (similarity 0.990)\n"
        );
        assert_eq!(store.check(prepared.id)?.status, Status::Done);
        Ok(())
    }

    /// New checks prefix `display_name` with the workspace and truncate long valid workspace
    /// names to stay within Agent Run's 64-character limit while retaining the suffix.
    #[test]
    fn display_name_prefixes_and_bounds_long_workspace() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = index(temp.path(), 6)?;
        let mut ctx = context(&db, Some(ENABLED), Arc::default())?;
        ctx.workspace = "sampledb".into();
        let Ok(mut check) = prepare(&ctx, &DuplicateCheckStartArgs::default())? else {
            bail!("refused");
        };
        check.batches = (0..3)
            .map(|i| Batch {
                first: i,
                end: i + 1,
                task: String::new(),
            })
            .collect();
        assert_eq!(
            display_name(&check, 1),
            "(sampledb) memory duplicates code 2/3"
        );
        check.workspace = "sampledb-prod-workspace-0123456789_abcdefghijklmnop".into();
        let bounded = display_name(&check, 1);
        assert_eq!(bounded.chars().count(), MAX_DISPLAY_NAME_CHARS);
        assert!(
            bounded.starts_with("(sampledb-prod-workspace-"),
            "{bounded}"
        );
        assert!(
            bounded.ends_with(") memory duplicates code 2/3"),
            "{bounded}"
        );
        check.idle_recover = false;
        assert_eq!(display_name(&check, 1), "memory duplicates code 2/3");
        Ok(())
    }

    /// Cost of the refresh-time summary on a real index; run with
    /// `AGENT_MEMORY_DUPLICATES_INDEX=/copy/index.sqlite cargo test --release -p agent-memory
    /// live_summary -- --ignored --nocapture`. Writes `duplicates.sqlite` next to the index.
    #[test]
    #[ignore = "reads a real index named by AGENT_MEMORY_DUPLICATES_INDEX"]
    fn live_summary() -> Result<()> {
        use std::io::Write as _;
        let Some(path) = std::env::var_os("AGENT_MEMORY_DUPLICATES_INDEX") else {
            return Ok(());
        };
        let db = PathBuf::from(path);
        let mut out = std::io::stderr().lock();
        let started = Instant::now();
        let digest = code_digest(&store::readable(&db)?)?;
        writeln!(
            out,
            "code digest {:.2} s ({})",
            started.elapsed().as_secs_f64(),
            &digest[..12]
        )?;
        for _ in 0..2 {
            let started = Instant::now();
            let computed = refresh_summary(&db)?;
            writeln!(
                out,
                "refresh_summary computed={computed} {:.2} s",
                started.elapsed().as_secs_f64()
            )?;
        }
        Ok(())
    }
}
