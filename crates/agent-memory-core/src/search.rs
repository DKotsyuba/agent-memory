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
/// Lexical candidates considered for each facet.
const FACET_CANDIDATES: usize = 32;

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
    /// Other revisions of the same declaration collapsed into this seed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
}

/// A short subquery that should be represented among the search seeds.
#[derive(Debug, Clone, Default)]
pub struct Facet {
    /// Distinct aspect of the question, such as a component, producer or consumer.
    pub query: String,
    /// Repository expected to hold the facet's evidence.
    pub repo: Option<String>,
    /// Exact identifier expected in the facet's evidence.
    pub symbol: Option<String>,
}

/// Ranked seeds with the seed reserved for each requested facet.
#[derive(Debug, Default)]
pub struct FacetedHits {
    /// Main hybrid seeds followed by facet seeds that were not already represented.
    pub hits: Vec<RankedHit>,
    /// Index into `hits` of each facet's reserved seed, or `None` when nothing matched.
    pub facets: Vec<Option<usize>>,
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
    fresh: crate::notes::read::Fresh,
    max_note_seeds: usize,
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
            fresh: crate::notes::read::Fresh::default(),
            max_note_seeds: 2,
        })
    }

    /// Overlay notes written since the last projection (read-your-writes). Replaces any
    /// earlier overlay; call before each query.
    pub fn set_fresh_notes(&mut self, fresh: crate::notes::read::Fresh) {
        self.fresh = fresh;
    }

    /// Limit note seeds per page unless the query is about notes.
    pub fn set_max_note_seeds(&mut self, limit: usize) {
        self.max_note_seeds = limit;
    }

    /// Ranking metadata of a projected note chunk.
    fn note_meta(&self, id: i64) -> Result<Option<crate::notes::project::NoteMeta>> {
        let body: Option<Option<String>> = self
            .conn
            .prepare_cached(
                "SELECT n.body FROM chunk_nodes j JOIN nodes n ON n.id=j.node_id
                 WHERE j.chunk_id=? AND n.kind LIKE 'note:%' LIMIT 1",
            )?
            .query_row([id], |row| row.get(0))
            .optional()?;
        Ok(body.and_then(|body| crate::notes::project::NoteMeta::parse(body.as_deref())))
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
        Ok(self.retrieve(text, limit, expand, &[])?.0)
    }

    /// Run the hybrid question once and retrieve each facet lexically in the same snapshot
    /// while the query embedding is in flight. Reserve one seed per facet that the main
    /// seeds do not already represent.
    pub fn query_faceted(
        &mut self,
        text: &str,
        facets: &[Facet],
        limit: usize,
        expand: bool,
    ) -> Result<FacetedHits> {
        let facets: Vec<Facet> = facets
            .iter()
            .map(|facet| Facet {
                query: self.redactor.text(&facet.query),
                repo: facet.repo.clone(),
                symbol: facet
                    .symbol
                    .as_deref()
                    .map(|symbol| self.redactor.text(symbol)),
            })
            .collect();
        let expressions: Vec<_> = facets.iter().map(facet_expression).collect();
        let (mut hits, candidates) = self.retrieve(text, limit, expand, &expressions)?;
        let redacted = self.redactor.text(text);
        let question = prefix(redacted.trim(), 4096);
        let prefer_code = !rationale_query(question) && code_query(question);
        let mut reserved = Vec::with_capacity(facets.len());
        for (facet, ids) in facets.iter().zip(&candidates) {
            let terms = facet_terms(&facet.query);
            // A main seed represents the facet only when it is the facet's own best candidate.
            let at = match self.facet_seed(question, facet, &terms, ids, prefer_code)? {
                Some(best) => Some(
                    hits.iter()
                        .position(|seed| same_location(seed, &best))
                        .unwrap_or_else(|| {
                            hits.push(best);
                            hits.len() - 1
                        }),
                ),
                None => hits.iter().position(|hit| represents(facet, &terms, hit)),
            };
            reserved.push(at);
        }
        Ok(FacetedHits {
            hits,
            facets: reserved,
        })
    }

    /// Choose a facet's best lexical candidate, ordered by facet rank, similarity to the whole
    /// question, term coverage and the facet's repository and symbol hints.
    fn facet_seed(
        &self,
        question: &str,
        facet: &Facet,
        terms: &BTreeSet<String>,
        ids: &[i64],
        prefer_code: bool,
    ) -> Result<Option<RankedHit>> {
        let vector = self
            .cache
            .iter()
            .find(|(text, _)| text == question)
            .map(|(_, vector)| vector);
        let semantic: HashMap<i64, usize> = vector
            .map(|vector| {
                let mut scored: Vec<_> = ids
                    .iter()
                    .filter_map(|&id| {
                        let at = self.vectors.ids.binary_search(&id).ok()?;
                        Some((id, self.vectors.score(at, vector)))
                    })
                    .collect();
                scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                scored
                    .into_iter()
                    .enumerate()
                    .map(|(rank, (id, _))| (id, rank))
                    .collect()
            })
            .unwrap_or_default();
        // Score each candidate as the declaration it documents, once per declaration.
        let mut scored = Vec::new();
        let mut targets = BTreeSet::new();
        for (rank, &id) in ids.iter().enumerate() {
            let (role, kind, tag, parent, owner) = self.details(id)?;
            let documents = prefer_code && kind.as_deref() == Some("doc comment");
            let target = owner.filter(|_| documents).unwrap_or(id);
            if !targets.insert(target) {
                continue;
            }
            let hit = store::by_id(self.conn, target)?;
            let mut score = 1.0 / (RRF_OFFSET + (rank + 1) as f64);
            if let Some(position) = semantic.get(&id) {
                score += 0.5 / (RRF_OFFSET + (*position + 1) as f64);
            }
            let text = format!("{}\n{}", hit.title, hit.body);
            score *= 0.5 + weighted_coverage(facet, terms, &text);
            if let Some(wanted) = facet.repo.as_deref() {
                let repo = hit.reference.split_once('@').map(|(repo, _)| repo);
                score *= if repo == Some(wanted) { 1.6 } else { 0.5 };
            }
            if let Some(symbol) = facet.symbol.as_deref().filter(|s| !s.trim().is_empty()) {
                score *= if text.contains(symbol.trim()) {
                    1.8
                } else {
                    0.7
                };
            }
            let lines = crate::reference::FileRef::parse(&hit.reference)
                .ok()
                .and_then(|file| file.lines);
            if hit.title.ends_with("(function)") || hit.title.ends_with("(method)") {
                score *= 1.15;
            } else if lines.is_some_and(|lines| lines.last - lines.first < 2)
                && hit.body.trim().len() < 120
            {
                score *= 0.8;
            }
            let priority = match (prefer_code, role.as_str()) {
                (true, "production") => 0,
                (true, "test") => 2,
                _ => 1,
            };
            let kind = if documents {
                Some("symbol".into())
            } else {
                kind
            };
            let parent = parent.filter(|_| !documents);
            scored.push((priority, score, target, role, kind, tag, parent));
        }
        scored.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2)));
        if let Some((_, score, target, role, kind, tag, parent)) = scored.into_iter().next() {
            let (id, also_in) = self.canonical(target)?;
            return Ok(Some(RankedHit {
                score,
                hit: store::by_id(self.conn, id)?,
                role,
                kind,
                tag,
                parent,
                also_in,
                variants: Vec::new(),
            }));
        }
        Ok(None)
    }

    /// Fuse lexical and semantic rankings for the question and return the facet expressions'
    /// lexical candidates from the same snapshot.
    fn retrieve(
        &mut self,
        text: &str,
        limit: usize,
        expand: bool,
        facets: &[String],
    ) -> Result<(Vec<RankedHit>, Vec<Vec<i64>>)> {
        self.embedding_ms = None;
        let redacted = self.redactor.text(text);
        let text = prefix(redacted.trim(), 4096);
        ensure!(!text.is_empty(), "search query must be nonempty");
        let candidates = (limit * 4).clamp(64, 400);
        let lexical = || store::lexical(self.conn, &expression(text), candidates);
        let facet_lexical = || {
            facets
                .iter()
                .map(|expression| store::lexical(self.conn, expression, FACET_CANDIDATES))
                .collect::<Result<Vec<_>>>()
        };
        let mut facet_result = None;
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
                            facet_result = Some(facet_lexical());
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
        let facet_ids = facet_result.unwrap_or_else(facet_lexical)?;
        let rationale = rationale_query(text);
        let prefer_code = !rationale && code_query(text);
        let prefer_data = prefer_code && data_flow_query(text);
        let named = query_repos(text, &self.labels);
        let about_notes = notes_query(text);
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
            let mut note_rank = None;
            if role == "note" {
                if self.fresh.hidden.contains(&hit.reference) {
                    continue;
                }
                let meta = self.note_meta(id)?.unwrap_or_default();
                let Some(adjusted) = note_ranking(&meta, rationale, about_notes) else {
                    continue;
                };
                note_rank = Some(adjusted);
            }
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
            if rationale && note_rank.is_none() {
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
            let mut priority = match (prefer_code, role.as_str(), styles && prefer_data) {
                (true, "production", false) => 0,
                (true, "test", _) => 3,
                (true, "production", true) => 2,
                _ => 1,
            };
            let mut tag = tag;
            if let Some((multiplier, tier, label)) = note_rank {
                score *= multiplier;
                priority = tier;
                tag = label;
            }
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
                    variants: Vec::new(),
                },
            ));
        }
        // Fresh lane: notes not yet projected rank as a lexical-only projected note would.
        for note in &self.fresh.hits {
            let Some((multiplier, tier, label)) = note_ranking(&note.meta, rationale, about_notes)
            else {
                continue;
            };
            let id = crate::notes::parse_ref(&note.reference).unwrap_or(0);
            ranked.push((
                tier,
                -id,
                RankedHit {
                    score: multiplier / (RRF_OFFSET + (note.rank + 1) as f64),
                    hit: Hit {
                        reference: note.reference.clone(),
                        source: "note".into(),
                        title: note.title.clone(),
                        body: note.body.clone(),
                    },
                    role: "note".into(),
                    kind: Some(format!("note:{}", note.meta.category)),
                    tag: label,
                    parent: None,
                    also_in: Vec::new(),
                    variants: Vec::new(),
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
        collapse_duplicates(&mut ranked, &self.labels);
        if !about_notes {
            let mut notes = 0;
            ranked.retain(|row| {
                if row.2.role != "note" {
                    return true;
                }
                notes += 1;
                notes <= self.max_note_seeds
            });
        }
        Ok((
            ranked.into_iter().take(limit).map(|row| row.2).collect(),
            facet_ids,
        ))
    }

    /// Prefer the pinned base copy of a byte-identical excerpt. The indexed embedding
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

/// Build a facet's lexical expression from its subquery and hints. A separated identifier
/// also matches as the phrase of its tokenized parts.
fn facet_expression(facet: &Facet) -> String {
    let mut text = facet.query.clone();
    if let Some(symbol) = &facet.symbol {
        text.push(' ');
        text.push_str(symbol);
    }
    if let Some(repo) = &facet.repo {
        text.push(' ');
        text.push_str(repo.strip_prefix("agent-").unwrap_or(repo));
    }
    let mut result = expression(prefix(text.trim(), 512));
    if let Some(symbol) = &facet.symbol {
        let parts: Vec<_> = symbol
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect();
        if parts.len() > 1 {
            if !result.is_empty() {
                result.push_str(" OR ");
            }
            result.push('"');
            result.push_str(&parts.join(" "));
            result.push('"');
        }
    }
    result
}

/// Fraction of a facet's terms present in the text, counting identifier-like terms
/// (camelCase, snake_case or digits) twice because they name the asked-for code.
fn weighted_coverage(facet: &Facet, terms: &BTreeSet<String>, text: &str) -> f64 {
    let identifiers: BTreeSet<String> = facet
        .query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|word| {
            word.contains('_')
                || word.chars().any(|ch| ch.is_ascii_digit())
                || word.chars().skip(1).any(char::is_uppercase)
        })
        .flat_map(|word| word.split('_'))
        .map(str::to_lowercase)
        .collect();
    let weight = |term: &String| {
        if identifiers
            .iter()
            .any(|known| known == term || known.contains(term.as_str()))
        {
            2.0
        } else {
            1.0
        }
    };
    let total: f64 = terms.iter().map(weight).sum();
    if total == 0.0 {
        return 0.0;
    }
    let lower = text.to_lowercase();
    terms
        .iter()
        .filter(|term| lower.contains(term.as_str()))
        .map(weight)
        .sum::<f64>()
        / total
}

/// Meaningful lowercase terms of a facet subquery.
fn facet_terms(query: &str) -> BTreeSet<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.len() >= 3)
        .map(str::to_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "the"
                    | "and"
                    | "for"
                    | "from"
                    | "with"
                    | "what"
                    | "where"
                    | "which"
                    | "does"
                    | "when"
                    | "how"
                    | "that"
                    | "this"
            )
        })
        .collect()
}

/// The same chunk, or overlapping lines of the same file in any revision.
fn same_location(a: &RankedHit, b: &RankedHit) -> bool {
    use crate::reference::FileRef;
    if a.hit.reference == b.hit.reference {
        return true;
    }
    match (
        FileRef::parse(&a.hit.reference),
        FileRef::parse(&b.hit.reference),
    ) {
        (Ok(x), Ok(y)) => {
            x.repo == y.repo
                && x.path == y.path
                && match (x.lines, y.lines) {
                    (Some(p), Some(q)) => p.first <= q.last && q.first <= p.last,
                    _ => false,
                }
        }
        _ => false,
    }
}

/// Without lexical candidates, a main seed represents a facet when it satisfies the hints
/// and mentions most of the facet's terms.
fn represents(facet: &Facet, terms: &BTreeSet<String>, hit: &RankedHit) -> bool {
    if facet
        .repo
        .as_deref()
        .is_some_and(|repo| hit.hit.reference.split_once('@').map(|(r, _)| r) != Some(repo))
    {
        return false;
    }
    let text = format!("{}\n{}", hit.hit.title, hit.hit.body);
    if let Some(symbol) = facet.symbol.as_deref().filter(|s| !s.trim().is_empty()) {
        return text.contains(symbol.trim());
    }
    if terms.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let found = terms
        .iter()
        .filter(|term| lower.contains(term.as_str()))
        .count();
    found * 5 >= terms.len() * 3
}

/// Merge seeds that repeat one piece of evidence into the earliest slot: spans of one file
/// and revision that mostly coincide, and the same declaration in another revision. The kept
/// copy prefers the current snapshot and short executable code over commentary.
fn collapse_duplicates(ranked: &mut Vec<(usize, i64, RankedHit)>, labels: &Labels) {
    let mut kept: Vec<(usize, i64, RankedHit)> = Vec::with_capacity(ranked.len());
    for row in ranked.drain(..) {
        let Some(at) = kept
            .iter()
            .position(|(_, _, seed)| same_evidence(seed, &row.2, labels))
        else {
            kept.push(row);
            continue;
        };
        let loser = if prefer_copy(&row.2, &kept[at].2, labels) {
            std::mem::replace(&mut kept[at], row)
        } else {
            row
        };
        let winner = &mut kept[at].2;
        if let (Ok(lost), Ok(won)) = (
            crate::reference::FileRef::parse(&loser.2.hit.reference),
            crate::reference::FileRef::parse(&winner.hit.reference),
        ) && lost.rev != won.rev
            && !labels.is_primary(lost.repo, lost.rev)
        {
            let label = labels.worktree(lost.repo, lost.rev);
            if !winner.variants.contains(&label) {
                winner.variants.push(label);
            }
        }
    }
    *ranked = kept;
}

/// Decide whether two seeds show the same evidence.
fn same_evidence(a: &RankedHit, b: &RankedHit, labels: &Labels) -> bool {
    use crate::reference::FileRef;
    let (Ok(x), Ok(y)) = (
        FileRef::parse(&a.hit.reference),
        FileRef::parse(&b.hit.reference),
    ) else {
        return false;
    };
    let (Some(p), Some(q)) = (x.lines, y.lines) else {
        return false;
    };
    if x.repo != y.repo || x.path != y.path {
        return false;
    }
    let overlap = p.first <= q.last && q.first <= p.last;
    if x.rev == y.rev {
        // Comparable spans only: a short comment or declaration inside a broad region is
        // distinct evidence, while a declaration and its doc-comment-extended copy are not.
        let shared = (p.last.min(q.last) + 1).saturating_sub(p.first.max(q.first));
        let longest = (p.last - p.first).max(q.last - q.first) + 1;
        return overlap && shared * 2 >= longest;
    }
    let declaration = a.hit.title == b.hit.title && a.hit.title.ends_with(')');
    (labels.is_primary(x.repo, x.rev) || labels.is_primary(y.repo, y.rev))
        && (overlap || declaration)
}

/// Prefer the current snapshot, then a short executable span over commentary. Otherwise the
/// earlier, higher-ranked copy stays, so a broad container never displaces a precise span.
fn prefer_copy(candidate: &RankedHit, current: &RankedHit, labels: &Labels) -> bool {
    use crate::reference::FileRef;
    let facts = |seed: &RankedHit| {
        FileRef::parse(&seed.hit.reference).map_or((false, usize::MAX), |file| {
            (
                labels.is_primary(file.repo, file.rev),
                file.lines
                    .map_or(usize::MAX, |lines| lines.last - lines.first),
            )
        })
    };
    let (new_primary, new_span) = facts(candidate);
    let (old_primary, _) = facts(current);
    if new_primary != old_primary {
        return new_primary;
    }
    commentary(current) && !commentary(candidate) && new_span < 40
}

/// A code chunk that is a doc comment or consists mostly of comment lines.
fn commentary(seed: &RankedHit) -> bool {
    if seed.kind.as_deref() == Some("doc comment") {
        return true;
    }
    let code = crate::reference::FileRef::parse(&seed.hit.reference)
        .is_ok_and(|file| crate::graph::code_path(file.path));
    if !code {
        return false;
    }
    let lines: Vec<_> = seed
        .hit
        .body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    !lines.is_empty()
        && lines
            .iter()
            .filter(|line| crate::graph::comment_line(line))
            .count()
            * 5
            >= lines.len() * 3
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

/// The FTS5 expression search runs for a question, for the notes fresh lane.
pub fn lexical_expression(redactor: &Redactor, question: &str) -> String {
    expression(prefix(redactor.text(question).trim(), 4096))
}

/// Whether the question asks about notes themselves, lifting the note seed cap and
/// including closed todos and tasks.
fn notes_query(question: &str) -> bool {
    let lower = question.to_lowercase();
    lower.contains("note-")
        || lower.split(|ch: char| !ch.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "note"
                    | "notes"
                    | "todo"
                    | "todos"
                    | "task"
                    | "tasks"
                    | "decision"
                    | "decisions"
                    | "convention"
                    | "conventions"
                    | "gotcha"
                    | "gotchas"
                    | "howto"
            )
        })
}

/// Score multiplier, priority tier and label of a note seed, or `None` when it must not be
/// a seed. Unverified notes take tier 4, below every code, test and doc seed.
fn note_ranking(
    meta: &crate::notes::project::NoteMeta,
    rationale: bool,
    about_notes: bool,
) -> Option<(f64, usize, Option<String>)> {
    if meta.closed() && !about_notes {
        return None;
    }
    let mut multiplier = 1.0;
    let mut label = None;
    if meta.confirmed {
        multiplier *= 1.10;
        label = Some("confirmed".to_owned());
    }
    if rationale {
        multiplier *= crate::notes::category(&meta.category).map_or(1.0, |c| c.rationale);
    }
    if let Some(reason) = &meta.stale {
        multiplier *= 0.70;
        label = Some(format!("STALE {reason}"));
    }
    if meta.unverified() {
        return Some((multiplier * 0.5, 4, Some("UNVERIFIED".into())));
    }
    Some((multiplier, 1, label))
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

    /// Build a code seed for collapse tests.
    fn seed(reference: &str, title: &str, body: &str) -> (usize, i64, RankedHit) {
        (
            0,
            0,
            RankedHit {
                score: 1.0,
                hit: Hit {
                    reference: reference.into(),
                    source: "code".into(),
                    title: title.into(),
                    body: body.into(),
                },
                role: "production".into(),
                kind: Some("symbol".into()),
                tag: None,
                parent: None,
                also_in: Vec::new(),
                variants: Vec::new(),
            },
        )
    }

    /// Collapse near-identical spans and older revisions, but keep precise spans distinct
    /// from a broad container.
    #[test]
    fn collapse_keeps_precise_current_seeds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = store::writable(&dir.path().join("labels.sqlite"))?;
        let primary = "a".repeat(40);
        let worktree = "b".repeat(40);
        let tx = conn.unchecked_transaction()?;
        store::set_meta(
            &tx,
            "last_build",
            &serde_json::json!({"revisions":{"demo":[primary, worktree]}}).to_string(),
        )?;
        tx.commit()?;
        let labels = Labels::from_snapshot(&conn)?;
        let current = |lines: &str| format!("demo@{primary}:src/sort.rs:{lines}");
        let mut ranked = vec![
            seed(
                &format!("demo@{worktree}:src/sort.rs:57-65"),
                "sort (function)",
                "fn sort() {}",
            ),
            seed(&current("57-65"), "sort (function)", "fn sort() {}"),
            seed(
                &current("56-65"),
                "sort (function)",
                "/// Sorts.\nfn sort() {}",
            ),
            seed(&current("1-55"), "header", "use std::cmp;"),
            seed(
                &current("40-40"),
                "LIMIT (constant)",
                "const LIMIT: u8 = 3;",
            ),
        ];
        collapse_duplicates(&mut ranked, &labels);
        let refs: Vec<_> = ranked
            .iter()
            .map(|row| row.2.hit.reference.clone())
            .collect();
        assert_eq!(refs, [current("57-65"), current("1-55"), current("40-40")]);
        assert_eq!(ranked[0].2.variants, [worktree[..12].to_owned()]);
        Ok(())
    }

    /// Facet expressions add hint terms and the phrase of a separated identifier.
    #[test]
    fn facet_expression_uses_hints() {
        let expression = facet_expression(&Facet {
            query: "outbox tick".into(),
            repo: Some("agent-pool".into()),
            symbol: Some("OBSERVATION_INTERVAL".into()),
        });
        assert!(expression.contains("\"outbox\""));
        assert!(expression.contains("\"pool\""));
        assert!(expression.ends_with("\"observation interval\""));
        let terms = facet_terms("the startup clock origin");
        assert!(terms.contains("startup") && !terms.contains("the"));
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
