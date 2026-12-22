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

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::Workspace,
    legacy_coverage::Coverage,
    progress::{self, Phase},
};
use agent_memory_core::{
    archive::{self, RecordSource},
    embedding::{Embedder, Fingerprint, Provider},
    graph,
    notes::{self, project},
    redact::Redactor,
    reference::FileRef,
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

/// How one build runs, beyond its sources and embedding provider.
pub(crate) struct Options<'a> {
    /// Keep the previous hybrid index instead of building a lexical one when the embedding
    /// probe fails.
    pub preserve_vectors: bool,
    /// Receives phase and chunk counts while the build runs.
    pub progress: Option<&'a Progress>,
    /// Agent-notes settings used by the anchor staleness check.
    pub notes: &'a agent_memory_core::notes::Limits,
}

/// Check whether an index can be rebuilt with a mismatched notes store excluded.
/// Refuse before opening a writable index when a live snapshot includes note projections.
fn ensure_code_only_index(path: &std::path::Path) -> Result<()> {
    if path.try_exists()? {
        let index = store::readable(path).context(
            "verify that the previous index contains only code and other non-note sources",
        )?;
        let has_notes: bool = index.query_row(
            "SELECT EXISTS(SELECT 1 FROM chunks WHERE source='note' UNION ALL
                           SELECT 1 FROM nodes WHERE kind GLOB 'note:*')",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            !has_notes,
            "the previous index contains notes from a different workspace"
        );
    }
    Ok(())
}

/// Publish a coherent replacement snapshot. Source failures roll back the index update.
pub(crate) fn build(
    workspace: &Workspace,
    redactor: &Redactor,
    provider: &Provider,
    client: Option<&dyn Embedder>,
    plugins: &[Box<dyn SourcePlugin + '_>],
    options: Options<'_>,
) -> Result<BuildReport> {
    let Options {
        preserve_vectors,
        progress,
        notes: notes_limits,
    } = options;
    let start = Instant::now();
    let phase_name = |phase| {
        if let Some(progress) = progress {
            progress.phase(phase);
        }
    };
    let notes_path = notes::path_for(&workspace.db);
    let binding = crate::registration::verify_notes_workspace(&notes_path, &workspace.name);
    let foreign_notes = binding.as_ref().is_err_and(|error| {
        matches!(
            error.downcast_ref::<agent_memory_mcp::ResidentError>(),
            Some(agent_memory_mcp::ResidentError::NotesWorkspaceMismatch)
        )
    });
    if foreign_notes {
        ensure_code_only_index(&workspace.db)
            .context("cannot publish an index for a different notes workspace")?;
    }
    let mut store = store::writable(&workspace.db)?;
    let excluded = workspace.excluded_runs()?;
    let note_store = binding.and_then(|()| notes::open_readable(&notes_path));
    let mut coverage_complete = note_store.is_ok() || foreign_notes;
    let note_store = note_store.unwrap_or_else(|error| {
        eprintln!("workspace {} notes unavailable: {error:#}", workspace.name);
        None
    });
    let mut coverage = read_coverage(workspace, note_store.as_ref(), notes_limits.enabled);
    let coverage_stamp = coverage.stamp()?;
    // The provider probe is a network round trip; it runs while the sources are stamped.
    let (stamp, probe, probe_seconds) = std::thread::scope(|scope| {
        let probing = client.map(|client| {
            scope.spawn(move || {
                let started = Instant::now();
                (Fingerprint::sample(client), started.elapsed().as_secs_f64())
            })
        });
        let stamp = stamp(
            workspace,
            provider,
            client.is_some(),
            plugins,
            &excluded,
            coverage_stamp.as_deref(),
        );
        let probe = probing.map(|job| {
            job.join()
                .unwrap_or_else(|_| (Err(anyhow::anyhow!("embedding probe panicked")), 0.0))
        });
        let probe_seconds = probe.as_ref().map_or(0.0, |(_, seconds)| *seconds);
        (stamp, probe.map(|(result, _)| result), probe_seconds)
    });
    let stamp = stamp?;
    let old_stamp = store::meta(&store, "refresh_stamp")?;
    let prior = store::meta(&store, "embedding_fingerprint")?
        .map(|json| serde_json::from_str::<Fingerprint>(&json))
        .transpose()?;
    let sampled = client.zip(probe).and_then(|(client, probe)| match probe {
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
    // Publication revisits index pages across the candidate diff passes. Give this
    // short-lived writer room to retain them and spill fewer pages under load.
    store.pragma_update(Some("main"), "cache_size", -32_768)?;
    store.pragma_update(Some("temp"), "cache_size", -16_384)?;
    let previous: bool = store.query_row(
        "SELECT EXISTS(SELECT 1 FROM chunks WHERE input_digest IS NOT NULL)",
        [],
        |r| r.get(0),
    )?;
    phase_name(Phase::Scan);
    let phase = Instant::now();
    let tx = refresh::begin(&mut store)?;
    let mut timings = BTreeMap::from([
        ("graph_reset".into(), phase.elapsed().as_secs_f64()),
        ("embedding_probe".into(), probe_seconds),
    ]);
    let phase = Instant::now();
    let mut snapshot = SourceBatch::default();
    // Load the projections used by this build before verifying any suppression.
    let mut notes_plan = note_store
        .as_ref()
        .map_or_else(project::Plan::default, |conn| {
            project::plan(conn, false).unwrap_or_else(|error| {
                eprintln!(
                    "workspace {} note projection unavailable: {error:#}",
                    workspace.name
                );
                coverage_complete = false;
                project::Plan::default()
            })
        });
    coverage.retain_projected(&notes_plan);
    drop(note_store);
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
        let batch = plugin.collect_with_source_digests(redactor, &known, &|repo, path| {
            coverage.digest(repo, path).is_some()
        })?;
        coverage_complete &=
            suppress_covered_files(&coverage, &batch, &mut snapshot.suppressed_files);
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
    drop(known.pool_bindings);
    drop(observed_executions);
    let mut observed = Vec::new();
    for plugin in plugins {
        observed.extend(plugin.work_commits(&recent, redactor)?);
    }
    let work_commits = work::save_commits(&tx, &observed)?;
    drop(observed);
    drop(recent);
    drop(coverage);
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
    let archive_counts = archive::append_chunks(&tx, &mut snapshot.chunks)?;
    // Live agent notes are projected like any other source; their marks are recorded once
    // the index commits.
    snapshot
        .chunks
        .extend(notes_plan.live.iter().flat_map(project::Projection::chunks));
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
    let history_change_readers: HashSet<_> = work_commits
        .iter()
        .map(|work| format!("{}@{}", work.repo, work.commit))
        .collect();
    let cancelled = AtomicBool::new(false);
    let mut history_commits_read = 0;
    let (mut bindings, generated, reused, tokens, current_stamp, chunk_count, sources) =
        std::thread::scope(|scope| -> Result<_> {
            // The sources are collected, so the stamp that admits this snapshot is taken again
            // now. A change after this point leaves the recorded stamp stale and the next
            // source check refreshes again.
            let restamp = scope.spawn(|| {
                let coverage = current_coverage_stamp(workspace, notes_limits.enabled)?;
                self::stamp(
                    workspace,
                    provider,
                    client.is_some(),
                    plugins,
                    &workspace.excluded_runs()?,
                    coverage.as_deref(),
                )
            });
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
            // Rows sent for embedding when some share an input; they receive copied vectors.
            let mut duplicate_rows = Vec::new();
            let mut staged_ids = Vec::new();
            let launch = |indices: Vec<usize>, chunks: &[agent_memory_core::chunk::Chunk]| {
                let file = tempfile::tempfile_in(
                    workspace
                        .db
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new(".")),
                )?;
                let mut seen = HashSet::new();
                let inputs: Vec<_> = indices
                    .iter()
                    .map(|&index| (index as i64, refresh::embedding_input(&chunks[index])))
                    .filter(|(_, text)| seen.insert(Sha256::digest(text.as_bytes())))
                    .collect();
                let duplicates = if inputs.len() == indices.len() {
                    Vec::new()
                } else {
                    indices
                };
                Ok::<_, anyhow::Error>((file, inputs, duplicates))
            };
            let on_file = |stage, done| {
                if let Some(progress) = progress {
                    progress.files_finished(stage, done);
                }
            };
            let index = graph::index_with_options(
                &tx,
                &mut snapshot,
                crate::registry::LANGUAGES,
                crate::registry::PROTOCOLS,
                redactor,
                graph::IndexOptions {
                    progress: &on_file,
                    cache_file_facts: true,
                    history_change_readers: Some(&history_change_readers),
                },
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
                        let (file, inputs, duplicates) =
                            launch((0..chunks.len()).collect(), chunks)?;
                        let client = *client;
                        duplicate_rows = duplicates;
                        let cancel = &cancelled;
                        phase_name(Phase::Embed);
                        embedding =
                            Some(scope.spawn(move || {
                                embed_to_spool(file, inputs, client, cancel, progress)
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
                        duplicate_rows = duplicates;
                        let cancel = &cancelled;
                        phase_name(Phase::Embed);
                        embedding =
                            Some(scope.spawn(move || {
                                embed_to_spool(file, inputs, client, cancel, progress)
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
            drop(std::mem::take(&mut snapshot.files));
            drop(std::mem::take(&mut snapshot.changes));
            let chunk_count = snapshot.chunks.len();
            let mut sources = BTreeMap::<_, usize>::new();
            for row in std::mem::take(&mut snapshot.chunks) {
                *sources.entry(row.source.as_str()).or_default() += 1;
            }
            let sources = sources
                .into_iter()
                .map(|(key, count)| (key.to_owned(), count))
                .collect();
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
                let followers = if duplicate_rows.is_empty() {
                    0
                } else {
                    let targets: Vec<i64> = duplicate_rows
                        .iter()
                        .filter_map(|&row| staged_ids.get(row).copied())
                        .collect();
                    refresh::copy_duplicates(
                        &tx,
                        model_id
                            .as_deref()
                            .ok_or_else(|| anyhow::anyhow!("missing model ID"))?,
                        &targets,
                    )?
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
            let current_stamp = restamp
                .join()
                .map_err(|_| anyhow::anyhow!("source stamp worker panicked"))??;
            Ok((
                bindings,
                generated,
                reused,
                tokens + probe_tokens,
                current_stamp,
                chunk_count,
                sources,
            ))
        })?;
    let phase = Instant::now();
    let work_history = work::link(
        &tx,
        &work_commits,
        &archive::work_records(&tx, !work_commits.is_empty())?,
        snapshot.work_gaps,
    )?;
    drop(work_commits);
    timings.insert("work_links".into(), phase.elapsed().as_secs_f64());
    let phase = Instant::now();
    let checked_notes = check_notes(&tx, workspace, &snapshot, &mut notes_plan, notes_limits)?;
    bindings.extend(agent_memory_core::notes::project::stage_graph(
        &tx,
        &notes_plan.live,
    )?);
    timings.insert("notes_graph".into(), phase.elapsed().as_secs_f64());
    phase_name(Phase::Publish);
    let published = Instant::now();
    let graph_delta = refresh::finish(&tx, model_id.as_deref(), &mut bindings)?;
    timings.insert("graph_publish".into(), published.elapsed().as_secs_f64());
    let embedded = reused + generated;
    let phase = Instant::now();
    bindings.reconcile(&tx)?;
    timings.insert("chunk_bindings".into(), phase.elapsed().as_secs_f64());
    let report = BuildReport {
        workspace: workspace.name.clone(),
        mode: if previous { "incremental" } else { "full" }.into(),
        reused_vectors: reused,
        timings,
        built_at_unix: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        seconds: start.elapsed().as_secs_f64(),
        chunks: chunk_count,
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
        archived_reports: archive_counts.reports,
        retired_reports: archive_counts.retired_reports,
        imported_reports: archive_counts.imported,
        pool_records: archive_counts.pool,
        retired_pool_records: archive_counts.retired_pool,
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
    if let Some(signature) = stamp
        .as_ref()
        .filter(|_| coverage_complete && stamp == current_stamp)
    {
        store::set_meta(&tx, "refresh_stamp", signature)?;
    } else {
        store::remove_meta(&tx, "refresh_stamp")?;
    }
    if let Some(signature) = coverage_stamp {
        store::set_meta(&tx, "migration_coverage_stamp", &signature)?;
    } else {
        store::remove_meta(&tx, "migration_coverage_stamp")?;
    }
    store::set_meta(&tx, "last_build", &serde_json::to_string(&report)?)?;
    store::mark_generation(&tx)?;
    tx.commit()?;
    if !notes_plan.marks.is_empty() || !checked_notes.is_empty() {
        let mut notes = agent_memory_core::notes::open_writable(&notes_path)?;
        agent_memory_core::notes::project::mark(&notes, &notes_plan.marks)?;
        // Link statuses follow the committed index; a lost write is recomputed next time.
        if !checked_notes.is_empty() {
            match agent_memory_core::notes::stale::write_back(
                &mut notes,
                &checked_notes,
                &notes_plan.live,
                agent_memory_core::notes::now_ms(),
            ) {
                Ok(summary) if summary.journaled() > 0 => eprintln!(
                    "workspace {} notes: {} flagged stale, {} cleared, {} re-anchored",
                    workspace.name, summary.flagged, summary.cleared, summary.reanchored
                ),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "workspace {} note staleness was not recorded: {error:#}",
                    workspace.name
                ),
            }
        }
    }
    Ok(report)
}

/// Check every anchor of the live notes against the staged snapshot (design §7) and carry
/// the result into the note projections staged next. A failed check leaves the previous
/// statuses in place and does not fail the refresh.
fn check_notes(
    tx: &rusqlite::Transaction<'_>,
    workspace: &Workspace,
    snapshot: &SourceBatch,
    plan: &mut agent_memory_core::notes::project::Plan,
    limits: &agent_memory_core::notes::Limits,
) -> Result<Vec<agent_memory_core::notes::stale::Checked>> {
    use agent_memory_core::notes::stale;
    if plan.live.is_empty() {
        return Ok(Vec::new());
    }
    let revisions = stale::Revisions::new(
        &snapshot.revisions,
        &snapshot.worktrees,
        agent_memory_core::reference::Labels::from_snapshot(tx)?,
    );
    let reachable =
        |repo: &str, sha: &str| commit_reachable(workspace, &snapshot.revisions, repo, sha);
    let bases: BTreeMap<String, Vec<String>> = snapshot
        .revisions
        .iter()
        .map(|(repo, revs)| (repo.clone(), revs.iter().take(1).cloned().collect()))
        .collect();
    let merged = |repo: &str, sha: &str| commit_reachable(workspace, &bases, repo, sha);
    let base_commits = base_commits(workspace, &bases, &plan.live);
    let last_change = |repo: &str, path: &str| last_change(workspace, &bases, repo, path);
    let sources = stale::IndexSources {
        conn: tx,
        reachable: &reachable,
        merged: &merged,
        base_commits: &base_commits,
        last_change: &last_change,
    };
    let now = agent_memory_core::notes::now_ms();
    match stale::check(&plan.live, &revisions, &sources, limits, now) {
        Ok(checked) => {
            for (note, result) in plan.live.iter_mut().zip(&checked) {
                stale::apply_to(note, result);
            }
            Ok(checked)
        }
        Err(error) => {
            eprintln!(
                "workspace {} note staleness check skipped: {error:#}",
                workspace.name
            );
            Ok(Vec::new())
        }
    }
}

/// Committer time in milliseconds of the last base commit that changes `path`; `None` when
/// Git cannot tell.
fn last_change(
    workspace: &Workspace,
    bases: &BTreeMap<String, Vec<String>>,
    repo: &str,
    path: &str,
) -> Option<i64> {
    #[cfg(feature = "source-git")]
    {
        let member = workspace.repos.iter().find(|member| member.name == repo)?;
        let base = bases.get(repo)?.first()?;
        agent_memory_source_git::last_change(&member.path, base, path)
            .ok()
            .flatten()
            .map(|time| time.saturating_mul(1000))
    }
    #[cfg(not(feature = "source-git"))]
    {
        let _ = (workspace, bases, repo, path);
        None
    }
}

/// Base commits of every member that contain the name of an open task. A member whose
/// history cannot be read contributes none and does not fail the refresh.
fn base_commits(
    workspace: &Workspace,
    bases: &BTreeMap<String, Vec<String>>,
    notes: &[agent_memory_core::notes::project::Projection],
) -> Vec<agent_memory_core::notes::stale::BaseCommit> {
    #[cfg(feature = "source-git")]
    {
        let names: Vec<String> = notes
            .iter()
            .flat_map(agent_memory_core::notes::stale::task_names)
            .collect();
        workspace
            .repos
            .iter()
            .filter_map(|member| Some((member, bases.get(&member.name)?.first()?)))
            .flat_map(|(member, base)| {
                agent_memory_source_git::commits_naming(&member.path, base, &names)
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "workspace {} task commit search skipped in {}: {error:#}",
                            workspace.name, member.name
                        );
                        Vec::new()
                    })
                    .into_iter()
                    .map(|commit| agent_memory_core::notes::stale::BaseCommit {
                        repo: member.name.clone(),
                        rev: commit.rev,
                        time: commit.time.saturating_mul(1000),
                        message: commit.message,
                    })
            })
            .collect()
    }
    #[cfg(not(feature = "source-git"))]
    {
        let _ = (workspace, bases, notes);
        Vec::new()
    }
}

/// Whether a commit is an ancestor of any indexed revision of its member; `None` when Git
/// cannot tell (for example a missing object).
fn commit_reachable(
    workspace: &Workspace,
    revisions: &BTreeMap<String, Vec<String>>,
    repo: &str,
    sha: &str,
) -> Option<bool> {
    if !agent_memory_core::reference::valid_oid(sha, 7) {
        return None;
    }
    let member = workspace.repos.iter().find(|member| member.name == repo)?;
    let mut safe = std::ffi::OsString::from("safe.directory=");
    safe.push(
        member
            .path
            .canonicalize()
            .as_deref()
            .unwrap_or(&member.path),
    );
    for tip in revisions.get(repo)? {
        let status = std::process::Command::new("git")
            .args(["--no-replace-objects", "--no-pager", "-c"])
            .arg(&safe)
            .arg("-C")
            .arg(&member.path)
            .args(["merge-base", "--is-ancestor", sha, tip])
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        match status.code() {
            Some(0) => return Some(true),
            Some(1) => {}
            _ => return None,
        }
    }
    Some(false)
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
    notes_enabled: bool,
) -> Result<bool> {
    let coverage = current_coverage_stamp(workspace, notes_enabled)?;
    let current = stamp(
        workspace,
        provider,
        embedded,
        plugins,
        &workspace.excluded_runs()?,
        coverage.as_deref(),
    )?;
    Ok(current.is_none() || current != store::meta(conn, "refresh_stamp")?)
}

/// Detect coverage changes independently of the stamps of other workspace sources.
pub(crate) fn coverage_needs_refresh(
    conn: &rusqlite::Connection,
    workspace: &Workspace,
    notes_enabled: bool,
) -> Result<bool> {
    Ok(current_coverage_stamp(workspace, notes_enabled)?
        != store::meta(conn, "migration_coverage_stamp")?)
}

fn read_coverage(
    workspace: &Workspace,
    conn: Option<&rusqlite::Connection>,
    enabled: bool,
) -> Coverage {
    if enabled && let Some(conn) = conn {
        return Coverage::load(conn, &workspace.name).unwrap_or_else(|error| {
            eprintln!(
                "workspace {} migration coverage unavailable: {error:#}",
                workspace.name
            );
            Coverage::default()
        });
    }
    Coverage::default()
}

fn current_coverage_stamp(workspace: &Workspace, enabled: bool) -> Result<Option<String>> {
    if !enabled {
        return Ok(None);
    }
    let notes_path = notes::path_for(&workspace.db);
    let conn = match crate::registration::verify_notes_workspace(&notes_path, &workspace.name)
        .and_then(|()| notes::open_readable(&notes_path))
    {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("workspace {} notes unavailable: {error:#}", workspace.name);
            None
        }
    };
    read_coverage(workspace, conn.as_ref(), enabled).stamp()
}

/// Keep failed verifications searchable and retry them on the next source check.
fn suppress_covered_files(
    coverage: &Coverage,
    batch: &SourceBatch,
    suppressed: &mut BTreeSet<String>,
) -> bool {
    let mut complete = true;
    for file in &batch.files {
        let Some(expected) = coverage.digest(&file.repo, &file.path) else {
            continue;
        };
        let reference = FileRef {
            repo: &file.repo,
            rev: &file.rev,
            path: &file.path,
            lines: None,
            part: None,
        }
        .to_string();
        match batch.raw_source_digests.get(&reference) {
            Some(actual) if actual == expected => {
                suppressed.insert(reference);
            }
            None => complete = false,
            _ => {}
        }
    }
    complete
}

fn stamp(
    workspace: &Workspace,
    provider: &Provider,
    embedded: bool,
    plugins: &[Box<dyn SourcePlugin + '_>],
    excluded: &BTreeSet<String>,
    coverage: Option<&str>,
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
    if let Some(coverage) = coverage {
        digest.update(b"migration coverage");
        digest.update(coverage.as_bytes());
    }
    for source in plugins {
        let Some(stamp) = source.stamp()? else {
            return Ok(None);
        };
        digest.update(stamp.len().to_le_bytes());
        digest.update(stamp.as_bytes());
    }
    Ok(Some(format!("{:x}", digest.finalize())))
}

/// Request text and its parallel chunk ordinal list.
#[derive(Default)]
struct EmbeddingBatch {
    ids: Vec<i64>,
    texts: Vec<String>,
}

/// Move inputs into requests bounded by item count and estimated maximum tokens.
fn batches(inputs: Vec<(i64, String)>, limit: usize) -> Vec<EmbeddingBatch> {
    let mut result = Vec::new();
    let mut batch = EmbeddingBatch::default();
    let mut bytes = 0;
    for (id, input) in inputs {
        let size = input.len().min(4096);
        if batch.ids.len() >= limit || bytes + size > 280_000 {
            result.push(std::mem::take(&mut batch));
            bytes = 0;
        }
        batch.ids.push(id);
        batch.texts.push(input);
        bytes += size;
    }
    if !batch.ids.is_empty() {
        result.push(batch);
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
    inputs: Vec<(i64, String)>,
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
    let mut batches = batches(inputs, batch_size);
    let mut tally = (0, 0);
    let mut output = BufWriter::new(file);
    if !batches.is_empty() {
        let EmbeddingBatch { ids: first, texts } = batches.remove(0);
        let initial = client.embed(&texts);
        drop(texts);
        match initial {
            Ok(initial) => {
                spool_batch(
                    &mut output,
                    &first,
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
                            batches
                                .into_par_iter()
                                .for_each(|EmbeddingBatch { ids, texts }| {
                                    if !cancel.load(Ordering::Relaxed)
                                        && !failed.load(Ordering::Relaxed)
                                    {
                                        let result = client.embed(&texts);
                                        drop(texts);
                                        if result.is_err() {
                                            failed.store(true, Ordering::Relaxed);
                                        }
                                        if send.send((ids, result)).is_err() {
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
                                    &batch,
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
    ids: &[i64],
    response: agent_memory_core::embedding::Embeddings,
    dimensions: usize,
    tally: &mut (usize, u64),
) -> Result<()> {
    ensure!(
        response.vectors.len() == ids.len()
            && response.vectors.iter().all(|v| v.len() == dimensions),
        "embedding response changed during build"
    );
    for (id, vector) in ids.iter().zip(response.vectors) {
        out.write_all(&id.to_le_bytes())?;
        let bytes: Vec<_> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
        out.write_all(&bytes)?;
    }
    tally.0 += ids.len();
    tally.1 += response.tokens;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mismatched notes store is left alone. A prior notes projection prevents
    /// publication, but a fresh code-only index can still be published.
    #[test]
    fn spaces_v1_build_workspace_binding() -> Result<()> {
        let temp = tempfile::tempdir()?;
        crate::config::init(
            Some(temp.path()),
            None,
            crate::config::InitOptions {
                name: Some("original"),
                ..crate::config::InitOptions::default()
            },
        )?;
        let mut workspace = crate::config::discover(Some(temp.path()), None, None)?;
        let redactor = Redactor::with_key(None)?;
        let limits = notes::Limits::default();
        let author = notes::Author::cli(1000);
        {
            let mut store = notes::open_writable(&notes::path_for(&workspace.db))?;
            let context = notes::write::Context {
                redactor: &redactor,
                index: None,
                limits: &limits,
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            };
            let tx = notes::write::begin(&mut store)?;
            notes::write::add(
                &tx,
                &context,
                &author,
                &notes::write::Draft {
                    category: "fact".into(),
                    title: "Bound note".into(),
                    body: "This note belongs to its original workspace.".into(),
                    ..Default::default()
                },
            )?;
            tx.commit()?;
            let response = notes::spaces_v1::execute(
                &mut store,
                &context,
                &author,
                "memory_v1_capabilities",
                serde_json::json!({"workspace":"original"}),
            );
            ensure!(response.ok(), "{response:?}");
        }
        let provider = Provider {
            base_url: "https://example.invalid".into(),
            host: "example.invalid".into(),
            model: "synthetic".into(),
            dimensions: 1,
        };
        let build = |workspace: &Workspace| {
            build(
                workspace,
                &redactor,
                &provider,
                None,
                &[],
                Options {
                    preserve_vectors: false,
                    progress: None,
                    notes: &limits,
                },
            )
        };
        build(&workspace)?;
        let index = store::readable(&workspace.db)?;
        let previous = store::meta(&index, "last_build")?.context("missing initial build")?;
        assert!(ensure_code_only_index(&workspace.db).is_err());
        workspace.name = "renamed".into();
        let error = build(&workspace)
            .err()
            .context("unexpectedly published renamed index")?;
        assert!(
            error
                .to_string()
                .contains("cannot publish an index for a different notes workspace")
        );
        assert_eq!(
            store::meta(&index, "last_build")?.as_deref(),
            Some(previous.as_str())
        );
        drop(index);

        workspace.db.set_file_name("clean-index.sqlite");
        let report = build(&workspace)?;
        assert_eq!(report.workspace, "renamed");
        ensure_code_only_index(&workspace.db)?;
        assert!(
            crate::registration::verify_notes_workspace(&notes::path_for(&workspace.db), "renamed")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn legacy_coverage_suppresses_only_exact_git_bytes_and_restores_files() -> Result<()> {
        use crate::legacy_coverage::record_legacy;
        use agent_memory_core::{classify::FileKind, notes::write, source::SnapshotFile};
        use std::sync::atomic::{AtomicBool, Ordering};

        const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const OVERLAY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const BODY: &str = "# Decision\n\nUse the selected build profile.\n";

        struct Documents<'a>(&'a AtomicBool);
        impl SourcePlugin for Documents<'_> {
            fn stamp(&self) -> Result<Option<String>> {
                // Simulate a source change to trigger a refresh after the old
                // covered blob becomes unavailable.
                Ok(Some(format!(
                    "immutable documents {}",
                    self.0.load(Ordering::Relaxed)
                )))
            }

            fn collect(&self, _: &Redactor) -> Result<SourceBatch> {
                let file = |repo: &str, rev: &str, path: &str| SnapshotFile {
                    repo: repo.into(),
                    rev: rev.into(),
                    path: path.into(),
                    kind: FileKind::Doc,
                    body: BODY.into(),
                };
                let files = vec![
                    file("repo", BASE, "plan.md"),
                    file("repo", OVERLAY, "plan.md"),
                    file("repo", BASE, "copied.md"),
                    file("other", BASE, "plan.md"),
                ];
                let raw_source_digests = files
                    .iter()
                    .filter(|f| {
                        !(f.repo == "repo" && f.rev == BASE && self.0.load(Ordering::Relaxed))
                    })
                    .map(|f| {
                        let reference = FileRef {
                            repo: &f.repo,
                            rev: &f.rev,
                            path: &f.path,
                            lines: None,
                            part: None,
                        }
                        .to_string();
                        let mut raw = BODY.as_bytes().to_vec();
                        if f.rev == OVERLAY {
                            raw.push(b'\n');
                        }
                        (reference, format!("{:x}", Sha256::digest(&raw)))
                    })
                    .collect();
                Ok(SourceBatch {
                    files,
                    raw_source_digests,
                    revisions: BTreeMap::from([
                        ("repo".into(), vec![BASE.into(), OVERLAY.into()]),
                        ("other".into(), vec![BASE.into()]),
                    ]),
                    ..SourceBatch::default()
                })
            }
        }

        let temp = tempfile::tempdir()?;
        crate::config::init(
            Some(temp.path()),
            None,
            crate::config::InitOptions {
                name: Some("coverage"),
                ..crate::config::InitOptions::default()
            },
        )?;
        let workspace = crate::config::discover(Some(temp.path()), None, None)?;
        let note_path = notes::path_for(&workspace.db);
        let mut conn = notes::open_writable(&note_path)?;
        let redactor = Redactor::with_key(None)?;
        let limits = notes::Limits::default();
        let ctx = write::Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        let author = notes::Author::cli(1000);
        let tx = write::begin(&mut conn)?;
        let added = write::add(
            &tx,
            &ctx,
            &author,
            &write::Draft {
                category: "fact".into(),
                title: "Selected build profile".into(),
                body: BODY.into(),
                ..write::Draft::default()
            },
        )?;
        tx.commit()?;
        let provider = Provider {
            base_url: "https://example.invalid".into(),
            host: "example.invalid".into(),
            model: "synthetic".into(),
            dimensions: 1,
        };
        let missing_digest = AtomicBool::new(false);
        let sources: Vec<Box<dyn SourcePlugin + '_>> = vec![Box::new(Documents(&missing_digest))];
        let rebuild = || {
            build(
                &workspace,
                &redactor,
                &provider,
                None,
                &sources,
                Options {
                    preserve_vectors: false,
                    progress: None,
                    notes: &limits,
                },
            )
        };
        rebuild()?;
        // Older releases wrote this ledger after a verified Markdown migration.
        record_legacy(
            &conn,
            "repo",
            "plan.md",
            &format!("{:x}", Sha256::digest(BODY.as_bytes())),
            &[(added.id, added.revision)],
        )?;
        let index = store::readable(&workspace.db)?;
        let stale = || needs_refresh(&index, &workspace, &provider, false, &sources, true);
        let searchable = |repo, rev, path| -> Result<bool> {
            Ok(index.query_row(
                "SELECT EXISTS(SELECT 1 FROM chunks WHERE repo=? AND rev=? AND path=?)",
                rusqlite::params![repo, rev, path],
                |row| row.get(0),
            )?)
        };
        assert!(stale()?);
        assert!(coverage_needs_refresh(&index, &workspace, true)?);
        rebuild()?;
        assert!(!stale()?);
        assert!(!searchable("repo", BASE, "plan.md")?);
        assert!(searchable("repo", OVERLAY, "plan.md")?);
        assert!(searchable("repo", BASE, "copied.md")?);
        assert!(searchable("other", BASE, "plan.md")?);
        let retained: bool = index.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_files WHERE repo='repo' AND rev=? AND path='plan.md')",
            [BASE],
            |row| row.get(0),
        )?;
        assert!(retained);

        missing_digest.store(true, Ordering::Relaxed);
        rebuild()?;
        assert!(searchable("repo", BASE, "plan.md")?);
        assert!(stale()?);
        missing_digest.store(false, Ordering::Relaxed);
        rebuild()?;
        assert!(!searchable("repo", BASE, "plan.md")?);

        drop(conn);
        let hidden = note_path.with_extension("hidden");
        fs::rename(&note_path, &hidden)?;
        assert!(stale()?);
        rebuild()?;
        assert!(searchable("repo", BASE, "plan.md")?);
        fs::rename(hidden, &note_path)?;
        assert!(stale()?);
        rebuild()?;
        assert!(!searchable("repo", BASE, "plan.md")?);

        let mut conn = notes::open_writable(&note_path)?;
        let tx = write::begin(&mut conn)?;
        write::update(
            &tx,
            &ctx,
            &author,
            added.id,
            &write::Change {
                body: Some("The revised note supersedes the original wording.".into()),
                ..write::Change::default()
            },
        )?;
        tx.commit()?;
        assert!(stale()?);
        assert!(coverage_needs_refresh(&index, &workspace, true)?);
        rebuild()?;
        assert!(searchable("repo", BASE, "plan.md")?);
        Ok(())
    }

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
