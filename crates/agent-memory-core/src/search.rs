//! Hybrid FTS5 and in-memory cosine search with a bounded query embedding cache.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use anyhow::{Result, ensure};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::{
    chunk::prefix,
    embedding::{Embedder, Fingerprint, from_blob},
    packed::{self, Quantized},
    query_cache::QueryCache,
    redact::Redactor,
    reference::Labels,
    store::{self, Hit},
};

const RRF_OFFSET: f64 = 60.0;
const CACHE_SIZE: usize = 128;

/// A ranked seed with its fused score and index record.
#[derive(Debug, Serialize)]
pub struct RankedHit {
    /// Exact fusion score with bounded evidence preferences.
    pub score: f64,
    #[serde(flatten)]
    /// The corresponding stored text and reference.
    pub hit: Hit,
    /// Indexed role used for production-first queries.
    pub role: String,
    /// Graph node kind when this chunk has a mapped node.
    pub kind: Option<String>,
    /// Evidence classification on a source span.
    pub tag: Option<String>,
    /// Parent reference for an embedded source span or attached documentation.
    pub parent: Option<String>,
    /// Configured branch snapshots containing the same matched content.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also_in: Vec<String>,
}

/// Keep the normalized f32 query alongside its compact search projection.
struct QueryVector {
    exact: Vec<f32>,
    compact: Quantized,
}

impl QueryVector {
    /// Normalize the live f32 input and prepare its integer projection.
    fn new(mut vector: Vec<f32>) -> Result<Self> {
        let norm = vector
            .iter()
            .map(|&f| f64::from(f) * f64::from(f))
            .sum::<f64>()
            .sqrt();
        ensure!(norm.is_finite() && norm > 0.0, "invalid embedding norm");
        for value in &mut vector {
            *value = (f64::from(*value) / norm) as f32;
        }
        let compact = Quantized::new(&vector)?;
        Ok(Self {
            exact: vector,
            compact,
        })
    }
}

/// Vector rows pinned to the same SQLite read snapshot used for lexical queries.
#[derive(Default)]
struct Vectors {
    ids: Vec<i64>,
    matrix: Vec<i8>,
    exact: Vec<f32>,
    scales: Vec<f32>,
    dimensions: usize,
    model_id: String,
}

impl Vectors {
    /// Decode and normalize the model's vector matrix once for a search session.
    fn load(conn: &Connection, fingerprint: &Fingerprint) -> Result<Self> {
        let mut query = conn.prepare(
            "SELECT chunk_id, vector FROM embeddings WHERE model_id=? ORDER BY chunk_id",
        )?;
        let model_id = fingerprint.model_id()?;
        let mut rows = query.query([&model_id])?;
        let mut index = Self {
            dimensions: fingerprint.provider.dimensions,
            model_id: model_id.clone(),
            ..Self::default()
        };
        let schema: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            let blob = row.get_ref(1)?.as_blob()?;
            // Keep a legacy read-only f32 index exact until its next writable build.
            if schema < 6 {
                let mut values = from_blob(blob)?;
                ensure!(
                    values.len() == index.dimensions,
                    "inconsistent legacy vector dimensions"
                );
                let inverse = 1.0
                    / values
                        .iter()
                        .map(|&v| f64::from(v) * f64::from(v))
                        .sum::<f64>()
                        .sqrt();
                for value in &mut values {
                    *value = (f64::from(*value) * inverse) as f32;
                }
                index.exact.extend(values);
                index.ids.push(id);
                continue;
            }
            let (scale, values) = if blob.len() == 4 * index.dimensions {
                let quantized = Quantized::new(&from_blob(blob)?)?;
                let scale = quantized.inverse_norm;
                index.matrix.extend(quantized.values);
                (scale, None)
            } else {
                let (scale, bytes) = packed::layout(blob, index.dimensions)?;
                (scale, Some(bytes))
            };
            index.ids.push(id);
            index.scales.push(scale);
            if let Some(bytes) = values {
                index.matrix.extend(bytes.iter().map(|&value| value as i8));
            }
        }
        Ok(index)
    }

    /// Rank candidate IDs by cosine similarity, with deterministic ties.
    fn score(&self, index: usize, query: &QueryVector) -> f32 {
        let begin = index * self.dimensions;
        let end = begin + self.dimensions;
        if self.exact.is_empty() {
            packed::dot(&self.matrix[begin..end], &query.compact.values) as f32
                * self.scales[index]
                * query.compact.inverse_norm
        } else {
            self.exact[begin..end]
                .iter()
                .zip(&query.exact)
                .map(|(a, b)| a * b)
                .sum()
        }
    }

    /// Rank candidate IDs by cosine similarity, with deterministic ties.
    fn cosine(&self, query: &QueryVector, limit: usize) -> Vec<i64> {
        let scores = |(i, &id)| (id, self.score(i, query));
        let mut scores: Vec<_> = if self.ids.len() * self.dimensions >= 12_000_000 {
            self.ids
                .par_iter()
                .with_min_len(4096)
                .enumerate()
                .map(scores)
                .collect()
        } else {
            self.ids.iter().enumerate().map(scores).collect()
        };
        let order = |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        if scores.len() > limit {
            scores.select_nth_unstable_by(limit, order);
            scores.truncate(limit);
        }
        scores.sort_unstable_by(order);
        scores.into_iter().map(|(id, _)| id).collect()
    }
}

type SeedDetails = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// A search session reuses model vectors and successful embeddings between queries.
pub struct Search<'a> {
    conn: &'a Connection,
    embedder: Option<&'a dyn Embedder>,
    vectors: Vectors,
    cache: VecDeque<(String, QueryVector)>,
    persistent: Option<&'a QueryCache>,
    degraded: bool,
    verification_failed: bool,
    graph: crate::graph::Neighborhoods,
    embedding_ms: Option<f64>,
    redactor: &'a Redactor,
    labels: Labels,
}

impl<'a> Search<'a> {
    /// Open against a pinned SQLite snapshot and pre-load only the active model.
    pub fn new(
        conn: &'a Connection,
        embedder: Option<&'a dyn Embedder>,
        redactor: &'a Redactor,
    ) -> Result<Self> {
        Self::with_query_cache(conn, embedder, redactor, None)
    }

    /// Share a workspace's durable verified embeddings across resident readers.
    pub fn with_query_cache(
        conn: &'a Connection,
        embedder: Option<&'a dyn Embedder>,
        redactor: &'a Redactor,
        persistent: Option<&'a QueryCache>,
    ) -> Result<Self> {
        let mut verification_failed = false;
        let vectors = match embedder
            .map(|client| verified_vectors(conn, client))
            .transpose()
        {
            Ok(Some(vectors)) => vectors,
            Ok(None) => Vectors::default(),
            Err(error) => {
                eprintln!(
                    "vector search disabled for this workspace: {error:#}; run agent-memory build with the intended provider to rebuild"
                );
                verification_failed = true;
                Vectors::default()
            }
        };
        Ok(Self {
            conn,
            embedder,
            vectors,
            cache: VecDeque::new(),
            persistent,
            degraded: false,
            verification_failed,
            graph: crate::graph::Neighborhoods::default(),
            embedding_ms: None,
            redactor,
            labels: Labels::from_snapshot(conn)?,
        })
    }

    /// Return the top fused seeds, with lexical ranking when query encoding fails.
    pub fn query(&mut self, text: &str, limit: usize) -> Result<Vec<RankedHit>> {
        self.query_with_graph(text, limit, false)
    }

    /// Overlap exact neighborhood preparation with provider encoding for unseen questions.
    pub fn query_with_graph(
        &mut self,
        text: &str,
        limit: usize,
        expand: bool,
    ) -> Result<Vec<RankedHit>> {
        self.embedding_ms = None;
        let redacted = self.redactor.text(text);
        let text = prefix(redacted.trim(), 4096);
        ensure!(!text.is_empty(), "search query must be nonempty");
        let candidates = (limit * 4).clamp(64, 400);
        let lexical = || store::lexical(self.conn, &expression(text), candidates);
        let mut lexical_result = None;
        self.degraded = self.verification_failed;
        let semantic = if let Some(client) = self.embedder.filter(|_| !self.vectors.ids.is_empty())
        {
            let vector =
                if let Some(position) = self.cache.iter().position(|(query, _)| query == text) {
                    if let Some(entry) = self.cache.remove(position) {
                        self.cache.push_back(entry);
                    }
                    Ok(None)
                } else {
                    let durable = self.persistent.and_then(|cache| {
                        cache
                            .get(&self.vectors.model_id, text, self.vectors.dimensions)
                            .ok()
                            .flatten()
                    });
                    let vector = if let Some(vector) = durable {
                        Ok(vector)
                    } else {
                        let (result, elapsed) = std::thread::scope(|scope| {
                            let query = scope.spawn(|| {
                                let started = std::time::Instant::now();
                                let vector = encode(client, text, self.vectors.dimensions);
                                (vector, started.elapsed().as_secs_f64() * 1000.0)
                            });
                            lexical_result = Some(lexical());
                            if expand
                                && !query.is_finished()
                                && let Some(Ok(ids)) = &lexical_result
                            {
                                let _ = self.graph.warm(self.conn, ids);
                            }
                            query
                                .join()
                                .map_err(|_| anyhow::anyhow!("query embedding worker panicked"))
                        })?;
                        self.embedding_ms = Some(elapsed);
                        if let Ok(vector) = &result
                            && let Some(cache) = self.persistent
                        {
                            let _ = cache.put(&self.vectors.model_id, text, vector);
                        }
                        result
                    };
                    vector.and_then(QueryVector::new).map(Some)
                };
            match vector {
                Ok(new) => {
                    if let Some(vector) = new {
                        if self.cache.len() == CACHE_SIZE {
                            self.cache.pop_front();
                        }
                        self.cache.push_back((text.to_owned(), vector));
                    }
                    self.cache.back().map_or_else(Vec::new, |(_, vector)| {
                        self.vectors.cosine(vector, candidates)
                    })
                }
                Err(error) => {
                    eprintln!(
                        "using lexical search for this request: query embedding failed: {error:#}"
                    );
                    self.degraded = true;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let lexical = lexical_result.unwrap_or_else(lexical)?;
        let rationale = rationale_query(text);
        let prefer_code = !rationale && code_query(text);
        let prefer_data = prefer_code && data_flow_query(text);
        let named = query_repos(text, &self.labels);
        let explicit = text.contains(['`', '_']) || text.contains("::");
        let semantic_weight =
            if !explicit && text.trim_start().to_ascii_lowercase().starts_with("if ") {
                1.3
            } else {
                1.0
            };
        let mut ranked = Vec::new();
        for (id, score) in rrf(&lexical, &semantic, semantic_weight) {
            let (mut id, mut also_in) = self.canonical(id)?;
            let (role, mut kind, tag, mut parent, owner) = self.details(id)?;
            let alias = if let Some(owner) = owner {
                let (canonical, copies) = self.canonical(owner)?;
                if prefer_code && kind.as_deref() == Some("doc comment") {
                    id = canonical;
                    also_in = copies;
                    kind = Some("symbol".into());
                    parent = None;
                }
                canonical
            } else {
                id
            };
            let hit = store::by_id(self.conn, id)?;
            let file = crate::reference::FileRef::parse(&hit.reference).ok();
            let styles = file
                .as_ref()
                .is_some_and(|file| file.path.ends_with(".css") || file.path.ends_with(".scss"));
            let repo = hit.reference.split_once('@').map(|(repo, _)| repo);
            let mut score = score;
            if repo.is_some_and(|repo| named.contains(repo)) {
                score *= 1.12;
            }
            if !rationale && role == "orchestrator" {
                score *= 1.10;
            }
            if rationale {
                score *= match role.as_str() {
                    "orchestrator" => 2.4,
                    "decision" | "proposal" | "leader" => 1.65,
                    "brief" | "agent" | "member" | "vote" => 1.3,
                    "doc" => 1.32,
                    "report" => 0.85,
                    _ => 1.0,
                };
            }
            if prefer_code
                && file
                    .as_ref()
                    .and_then(|file| file.lines)
                    .is_some_and(|lines| lines.last - lines.first < 2)
                && hit.body.trim().len() < 120
                && kind.as_deref() != Some("source span")
            {
                score *= 0.81;
            }
            let priority = match (prefer_code, role.as_str(), styles && prefer_data) {
                (true, "production", false) => 0,
                (true, "test", _) => 3,
                (true, "production", true) => 2,
                _ => 1,
            };
            ranked.push((
                priority,
                alias,
                RankedHit {
                    score,
                    hit,
                    role,
                    kind,
                    tag,
                    parent,
                    also_in,
                },
            ));
        }
        let comparator = |a: &(usize, i64, RankedHit), b: &(usize, i64, RankedHit)| {
            a.0.cmp(&b.0).then_with(|| b.2.score.total_cmp(&a.2.score))
        };
        ranked.sort_by(comparator);
        let mut seen = BTreeSet::new();
        ranked.retain(|row| seen.insert(row.1));
        if !explicit {
            promote_supported_file(&mut ranked, prefer_code);
        }
        if prefer_code && !explicit {
            refine_file_slots(&mut ranked, &redacted, limit);
        }
        Ok(ranked.into_iter().take(limit).map(|row| row.2).collect())
    }

    /// Prefer the origin/main copy of a byte-identical excerpt. The indexed embedding
    /// prefix narrows lookup, while full text and title equality prove equivalence.
    fn canonical(&self, id: i64) -> Result<(i64, Vec<String>)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.id,d.repo,d.rev FROM chunks c CROSS JOIN chunks d
             WHERE c.id=? AND d.input_digest=c.input_digest AND d.repo=c.repo AND d.path=c.path
                AND d.title=c.title AND d.body=c.body AND d.source=c.source AND d.role=c.role
             ORDER BY d.id",
        )?;
        let rows = stmt
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut revisions = BTreeSet::new();
        if rows.iter().any(|(_, _, rev)| !revisions.insert(rev)) {
            return Ok((id, Vec::new()));
        }
        let Some(main) = rows
            .iter()
            .find(|(_, repo, rev)| self.labels.is_primary(repo, rev))
            .or_else(|| rows.first())
        else {
            return Ok((id, Vec::new()));
        };
        let mut also_in = BTreeSet::new();
        for (_, repo, rev) in &rows {
            if rev != &main.2 && !self.labels.is_primary(repo, rev) {
                also_in.insert(self.labels.worktree(repo, rev));
            }
        }
        Ok((main.0, also_in.into_iter().collect()))
    }

    /// Share a symbol's seed slot among its declaration, doc comments, and evidence spans.
    fn details(&self, id: i64) -> Result<SeedDetails> {
        let mut role=self.conn.prepare_cached(
            "SELECT CASE WHEN rcd.kind LIKE 'conversation-%' THEN substr(rcd.kind,14) ELSE c.role END,n.kind,n.symbol_key,p.ref,
              (SELECT min(chunk_id) FROM chunk_nodes r WHERE r.node_id=CASE WHEN n.kind IN ('commit','agent report','pool record') THEN n.id ELSE p.id END)
             FROM chunks c LEFT JOIN source_records rcd ON rcd.id=c.record_id LEFT JOIN chunk_nodes j ON c.id=j.chunk_id LEFT JOIN nodes n ON j.node_id=n.id
             LEFT JOIN edges e ON e.src=n.id AND ((n.kind='doc comment' AND e.type='documents') OR e.type='part_of')
             LEFT JOIN nodes p ON p.id=e.dst AND p.kind='symbol'
             WHERE c.id=? ORDER BY p.id IS NULL LIMIT 1")?;
        let value = role
            .query_row([id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .optional()?;
        value.ok_or_else(|| anyhow::anyhow!("ranked chunk is missing"))
    }

    /// Render results after retrieval has used the exact internal refs.
    pub fn labels(&self) -> &Labels {
        &self.labels
    }
    /// Trace preserved ranked seeds without reranking them or calling the embedding provider.
    pub fn chains(&self, text: &str, seeds: &[RankedHit]) -> Result<Vec<crate::graph::Chain>> {
        self.chains_with_related(text, seeds, &[])
    }

    /// Consider additional reachable evidence as starting points without changing search seeds.
    pub fn chains_with_related(
        &self,
        text: &str,
        seeds: &[RankedHit],
        related: &[crate::graph::Related],
    ) -> Result<Vec<crate::graph::Chain>> {
        let mut refs: Vec<_> = seeds
            .iter()
            .map(|seed| seed.parent.as_deref().unwrap_or(&seed.hit.reference))
            .collect();
        refs.extend(
            related
                .iter()
                .filter(|row| {
                    matches!(
                        row.edge.trim_start_matches('←').split(' ').next(),
                        Some("serves" | "calls" | "translates" | "implements")
                    )
                })
                .take(5)
                .map(|row| row.reference.as_str()),
        );
        let redacted = self.redactor.text(text);
        let query = prefix(redacted.trim(), 4096);
        let vector = self
            .cache
            .iter()
            .find(|(text, _)| text == query)
            .map(|(_, vector)| vector);
        crate::graph::trace_ranked(
            self.conn,
            &refs,
            query,
            4,
            |id| {
                let vector = vector?;
                let index = self.vectors.ids.binary_search(&id).ok()?;
                Some(f64::from(self.vectors.score(index, vector)))
            },
            Some(&self.graph),
        )
    }

    /// Expand preserved seeds without requesting a second query embedding.
    pub fn related(
        &self,
        text: &str,
        seeds: &[RankedHit],
        limit: usize,
    ) -> Result<Vec<crate::graph::Related>> {
        let redacted = self.redactor.text(text);
        let query = prefix(redacted.trim(), 4096);
        let vector = self
            .cache
            .iter()
            .find(|(text, _)| text == query)
            .map(|(_, vector)| vector);
        crate::graph::related_cached(
            self.conn,
            seeds,
            query,
            limit,
            |id| {
                let vector = vector?;
                let idx = self.vectors.ids.binary_search(&id).ok()?;
                Some(f64::from(self.vectors.score(idx, vector)))
            },
            Some(&self.graph),
        )
    }

    /// Wall time of the last uncached embedding request, including provider time and response decoding.
    pub fn embedding_ms(&self) -> Option<f64> {
        self.embedding_ms
    }

    /// Identify a temporary provider failure so the resident can avoid caching the degraded response.
    pub fn degraded(&self) -> bool {
        self.degraded
    }
}

/// Obtain one provider vector without holding the index connection on the worker thread.
fn encode(client: &dyn Embedder, text: &str, dimensions: usize) -> Result<Vec<f32>> {
    let mut response = client.embed(&[text.to_owned()])?;
    ensure!(
        response.vectors.len() == 1,
        "query embedding returned an unexpected number of vectors"
    );
    let vector = response
        .vectors
        .pop()
        .ok_or_else(|| anyhow::anyhow!("empty query embedding response"))?;
    ensure!(
        vector.len() == dimensions,
        "query embedding dimensions do not match index"
    );
    crate::embedding::validate(&vector)?;
    Ok(vector)
}

/// Validate the stored identity before sending a fixed probe, then verify drift and load its tagged rows.
fn verified_vectors(conn: &Connection, client: &dyn Embedder) -> Result<Vectors> {
    let identity = store::meta(conn, "embedding_provider")?
        .ok_or_else(|| anyhow::anyhow!("index has no embedding provider metadata"))?;
    let identity: crate::embedding::Provider = serde_json::from_str(&identity)?;
    ensure!(
        &identity == client.provider(),
        "provider, model, or dimensions differ from the index"
    );
    let Some(stored) = store::meta(conn, "embedding_fingerprint")? else {
        return Ok(Vectors::default());
    };
    let stored: Fingerprint = serde_json::from_str(&stored)?;
    ensure!(
        stored.provider == identity,
        "stored embedding metadata is inconsistent"
    );
    // Disk scan and model verification are independent. Never return the matrix if the probe fails.
    std::thread::scope(|scope| {
        let probe = scope.spawn(|| Fingerprint::sample(client));
        let vectors = Vectors::load(conn, &stored);
        let (observed, _) = probe
            .join()
            .map_err(|_| anyhow::anyhow!("embedding probe panicked"))??;
        ensure!(
            stored.matches(&observed),
            "embedding probe fingerprint does not match the index (cosine below 0.999)"
        );
        vectors
    })
}

/// Promote a concentrated source window only within existing slots for the
/// same file and role. Repository and file discovery order stays intact.
fn refine_file_slots(ranked: &mut [(usize, i64, RankedHit)], question: &str, limit: usize) {
    let topics: BTreeSet<_> = question
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.len() >= 4)
        .map(str::to_ascii_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "where"
                    | "which"
                    | "what"
                    | "does"
                    | "when"
                    | "from"
                    | "with"
                    | "then"
                    | "would"
                    | "this"
                    | "that"
                    | "into"
                    | "have"
                    | "call"
            )
        })
        .collect();
    if topics.len() < 2 {
        return;
    }
    let focus = |hit: &RankedHit| {
        let lines: Vec<_> = hit
            .hit
            .body
            .lines()
            .take(96)
            .map(str::to_ascii_lowercase)
            .collect();
        lines
            .chunks(4)
            .map(|block| {
                topics
                    .iter()
                    .filter(|term| block.iter().any(|line| line.contains(term.as_str())))
                    .count()
            })
            .max()
            .unwrap_or(0)
    };
    let cap = ranked.len().min(limit.max(10)).min(24);
    for leader in 1..cap {
        let row = &ranked[leader];
        let Ok(file) = crate::reference::FileRef::parse(&row.2.hit.reference) else {
            continue;
        };
        let base = focus(&row.2);
        let mut best = (leader, base);
        for (at, candidate) in ranked.iter().enumerate().take(cap).skip(leader + 1) {
            if candidate.0 != row.0 || candidate.2.score < row.2.score * 0.72 {
                continue;
            }
            let Ok(other) = crate::reference::FileRef::parse(&candidate.2.hit.reference) else {
                continue;
            };
            if (other.repo, other.rev, other.path) != (file.repo, file.rev, file.path) {
                continue;
            }
            let score = focus(&candidate.2);
            if score >= base + 2 && score > best.1 {
                best = (at, score);
            }
        }
        ranked.swap(leader, best.0);
    }
}

/// Choose a corroborated lead while keeping the remaining fused evidence in order.
fn promote_supported_file(ranked: &mut [(usize, i64, RankedHit)], implementation: bool) {
    let identity = |reference: &str| {
        crate::reference::FileRef::parse(reference)
            .ok()
            .map(|file| (file.repo.to_owned(), file.path.to_owned()))
    };
    let mut support = HashMap::<(String, String), (usize, f64)>::new();
    for (rank, (_, _, hit)) in ranked.iter().take(10).enumerate() {
        let Some(file) = identity(&hit.hit.reference) else {
            continue;
        };
        let entry = support.entry(file).or_default();
        if (1..=3).contains(&entry.0) {
            entry.1 += 1.0 / ((rank + 1) as f64).powf(0.7);
        }
        entry.0 += 1;
    }
    let Some(priority) = ranked.first().map(|row| row.0) else {
        return;
    };
    let mut best = None::<(usize, f64)>;
    for (index, (_, _, hit)) in ranked
        .iter()
        .take_while(|row| row.0 == priority)
        .enumerate()
    {
        let corroboration = identity(&hit.hit.reference)
            .and_then(|file| support.get(&file))
            .map_or(0.0, |entry| 0.007 * entry.1);
        let executable = implementation
            && (hit.hit.title.ends_with("(function)") || hit.hit.title.ends_with("(method)"));
        let score = hit.score + corroboration + if executable { 0.001 } else { 0.0 };
        if best.is_none_or(|(_, current)| score > current) {
            best = Some((index, score));
        }
    }
    if let Some((index, score)) = best {
        ranked[index].2.score = score;
        ranked[..=index].rotate_right(1);
    }
}

/// Recognize explicit project names without treating ordinary lower-case verbs as repositories.
fn query_repos<'a>(question: &str, labels: &'a Labels) -> BTreeSet<&'a str> {
    let literal = question.to_ascii_lowercase();
    let proper: BTreeSet<_> = question
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().next().is_some_and(char::is_uppercase))
        .map(str::to_ascii_lowercase)
        .collect();
    labels
        .repositories()
        .filter(|repo| {
            let short = repo.strip_prefix("agent-").unwrap_or(repo);
            literal
                .split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
                .any(|word| word == *repo)
                || proper.contains(short)
        })
        .collect()
}

/// Recognize implementation questions without demoting tests in explicit test searches.
fn code_query(question: &str) -> bool {
    let q = question.to_lowercase();
    if q.starts_with("why ")
        || q.split(|ch: char| !ch.is_alphanumeric())
            .any(|token| matches!(token, "test" | "tests" | "fixture" | "fixtures"))
    {
        return false;
    }
    [
        "where does ",
        "where do ",
        "how does ",
        "how do ",
        "which code ",
        "where is ",
        "when ",
        "if ",
        "after ",
        "what ",
    ]
    .iter()
    .any(|stem| q.starts_with(stem))
        || q.contains("::")
        || [".rs", ".tsx", ".py", ".ts"]
            .iter()
            .any(|token| q.contains(token))
        || [
            "function",
            "method",
            "handler",
            "calls",
            "imports",
            "dispatch",
            "resolv",
            "validat",
            "pars",
            "verif",
            "returns",
            "implementation",
        ]
        .iter()
        .any(|word| q.contains(word))
}

/// Distinguish an input or value-flow lookup from a visual styling lookup.
fn data_flow_query(question: &str) -> bool {
    let words: BTreeSet<_> = question
        .split(|ch: char| !ch.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .collect();
    [
        "get",
        "read",
        "load",
        "fetch",
        "derive",
        "calculate",
        "receive",
        "decode",
        "normalize",
        "populate",
        "select",
    ]
    .iter()
    .any(|term| words.contains(*term))
        && ![
            "css", "style", "styles", "layout", "color", "selector", "font",
        ]
        .iter()
        .any(|term| words.contains(*term))
}

/// Construct quoted, deduplicated OR terms from natural language and identifiers.
fn expression(question: &str) -> String {
    const STOP: &[&str] = &[
        "a", "an", "and", "are", "by", "did", "do", "does", "for", "from", "how", "in", "is", "it",
        "of", "on", "or", "that", "the", "this", "to", "what", "when", "where", "which", "who",
        "with",
    ];
    let terms: BTreeSet<_> = question
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .filter(|word| !STOP.contains(&word.as_str()))
        .take(32)
        .collect();
    terms
        .into_iter()
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Fuse rank lists with equal weight and prefer lexical position for equal scores.
fn rrf(lexical: &[i64], semantic: &[i64], semantic_weight: f64) -> Vec<(i64, f64)> {
    let mut scores = BTreeMap::<i64, f64>::new();
    for (ranking, weight) in [(lexical, 1.0), (semantic, semantic_weight)] {
        for (index, id) in ranking.iter().copied().enumerate() {
            *scores.entry(id).or_insert(0.0) += weight / (RRF_OFFSET + (index + 1) as f64);
        }
    }
    let lexical_rank: BTreeMap<_, _> = lexical
        .iter()
        .enumerate()
        .map(|(rank, id)| (*id, rank))
        .collect();
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_unstable_by(|(a_id, a), (b_id, b)| {
        b.total_cmp(a)
            .then_with(|| {
                lexical_rank
                    .get(a_id)
                    .unwrap_or(&usize::MAX)
                    .cmp(lexical_rank.get(b_id).unwrap_or(&usize::MAX))
            })
            .then(a_id.cmp(b_id))
    });
    ranked
}

/// Recognize questions asking for reasoning or an earlier decision.
pub(crate) fn rationale_query(query: &str) -> bool {
    let lower = query.trim_start().to_ascii_lowercase();
    lower.starts_with("why ")
        || lower.contains("why was ")
        || lower.contains("why did ")
        || lower.contains("decided")
        || lower.contains("decision")
        || lower.contains("rationale")
        || lower.contains("agreed")
        || lower.contains("rejected")
        || lower.contains("trade-off")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::{Origin, chunks},
        embedding::Embeddings,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Verify agreement beats a single first-place hit and ties retain lexical order.
    #[test]
    fn fusion_and_expression() {
        let ranked = rrf(&[8, 3, 5], &[7, 3], 1.0);
        assert_eq!(
            ranked.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [3, 8, 7, 5]
        );
        assert_eq!(
            expression("What is AGENT_RUN? agent RUN"),
            "\"agent\" OR \"run\""
        );
    }

    /// Test encoder that returns a known vector while counting requests.
    struct Fixed {
        calls: AtomicUsize,
        provider: crate::embedding::Provider,
        drift: bool,
    }

    impl Embedder for Fixed {
        fn provider(&self) -> &crate::embedding::Provider {
            &self.provider
        }
        fn batch_size(&self) -> usize {
            1
        }
        fn embed(&self, texts: &[String]) -> Result<Embeddings> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let vector = if self.drift && texts[0] == crate::embedding::PROBE {
                vec![0.0, 3.0]
            } else {
                vec![3.0, 0.0]
            };
            Ok(Embeddings {
                vectors: vec![vector],
                tokens: 1,
            })
        }
    }

    /// Exercise semantic-only retrieval and verify the query vector is reused.
    #[test]
    fn search_caches_vectors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("test.sqlite"))?;
        let mut rows = chunks(Origin::Report { id: "a" }, None, "A", "other");
        rows.extend(chunks(Origin::Report { id: "b" }, None, "B", "different"));
        let client = Fixed {
            calls: AtomicUsize::new(0),
            provider: crate::embedding::Provider {
                base_url: "https://test.invalid/v1".into(),
                host: "test.invalid".into(),
                model: "test".into(),
                dimensions: 2,
            },
            drift: false,
        };
        let probe = Fingerprint {
            provider: client.provider.clone(),
            vector: vec![3.0, 0.0],
        };
        let tx = store::rebuild(&mut conn)?;
        store::set_meta(
            &tx,
            "embedding_provider",
            &serde_json::to_string(&client.provider)?,
        )?;
        store::set_meta(
            &tx,
            "embedding_fingerprint",
            &serde_json::to_string(&probe)?,
        )?;
        store::insert(
            &tx,
            &rows,
            Some((&probe.model_id()?, &[vec![0.0, 10.0], vec![0.5, 0.0]])),
        )?;
        tx.commit()?;
        let redactor = Redactor::with_key(None)?;
        let mut engine = Search::new(&conn, Some(&client), &redactor)?;
        for _ in 0..2 {
            assert_eq!(engine.query("semantic", 1)?[0].hit.reference, "b#1");
        }
        assert_eq!(client.calls.load(Ordering::Relaxed), 2);
        let path = dir.path().join("queries.sqlite");
        {
            let cache = QueryCache::open(&path)?;
            let mut persistent =
                Search::with_query_cache(&conn, Some(&client), &redactor, Some(&cache))?;
            assert_eq!(persistent.query("semantic", 1)?[0].hit.reference, "b#1");
        }
        assert_eq!(client.calls.load(Ordering::Relaxed), 4);
        {
            let cache = QueryCache::open(&path)?;
            let mut restarted =
                Search::with_query_cache(&conn, Some(&client), &redactor, Some(&cache))?;
            assert_eq!(restarted.query(" semantic ", 1)?[0].hit.reference, "b#1");
        }
        assert_eq!(client.calls.load(Ordering::Relaxed), 5);
        let drifted = Fixed {
            drift: true,
            ..client
        };
        let mut fallback = Search::new(&conn, Some(&drifted), &redactor)?;
        assert!(fallback.query("semantic", 1)?.is_empty());
        assert_eq!(fallback.query("different", 1)?[0].hit.reference, "b#1");
        assert_eq!(drifted.calls.load(Ordering::Relaxed), 6);
        Ok(())
    }
}
