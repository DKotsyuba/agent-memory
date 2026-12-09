//! Rebuild a workspace snapshot in a single transaction with optional model vectors.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File},
    io::{BufReader, BufWriter, Seek, Write},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::Workspace,
    progress::{self, Phase},
};
use agent_memory_core::{
    archive::{self, RecordSource, RecordState},
    embedding::{Embedder, Fingerprint, Provider},
    graph,
    redact::Redactor,
    refresh,
    source::{SourceBatch, SourcePlugin},
    store, work,
};

const CONCURRENCY: usize = 12;

/// Measurements recorded with the snapshot and reported by build/status.
#[derive(Serialize, Deserialize)]
pub(crate) struct BuildReport {
    pub workspace: String,
    pub mode: String,
    pub reused_vectors: usize,
    pub timings: BTreeMap<String, f64>,
    pub built_at_unix: u64,
    pub seconds: f64,
    pub chunks: usize,
    /// Source files in the snapshot; 0 in reports written before 0.7.1.
    #[serde(default)]
    pub files: usize,
    pub sources: BTreeMap<String, usize>,
    pub revisions: BTreeMap<String, Vec<String>>,
    /// Base aliases of members whose base is not `origin/main`, displayed in their refs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bases: BTreeMap<String, String>,
    #[serde(default)]
    pub worktrees: BTreeMap<String, BTreeMap<String, String>>,
    pub reports: usize,
    pub unavailable_reports: usize,
    pub archived_reports: usize,
    pub retired_reports: usize,
    pub imported_reports: usize,
    #[serde(default)]
    pub history_commits_read: usize,
    #[serde(default)]
    pub graph_delta: graph::GraphDelta,
    #[serde(default)]
    pub pool_records: usize,
    #[serde(default)]
    pub retired_pool_records: usize,
    #[serde(default)]
    pub work_history: work::Coverage,
    /// Inputs this build skipped, such as a vanished worktree, each naming the path, revision
    /// and cause. Absent in reports written before 0.7.4.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// What the Pool observer showed during this build; absent when the Pool source is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_health: Option<work::PoolHealth>,
    pub embedding_provider: Provider,
    pub embedded_chunks: usize,
    pub embedding_tokens: u64,
    pub estimated_embedding_usd: Option<f64>,
}

/// The running build's current phase and clocks.
struct Live {
    started: Instant,
    phase: Phase,
    phase_started: Instant,
    /// Whether the build plans to embed; selects the percent bands.
    embedding: bool,
}

/// Live state of a running build, shared with the resident's status page.
#[derive(Default)]
pub(crate) struct Progress {
    live: Mutex<Option<Live>>,
    files_total: AtomicUsize,
    files_done: AtomicUsize,
    chunks: AtomicUsize,
    to_embed: AtomicUsize,
    embedded: AtomicUsize,
    /// Highest percent shown for the current build, so the bar never moves back.
    high: AtomicU8,
}

impl Progress {
    /// Begin a build: reset counters and record the start time. `embedding` selects the
    /// percent bands for a build that expects to embed chunks.
    pub(crate) fn start(&self, embedding: bool) {
        for counter in [
            &self.files_total,
            &self.files_done,
            &self.chunks,
            &self.to_embed,
            &self.embedded,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
        self.high.store(0, Ordering::Relaxed);
        if let Ok(mut live) = self.live.lock() {
            let now = Instant::now();
            *live = Some(Live {
                started: now,
                phase: Phase::Check,
                phase_started: now,
                embedding,
            });
        }
    }

    /// Enter `next` unless the build is already at or past it.
    fn phase(&self, next: Phase) {
        if let Ok(mut live) = self.live.lock()
            && let Some(live) = live.as_mut()
            && next > live.phase
        {
            live.phase = next;
            live.phase_started = Instant::now();
        }
    }

    /// Record the number of source files this build will process.
    fn files(&self, total: usize) {
        self.files_total.store(total, Ordering::Relaxed);
        self.files_done.store(0, Ordering::Relaxed);
    }

    /// Record a per-file stage's finished count, entering that stage's phase.
    fn files_finished(&self, stage: graph::IndexStage, done: usize) {
        self.phase(match stage {
            graph::IndexStage::Parse => Phase::Parse,
            graph::IndexStage::Declare => Phase::Graph,
        });
        // Parse completions race across threads: keep the largest count.
        if stage == graph::IndexStage::Declare {
            self.files_done.store(done, Ordering::Relaxed);
        } else {
            self.files_done.fetch_max(done, Ordering::Relaxed);
        }
    }

    /// Mark the build as no longer running.
    pub(crate) fn finish(&self) {
        if let Ok(mut live) = self.live.lock() {
            *live = None;
        }
    }

    /// One line describing a running build, or `None` when idle.
    pub(crate) fn describe(&self) -> Option<String> {
        let (started, phase) = {
            let live = self.live.lock().ok()?;
            let live = live.as_ref()?;
            (live.started, live.phase.legacy())
        };
        let mut text = format!("{phase}, {:.0} s elapsed", started.elapsed().as_secs_f64());
        let chunks = self.chunks.load(Ordering::Relaxed);
        if chunks > 0 {
            text.push_str(&format!(", {chunks} chunks"));
        }
        let to_embed = self.to_embed.load(Ordering::Relaxed);
        if to_embed > 0 {
            text.push_str(&format!(
                ", {} of {to_embed} embedding inputs done",
                self.embedded.load(Ordering::Relaxed)
            ));
        }
        Some(text)
    }

    /// The structured reading for the status page. Idle builds report `running: false`.
    /// The percent is the weighted overall percent, held monotonic for the build.
    pub(crate) fn snapshot(&self) -> progress::Snapshot {
        let live = self.live.lock().ok().and_then(|live| {
            live.as_ref()
                .map(|live| (live.started, live.phase, live.phase_started, live.embedding))
        });
        let Some((started, phase, phase_started, embedding)) = live else {
            return progress::Snapshot {
                v: 1,
                phase: "idle".into(),
                ..progress::Snapshot::default()
            };
        };
        let files_total = self.files_total.load(Ordering::Relaxed) as u64;
        let files_done = self.files_done.load(Ordering::Relaxed) as u64;
        let inputs_total = self.to_embed.load(Ordering::Relaxed) as u64;
        let inputs_done = self.embedded.load(Ordering::Relaxed) as u64;
        let (done, total) = match phase {
            Phase::Parse | Phase::Graph => (files_done, files_total),
            Phase::Embed => (inputs_done, inputs_total),
            _ => (0, 0),
        };
        let now = progress::percent(embedding, phase, done, total);
        let percent = self.high.fetch_max(now, Ordering::Relaxed).max(now);
        progress::Snapshot {
            v: 1,
            running: true,
            phase: phase.name().into(),
            percent,
            elapsed_ms: started.elapsed().as_millis() as u64,
            // Per-file work is over once embedding starts.
            files_done: if phase >= Phase::Embed {
                files_total
            } else {
                files_done
            },
            files_total,
            chunks: self.chunks.load(Ordering::Relaxed) as u64,
            inputs_done,
            inputs_total,
            eta_ms: (phase == Phase::Embed)
                .then(|| progress::eta(inputs_done, inputs_total, phase_started.elapsed()))
                .flatten()
                .map(|eta| eta.as_millis() as u64),
            ..progress::Snapshot::default()
        }
    }
}

/// Publish a coherent replacement snapshot. Source failures roll back the index update.
/// `progress` receives phase and chunk counts while the build runs.
pub(crate) fn build(
    workspace: &Workspace,
    redactor: &Redactor,
    provider: &Provider,
    client: Option<&dyn Embedder>,
    plugins: &[Box<dyn SourcePlugin + '_>],
    preserve_vectors: bool,
    progress: Option<&Progress>,
) -> Result<BuildReport> {
    let start = Instant::now();
    let phase_name = |phase| {
        if let Some(progress) = progress {
            progress.phase(phase);
        }
    };
    let mut store = store::writable(&workspace.db)?;
    let excluded = workspace.excluded_runs()?;
    let stamp = stamp(workspace, provider, client.is_some(), plugins, &excluded)?;
    let old_stamp = store::meta(&store, "refresh_stamp")?;
    let prior = store::meta(&store, "embedding_fingerprint")?
        .map(|json| serde_json::from_str::<Fingerprint>(&json))
        .transpose()?;
    let sampled = client.and_then(|client| match Fingerprint::sample(client) {
        Ok((probe, tokens)) => Some((client, probe, tokens)),
        Err(error) => {
            eprintln!("using lexical search for this build: embedding probe failed: {error:#}");
            None
        }
    });
    let matching = sampled
        .as_ref()
        .and_then(|(_, current, _)| prior.as_ref().filter(|old| old.matches(current)));
    if stamp.is_some()
        && stamp == old_stamp
        && (client.is_none()
            || matching.is_some()
            || sampled.is_none()
                && prior
                    .as_ref()
                    .is_some_and(|fingerprint| &fingerprint.provider == provider))
        && let Some(previous) = store::meta(&store, "last_build")?
        && let Ok(mut report) = serde_json::from_str::<BuildReport>(&previous)
        && report.embedded_chunks == if client.is_some() { report.chunks } else { 0 }
    {
        report.mode = "unchanged".into();
        report.reused_vectors = report.embedded_chunks;
        report.history_commits_read = 0;
        report.graph_delta = graph::GraphDelta::default();
        report.seconds = start.elapsed().as_secs_f64();
        report.timings.clear();
        report.embedding_tokens = sampled.as_ref().map_or(0, |(_, _, tokens)| *tokens);
        report.estimated_embedding_usd = Some(
            client
                .and_then(|c| c.estimated_usd(report.embedding_tokens))
                .unwrap_or(0.0),
        );
        return Ok(report);
    }
    ensure!(
        !(preserve_vectors && client.is_some() && prior.is_some() && sampled.is_none()),
        "embedding probe failed; previous hybrid index retained"
    );
    let previous: bool = store.query_row(
        "SELECT EXISTS(SELECT 1 FROM chunks WHERE input_digest IS NOT NULL)",
        [],
        |r| r.get(0),
    )?;
    phase_name(Phase::Scan);
    let phase = Instant::now();
    let tx = refresh::begin(&mut store)?;
    let mut timings = BTreeMap::from([("graph_reset".into(), phase.elapsed().as_secs_f64())]);
    let phase = Instant::now();
    let mut snapshot = SourceBatch::default();
    let mut excluded = workspace.excluded_runs()?;
    archive::exclude(&tx, RecordSource::Report, &excluded)?;
    archive::exclude(&tx, RecordSource::Pool, &workspace.pool.excluded_ids)?;
    let mut known = work::source_state(&tx)?;
    known
        .runs
        .retain(|run| !excluded.contains(&run.execution) && !excluded.contains(&run.lineage));
    let mut observed_executions = HashSet::new();
    let mut pool_health = None;
    for plugin in plugins {
        let batch = plugin.collect_work(redactor, &known)?;
        pool_health = batch.work_pool_health.or(pool_health);
        snapshot.chunks.extend(batch.chunks);
        snapshot.files.extend(batch.files);
        snapshot.changes.extend(batch.changes);
        snapshot.commits.extend(batch.commits);
        snapshot.revisions.extend(batch.revisions);
        snapshot.worktrees.extend(batch.worktrees);
        snapshot.reports += batch.reports;
        snapshot.unavailable_reports += batch.unavailable_reports;
        snapshot.work_gaps += batch.work_gaps;
        snapshot.warnings.extend(batch.warnings);
        known.pool_bindings.extend(batch.work_pool_bindings);
        if !batch.work_excluded.is_empty() {
            archive::exclude(&tx, RecordSource::Report, &batch.work_excluded)?;
            excluded.extend(batch.work_excluded);
        }
        observed_executions.extend(batch.work_runs.iter().map(|run| run.execution.clone()));
        work::save_windows(&tx, &batch.work_runs)?;
        work::save_members(&tx, &batch.work_members)?;
        work::save_pool(&tx, &batch.work_pool_cursors, &batch.work_pool_posts)?;
        if let Some((source, present)) = batch.work_present {
            work::reconcile(&tx, source, &present)?;
        }
        if !batch.work_runs.is_empty() {
            known.runs = work::windows(&tx)?;
            let excluded_lineages: Vec<_> = known
                .runs
                .iter()
                .filter(|run| excluded.contains(&run.execution))
                .map(|run| run.lineage.clone())
                .collect();
            excluded.extend(excluded_lineages);
            archive::exclude(&tx, RecordSource::Report, &excluded)?;
            known.runs.retain(|run| {
                !excluded.contains(&run.execution) && !excluded.contains(&run.lineage)
            });
        }
        if let Some((source, records)) = batch.records {
            let exclusions = match source {
                RecordSource::Report => &excluded,
                RecordSource::Pool => &workspace.pool.excluded_ids,
            };
            archive::refresh(&tx, source, &records, exclusions)?;
        }
    }
    let recent: Vec<_> = known
        .runs
        .into_iter()
        .filter(|run| run.finished.is_some() || observed_executions.contains(&run.execution))
        .collect();
    let mut observed = Vec::new();
    for plugin in plugins {
        observed.extend(plugin.work_commits(&recent, redactor)?);
    }
    let work_commits = work::save_commits(&tx, &observed)?;
    for item in &work_commits {
        let Some(_) = snapshot.revisions.get(&item.repo) else {
            continue;
        };
        if !snapshot
            .commits
            .iter()
            .any(|row| row.repo == item.repo && row.rev == item.commit)
        {
            use agent_memory_core::{
                chunk::{Origin, chunks},
                source::CommitSource,
            };
            snapshot.chunks.extend(chunks(
                Origin::Commit {
                    repo: &item.repo,
                    rev: &item.commit,
                },
                None,
                &format!("{} {}", item.repo, item.subject),
                &item.subject,
            ));
            snapshot.commits.push(CommitSource {
                repo: item.repo.clone(),
                rev: item.commit.clone(),
                parent: item.parent.clone(),
            });
        }
    }
    let archive = archive::all(&tx)?;
    snapshot
        .chunks
        .extend(archive::report_chunks(&tx, &archive)?);
    // Live agent notes are projected like any other source; their marks are recorded once
    // the index commits.
    let notes_path = agent_memory_core::notes::path_for(&workspace.db);
    let notes_plan = match agent_memory_core::notes::open_readable(&notes_path)? {
        Some(notes) => agent_memory_core::notes::project::plan(&notes, false)?,
        None => agent_memory_core::notes::project::Plan::default(),
    };
    snapshot.chunks.extend(
        notes_plan
            .live
            .iter()
            .map(agent_memory_core::notes::project::Projection::chunk),
    );
    let file_count = snapshot.files.len();
    let cached = Instant::now();
    refresh::stage_sources(&tx, &snapshot.files, redactor)?;
    if let Some(progress) = progress {
        progress.files(file_count);
        progress.phase(Phase::Parse);
    }
    timings.insert("source_blobs".into(), cached.elapsed().as_secs_f64());
    timings.insert("sources".into(), phase.elapsed().as_secs_f64());
    let phase = Instant::now();
    store::set_meta(&tx, "embedding_provider", &serde_json::to_string(provider)?)?;
    store::remove_meta(&tx, "embedding_fingerprint")?;
    let fingerprint = sampled
        .as_ref()
        .map(|(_, sample, _)| matching.unwrap_or(sample));
    let model_id = fingerprint.map(Fingerprint::model_id).transpose()?;
    if matching.is_some()
        && let Some(model_id) = &model_id
    {
        refresh::prepare_vectors(&tx, model_id)?;
    }
    let commits = std::mem::take(&mut snapshot.commits);
    let cancelled = AtomicBool::new(false);
    let mut history_commits_read = 0;
    let (mut bindings, generated, reused, tokens) = std::thread::scope(|scope| -> Result<_> {
        let history = scope.spawn(|| {
            let started = Instant::now();
            let history_pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
            let (changes, read) = history_pool.install(|| {
                crate::history_cache::collect(&workspace.db, &commits, plugins, redactor)
            })?;
            Ok::<_, anyhow::Error>((changes, started.elapsed().as_secs_f64(), read))
        });
        let mut embedding = None;
        let mut reused = 0;
        let mut deduplicated = false;
        let mut staged_ids = Vec::new();
        let launch = |indices: Vec<usize>, chunks: &[agent_memory_core::chunk::Chunk]| {
            let file = tempfile::tempfile_in(
                workspace
                    .db
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(".")),
            )?;
            let mut seen = HashSet::new();
            let count = indices.len();
            let inputs: Vec<_> = indices
                .into_iter()
                .map(|index| (index as i64, refresh::embedding_input(&chunks[index])))
                .filter(|(_, text)| seen.insert(Sha256::digest(text.as_bytes())))
                .collect();
            let deduplicated = inputs.len() != count;
            Ok::<_, anyhow::Error>((file, inputs, deduplicated))
        };
        let on_file = |stage, done| {
            if let Some(progress) = progress {
                progress.files_finished(stage, done);
            }
        };
        let index = graph::index_with_progress(
            &tx,
            &mut snapshot,
            crate::registry::LANGUAGES,
            crate::registry::PROTOCOLS,
            redactor,
            &on_file,
            |chunks| {
                timings.insert("prepare_chunks".into(), phase.elapsed().as_secs_f64());
                if let Some(progress) = progress {
                    progress.chunks.store(chunks.len(), Ordering::Relaxed);
                }
                // A fresh model has no matching vectors. Start its requests before FTS staging.
                if matching.is_none()
                    && let Some((client, _, _)) = &sampled
                    && !chunks.is_empty()
                {
                    let (file, inputs, duplicates) = launch((0..chunks.len()).collect(), chunks)?;
                    let client = *client;
                    deduplicated = duplicates;
                    let cancel = &cancelled;
                    phase_name(Phase::Embed);
                    embedding =
                        Some(scope.spawn(move || {
                            embed_to_spool(file, &inputs, client, cancel, progress)
                        }));
                }
                let stage_start = Instant::now();
                let (ids, missing, kept) = refresh::stage(&tx, chunks, model_id.as_deref())?;
                staged_ids = ids;
                reused = kept;
                timings.insert("stage".into(), stage_start.elapsed().as_secs_f64());
                if matching.is_some()
                    && let Some((client, _, _)) = &sampled
                    && !missing.is_empty()
                {
                    let (file, inputs, duplicates) = launch(missing, chunks)?;
                    let client = *client;
                    deduplicated = duplicates;
                    let cancel = &cancelled;
                    phase_name(Phase::Embed);
                    embedding =
                        Some(scope.spawn(move || {
                            embed_to_spool(file, &inputs, client, cancel, progress)
                        }));
                }
                if embedding.is_none() {
                    phase_name(Phase::Link);
                }
                let (changes, seconds, read) = history
                    .join()
                    .map_err(|_| anyhow::anyhow!("source history worker panicked"))??;
                timings.insert("history_read".into(), seconds);
                history_commits_read = read;
                Ok(changes)
            },
        );
        if index.is_err() {
            cancelled.store(true, Ordering::Relaxed);
        }
        let bindings = index?;
        timings.extend(
            bindings
                .timings()
                .map(|(phase, elapsed)| (phase.to_owned(), elapsed)),
        );
        timings.insert("graph_and_stage".into(), phase.elapsed().as_secs_f64());
        snapshot.files.clear();
        snapshot.changes.clear();
        let phase = Instant::now();
        let (generated, tokens) = if let Some(job) = embedding {
            let result = job
                .join()
                .map_err(|_| anyhow::anyhow!("embedding worker panicked"))??;
            phase_name(Phase::Link);
            timings.insert("embedding_worker".into(), result.seconds);
            refresh::import_vectors(
                &tx,
                model_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("missing model ID"))?,
                provider.dimensions,
                result.rows,
                &staged_ids,
                BufReader::new(result.file),
            )?;
            let followers = if deduplicated {
                refresh::copy_duplicates(
                    &tx,
                    model_id
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("missing model ID"))?,
                )?
            } else {
                0
            };
            (result.rows + followers, result.tokens)
        } else {
            (0, 0)
        };
        timings.insert("embedding_tail".into(), phase.elapsed().as_secs_f64());
        let probe_tokens = sampled.as_ref().map_or(0, |(_, _, tokens)| *tokens);
        if let Some(fingerprint) = fingerprint {
            store::set_meta(
                &tx,
                "embedding_fingerprint",
                &serde_json::to_string(fingerprint)?,
            )?;
        }
        Ok((bindings, generated, reused, tokens + probe_tokens))
    })?;
    let work_history = work::link(&tx, &work_commits, &archive, snapshot.work_gaps)?;
    bindings.extend(agent_memory_core::notes::project::stage_graph(
        &tx,
        &notes_plan.live,
    )?);
    phase_name(Phase::Publish);
    let published = Instant::now();
    let graph_delta = refresh::finish(&tx, model_id.as_deref())?;
    timings.insert("graph_publish".into(), published.elapsed().as_secs_f64());
    let embedded = reused + generated;
    bindings.reconcile(&tx)?;
    let mut sources = BTreeMap::new();
    for row in &snapshot.chunks {
        *sources.entry(row.source.as_str().to_owned()).or_default() += 1;
    }
    let report = BuildReport {
        workspace: workspace.name.clone(),
        mode: if previous { "incremental" } else { "full" }.into(),
        reused_vectors: reused,
        timings,
        built_at_unix: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        seconds: start.elapsed().as_secs_f64(),
        chunks: snapshot.chunks.len(),
        files: file_count,
        sources,
        revisions: snapshot.revisions,
        bases: workspace
            .repos
            .iter()
            .filter(|repo| repo.base() != agent_memory_core::source::DEFAULT_BASE)
            .map(|repo| (repo.name.clone(), repo.base().to_owned()))
            .collect(),
        worktrees: snapshot.worktrees,
        reports: snapshot.reports,
        unavailable_reports: snapshot.unavailable_reports,
        history_commits_read,
        graph_delta,
        archived_reports: archive
            .iter()
            .filter(|row| {
                row.record.source == RecordSource::Report
                    && !row.record.kind.starts_with("conversation-")
            })
            .count(),
        retired_reports: archive
            .iter()
            .filter(|row| {
                row.record.source == RecordSource::Report
                    && !row.record.kind.starts_with("conversation-")
                    && row.record.state == RecordState::Retired
            })
            .count(),
        imported_reports: archive
            .iter()
            .filter(|row| row.record.state == RecordState::ImportedPrototype)
            .count(),
        pool_records: archive
            .iter()
            .filter(|row| row.record.source == RecordSource::Pool)
            .count(),
        retired_pool_records: archive
            .iter()
            .filter(|row| {
                row.record.source == RecordSource::Pool && row.record.state == RecordState::Retired
            })
            .count(),
        work_history,
        warnings: bounded_warnings(snapshot.warnings),
        pool_health,
        embedding_provider: provider.clone(),
        embedded_chunks: embedded,
        embedding_tokens: tokens,
        estimated_embedding_usd: if tokens == 0 {
            Some(0.0)
        } else {
            client.and_then(|client| client.estimated_usd(tokens))
        },
    };
    let current_stamp = self::stamp(
        workspace,
        provider,
        client.is_some(),
        plugins,
        &workspace.excluded_runs()?,
    )?;
    if let Some(signature) = stamp.as_ref().filter(|_| stamp == current_stamp) {
        store::set_meta(&tx, "refresh_stamp", signature)?;
    } else {
        store::remove_meta(&tx, "refresh_stamp")?;
    }
    store::set_meta(&tx, "last_build", &serde_json::to_string(&report)?)?;
    store::mark_generation(&tx)?;
    tx.commit()?;
    if !notes_plan.marks.is_empty() {
        let notes = agent_memory_core::notes::open_writable(&notes_path)?;
        agent_memory_core::notes::project::mark(&notes, &notes_plan.marks)?;
    }
    Ok(report)
}

/// Keep a sorted, de-duplicated and bounded list of warnings for the report.
fn bounded_warnings(warnings: Vec<String>) -> Vec<String> {
    const LIMIT: usize = 20;
    let mut warnings: Vec<_> = warnings
        .into_iter()
        .map(|text| agent_memory_core::chunk::prefix(&text, 400).to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if warnings.len() > LIMIT {
        let more = warnings.len() - LIMIT;
        warnings.truncate(LIMIT);
        warnings.push(format!("{more} more warnings omitted"));
    }
    warnings
}

/// Bind the fast refresh to source revisions, accepted exclusions, config, and model policy.
/// Compare committed source stamps without sampling the embedding service.
pub(crate) fn needs_refresh(
    conn: &rusqlite::Connection,
    workspace: &Workspace,
    provider: &Provider,
    embedded: bool,
    plugins: &[Box<dyn SourcePlugin + '_>],
) -> Result<bool> {
    let current = stamp(
        workspace,
        provider,
        embedded,
        plugins,
        &workspace.excluded_runs()?,
    )?;
    Ok(current.is_none() || current != store::meta(conn, "refresh_stamp")?)
}

fn stamp(
    workspace: &Workspace,
    provider: &Provider,
    embedded: bool,
    plugins: &[Box<dyn SourcePlugin + '_>],
    excluded: &BTreeSet<String>,
) -> Result<Option<String>> {
    let mut digest = Sha256::new();
    digest.update(b"agent-memory search snapshot labels refresh v4");
    digest.update(env!("CARGO_PKG_VERSION").as_bytes());
    digest.update(fs::read(workspace.db.with_file_name("config.toml"))?);
    digest.update(serde_json::to_vec(&(
        provider,
        embedded,
        excluded,
        crate::registry::LANGUAGES.len(),
        crate::registry::PROTOCOLS.len(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86_400,
    ))?);
    for source in plugins {
        let Some(stamp) = source.stamp()? else {
            return Ok(None);
        };
        digest.update(stamp.len().to_le_bytes());
        digest.update(stamp.as_bytes());
    }
    Ok(Some(format!("{:x}", digest.finalize())))
}

/// Bound batches both by input count and conservatively estimated maximum tokens.
fn batches(inputs: &[(i64, String)], limit: usize) -> Vec<&[(i64, String)]> {
    let mut result = Vec::new();
    let mut from = 0;
    let mut bytes = 0;
    for (i, (_, input)) in inputs.iter().enumerate() {
        let size = input.len().min(4096);
        if i - from >= limit || bytes + size > 280_000 {
            result.push(&inputs[from..i]);
            from = i;
            bytes = 0;
        }
        bytes += size;
    }
    if from < inputs.len() {
        result.push(&inputs[from..]);
    }
    result
}

struct Spool {
    file: File,
    rows: usize,
    tokens: u64,
    seconds: f64,
}

/// Embed while graph writing proceeds. The private spool contains only row IDs and vectors.
/// `progress` counts submitted and completed inputs.
fn embed_to_spool(
    file: File,
    inputs: &[(i64, String)],
    client: &dyn Embedder,
    cancel: &AtomicBool,
    progress: Option<&Progress>,
) -> Result<Spool> {
    let start = Instant::now();
    if let Some(progress) = progress {
        progress.to_embed.store(inputs.len(), Ordering::Relaxed);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(CONCURRENCY)
        .build()?;
    let batch_size = client.batch_size();
    ensure!(
        (1..=2048).contains(&batch_size),
        "provider returned an invalid embedding batch size"
    );
    let batches = batches(inputs, batch_size);
    let mut tally = (0, 0);
    let mut output = BufWriter::new(file);
    if let Some((first, remaining)) = batches.split_first() {
        let initial = client.embed(
            &first
                .iter()
                .map(|(_, text)| text.clone())
                .collect::<Vec<_>>(),
        );
        match initial {
            Ok(initial) => {
                spool_batch(
                    &mut output,
                    first,
                    initial,
                    client.provider().dimensions,
                    &mut tally,
                )?;
                if let Some(progress) = progress {
                    progress.embedded.fetch_add(first.len(), Ordering::Relaxed);
                }
                std::thread::scope(|scope| -> Result<()> {
                    let (send, recv) = std::sync::mpsc::sync_channel(CONCURRENCY);
                    let failed = AtomicBool::new(false);
                    let job = scope.spawn(move || {
                        pool.install(|| {
                            remaining.par_iter().for_each(|batch| {
                                if !cancel.load(Ordering::Relaxed)
                                    && !failed.load(Ordering::Relaxed)
                                {
                                    let texts: Vec<_> =
                                        batch.iter().map(|(_, text)| text.clone()).collect();
                                    let result = client.embed(&texts);
                                    if result.is_err() {
                                        failed.store(true, Ordering::Relaxed);
                                    }
                                    if send.send((*batch, result)).is_err() {
                                        failed.store(true, Ordering::Relaxed);
                                    }
                                }
                            })
                        })
                    });
                    let mut warned = false;
                    while let Ok((batch, response)) = recv.recv() {
                        match response {
                            Ok(response) => {
                                spool_batch(
                                    &mut output,
                                    batch,
                                    response,
                                    client.provider().dimensions,
                                    &mut tally,
                                )?;
                                if let Some(progress) = progress {
                                    progress.embedded.fetch_add(batch.len(), Ordering::Relaxed);
                                }
                            }
                            Err(error) if !warned => {
                                eprintln!(
                                    "using lexical search for remaining unembedded chunks: {error:#}"
                                );
                                warned = true;
                            }
                            Err(_) => {}
                        }
                    }
                    job.join()
                        .map_err(|_| anyhow::anyhow!("embedding request pool panicked"))?;
                    Ok(())
                })?;
            }
            Err(error) => {
                eprintln!("using lexical search for remaining unembedded chunks: {error:#}")
            }
        }
    }
    let (rows, tokens) = tally;
    let mut file = output.into_inner()?;
    file.rewind()?;
    Ok(Spool {
        file,
        rows,
        tokens,
        seconds: start.elapsed().as_secs_f64(),
    })
}

/// Write one checked response and preserve exact input row IDs.
fn spool_batch(
    out: &mut impl Write,
    batch: &[(i64, String)],
    response: agent_memory_core::embedding::Embeddings,
    dimensions: usize,
    tally: &mut (usize, u64),
) -> Result<()> {
    ensure!(
        response.vectors.len() == batch.len()
            && response.vectors.iter().all(|v| v.len() == dimensions),
        "embedding response changed during build"
    );
    for ((id, _), vector) in batch.iter().zip(response.vectors) {
        out.write_all(&id.to_le_bytes())?;
        let bytes: Vec<_> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
        out.write_all(&bytes)?;
    }
    tally.0 += batch.len();
    tally.1 += response.tokens;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build's snapshot moves through the phases with a monotonic percent, counts files
    /// per stage, and measures an ETA only while embedding.
    #[test]
    fn progress_snapshot_follows_the_phases() {
        let progress = Progress::default();
        assert!(!progress.snapshot().running);
        assert_eq!(progress.snapshot().phase, "idle");
        progress.start(true);
        assert_eq!(progress.snapshot().phase, "check");
        progress.phase(Phase::Scan);
        progress.files(200);
        progress.phase(Phase::Parse);
        progress.files_finished(graph::IndexStage::Parse, 100);
        // Out-of-order completions from worker threads never lower the count.
        progress.files_finished(graph::IndexStage::Parse, 90);
        let parsing = progress.snapshot();
        assert_eq!(
            (
                parsing.phase.as_str(),
                parsing.files_done,
                parsing.files_total
            ),
            ("parse", 100, 200)
        );
        assert_eq!(parsing.percent, 17);
        assert_eq!(parsing.eta_ms, None);
        progress.files_finished(graph::IndexStage::Declare, 200);
        assert_eq!(progress.snapshot().phase, "graph");
        progress.phase(Phase::Embed);
        progress.to_embed.store(1000, Ordering::Relaxed);
        progress.embedded.store(250, Ordering::Relaxed);
        let embedding = progress.snapshot();
        assert_eq!(
            (
                embedding.files_done,
                embedding.inputs_done,
                embedding.inputs_total
            ),
            (200, 250, 1000)
        );
        assert!(embedding.percent >= parsing.percent);
        // A phase going backwards is ignored, and the high-water mark holds the percent.
        progress.phase(Phase::Scan);
        progress.to_embed.store(0, Ordering::Relaxed);
        let held = progress.snapshot();
        assert_eq!(held.phase, "embed");
        assert!(held.percent >= embedding.percent);
        assert!(
            progress
                .describe()
                .is_some_and(|text| text.starts_with("indexing, "))
        );
        progress.finish();
        assert!(!progress.snapshot().running);
        assert_eq!(progress.describe(), None);
    }
}
