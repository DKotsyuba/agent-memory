//! Rebuild a workspace snapshot in a single transaction with optional model vectors.

use std::{
    collections::BTreeMap,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use rayon::prelude::*;
use rusqlite::Transaction;
use serde::Serialize;

use crate::config::Workspace;
use agent_memory_core::{
    archive::{self, RecordSource, RecordState},
    chunk::Chunk,
    embedding::{Embedder, Fingerprint, Provider},
    graph,
    redact::Redactor,
    source::{SourceBatch, SourcePlugin},
    store,
};

const CONCURRENCY: usize = 4;

/// Measurements recorded with the snapshot and reported by build/status.
#[derive(Serialize)]
pub(crate) struct BuildReport {
    pub workspace: String,
    pub built_at_unix: u64,
    pub seconds: f64,
    pub chunks: usize,
    pub sources: BTreeMap<String, usize>,
    pub revisions: BTreeMap<String, Vec<String>>,
    pub reports: usize,
    pub unavailable_reports: usize,
    pub archived_reports: usize,
    pub retired_reports: usize,
    pub imported_reports: usize,
    pub embedding_provider: Provider,
    pub embedded_chunks: usize,
    pub embedding_tokens: u64,
    pub estimated_embedding_usd: Option<f64>,
}

/// Publish a coherent replacement snapshot. Source failures roll back the index update.
pub(crate) fn build(
    workspace: &Workspace,
    redactor: &Redactor,
    provider: &Provider,
    client: Option<&dyn Embedder>,
    plugins: &[Box<dyn SourcePlugin + '_>],
) -> Result<BuildReport> {
    let start = Instant::now();
    let mut store = store::writable(&workspace.db)?;
    let tx = store::rebuild(&mut store)?;
    let mut snapshot = SourceBatch::default();
    let excluded = workspace.excluded_runs()?;
    archive::exclude(&tx, RecordSource::Report, &excluded)?;
    for plugin in plugins {
        let batch = plugin.collect(redactor)?;
        snapshot.chunks.extend(batch.chunks);
        snapshot.files.extend(batch.files);
        snapshot.changes.extend(batch.changes);
        snapshot.revisions.extend(batch.revisions);
        snapshot.reports += batch.reports;
        snapshot.unavailable_reports += batch.unavailable_reports;
        if let Some((source, records)) = batch.records {
            archive::refresh(&tx, source, &records, &excluded)?;
        }
    }
    let archive = archive::all(&tx)?;
    snapshot
        .chunks
        .extend(archive::report_chunks(&tx, &archive)?);
    let bindings = graph::index(&tx, &mut snapshot, crate::registry::LANGUAGES, redactor)?;
    // Source bodies and historical blobs are only needed while compiling the graph.
    snapshot.files.clear();
    snapshot.changes.clear();

    store::set_meta(&tx, "embedding_provider", &serde_json::to_string(provider)?)?;
    store::remove_meta(&tx, "embedding_fingerprint")?;
    let probe = client.and_then(|client| match Fingerprint::sample(client) {
        Ok((probe, tokens)) => Some((client, probe, tokens)),
        Err(error) => {
            eprintln!("using lexical search for this build: embedding probe failed: {error:#}");
            None
        }
    });
    let (embedded, tokens) = match probe {
        Some((client, probe, probe_tokens)) => {
            let model_id = probe.model_id()?;
            let (embedded, tokens) = insert_embedded(&tx, &snapshot.chunks, client, &model_id)?;
            store::set_meta(
                &tx,
                "embedding_fingerprint",
                &serde_json::to_string(&probe)?,
            )?;
            (embedded, tokens + probe_tokens)
        }
        None => {
            store::insert(&tx, &snapshot.chunks, None)?;
            (0, 0)
        }
    };
    bindings.attach(&tx)?;
    let mut sources = BTreeMap::new();
    for row in &snapshot.chunks {
        *sources.entry(row.source.as_str().to_owned()).or_default() += 1;
    }
    let report = BuildReport {
        workspace: workspace.name.clone(),
        built_at_unix: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        seconds: start.elapsed().as_secs_f64(),
        chunks: snapshot.chunks.len(),
        sources,
        revisions: snapshot.revisions,
        reports: snapshot.reports,
        unavailable_reports: snapshot.unavailable_reports,
        archived_reports: archive.len(),
        retired_reports: archive
            .iter()
            .filter(|row| row.record.state == RecordState::Retired)
            .count(),
        imported_reports: archive
            .iter()
            .filter(|row| row.record.state == RecordState::ImportedPrototype)
            .count(),
        embedding_provider: provider.clone(),
        embedded_chunks: embedded,
        embedding_tokens: tokens,
        estimated_embedding_usd: if tokens == 0 {
            Some(0.0)
        } else {
            client.and_then(|client| client.estimated_usd(tokens))
        },
    };
    store::set_meta(&tx, "last_build", &serde_json::to_string(&report)?)?;
    tx.commit()?;
    Ok(report)
}

/// Batch embedding requests and stop requesting new batches after a provider failure.
/// Completed vectors stay available, and every chunk still enters FTS5.
fn insert_embedded(
    tx: &Transaction<'_>,
    chunks: &[Chunk],
    client: &dyn Embedder,
    model_id: &str,
) -> Result<(usize, u64)> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(CONCURRENCY)
        .build()?;
    let mut embedded = 0;
    let mut tokens = 0;
    let mut provider_failed = false;
    // The first request catches missing permissions and other persistent failures
    // without sending a concurrent wave of otherwise identical requests.
    let batch_size = client.batch_size();
    ensure!(
        (1..=2048).contains(&batch_size),
        "provider returned an invalid embedding batch size"
    );
    let first = chunks.len().min(batch_size);
    let groups = [&chunks[..first]]
        .into_iter()
        .chain(chunks[first..].chunks(batch_size * CONCURRENCY));
    for group in groups.filter(|group| !group.is_empty()) {
        if provider_failed {
            store::insert(tx, group, None)?;
            continue;
        }
        let batches: Vec<_> = group.chunks(batch_size).collect();
        let results: Vec<_> = pool.install(|| {
            batches
                .par_iter()
                .map(|batch| {
                    let inputs: Vec<_> = batch
                        .iter()
                        .map(|row| format!("{}\n\n{}", row.title, row.body))
                        .collect();
                    client.embed(&inputs)
                })
                .collect()
        });
        for (batch, result) in batches.into_iter().zip(results) {
            match result {
                Ok(result) => {
                    let width = result.vectors.first().map_or(0, Vec::len);
                    ensure!(
                        width > 0
                            && result.vectors.iter().all(|vector| vector.len() == width)
                            && client.provider().dimensions == width,
                        "embedding dimensions changed during build"
                    );
                    store::insert(tx, batch, Some((model_id, &result.vectors)))?;
                    tokens += result.tokens;
                    embedded += batch.len();
                }
                Err(error) => {
                    if !provider_failed {
                        eprintln!(
                            "using lexical search for remaining unembedded chunks: {error:#}"
                        );
                    }
                    provider_failed = true;
                    store::insert(tx, batch, None)?;
                }
            }
        }
    }
    Ok((embedded, tokens))
}
