//! Durable Run admissions and validated classification metadata for an explicit scan.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use agent_memory_core::archive::valid_id;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    agents,
    dupes::{CheckContext, Pace, Poll, RunClient, StartError},
};

use super::{
    Proposal,
    classify::{ADMISSION_JOBS, Batch, apply_answer, job, mark_review},
    digest,
};

const RESULT_VERSION: u32 = 2;

/// The current scan's compact pointer and progress. Older residents wrote all
/// waves into the plan. Those fields are imported before the pointer is saved.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    pub(super) snapshot: String,
    layout: Option<String>,
    store: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    waves: Vec<Wave>,
    #[serde(default)]
    queue: Option<String>,
    #[serde(default)]
    wave_count: usize,
    #[serde(default)]
    progress: Progress,
    #[serde(default)]
    sampled_jobs: usize,
    #[serde(default)]
    observed_ms: u64,
    #[serde(default)]
    result_version: u32,
    pub(super) complete: bool,
}

/// Terminal classifier outcomes include labels that still need manual review.
/// Timing uses only observed polling time, excluding intervals between invocations.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct Progress {
    pub(super) total: usize,
    pub(super) admitted: usize,
    pub(super) finished: usize,
    pub(super) classified_sections: usize,
    pub(super) remaining_seconds: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Wave {
    attempt: usize,
    request: Option<String>,
    jobs: Vec<ObservedJob>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ObservedJob {
    id: String,
    result: Option<Vec<Proposal>>,
}

/// A stopped or interrupted scan keeps its complete admission state for explicit resumption.
#[derive(Debug)]
pub(super) struct Paused;

impl std::fmt::Display for Paused {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Markdown classification paused with a saved checkpoint")
    }
}

impl std::error::Error for Paused {}

impl Checkpoint {
    pub(super) fn new(snapshot: String) -> Self {
        Self {
            snapshot,
            layout: None,
            store: None,
            waves: Vec::new(),
            queue: None,
            wave_count: 0,
            progress: Progress::default(),
            sampled_jobs: 0,
            observed_ms: 0,
            result_version: RESULT_VERSION,
            complete: false,
        }
    }

    /// Old metadata may predate exact-execution proof or label validation.
    pub(super) fn needs_reparse(&self) -> bool {
        self.result_version != RESULT_VERSION && self.totals().finished > 0
    }

    /// Legacy status remains readable before the scan is resumed and converted.
    pub(super) fn totals(&self) -> Progress {
        if self.waves.is_empty() {
            return self.progress;
        }
        let mut progress = self.progress;
        for wave in &self.waves {
            progress.admitted += wave.jobs.len();
            for job in &wave.jobs {
                if let Some(result) = &job.result {
                    progress.finished += 1;
                    progress.classified_sections += result.len();
                }
            }
        }
        progress.total = progress.total.max(progress.admitted);
        progress
    }

    /// Read live counters for the exact published queue. Status can still
    /// display its last saved counters if the queue cannot be opened.
    pub(super) fn status_totals(&self, index: &Path) -> Progress {
        let saved = self.queue.as_deref().and_then(|id| {
            Queue::open(&queue_path(index), false)
                .ok()
                .flatten()?
                .checkpoint(id)
                .ok()
                .flatten()
        });
        saved
            .filter(|saved| {
                saved.snapshot == self.snapshot
                    && saved.layout == self.layout
                    && saved.store == self.store
                    && saved.result_version == self.result_version
                    && saved.progress.finished <= saved.progress.admitted
                    && saved.progress.admitted <= saved.progress.total
            })
            .map_or_else(|| self.totals(), |saved| saved.progress)
    }

    /// Permit replacement only after every known admission has settled.
    pub(super) fn can_replace(&self, ctx: &CheckContext, stop: &AtomicBool) -> bool {
        self.can_replace_checked(ctx, stop).unwrap_or(false)
    }

    fn can_replace_checked(&self, ctx: &CheckContext, stop: &AtomicBool) -> Result<bool> {
        let path = queue_path(&ctx.db);
        if let Some(id) = &self.queue {
            let Some(queue) = Queue::open(&path, false)? else {
                return Ok(false);
            };
            let saved = queue.checkpoint(id)?.context("missing classifier queue")?;
            if !saved.needs_reparse() && saved.complete {
                return Ok(true);
            }
            for index in 0..saved.wave_count {
                let wave = queue.wave(id, index)?.context("missing classifier wave")?;
                if !replaceable_wave(&saved, &wave, ctx, stop) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        Ok(self
            .waves
            .iter()
            .all(|wave| replaceable_wave(self, wave, ctx, stop)))
    }

    fn observe(&mut self, sections: usize, elapsed: Duration) {
        self.progress.finished += 1;
        self.progress.classified_sections += sections;
        self.sampled_jobs += 1;
        self.observed_ms = self
            .observed_ms
            .saturating_add(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        let remaining = self.progress.total.saturating_sub(self.progress.finished);
        self.progress.remaining_seconds = if remaining == 0 {
            Some(0)
        } else if self.observed_ms == 0 {
            None
        } else {
            let millis = u128::from(self.observed_ms) * remaining as u128;
            let seconds = millis.div_ceil(self.sampled_jobs as u128 * 1_000);
            Some(u64::try_from(seconds).unwrap_or(u64::MAX))
        };
    }
}

/// A pending request with no receipt can only be replayed against its original
/// store. A known receipt can be discarded only when all its jobs are terminal.
fn replaceable_wave(
    checkpoint: &Checkpoint,
    wave: &Wave,
    ctx: &CheckContext,
    stop: &AtomicBool,
) -> bool {
    if wave.jobs.is_empty() {
        return wave.request.is_none();
    }
    let mut unfinished = wave
        .jobs
        .iter()
        .filter(|job| checkpoint.result_version != RESULT_VERSION || job.result.is_none());
    let Some(first) = unfinished.next() else {
        return true;
    };
    let Some(run) = ctx.run.as_deref() else {
        return false;
    };
    !stop.load(Ordering::Acquire)
        && run
            .store_id()
            .is_ok_and(|store| checkpoint.store.as_ref() == Some(&store))
        && std::iter::once(first).chain(unfinished).all(|job| {
            !stop.load(Ordering::Acquire)
                && matches!(
                    run.poll_classification(&job.id),
                    Ok(Poll::Answer(_) | Poll::Failed(_))
                )
        })
}

fn queue_path(index: &Path) -> PathBuf {
    index.with_file_name("markdown-migration-classification.sqlite3")
}

/// Workspace-private SQLite queue. A transaction writes one bounded wave and
/// its progress. The workspace's existing migration lock serializes writers.
struct Queue(Connection);

impl Queue {
    fn open(path: &Path, write: bool) -> Result<Option<Self>> {
        let created = if write {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error.into()),
            }
        } else {
            false
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !write => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            metadata.is_file()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.nlink() == 1
                && metadata.mode() & 0o077 == 0,
            "unsafe classifier queue"
        );
        let access = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        if write {
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 PRAGMA synchronous=FULL;
                 CREATE TABLE IF NOT EXISTS scans (
                     id TEXT PRIMARY KEY NOT NULL,
                     state TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS waves (
                     scan TEXT NOT NULL REFERENCES scans(id) ON DELETE CASCADE,
                     wave INTEGER NOT NULL,
                     state TEXT NOT NULL,
                     PRIMARY KEY(scan, wave)
                 );",
            )?;
        }
        if created {
            let parent = path
                .parent()
                .context("missing classifier queue directory")?;
            File::open(parent)?.sync_all()?;
        }
        Ok(Some(Self(conn)))
    }

    /// Read the authoritative state, including progress newer than the plan pointer.
    fn checkpoint(&self, id: &str) -> Result<Option<Checkpoint>> {
        let row: Option<String> = self
            .0
            .query_row("SELECT state FROM scans WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        row.map(|text| -> Result<_> {
            let state: Checkpoint = serde_json::from_str(&text)?;
            ensure!(
                state.queue.as_deref() == Some(id) && state.waves.is_empty(),
                "damaged classifier queue"
            );
            Ok(state)
        })
        .transpose()
    }

    /// Read one wave. Older completed waves need no broker calls on restart.
    fn wave(&self, id: &str, index: usize) -> Result<Option<Wave>> {
        let row: Option<String> = self
            .0
            .query_row(
                "SELECT state FROM waves WHERE scan = ?1 AND wave = ?2",
                params![id, i64::try_from(index)?],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(Into::into)
    }

    /// Import the whole legacy inline queue atomically before changing the plan.
    /// Normally there are no inline waves and this creates only the scan row.
    fn initialize(&mut self, id: &str, state: &Checkpoint, legacy: &[Wave]) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO scans(id, state) VALUES (?1, ?2)",
            params![id, serde_json::to_string(state)?],
        )?;
        for (index, wave) in legacy.iter().enumerate() {
            write_wave(&tx, id, index, wave)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// A wave and its counters become durable together, before the plan snapshot.
    fn persist(
        &mut self,
        id: &str,
        state: &Checkpoint,
        wave: Option<(usize, &Wave)>,
    ) -> Result<()> {
        let tx = self.0.transaction()?;
        ensure!(
            tx.execute(
                "UPDATE scans SET state = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(state)?],
            )? == 1,
            "missing classifier queue"
        );
        if let Some((index, wave)) = wave {
            write_wave(&tx, id, index, wave)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Retire superseded and abandoned queue generations after the plan pointer
    /// is durable. The owning workspace lock prevents a concurrent replacement.
    fn retain(&self, id: &str) -> Result<()> {
        self.0.execute("DELETE FROM scans WHERE id <> ?1", [id])?;
        Ok(())
    }
}

fn write_wave(tx: &Transaction<'_>, id: &str, index: usize, wave: &Wave) -> Result<()> {
    tx.execute(
        "INSERT INTO waves(scan, wave, state) VALUES (?1, ?2, ?3)
         ON CONFLICT(scan, wave) DO UPDATE SET state = excluded.state",
        params![id, i64::try_from(index)?, serde_json::to_string(wave)?],
    )?;
    Ok(())
}

/// Continue from the durable queue for this exact input, retaining the existing
/// per-wave admission algorithm and the original broker request identities.
pub(super) fn run(
    ctx: &CheckContext,
    mut proposals: Vec<Proposal>,
    batches: Vec<Batch<'_>>,
    checkpoint: &mut Checkpoint,
    mut save: impl FnMut(&Checkpoint) -> Result<()>,
    stop: &AtomicBool,
) -> Result<Vec<Proposal>> {
    let skipped = proposals.len() - batches.iter().map(|batch| batch.slots.len()).sum::<usize>();
    if batches.is_empty() {
        ensure!(
            checkpoint.can_replace(ctx, stop),
            "classifier batch layout changed"
        );
        *checkpoint = Checkpoint::new(checkpoint.snapshot.clone());
        checkpoint.complete = true;
        checkpoint.progress.classified_sections = skipped;
        save(checkpoint)?;
        return Ok(proposals);
    }
    let chain = agents::migration_chain(ctx.agents.as_ref())?;
    let primary = chain.first().context("missing classifier model")?;
    let workdir = ctx
        .root
        .to_str()
        .context("Agent Run workdir is not UTF-8")?;
    let run = ctx
        .run
        .as_deref()
        .context("this build has no Agent Run support")?;
    let mut layout = Sha256::new();
    layout.update(serde_json::to_vec(&(&chain, ADMISSION_JOBS))?);
    for (number, batch) in batches.iter().enumerate() {
        ensure!(!stop.load(Ordering::Acquire), Paused);
        layout.update(serde_json::to_vec(&(
            &batch.slots,
            job(batch, workdir, number + 1, primary)?,
        ))?);
    }
    let layout = format!("{:x}", layout.finalize());
    if checkpoint
        .layout
        .as_ref()
        .is_some_and(|previous| previous != &layout)
        || (checkpoint.layout.is_none() && checkpoint.complete)
    {
        ensure!(
            checkpoint.can_replace(ctx, stop),
            "classifier batch layout or policy changed"
        );
        *checkpoint = Checkpoint::new(checkpoint.snapshot.clone());
    }
    let id = digest(&(&checkpoint.snapshot, &layout))?;
    ensure!(
        checkpoint
            .queue
            .as_ref()
            .is_none_or(|previous| previous == &id),
        "classifier queue identity changed"
    );
    let mut queue = Queue::open(&queue_path(&ctx.db), true)?.context("missing classifier queue")?;
    let saved = queue.checkpoint(&id)?;
    if checkpoint.queue.is_some() {
        ensure!(saved.is_some(), "missing durable classifier queue");
    }
    let existing = saved.is_some();
    let mut next = if let Some(saved) = saved {
        ensure!(
            saved.snapshot == checkpoint.snapshot && saved.layout.as_ref() == Some(&layout),
            "classifier queue identity changed"
        );
        saved
    } else {
        checkpoint.clone()
    };
    next.progress = next.totals();
    let legacy = std::mem::take(&mut next.waves);
    if !existing {
        next.wave_count = legacy.len();
        next.progress.classified_sections += skipped;
        next.progress.total = batches.len();
    }
    ensure!(
        next.progress.total == batches.len()
            && next.wave_count <= batches.len().div_ceil(ADMISSION_JOBS)
            && next.progress.finished <= next.progress.admitted
            && next.progress.admitted <= next.progress.total,
        "damaged classifier queue progress"
    );
    let reparse = next.result_version != RESULT_VERSION;
    if !next.complete || reparse {
        ensure!(!stop.load(Ordering::Acquire), Paused);
        let store = run.store_id()?;
        ensure!(
            next.store
                .as_ref()
                .is_none_or(|previous| previous == &store),
            "Agent Run store changed during Markdown classification"
        );
        next.store = Some(store);
    }
    if !existing {
        next.queue = Some(id.clone());
        next.layout = Some(layout);
        queue.initialize(&id, &next, &legacy)?;
    }
    *checkpoint = next;
    if reparse {
        ensure!(!stop.load(Ordering::Acquire), Paused);
        reset_results(&mut queue, &id, checkpoint, skipped, stop)?;
    }
    save(checkpoint)?;
    queue.retain(&id)?;

    let mut session = Session {
        queue: &mut queue,
        id: &id,
        checkpoint,
        stop,
    };
    for (index, wave_batches) in batches.chunks(ADMISSION_JOBS).enumerate() {
        ensure!(!stop.load(Ordering::Acquire), Paused);
        let state = session.queue.wave(&id, index)?;
        ensure!(
            state.is_some() == (index < session.checkpoint.wave_count),
            "missing or unexpected classifier wave"
        );
        let mut wave = state.unwrap_or_default();
        if wave.jobs.is_empty() {
            ensure!(!session.checkpoint.complete, "missing classifier receipt");
            session.admit(ctx, run, &chain, workdir, index, wave_batches, &mut wave)?;
        }
        session.observe(
            run,
            wave_batches,
            index,
            &mut wave,
            &mut proposals,
            ctx.pace,
        )?;
    }
    if !session.checkpoint.complete {
        session.checkpoint.complete = true;
        session.checkpoint.progress.remaining_seconds = Some(0);
        session.persist(None)?;
    }
    Ok(proposals)
}

/// Invalidate earlier parser metadata in one transaction without changing
/// receipts. Existing executions are verified again rather than relaunched.
fn reset_results(
    queue: &mut Queue,
    id: &str,
    checkpoint: &mut Checkpoint,
    skipped: usize,
    stop: &AtomicBool,
) -> Result<()> {
    let tx = queue.0.transaction()?;
    for index in 0..checkpoint.wave_count {
        ensure!(!stop.load(Ordering::Acquire), Paused);
        let text: String = tx.query_row(
            "SELECT state FROM waves WHERE scan = ?1 AND wave = ?2",
            params![id, i64::try_from(index)?],
            |row| row.get(0),
        )?;
        let mut wave: Wave = serde_json::from_str(&text)?;
        for job in &mut wave.jobs {
            job.result = None;
        }
        write_wave(&tx, id, index, &wave)?;
    }
    checkpoint.complete = false;
    checkpoint.progress.finished = 0;
    checkpoint.progress.classified_sections = skipped;
    checkpoint.progress.remaining_seconds = None;
    checkpoint.sampled_jobs = 0;
    checkpoint.observed_ms = 0;
    checkpoint.result_version = RESULT_VERSION;
    tx.execute(
        "UPDATE scans SET state = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(checkpoint)?],
    )?;
    tx.commit()?;
    Ok(())
}

/// The plan identifies this queue. Subsequent admissions and results update
/// only the queue and its current progress.
struct Session<'a> {
    queue: &'a mut Queue,
    id: &'a str,
    checkpoint: &'a mut Checkpoint,
    stop: &'a AtomicBool,
}

impl Session<'_> {
    fn persist(&mut self, wave: Option<(usize, &Wave)>) -> Result<()> {
        self.queue.persist(self.id, self.checkpoint, wave)
    }

    /// Persist the exact request before dispatch. Once admission is uncertain,
    /// replay uses the same Run store and request ID and never falls back.
    #[expect(clippy::too_many_arguments)]
    fn admit(
        &mut self,
        ctx: &CheckContext,
        run: &dyn RunClient,
        chain: &[agents::ModelChoice],
        workdir: &str,
        index: usize,
        batches: &[Batch<'_>],
        wave: &mut Wave,
    ) -> Result<()> {
        if wave.request.is_none() && wave.attempt == chain.len() {
            wave.attempt = 0;
        }
        loop {
            ensure!(!self.stop.load(Ordering::Acquire), Paused);
            let attempt = wave.attempt;
            let model = chain
                .get(attempt)
                .context("Agent Run refused Markdown classification on every allowed model")?;
            let store = self
                .checkpoint
                .store
                .as_ref()
                .context("missing classifier store")?;
            let jobs: Vec<_> = batches
                .iter()
                .enumerate()
                .map(|(offset, batch)| {
                    job(batch, workdir, index * ADMISSION_JOBS + offset + 1, model)
                })
                .collect::<Result<_>>()?;
            let hash = digest(&(
                &ctx.workspace,
                &self.checkpoint.snapshot,
                store,
                index,
                attempt,
                &jobs,
            ))?;
            let request = format!("memmd-{}", &hash[..40]);
            let replay = wave.request.is_some();
            ensure!(
                wave.request.as_ref().is_none_or(|saved| saved == &request),
                "classifier admission changed"
            );
            if !replay {
                wave.request = Some(request.clone());
                self.checkpoint.wave_count = self.checkpoint.wave_count.max(index + 1);
                self.persist(Some((index, wave)))?;
            }
            let spec =
                json!({"request_id":request,"expected_store_id":self.checkpoint.store,"jobs":jobs});
            if self.stop.load(Ordering::Acquire) {
                if !replay {
                    wave.request = None;
                    self.persist(Some((index, wave)))?;
                }
                return Err(Paused.into());
            }
            match run.start_batch(&spec) {
                Ok(ids) => {
                    wave.jobs = receipt(ids, batches.len(), &request)?;
                    self.checkpoint.progress.admitted += wave.jobs.len();
                    return self.persist(Some((index, wave)));
                }
                Err(StartError::Refused(_)) if !replay => {
                    wave.attempt += 1;
                    wave.request = None;
                    self.persist(Some((index, wave)))?;
                }
                Err(StartError::Refused(_) | StartError::Unknown(_)) => {
                    bail!("Agent Run admission {request} has an unknown outcome");
                }
            }
        }
    }

    /// Save terminal outcomes as they arrive. Polling errors and timeouts hold
    /// the receipts open so the next invocation can observe the same executions.
    fn observe(
        &mut self,
        run: &dyn RunClient,
        batches: &[Batch<'_>],
        index: usize,
        wave: &mut Wave,
        proposals: &mut [Proposal],
        pace: Pace,
    ) -> Result<()> {
        ensure!(
            wave.jobs.len() == batches.len(),
            "damaged classifier receipt"
        );
        for (observed, batch) in wave.jobs.iter().zip(batches) {
            if let Some(result) = &observed.result {
                ensure!(
                    result.len() == batch.slots.len(),
                    "damaged classifier checkpoint"
                );
                for (&slot, saved) in batch.slots.iter().zip(result) {
                    let proposal = &mut proposals[slot];
                    ensure!(
                        saved.key == proposal.key && saved.body.is_empty(),
                        "damaged classifier result"
                    );
                    let body = std::mem::take(&mut proposal.body);
                    *proposal = saved.clone();
                    proposal.body = body;
                }
            }
        }
        let started = Instant::now();
        let mut sampled = started;
        let mut failures = vec![0_u32; batches.len()];
        while wave.jobs.iter().any(|job| job.result.is_none()) {
            ensure!(
                !self.checkpoint.complete,
                "incomplete classifier checkpoint"
            );
            for (offset, batch) in batches.iter().enumerate() {
                ensure!(
                    !self.stop.load(Ordering::Acquire) && started.elapsed() < pace.deadline,
                    Paused
                );
                let observed = &mut wave.jobs[offset];
                if observed.result.is_some() {
                    continue;
                }
                match run.poll_classification(&observed.id) {
                    Ok(Poll::Pending) => {
                        failures[offset] = 0;
                        continue;
                    }
                    Ok(Poll::Answer(text)) => apply_answer(batch, &text, proposals),
                    Ok(Poll::Failed(_)) => mark_review(
                        batch,
                        proposals,
                        "The classifier finished without an answer.",
                    ),
                    Err(_) => {
                        failures[offset] += 1;
                        ensure!(failures[offset] < pace.poll_errors, Paused);
                        continue;
                    }
                }
                observed.result = Some(
                    batch
                        .slots
                        .iter()
                        .map(|&slot| {
                            let proposal = &proposals[slot];
                            Proposal {
                                key: proposal.key.clone(),
                                category: proposal.category.clone(),
                                title: proposal.title.clone(),
                                body: String::new(),
                                status: proposal.status.clone(),
                                reason: proposal.reason.clone(),
                                review: proposal.review,
                            }
                        })
                        .collect(),
                );
                let now = Instant::now();
                self.checkpoint.observe(batch.slots.len(), now - sampled);
                sampled = now;
                self.persist(Some((index, wave)))?;
            }
            if wave.jobs.iter().any(|job| job.result.is_none()) {
                thread::sleep(
                    pace.poll
                        .min(pace.deadline.saturating_sub(started.elapsed())),
                );
            }
        }
        Ok(())
    }
}

fn receipt(ids: Vec<String>, expected: usize, request: &str) -> Result<Vec<ObservedJob>> {
    let unique: BTreeSet<_> = ids.iter().collect();
    ensure!(
        ids.len() == expected && ids.len() == unique.len() && ids.iter().all(|id| valid_id(id)),
        "Agent Run returned an invalid admission receipt for {request}"
    );
    Ok(ids
        .into_iter()
        .map(|id| ObservedJob { id, result: None })
        .collect())
}
