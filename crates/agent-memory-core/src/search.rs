//! Hybrid FTS5 and in-memory cosine search with a bounded query embedding cache.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError, Weak},
};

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
    scope::Scope,
    store::{self, Hit},
};

const RRF_OFFSET: f64 = 60.0;
const CACHE_SIZE: usize = 128;
/// Path components that hold superseded documents.
const ARCHIVE_DIRS: &[&str] = &["archive", "archives", "archived", "old"];
/// Roles of Run and Pool report sections.
const REPORT_ROLES: &[&str] = &[
    "report",
    "orchestrator",
    "decision",
    "leader",
    "brief",
    "agent",
    "member",
    "vote",
];
/// Score multiplier of a hit in an active work branch overlay, so the base wins a near tie
/// for active overlays.
const OVERLAY_WEIGHT: f64 = 0.9;
/// Score penalty of a document under an archive-like directory.
const ARCHIVE_PENALTY: f64 = 0.6;
/// Score multiplier of a recent report for a status question.
const STATUS_REPORT_BOOST: f64 = 2.0;
/// Age in days up to which a report counts as recent, counted from the newest indexed report.
const RECENT_REPORT_DAYS: i64 = 90;
/// Score multiplier of a file marked as generated, which also ranks behind hand-written code.
const GENERATED_PENALTY: f64 = 0.6;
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
    /// Branch label when the hit is in an active work branch overlay rather than the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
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

/// Recheck final search results against General, including graph neighbors
/// and facet-only hits. A withdrawal can fall beyond the bounded dirty-note
/// overlay while an older index snapshot is still serving requests.
pub fn retain_live_notes(
    notes: Option<&Connection>,
    hits: &mut Vec<RankedHit>,
    facets: &mut [Option<usize>],
    related: &mut Vec<crate::graph::Related>,
    chains: &mut Vec<crate::graph::Chain>,
) -> Result<()> {
    let refs = hits
        .iter()
        .map(|seed| &seed.hit.reference)
        .chain(related.iter().flat_map(|row| [&row.from, &row.reference]))
        .chain(chains.iter().flat_map(|chain| {
            std::iter::once(&chain.root).chain(chain.hops.iter().map(|hop| &hop.target))
        }));
    let mut hidden = BTreeSet::new();
    for reference in refs {
        if !crate::notes::read::recommendable(notes, reference, true)? {
            hidden.insert(reference.clone());
        }
    }
    if hidden.is_empty() {
        return Ok(());
    }

    // Facets refer to positions in the original hit list.
    let mut positions = Vec::with_capacity(hits.len());
    let mut next = 0;
    hits.retain(|seed| {
        let keep = !hidden.contains(&seed.hit.reference);
        positions.push(keep.then_some(next));
        next += usize::from(keep);
        keep
    });
    for position in facets {
        *position = position.and_then(|old| positions.get(old).copied().flatten());
    }
    related.retain(|row| !hidden.contains(&row.from) && !hidden.contains(&row.reference));
    chains.retain(|chain| {
        !hidden.contains(&chain.root) && chain.hops.iter().all(|hop| !hidden.contains(&hop.target))
    });
    Ok(())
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
        // Final-size buffers skip the doubling copies that leave freed heap behind each load.
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM embeddings WHERE model_id=?",
            [&model_id],
            |row| row.get(0),
        )?;
        let count = usize::try_from(count)?;
        let cells = count.saturating_mul(index.dimensions);
        let _ = index.ids.try_reserve_exact(count);
        if schema < 6 {
            let _ = index.exact.try_reserve_exact(cells);
        } else {
            let _ = index.scales.try_reserve_exact(count);
            let _ = index.matrix.try_reserve_exact(cells);
        }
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

/// Identity of the vector rows a snapshot holds for one model.
///
/// Every writer of `embeddings` marks a new `generation` in the same transaction and a
/// migration changes the schema version, so snapshots with equal keys hold equal rows.
#[derive(PartialEq, Eq)]
struct VectorKey {
    generation: String,
    schema: i64,
    model_id: String,
    dimensions: usize,
}

impl VectorKey {
    /// Read the key from the snapshot of `conn`; `None` before any published generation.
    fn read(conn: &Connection, fingerprint: &Fingerprint) -> Result<Option<Self>> {
        let Some(generation) = store::meta(conn, "generation")? else {
            return Ok(None);
        };
        Ok(Some(Self {
            generation,
            schema: conn.pragma_query_value(None, "user_version", |row| row.get(0))?,
            model_id: fingerprint.model_id()?,
            dimensions: fingerprint.provider.dimensions,
        }))
    }
}

/// Share one matrix per live index snapshot. A late reader of an older snapshot
/// cannot evict a newer one. Only the search sessions keep their matrices alive.
#[derive(Default)]
pub struct SharedVectors(Mutex<Vec<(VectorKey, Weak<Vectors>)>>);

impl SharedVectors {
    /// Serialize loads so readers opening the same generation decode it only once.
    fn get_or_load(&self, conn: &Connection, fingerprint: &Fingerprint) -> Result<Arc<Vectors>> {
        let Some(key) = VectorKey::read(conn, fingerprint)? else {
            return Vectors::load(conn, fingerprint).map(Arc::new);
        };
        let mut live = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        live.retain(|(_, vectors)| vectors.strong_count() > 0);
        if let Some((_, vectors)) = live.iter().find(|(held, _)| *held == key)
            && let Some(vectors) = vectors.upgrade()
        {
            return Ok(vectors);
        }
        let vectors = Arc::new(Vectors::load(conn, fingerprint)?);
        // Outside a read transaction a commit can land during the scan; keep that copy private.
        if VectorKey::read(conn, fingerprint)?.is_some_and(|after| after == key) {
            live.push((key, Arc::downgrade(&vectors)));
        }
        Ok(vectors)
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
    vectors: Arc<Vectors>,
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
    /// Member and overlay revision of the caller's own branch.
    own: Option<(String, String)>,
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
        Self::with_shared(conn, embedder, redactor, persistent, None)
    }

    /// Also reuse the decoded vector matrix that another session of the same index
    /// snapshot identity holds. Each session still verifies the provider itself.
    pub fn with_shared(
        conn: &'a Connection,
        embedder: Option<&'a dyn Embedder>,
        redactor: &'a Redactor,
        persistent: Option<&'a QueryCache>,
        shared: Option<&SharedVectors>,
    ) -> Result<Self> {
        let mut verification_failed = false;
        let vectors = match embedder
            .map(|client| verified_vectors(conn, client, shared))
            .transpose()
        {
            Ok(Some(vectors)) => vectors,
            Ok(None) => Arc::default(),
            Err(error) => {
                eprintln!(
                    "vector search disabled for this workspace: {error:#}; run agent-memory build with the intended provider to rebuild"
                );
                verification_failed = true;
                Arc::default()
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
            own: None,
        })
    }

    /// Overlay notes written since the last projection (read-your-writes). Replaces any
    /// earlier overlay; call before each query.
    pub fn set_fresh_notes(&mut self, fresh: crate::notes::read::Fresh) {
        self.fresh = fresh;
    }

    /// Prefer the indexed overlay of the caller's own checkout, named by `names`: its hits
    /// are not ranked below the base and win over a matching base copy. Replaces any
    /// earlier preference; call before each query.
    pub fn prefer_branch(&mut self, checkout: Option<(&str, &[String])>) {
        self.own = checkout.and_then(|(repo, names)| {
            let rev = self.labels.overlay_revision(repo, names)?;
            Some((repo.to_owned(), rev.to_owned()))
        });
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

    /// Indexed date of a report or commit chunk.
    fn chunk_date(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT date FROM chunks WHERE id=?")?
            .query_row([id], |row| row.get(0))?)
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
        Ok(self.query_scoped(text, &[], limit, expand, None)?.hits)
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
        self.query_scoped(text, facets, limit, expand, None)
    }

    /// Apply a location preference across hybrid seeds and reserved facet evidence.
    pub fn query_scoped(
        &mut self,
        text: &str,
        facets: &[Facet],
        limit: usize,
        expand: bool,
        scope: Option<&Scope>,
    ) -> Result<FacetedHits> {
        self.query_scoped_filtered(text, facets, limit, expand, scope, &|_| Ok(true))
    }

    /// Check bounded note candidates against the caller's current store view
    /// before choosing the main and facet seeds. The session can outlive that
    /// view, so the predicate belongs to this query only.
    pub fn query_scoped_filtered(
        &mut self,
        text: &str,
        facets: &[Facet],
        limit: usize,
        expand: bool,
        scope: Option<&Scope>,
        allow_note: &dyn Fn(&str) -> Result<bool>,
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
        let (mut hits, candidates) =
            self.retrieve(text, limit, expand, &expressions, scope, allow_note)?;
        let redacted = self.redactor.text(text);
        let question = prefix(redacted.trim(), 4096);
        let mut reserved = Vec::with_capacity(facets.len());
        for (facet, ids) in facets.iter().zip(&candidates) {
            let terms = facet_terms(&facet.query);
            // A main seed represents the facet only when it is the facet's own best candidate.
            let at = match self.facet_seed(question, facet, &terms, ids, scope, allow_note)? {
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
    /// question, term coverage, the facet hints and the whole-query location preference.
    fn facet_seed(
        &self,
        question: &str,
        facet: &Facet,
        terms: &BTreeSet<String>,
        ids: &[i64],
        scope: Option<&Scope>,
        allow_note: &dyn Fn(&str) -> Result<bool>,
    ) -> Result<Option<RankedHit>> {
        let prefer_code = !rationale_query(question) && code_query(question);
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
            if role == "note" && !allow_note(&hit.reference)? {
                continue;
            }
            let mut score = 1.0 / (RRF_OFFSET + (rank + 1) as f64);
            if let Some(position) = semantic.get(&id) {
                score += 0.5 / (RRF_OFFSET + (*position + 1) as f64);
            }
            if let Some(scope) = scope {
                score *= scope.weight(&hit.reference);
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
            let hit = store::by_id(self.conn, id)?;
            return Ok(Some(RankedHit {
                score,
                branch: self.labels.branch_of(&hit.reference),
                hit,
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
    /// lexical candidates from the same snapshot, using scope as a relevance multiplier.
    fn retrieve(
        &mut self,
        text: &str,
        limit: usize,
        expand: bool,
        facets: &[String],
        scope: Option<&Scope>,
        allow_note: &dyn Fn(&str) -> Result<bool>,
    ) -> Result<(Vec<RankedHit>, Vec<Vec<i64>>)> {
        self.embedding_ms = None;
        let redacted = self.redactor.text(text);
        let text = prefix(redacted.trim(), 4096);
        ensure!(!text.is_empty(), "search query must be nonempty");
        // Keep the original ranking prefixes and look deeper only for matching supplements.
        let baseline = (limit * 4).clamp(64, 400);
        let candidates = if scope.is_some() {
            (limit * 8).clamp(128, 400)
        } else {
            baseline
        };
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
                                let _ = self.graph.warm(self.conn, &ids[..ids.len().min(baseline)]);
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
        let status = !rationale && status_query(text);
        let horizon = status
            .then(|| recent_report_horizon(self.conn))
            .transpose()?
            .flatten();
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
        let supplements = scope_supplements(self.conn, scope, baseline, &lexical, &semantic)?;
        let eligible = |rank, id| rank < baseline || supplements.contains(&id);
        let mut ranked = Vec::new();
        let mut generated = HashMap::new();
        for (id, score) in rrf(&lexical, &semantic, semantic_weight, eligible) {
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
                let base = hit
                    .reference
                    .split_once('#')
                    .map_or(hit.reference.as_str(), |(b, _)| b);
                if self.fresh.hidden.contains(base) || !allow_note(&hit.reference)? {
                    continue;
                }
                let meta = self.note_meta(id)?.unwrap_or_default();
                let Some(adjusted) = note_ranking(&meta, rationale, about_notes, status) else {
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
            if file.as_ref().is_some_and(|file| {
                !crate::reference::valid_base(file.rev)
                    && !own_revision(self.own.as_ref(), file)
                    && self.labels.overlay(file.repo, file.rev).is_some()
            }) {
                score *= OVERLAY_WEIGHT;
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
            if role != "note" {
                let date = if status { self.chunk_date(id)? } else { None };
                let (multiplier, floor) = evidence_rank(
                    role.as_str(),
                    hit.source.as_str(),
                    &hit.reference,
                    date.as_deref(),
                    status,
                    horizon.as_deref(),
                );
                score *= multiplier;
                match floor {
                    Some(Confine::Below(at)) if priority < at => priority = at,
                    Some(Confine::Below(_)) => {}
                    Some(Confine::Lead) => priority = 0,
                    None => {}
                }
            }
            if let Some((multiplier, tier, label)) = note_rank {
                score *= multiplier;
                priority = tier;
                tag = label;
            }
            if let Some(file) = &file
                && role != "note"
                && crate::graph::code_path(file.path)
                && !names_file(&redacted, file.path)
                && *generated
                    .entry((
                        file.repo.to_owned(),
                        file.rev.to_owned(),
                        file.path.to_owned(),
                    ))
                    .or_insert_with(|| self.generated(file))
            {
                score *= GENERATED_PENALTY;
                priority = priority.max(2);
            }
            if let Some(scope) = scope {
                score *= scope.weight(&hit.reference);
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
                    branch: None,
                },
            ));
        }
        // Fresh lane: notes not yet projected rank as a lexical-only projected note would.
        for note in &self.fresh.hits {
            if !allow_note(&note.reference)? {
                continue;
            }
            let Some((multiplier, tier, label)) =
                note_ranking(&note.meta, rationale, about_notes, status)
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
                    branch: None,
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
        collapse_duplicates(&mut ranked, &self.labels, self.own.as_ref());
        collapse_turns(&mut ranked);
        // Label after collapse: the kept copy decides whether the seed is base or overlay.
        for row in &mut ranked {
            row.2.branch = self.labels.branch_of(&row.2.hit.reference);
        }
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

    /// Whether the indexed source of a file carries a generated-code header. An index without
    /// stored sources reports no.
    fn generated(&self, file: &crate::reference::FileRef<'_>) -> bool {
        self.conn
            .prepare_cached(
                "SELECT substr(b.body,1,800) FROM source_files f JOIN source_blobs b
                 ON b.digest=f.digest WHERE f.repo=? AND f.rev=? AND f.path=?",
            )
            .and_then(|mut query| {
                query.query_row([file.repo, file.rev, file.path], |row| {
                    row.get::<_, String>(0)
                })
            })
            .is_ok_and(|head| crate::graph::generated_head(&head))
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
        self.chains_scoped(text, seeds, related, None)
    }

    /// Prefer paths that touch the scope, preserving cross-repository hops.
    pub fn chains_scoped(
        &self,
        text: &str,
        seeds: &[RankedHit],
        related: &[crate::graph::Related],
        scope: Option<&Scope>,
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
            scope,
        )
    }

    /// Expand preserved seeds without requesting a second query embedding.
    pub fn related(
        &self,
        text: &str,
        seeds: &[RankedHit],
        limit: usize,
    ) -> Result<Vec<crate::graph::Related>> {
        self.related_scoped(text, seeds, limit, None)
    }

    /// Rank reachable context with the same location preference as the seeds.
    pub fn related_scoped(
        &self,
        text: &str,
        seeds: &[RankedHit],
        limit: usize,
        scope: Option<&Scope>,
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
            scope,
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

/// Validate the stored identity before sending a fixed probe, then verify drift and load its
/// tagged rows, reusing a matrix in `shared` when one matches this snapshot.
fn verified_vectors(
    conn: &Connection,
    client: &dyn Embedder,
    shared: Option<&SharedVectors>,
) -> Result<Arc<Vectors>> {
    let identity = store::meta(conn, "embedding_provider")?
        .ok_or_else(|| anyhow::anyhow!("index has no embedding provider metadata"))?;
    let identity: crate::embedding::Provider = serde_json::from_str(&identity)?;
    ensure!(
        &identity == client.provider(),
        "provider, model, or dimensions differ from the index"
    );
    let Some(stored) = store::meta(conn, "embedding_fingerprint")? else {
        return Ok(Arc::default());
    };
    let stored: Fingerprint = serde_json::from_str(&stored)?;
    ensure!(
        stored.provider == identity,
        "stored embedding metadata is inconsistent"
    );
    // Disk scan and model verification are independent. Never return the matrix if the probe fails.
    std::thread::scope(|scope| {
        let probe = scope.spawn(|| Fingerprint::sample(client));
        let vectors = match shared {
            Some(shared) => shared.get_or_load(conn, &stored),
            None => Vectors::load(conn, &stored).map(Arc::new),
        };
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

/// Whether a file ref is at the caller's own overlay revision.
fn own_revision(own: Option<&(String, String)>, file: &crate::reference::FileRef<'_>) -> bool {
    own.is_some_and(|(repo, rev)| file.repo == repo && file.rev == rev)
}

/// Merge seeds that repeat one piece of evidence into the earliest slot: spans of one file
/// and revision that mostly coincide, and the same declaration in another revision. The kept
/// copy prefers the caller's own branch, then the current snapshot, then short executable
/// code over commentary.
fn collapse_duplicates(
    ranked: &mut Vec<(usize, i64, RankedHit)>,
    labels: &Labels,
    own: Option<&(String, String)>,
) {
    let mut kept: Vec<(usize, i64, RankedHit)> = Vec::with_capacity(ranked.len());
    for row in ranked.drain(..) {
        let Some(at) = kept
            .iter()
            .position(|(_, _, seed)| same_evidence(seed, &row.2, labels))
        else {
            kept.push(row);
            continue;
        };
        let loser = if prefer_copy(&row.2, &kept[at].2, labels, own) {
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

/// Keep the best-ranked copy of archived conversation turns that say the same thing. Briefs
/// and status turns repeat across agents, differing only in ids and punctuation.
fn collapse_turns(ranked: &mut Vec<(usize, i64, RankedHit)>) {
    let mut seen = BTreeSet::new();
    ranked.retain(|(_, _, row)| {
        let reference = &row.hit.reference;
        if !(reference.starts_with("ag-turn-") || reference.starts_with("pool-turn-")) {
            return true;
        }
        let key = turn_key(&row.hit.body);
        key.is_empty() || seen.insert(key)
    });
}

/// The whole text of a turn as lowercase words, without the tokens that only name a run, a
/// record or a commit. Numbers stay, because they tell outcomes apart.
fn turn_key(body: &str) -> String {
    body.split(|ch: char| !(ch.is_alphanumeric() || ch == '-' || ch == '_'))
        .filter(|token| !id_like(token))
        .flat_map(|token| token.split(['-', '_']))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// An agent, turn or pool id, a UUID, or a long hexadecimal digest.
fn id_like(token: &str) -> bool {
    let digit = token.contains(|ch: char| ch.is_ascii_digit());
    let hex = |text: &str| text.chars().all(|ch| ch.is_ascii_hexdigit());
    let prefixed = (token.starts_with("ag-") || token.starts_with("pool-")) && digit;
    let uuid = token.len() == 36
        && token.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && token.split('-').all(hex);
    let digest = token.len() >= 8
        && digit
        && hex(token)
        && token.contains(|ch: char| ch.is_ascii_alphabetic());
    prefixed || uuid || digest
}

/// Whether the question names this file, which asks for it even when it is generated.
fn names_file(question: &str, path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    question.to_lowercase().contains(&name.to_lowercase())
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

/// Prefer the caller's own branch, then the current snapshot, then a short executable span
/// over commentary. Otherwise the earlier, higher-ranked copy stays, so a broad container
/// never displaces a precise span.
fn prefer_copy(
    candidate: &RankedHit,
    current: &RankedHit,
    labels: &Labels,
    own: Option<&(String, String)>,
) -> bool {
    use crate::reference::FileRef;
    let facts = |seed: &RankedHit| {
        FileRef::parse(&seed.hit.reference).map_or((0, usize::MAX), |file| {
            let source = if own_revision(own, &file) {
                2
            } else {
                u8::from(labels.is_primary(file.repo, file.rev))
            };
            (
                source,
                file.lines
                    .map_or(usize::MAX, |lines| lines.last - lines.first),
            )
        })
    };
    let (new_source, new_span) = facts(candidate);
    let (old_source, _) = facts(current);
    if new_source != old_source {
        return new_source > old_source;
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

/// Extra score multiplier of a non-note seed and the tier it is confined to: `Below` a tier
/// for a demoted document, `Lead` for evidence that joins the leading tier. Only an archived
/// document changes for an ordinary question.
fn evidence_rank(
    role: &str,
    source: &str,
    reference: &str,
    date: Option<&str>,
    status: bool,
    horizon: Option<&str>,
) -> (f64, Option<Confine>) {
    if source == "doc" && archive_path(reference) {
        return (ARCHIVE_PENALTY, Some(Confine::Below(2)));
    }
    if status
        && REPORT_ROLES.contains(&role)
        && date.is_some_and(|date| horizon.is_some_and(|horizon| date >= horizon))
    {
        return (STATUS_REPORT_BOOST, Some(Confine::Lead));
    }
    (1.0, None)
}

/// How a seed's priority tier is limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confine {
    /// No tier lower (numerically higher) than this one.
    Below(usize),
    /// The leading tier.
    Lead,
}

/// Whether a file reference lies under an archive-like directory.
fn archive_path(reference: &str) -> bool {
    crate::reference::FileRef::parse(reference).is_ok_and(|file| {
        file.path
            .split('/')
            .any(|part| ARCHIVE_DIRS.contains(&part.to_ascii_lowercase().as_str()))
    })
}

/// The earliest date that still counts as a recent report, from the newest indexed one.
fn recent_report_horizon(conn: &Connection) -> Result<Option<String>> {
    let newest: Option<Option<String>> = conn
        .prepare_cached("SELECT max(date) FROM chunks WHERE source IN ('report','pool')")?
        .query_row([], |row| row.get(0))?;
    let Some(newest) = newest.flatten() else {
        return Ok(None);
    };
    let shift = format!("-{RECENT_REPORT_DAYS} days");
    Ok(conn.query_row("SELECT date(?1, ?2)", [newest, shift], |row| row.get(0))?)
}

/// Score multiplier, priority tier and label of a note seed, or `None` when it must not be
/// a seed. Unverified notes take tier 4, below every code, test and doc seed. For a status
/// question, live tasks, decisions and todos join the leading tier above documentation.
fn note_ranking(
    meta: &crate::notes::project::NoteMeta,
    rationale: bool,
    about_notes: bool,
    status: bool,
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
    let mut tier = 1;
    if status && !meta.unverified() {
        let boost = match meta.category.as_str() {
            "task" => Some(2.5),
            "decision" => Some(2.2),
            "todo" => Some(1.6),
            _ => None,
        };
        if let Some(boost) = boost {
            multiplier *= boost;
            tier = 0;
        }
    }
    if meta.unverified() {
        tier = 4;
        multiplier *= 0.5;
        label = Some("UNVERIFIED".into());
    }
    Some((multiplier, tier, label))
}

/// Whether the question asks for the current state of work: an issue or merge request id, or
/// a status word in a question that does not ask about code.
fn status_query(question: &str) -> bool {
    if issue_id(question) {
        return true;
    }
    let q = question.to_lowercase();
    [
        "where are we",
        "where we are",
        "up to date",
        "current state",
        "state of",
        "how far",
    ]
    .iter()
    .any(|phrase| q.contains(phrase))
        || (q.split(|ch: char| !ch.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "status" | "progress" | "state" | "done" | "blocked" | "remaining"
            )
        }) && !implementation_question(&q))
}

/// Whether the question names code to find, so a status word in it describes the code.
fn implementation_question(q: &str) -> bool {
    [
        "why ",
        "where does ",
        "where do ",
        "how does ",
        "how do ",
        "which code ",
        "if ",
        "after ",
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
            "test",
        ]
        .iter()
        .any(|word| q.contains(word))
}

/// Whether the question carries an issue or merge request id: `!386`, `#123` or `AB-225`.
fn issue_id(question: &str) -> bool {
    let bytes = question.as_bytes();
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let separated = |at: usize| {
        bytes
            .get(at)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'-'))
    };
    for (at, &byte) in bytes.iter().enumerate() {
        let count = digits(at + 1);
        match byte {
            b'!' | b'#' => {
                if (1..=7).contains(&count)
                    && separated(at + 1 + count)
                    && (at == 0 || !bytes[at - 1].is_ascii_alphanumeric())
                {
                    return true;
                }
            }
            b'-' if at >= 2 => {
                let letters = bytes[..at]
                    .iter()
                    .rev()
                    .take_while(|byte| byte.is_ascii_uppercase())
                    .count();
                if (2..=10).contains(&letters)
                    && count >= 3
                    && separated(at + 1 + count)
                    && bytes[..at - letters].last().is_none_or(|byte| {
                        !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'-')
                    })
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Identify scope matches beyond the baseline depth of either retrieval lane.
fn scope_supplements(
    conn: &Connection,
    scope: Option<&Scope>,
    baseline: usize,
    lexical: &[i64],
    semantic: &[i64],
) -> Result<BTreeSet<i64>> {
    let mut matches = BTreeSet::new();
    if let Some(scope) = scope {
        let tail: BTreeSet<_> = lexical
            .iter()
            .skip(baseline)
            .chain(semantic.iter().skip(baseline))
            .copied()
            .collect();
        let mut reference = conn.prepare_cached("SELECT ref FROM chunks WHERE id=?")?;
        for id in tail {
            let value: String = reference.query_row([id], |row| row.get(0))?;
            if scope.matches(&value) {
                matches.insert(id);
            }
        }
    }
    Ok(matches)
}

/// Fuse eligible candidates at their original ranks and prefer lexical position on ties.
fn rrf(
    lexical: &[i64],
    semantic: &[i64],
    semantic_weight: f64,
    eligible: impl Fn(usize, i64) -> bool,
) -> Vec<(i64, f64)> {
    let mut scores = BTreeMap::<i64, f64>::new();
    for (ranking, weight) in [(lexical, 1.0), (semantic, semantic_weight)] {
        for (index, id) in ranking.iter().copied().enumerate() {
            if eligible(index, id) {
                *scores.entry(id).or_insert(0.0) += weight / (RRF_OFFSET + (index + 1) as f64);
            }
        }
    }
    let lexical_rank: BTreeMap<_, _> = lexical
        .iter()
        .enumerate()
        .filter(|&(rank, &id)| eligible(rank, id))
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

    /// Status questions: an id alone, or a status word without a code target. Plain code and
    /// ordinary questions are not status questions.
    #[test]
    fn status_query_needs_an_id_or_a_status_word() {
        for text in [
            "status of MR !386",
            "What is the status of !386?",
            "anything about #123",
            "AB-225 progress",
            "where are we with the bridge",
            "is the refresh done",
            "what remains blocked on pool",
        ] {
            assert!(status_query(text), "{text}");
        }
        for text in [
            "where does the parser validate the refresh token",
            "how does state get parsed in resident",
            "what is the status code returned by handler",
            "UTF-8 decoding",
            "the parser handles a!b and x-y fields",
            "zephyr outbox drains",
            "why was !386 rejected",
            "when does the outbox drain",
            "tests for state",
        ] {
            let rationale = rationale_query(text);
            assert!(!(!rationale && status_query(text)), "{text}");
        }
    }

    /// An index holding reports dated `2026-12-01`, `2026-06-01` and `2026-12-10`.
    fn fixture_with_reports() -> Result<Connection> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("reports.sqlite"))?;
        let tx = conn.transaction()?;
        for (id, date) in [
            ("a", "2026-12-01"),
            ("b", "2026-06-01"),
            ("c", "2026-12-10"),
        ] {
            store::insert(
                &tx,
                &crate::chunk::chunks(
                    crate::chunk::Origin::Report { id },
                    Some(date),
                    "Zephyr outbox",
                    "Zephyr outbox drains in the report.",
                ),
                None,
            )?;
        }
        tx.commit()?;
        Ok(conn)
    }

    /// Only an archived document changes for an ordinary question; status questions lift recent
    /// reports into the leading tier and leave code alone.
    #[test]
    fn evidence_rank_keeps_ordinary_questions() -> Result<()> {
        for role in REPORT_ROLES
            .iter()
            .copied()
            .chain(["production", "test", "doc", "commit"])
        {
            for reference in [
                "repo@aaaa:src/lib.rs:1-9",
                "ag-x#3",
                "repo@aaaa:guide.md:1-9",
            ] {
                assert_eq!(
                    evidence_rank(role, "code", reference, Some("2026-12-01"), false, None),
                    (1.0, None),
                    "{role} {reference}"
                );
            }
            assert_eq!(
                evidence_rank(role, role, "ag-x#3", Some("2026-12-01"), false, None),
                (1.0, None),
                "{role}"
            );
        }
        let rev = "0123456789012345678901234567890123456789";
        let at = |path: &str| format!("repo@{rev}:{path}:1-9");
        assert_eq!(
            evidence_rank("doc", "doc", &at("docs/archive/mr.md"), None, false, None),
            (ARCHIVE_PENALTY, Some(Confine::Below(2)))
        );
        assert_eq!(
            evidence_rank("doc", "doc", &at("old/plan.md"), None, true, None),
            (ARCHIVE_PENALTY, Some(Confine::Below(2)))
        );
        assert_eq!(
            evidence_rank(
                "doc",
                "doc",
                &at("docs/Archive/notes/plan.md"),
                None,
                false,
                None
            ),
            (ARCHIVE_PENALTY, Some(Confine::Below(2)))
        );
        assert_eq!(
            evidence_rank("doc", "doc", &at("docs/plan.md"), None, false, None),
            (1.0, None)
        );
        assert_eq!(
            evidence_rank("production", "code", &at("old/plan.rs"), None, false, None),
            (1.0, None)
        );
        let old = "2026-01-01";
        let fresh = "2026-12-01";
        for role in ["report", "agent", "decision", "vote", "member"] {
            assert_eq!(
                evidence_rank(role, "report", "ag-x#1", Some(fresh), true, Some(old)),
                (STATUS_REPORT_BOOST, Some(Confine::Lead)),
                "{role}"
            );
        }
        assert_eq!(
            evidence_rank(
                "report",
                "report",
                "ag-x#1",
                Some(old),
                true,
                Some("2026-09-15")
            ),
            (1.0, None)
        );
        for role in ["production", "test", "doc", "commit"] {
            assert_eq!(
                evidence_rank(
                    role,
                    "code",
                    "repo@aaaa:src/lib.rs:1-9",
                    Some(fresh),
                    true,
                    Some(old)
                ),
                (1.0, None),
                "{role}"
            );
        }
        assert_eq!(
            recent_report_horizon(&fixture_with_reports()?)?.as_deref(),
            Some("2026-09-11")
        );
        Ok(())
    }

    /// Seed a documentation or code file for ranking tests.
    fn file(
        tx: &rusqlite::Transaction<'_>,
        repo: &'static str,
        path: &'static str,
        kind: crate::classify::FileKind,
        body: &str,
    ) -> Result<()> {
        let rows = crate::chunk::chunks(
            crate::chunk::Origin::GitFile {
                repo,
                rev: "0123456789012345678901234567890123456789",
                path,
                kind,
            },
            None,
            path,
            body,
        );
        store::insert(tx, &rows, None)?;
        Ok(())
    }

    /// Scope breaks near ties and still returns relevant outside evidence.
    #[test]
    fn scoped_search_prefers_relevant_files_without_filtering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("scoped.sqlite"))?;
        let tx = conn.transaction()?;
        let kind = crate::classify::FileKind::Code;
        let body = "const ZEPHYR_QUOTA: usize = 7;";
        file(&tx, "client", "src/quota.rs", kind, body)?;
        file(&tx, "server", "src/quota.rs", kind, body)?;
        file(&tx, "server", "src/other.rs", kind, "fn unrelated() {}")?;
        tx.commit()?;
        let redactor = Redactor::with_key(None)?;
        let mut search = Search::new(&conn, None, &redactor)?;
        let refs = |hits: Vec<RankedHit>| {
            hits.into_iter()
                .map(|hit| hit.hit.reference)
                .collect::<Vec<_>>()
        };
        let query = "ZEPHYR_QUOTA";
        let baseline = refs(search.query(query, 5)?);
        assert_eq!(baseline.len(), 2);
        assert!(baseline[0].starts_with("client@"));
        let preferred = Scope::compile(Some("server"), Some("src/*.rs"))?;
        let scoped = refs(
            search
                .query_scoped(query, &[], 5, false, Some(&preferred))?
                .hits,
        );
        assert_eq!(scoped, [baseline[1].clone(), baseline[0].clone()]);
        let miss = Scope::compile(Some("server"), Some("src/other.rs"))?;
        assert_eq!(
            refs(search.query_scoped(query, &[], 5, false, Some(&miss))?.hits),
            baseline
        );
        assert_eq!(refs(search.query(query, 5)?), baseline);
        Ok(())
    }

    /// Two retrieval tails can agree strongly, but only a scope match may join the baseline.
    #[test]
    fn scoped_search_supplements_only_matching_candidates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("candidate-depth.sqlite"))?;
        let tx = conn.transaction()?;
        for i in 0..130 {
            let repo = if i == 129 { "server" } else { "client" };
            let body = if (64..128).contains(&i) {
                "unrelated"
            } else {
                "ZEPHYR_QUOTA"
            };
            let rows = chunks(
                Origin::GitFile {
                    repo,
                    rev: "0123456789012345678901234567890123456789",
                    path: &format!("src/entry-{i}.rs"),
                    kind: crate::classify::FileKind::Code,
                },
                None,
                "fixture",
                body,
            );
            store::insert(&tx, &rows, None)?;
        }
        tx.commit()?;
        let ids = conn
            .prepare("SELECT id FROM chunks ORDER BY id LIMIT -1 OFFSET 64")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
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
        let redactor = Redactor::with_key(None)?;
        let mut search = Search::new(&conn, None, &redactor)?;
        search.embedder = Some(&client);
        search.vectors = Arc::new(Vectors {
            ids,
            exact: std::iter::repeat_n([1.0, 0.0], 64)
                .chain([[0.0, 1.0]; 2])
                .flatten()
                .collect(),
            dimensions: 2,
            ..Vectors::default()
        });
        let query = "ZEPHYR_QUOTA";
        search
            .cache
            .push_back((query.into(), QueryVector::new(vec![1.0, 0.0])?));
        let snapshot = |hits: Vec<RankedHit>| {
            hits.into_iter()
                .map(|hit| (hit.hit.reference, hit.score))
                .collect::<Vec<_>>()
        };
        let baseline = snapshot(search.query(query, 5)?);
        assert_eq!(baseline.len(), 5);
        assert!(
            baseline
                .iter()
                .all(|(reference, _)| reference.starts_with("client@"))
        );
        let miss = Scope::compile(Some("server"), Some("src/missing.rs"))?;
        assert_eq!(
            snapshot(search.query_scoped(query, &[], 5, false, Some(&miss))?.hits),
            baseline
        );
        let scope = Scope::compile(Some("server"), None)?;
        let scoped = snapshot(
            search
                .query_scoped(query, &[], 5, false, Some(&scope))?
                .hits,
        );
        assert!(scoped[0].0.starts_with("server@"));
        assert_eq!(scoped[1..], baseline[..4]);
        Ok(())
    }

    /// A plain question keeps its fusion order and scores: no seed is boosted, demoted or
    /// moved between tiers.
    #[test]
    fn plain_question_ranks_as_before() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("plain.sqlite"))?;
        let tx = conn.transaction()?;
        file(
            &tx,
            "demo",
            "docs/outbox.md",
            crate::classify::FileKind::Doc,
            "The zephyr outbox drains every minute.",
        )?;
        file(
            &tx,
            "demo",
            "src/outbox.rs",
            crate::classify::FileKind::Code,
            "pub fn zephyr() {\n    outbox.drain();\n}\n",
        )?;
        for (id, date) in [("a", "2026-12-01"), ("b", "2026-06-01")] {
            store::insert(
                &tx,
                &crate::chunk::chunks(
                    crate::chunk::Origin::Report { id },
                    Some(date),
                    "Zephyr outbox",
                    "Zephyr outbox drains in the report.",
                ),
                None,
            )?;
        }
        tx.commit()?;
        let redactor = Redactor::with_key(None)?;
        let mut engine = Search::new(&conn, None, &redactor)?;
        for question in ["zephyr outbox drains", "where does zephyr drain the outbox"] {
            let hits = engine.query(question, 10)?;
            let positions: Vec<i64> = hits
                .iter()
                .map(|hit| (1.0 / hit.score - RRF_OFFSET - 1.0).round() as i64)
                .collect();
            // Lexical-only fusion: every score is exactly 1 / (60 + lexical rank).
            assert!(
                positions.windows(2).all(|pair| pair[0] < pair[1]),
                "{question}: {:?}",
                hits.iter().map(|h| &h.hit.reference).collect::<Vec<_>>()
            );
            // An implementation question keeps code in the leading tier, ahead of the reports
            // and the document, which stay in fusion order.
            if question.starts_with("where does") {
                let roles: Vec<_> = hits.iter().map(|hit| hit.role.as_str()).collect();
                assert_eq!(roles.first(), Some(&"production"), "{question}: {roles:?}");
                assert_eq!(
                    roles[1..]
                        .iter()
                        .filter(|role| **role == "production")
                        .count(),
                    0
                );
            }
        }
        Ok(())
    }

    /// A status question ranks the live task above an older archived analysis of the same id
    /// and lifts the recent report above documentation; an id alone does the same.
    #[test]
    fn status_question_ranks_live_task_above_archived_doc() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("status.sqlite"))?;
        let tx = conn.transaction()?;
        file(
            &tx,
            "demo",
            "docs/archive/analysis.md",
            crate::classify::FileKind::Doc,
            "Analysis of MR !386\n\nMR !386 touched !386 files. The !386 review of !386.",
        )?;
        file(
            &tx,
            "demo",
            "docs/analysis.md",
            crate::classify::FileKind::Doc,
            "Older analysis of MR !386\n\nMR !386 touched files. The !386 review of !386.",
        )?;
        for (id, date) in [("ag-recent", "2026-12-01"), ("ag-old", "2026-01-01")] {
            store::insert(
                &tx,
                &crate::chunk::chunks(
                    crate::chunk::Origin::Report { id },
                    Some(date),
                    "Run report",
                    "MR !386 !386 report !386 of the merge request !386.",
                ),
                None,
            )?;
        }
        tx.commit()?;
        let redactor = Redactor::with_key(None)?;
        let notes = crate::notes::open_writable(&dir.path().join("notes.sqlite"))?;
        let mut notes = notes;
        let limits = crate::notes::Limits::default();
        let note_tx = crate::notes::write::begin(&mut notes)?;
        let mut draft = crate::notes::write::Draft {
            category: "task".into(),
            title: "Land MR !386".into(),
            body: "MR !386 is blocked on review.".into(),
            ..Default::default()
        };
        draft.fields = serde_json::json!({"status": "blocked", "priority": "p1"})
            .as_object()
            .cloned()
            .unwrap_or_default();
        let author = crate::notes::Author {
            kind: "run".into(),
            id: Some("ag-20261209-000000-abcdef0123".into()),
            launch: Some("00000000-0000-0000-0000-000000000001".into()),
            model: None,
            uid: 1000,
            verified: false,
            client: Some("test/1".into()),
            exempt: true,
        };
        let outcome = crate::notes::write::add(
            &note_tx,
            &crate::notes::write::Context {
                redactor: &redactor,
                index: Some(&conn),
                limits: &limits,
                now: 1_796_000_000_000,
                workspace: "ws",
                batch: None,
            },
            &author,
            &draft,
        )?;
        note_tx.commit()?;
        crate::notes::project::fast_path(&mut conn, &notes, None)?;
        let task = format!("note-{}", outcome.id);
        let mut engine = Search::new(&conn, None, &redactor)?;
        for question in [
            "status of MR !386",
            "What is the status of !386?",
            "where are we on !386",
        ] {
            let hits = engine.query(question, 10)?;
            let refs: Vec<_> = hits
                .iter()
                .map(|hit| (hit.hit.reference.as_str(), hit.role.as_str()))
                .collect();
            assert_eq!(
                refs.first().copied(),
                Some((task.as_str(), "note")),
                "{question}: {refs:?}"
            );
            let at = |role: &str, part: &str| {
                hits.iter()
                    .position(|hit| hit.role == role && hit.hit.reference.contains(part))
            };
            let recent = at("report", "ag-recent");
            let old = at("report", "ag-old");
            let doc = at("doc", "docs/analysis");
            let archived = at("doc", "docs/archive");
            assert!(recent < old && recent < doc, "{question}: {refs:?}");
            assert!(doc < archived, "{question}: {refs:?}");
        }
        Ok(())
    }

    /// Verify agreement beats a single first-place hit and ties retain lexical order.
    #[test]
    fn fusion_and_expression() {
        let ranked = rrf(&[8, 3, 5], &[7, 3], 1.0, |_, _| true);
        assert_eq!(
            ranked.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [3, 8, 7, 5]
        );
        assert_eq!(
            expression("What is AGENT_RUN? agent RUN"),
            "\"agent\" OR \"run\""
        );
    }

    /// A withdrawn top hit beyond the 200 dirty IDs must leave room for a
    /// lower live match in both the main and the reserved facet slots.
    #[test]
    fn recommendations_check_live_notes_beyond_the_dirty_limit() -> Result<()> {
        use crate::notes::{self, Author, Limits, project, read, spaces_v1, write};
        use anyhow::Context as _;
        use serde_json::json;

        let dir = tempfile::tempdir()?;
        let mut index = store::writable(&dir.path().join("index.sqlite"))?;
        let mut db = notes::open_writable(&dir.path().join("notes.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        let ctx = write::Context {
            redactor: &redactor,
            limits: &Limits::default(),
            index: None,
            now: notes::now_ms(),
            workspace: "demo",
            batch: None,
        };
        let author = Author::cli(123);
        let tx = write::begin(&mut db)?;
        for i in 0..200 {
            write::add(
                &tx,
                &ctx,
                &author,
                &write::Draft {
                    category: "fact".into(),
                    title: format!("Filler{i}"),
                    body: format!("Body{i}"),
                    ..Default::default()
                },
            )?;
        }
        let mut rules = Vec::new();
        for title in ["firstpolicy", "secondpolicy", "retiredpolicy"] {
            let mut links = vec![write::LinkInput {
                kind: "applies_to".into(),
                target: "repo:src/*.rs".into(),
            }];
            if title == "retiredpolicy" {
                links.push(write::LinkInput {
                    kind: "see".into(),
                    target: format!("note-{}", rules[0]),
                });
            }
            rules.push(
                write::add(
                    &tx,
                    &ctx,
                    &author,
                    &write::Draft {
                        category: "convention".into(),
                        title: title.into(),
                        body: match title {
                            "retiredpolicy" => "rankmarker rankmarker rankmarker".into(),
                            "secondpolicy" => {
                                "Follow the lower scoring rankmarker guideline.".into()
                            }
                            _ => format!("Follow {title}."),
                        },
                        links,
                        ..Default::default()
                    },
                )?
                .id,
            );
        }
        tx.commit()?;
        project::fast_path(&mut index, &db, None)?;

        // Simulate a backlog of earlier unprojected writes.
        db.execute("UPDATE notes SET projected_seq=0 WHERE id<=200", [])?;
        let retired = format!("note-{}", rules[2]);
        let caps = json!(spaces_v1::execute(
            &mut db,
            &ctx,
            &author,
            "memory_v1_capabilities",
            json!({"workspace":"demo"})
        ));
        let withdrawal = spaces_v1::execute(
            &mut db,
            &ctx,
            &author,
            "memory_v1_note_withdraw",
            json!({"workspace":"demo","store_id":caps["data"]["store_id"],
                "space_id":caps["data"]["general_space_id"],"note_id":retired,"expect_revision":1,
                "idempotency_key":"00000000-0000-4000-8000-000000000001"}),
        );
        assert!(withdrawal.ok(), "{withdrawal:?}");
        let overlay = read::fresh(&db, "rankmarker")?;
        assert_eq!(overlay.hidden.len(), 200);
        assert!(!overlay.hidden.contains(&retired));
        let mut search = Search::new(&index, None, &redactor)?;
        search.set_fresh_notes(overlay);
        search.set_max_note_seeds(1);
        let mut hits = search.query("rankmarker", 1)?;
        assert_eq!(hits[0].hit.reference, retired);
        let allowed = |reference: &str| read::recommendable(Some(&db), reference, true);
        let lower = format!("note-{}", rules[1]);
        let ranked = search.query_scoped_filtered("rankmarker", &[], 1, false, None, &allowed)?;
        assert_eq!(ranked.hits[0].hit.reference, lower);
        let facet = Facet {
            query: "rankmarker".into(),
            ..Default::default()
        };
        let projected =
            search.query_faceted("firstpolicy", std::slice::from_ref(&facet), 1, false)?;
        assert_eq!(projected.facets, [Some(1)]);
        assert_eq!(projected.hits[1].hit.reference, retired);
        let faceted =
            search.query_scoped_filtered("firstpolicy", &[facet], 1, false, None, &allowed)?;
        assert_eq!(faceted.facets, [Some(1)]);
        assert_eq!(faceted.hits[1].hit.reference, lower);
        let live = search.query("firstpolicy", 1)?;
        let mut related = search.related("retiredpolicy", &live, 10)?;
        assert!(related.iter().any(|row| row.reference == retired));
        let code = "repo@0123456789012345678901234567890123456789:src/lib.rs:1-3";
        hits.push(seed(code, "code", "fn keep() {}").2);
        hits.extend(live);
        let mut facets = [Some(0), Some(1), Some(2)];
        let mut chains = vec![crate::graph::Chain {
            root: retired.clone(),
            hops: vec![],
            unresolved: None,
        }];
        retain_live_notes(Some(&db), &mut hits, &mut facets, &mut related, &mut chains)?;
        assert_eq!(facets, [None, Some(0), Some(1)]);
        assert!(chains.is_empty());
        assert_eq!(hits[0].hit.reference, code);
        assert_eq!(hits[1].hit.reference, format!("note-{}", rules[0]));
        assert!(related.iter().all(|row| row.reference != retired));
        assert!(!read::recommendable(
            Some(&db),
            &format!("{retired}#section"),
            true
        )?);

        let shown = [code.to_owned()];
        let exclude = BTreeSet::new();
        let footer = project::attached_live(&index, Some(&db), &shown, &exclude)?
            .context("missing live conventions")?;
        assert!(!footer.contains("retiredpolicy"));
        assert!(footer.contains("firstpolicy") && footer.contains("secondpolicy"));

        db.execute("UPDATE notes SET state='unverified' WHERE id=?", [rules[0]])?;
        let footer = project::attached_live(&index, Some(&db), &shown, &exclude)?
            .context("missing active convention")?;
        assert!(footer.contains("secondpolicy") && !footer.contains("firstpolicy"));
        assert!(read::recommendable(
            Some(&db),
            &hits[1].hit.reference,
            true
        )?);

        // Missing notes storage must not suppress unrelated code.
        retain_live_notes(None, &mut hits, &mut facets, &mut related, &mut chains)?;
        assert_eq!(facets, [None, Some(0), None]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.reference, code);
        assert!(project::attached_live(&index, None, &shown, &exclude)?.is_none());
        assert!(read::show(&db, rules[2], None)?.contains("retiredpolicy"));
        Ok(())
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
                branch: None,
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
        collapse_duplicates(&mut ranked, &labels, None);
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

    /// Publish two reports whose vector nearest the probe belongs to `near`.
    fn publish(
        conn: &mut Connection,
        probe: &Fingerprint,
        near: &str,
        generation: bool,
    ) -> Result<()> {
        let tx = store::rebuild(conn)?;
        store::set_meta(
            &tx,
            "embedding_provider",
            &serde_json::to_string(&probe.provider)?,
        )?;
        store::set_meta(&tx, "embedding_fingerprint", &serde_json::to_string(probe)?)?;
        let mut rows = chunks(Origin::Report { id: "a" }, None, "A", "other");
        rows.extend(chunks(Origin::Report { id: "b" }, None, "B", "different"));
        let (far, close) = (vec![0.0, 10.0], vec![0.5, 0.0]);
        let vectors = if near == "a" {
            [close, far]
        } else {
            [far, close]
        };
        store::insert(&tx, &rows, Some((&probe.model_id()?, &vectors)))?;
        if generation {
            store::mark_generation(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Readers of one snapshot identity share one matrix; a new generation loads its own
    /// rows while a pinned session keeps its results, and the slot frees unused matrices.
    #[test]
    fn sessions_share_vectors_per_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shared.sqlite");
        let mut writer = store::writable(&path)?;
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
        let redactor = Redactor::with_key(None)?;
        let shared = SharedVectors::default();
        let (first, second) = (store::readable(&path)?, store::readable(&path)?);
        let open = |conn| Search::with_shared(conn, Some(&client), &redactor, None, Some(&shared));
        // Without a published generation the identity is unknown: each session loads its own.
        publish(&mut writer, &probe, "b", false)?;
        {
            let (a, b) = (open(&first)?, open(&second)?);
            assert!(!Arc::ptr_eq(&a.vectors, &b.vectors));
        }
        publish(&mut writer, &probe, "b", true)?;
        let pinned = first.unchecked_transaction()?;
        let mut a = open(&first)?;
        let mut b = open(&second)?;
        assert!(Arc::ptr_eq(&a.vectors, &b.vectors));
        assert_eq!(a.query("semantic", 1)?[0].hit.reference, "b#1");
        assert_eq!(b.query("semantic", 1)?[0].hit.reference, "b#1");
        drop(b);
        publish(&mut writer, &probe, "a", true)?;
        let mut b = open(&second)?;
        assert!(!Arc::ptr_eq(&a.vectors, &b.vectors));
        assert_eq!(b.query("semantic", 1)?[0].hit.reference, "a#1");
        assert_eq!(a.query("semantic", 1)?[0].hit.reference, "b#1");
        // An older reader arriving late must not displace the newer generation.
        drop(a);
        let late = open(&first)?;
        assert!(!Arc::ptr_eq(&late.vectors, &b.vectors));
        drop((late, pinned));
        let c = open(&first)?;
        assert!(Arc::ptr_eq(&b.vectors, &c.vectors));
        drop((b, c));
        let slot = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(slot.iter().all(|(_, vectors)| vectors.upgrade().is_none()));
        Ok(())
    }

    /// Archived turns that differ only in ids take one slot, and a generated
    /// file ranks behind the hand-written one unless the question names it.
    #[test]
    fn repeated_turns_collapse_and_generated_files_rank_lower() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("generated.sqlite"))?;
        let tx = conn.transaction()?;
        for (id, run) in [
            ("ag-turn-aa", "ag-20261211-000000-0000000001"),
            ("ag-turn-bb", "ag-20261211-000000-0000000002"),
        ] {
            store::insert(
                &tx,
                &chunks(
                    Origin::Report { id },
                    None,
                    "worker",
                    &format!("Zephyr outbox drained by {run}."),
                ),
                None,
            )?;
        }
        let rev = "a".repeat(40);
        for (path, body) in [
            (
                "src/api.rs",
                "// Code generated by zephyr-gen. DO NOT EDIT.\nfn zephyr_outbox_drain() {}\n",
            ),
            ("src/hand.rs", "fn drain_zephyr_outbox_by_hand() {}\n"),
        ] {
            store::insert(
                &tx,
                &chunks(
                    Origin::GitFile {
                        repo: "demo",
                        rev: &rev,
                        path,
                        kind: crate::classify::FileKind::Code,
                    },
                    None,
                    path,
                    body,
                ),
                None,
            )?;
            tx.execute(
                "INSERT INTO source_blobs(digest,body) VALUES(?1,?2)",
                rusqlite::params![path.as_bytes(), body],
            )?;
            tx.execute(
                "INSERT INTO source_files(repo,rev,path,digest) VALUES('demo',?1,?2,?3)",
                rusqlite::params![rev, path, path.as_bytes()],
            )?;
        }
        tx.commit()?;
        let redactor = Redactor::with_key(None)?;
        let mut search = Search::new(&conn, None, &redactor)?;
        let order = |hits: Vec<RankedHit>| -> Vec<String> {
            hits.into_iter().map(|row| row.hit.reference).collect()
        };
        let plain = order(search.query("zephyr outbox drain", 5)?);
        assert_eq!(
            plain.iter().filter(|r| r.starts_with("ag-turn-")).count(),
            1,
            "{plain:?}"
        );
        let at = |refs: &[String], path: &str| refs.iter().position(|r| r.contains(path));
        assert!(at(&plain, "hand.rs") < at(&plain, "api.rs"), "{plain:?}");
        assert!(at(&plain, "api.rs").is_some(), "{plain:?}");
        Ok(())
    }

    /// Turns collapse only when everything but their ids reads the same.
    #[test]
    fn turn_key_keeps_outcomes_apart() {
        let preamble = "shared preamble ".repeat(60);
        assert_ne!(
            turn_key(&format!("{preamble} result: merged")),
            turn_key(&format!("{preamble} result: rejected"))
        );
        assert_ne!(
            turn_key("12 passed, 0 failed"),
            turn_key("0 passed, 12 failed")
        );
        assert_ne!(turn_key("limit 10000000"), turn_key("limit 20000000"));
        assert_eq!(
            turn_key("Run ag-20261211-230133-9475f43645 at 5fc6754d14cc: done."),
            turn_key("run ag-turn-48b5fa9d84f31cb4 at b357646f97ac done")
        );
        assert_eq!(
            turn_key("job 123e4567-e89b-12d3-a456-426614174000 ready"),
            turn_key("job ready")
        );
    }
}
