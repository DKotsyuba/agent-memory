//! Hybrid FTS5 and in-memory cosine search with a bounded query embedding cache.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::Serialize;

use crate::{
    chunk::prefix,
    embedding::{Embedder, Fingerprint, from_blob},
    redact::Redactor,
    store::{self, Hit},
};

const RRF_OFFSET: f64 = 60.0;
const CACHE_SIZE: usize = 128;

/// A ranked seed with its fused score and index record.
#[derive(Debug, Serialize)]
pub struct RankedHit {
    /// Reciprocal rank fusion score.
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
}

/// Vector rows pinned to the same SQLite read snapshot used for lexical queries.
#[derive(Default)]
struct Vectors {
    ids: Vec<i64>,
    matrix: Vec<f32>,
    dimensions: usize,
}

impl Vectors {
    /// Decode and normalize the model's vector matrix once for a search session.
    fn load(conn: &Connection, fingerprint: &Fingerprint) -> Result<Self> {
        let mut query = conn.prepare(
            "SELECT chunk_id, vector FROM embeddings WHERE model_id=? ORDER BY chunk_id",
        )?;
        let mut rows = query.query([fingerprint.model_id()?])?;
        let mut index = Self {
            dimensions: fingerprint.provider.dimensions,
            ..Self::default()
        };
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            let blob = row.get_ref(1)?.as_blob()?;
            let mut vector = from_blob(blob)?;
            ensure!(
                vector.len() == index.dimensions,
                "stored embeddings have inconsistent dimensions"
            );
            normalize(&mut vector)?;
            index.ids.push(id);
            index.matrix.extend(vector);
        }
        Ok(index)
    }

    /// Rank candidate IDs by cosine similarity, with deterministic ties.
    fn cosine(&self, query: &[f32], limit: usize) -> Vec<i64> {
        let mut scores: Vec<_> = self
            .ids
            .iter()
            .copied()
            .zip(self.matrix.chunks_exact(self.dimensions).map(|row| {
                row.iter()
                    .zip(query)
                    .map(|(value, query)| value * query)
                    .sum::<f32>()
            }))
            .collect();
        let order = |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        if scores.len() > limit {
            scores.select_nth_unstable_by(limit, order);
            scores.truncate(limit);
        }
        scores.sort_unstable_by(order);
        scores.into_iter().map(|(id, _)| id).collect()
    }
}

/// A search session reuses model vectors and successful embeddings between queries.
pub struct Search<'a> {
    conn: &'a Connection,
    embedder: Option<&'a dyn Embedder>,
    vectors: Vectors,
    cache: VecDeque<(String, Vec<f32>)>,
    redactor: &'a Redactor,
}

impl<'a> Search<'a> {
    /// Open against a pinned SQLite snapshot and pre-load only the active model.
    pub fn new(
        conn: &'a Connection,
        embedder: Option<&'a dyn Embedder>,
        redactor: &'a Redactor,
    ) -> Result<Self> {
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
                Vectors::default()
            }
        };
        Ok(Self {
            conn,
            embedder,
            vectors,
            cache: VecDeque::new(),
            redactor,
        })
    }

    /// Return the top fused seeds, with lexical ranking when query encoding fails.
    pub fn query(&mut self, text: &str, limit: usize) -> Result<Vec<RankedHit>> {
        let redacted = self.redactor.text(text);
        let text = prefix(redacted.trim(), 4096);
        ensure!(!text.is_empty(), "search query must be nonempty");
        let candidates = limit.max(50);
        let lexical = store::lexical(self.conn, &expression(text), candidates)?;
        let semantic = match self.vector_rank(text, candidates) {
            Ok(ranks) => ranks,
            Err(error) => {
                eprintln!(
                    "vector search disabled for this workspace session: {error:#}; rebuild if the provider or model changed"
                );
                self.embedder = None;
                Vec::new()
            }
        };
        let mut role = self.conn.prepare_cached(
            "SELECT c.role,n.kind,e.dst,n.id,n.symbol_key,p.ref FROM chunks c
             LEFT JOIN chunk_nodes j ON c.id=j.chunk_id LEFT JOIN nodes n ON j.node_id=n.id
             LEFT JOIN edges e ON e.src=n.id AND ((n.kind='doc comment' AND e.type='documents') OR e.type='part_of')
             LEFT JOIN nodes p ON p.id=e.dst WHERE c.id=? LIMIT 1",
        )?;
        let prefer_code = code_query(text);
        let mut candidates = Vec::new();
        for (id, score) in rrf(&lexical, &semantic) {
            let (role, kind, target, node, tag, parent) = role.query_row([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })?;
            let priority = match (prefer_code, role.as_str()) {
                (true, "production") => 0,
                (true, "test") => 2,
                _ => 1,
            };
            let alias = match kind.as_deref() {
                Some("doc comment") => target,
                Some("symbol") => node,
                _ => None,
            };
            candidates.push((priority, id, score, alias, role, kind, tag, parent));
        }
        candidates.sort_by_key(|row| row.0);
        let mut seen = BTreeSet::new();
        candidates
            .into_iter()
            .filter(|row| row.3.is_none_or(|alias| seen.insert(alias)))
            .take(limit)
            .map(|(_, id, score, _, role, kind, tag, parent)| {
                Ok(RankedHit {
                    score,
                    hit: store::by_id(self.conn, id)?,
                    role,
                    kind,
                    tag,
                    parent,
                })
            })
            .collect()
    }

    /// Trace preserved ranked seeds without reranking them or calling the embedding provider.
    pub fn chains(&self, text: &str, seeds: &[RankedHit]) -> Result<Vec<crate::graph::Chain>> {
        let refs: Vec<_> = seeds
            .iter()
            .map(|seed| seed.hit.reference.as_str())
            .collect();
        crate::graph::trace(self.conn, &refs, &self.redactor.text(text), 3)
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
        crate::graph::related(self.conn, seeds, query, limit, |id| {
            let vector = vector?;
            let idx = self.vectors.ids.binary_search(&id).ok()?;
            let dim = self.vectors.dimensions;
            let stored = &self.vectors.matrix[idx * dim..(idx + 1) * dim];
            Some(f64::from(
                stored.iter().zip(vector).map(|(a, b)| a * b).sum::<f32>(),
            ))
        })
    }

    /// Reuse a cached normalized query vector or encode it once.
    fn vector_rank(&mut self, text: &str, limit: usize) -> Result<Vec<i64>> {
        let Some(client) = self.embedder.filter(|_| !self.vectors.ids.is_empty()) else {
            return Ok(Vec::new());
        };
        if let Some(position) = self.cache.iter().position(|(query, _)| query == text)
            && let Some(entry) = self.cache.remove(position)
        {
            let ranks = self.vectors.cosine(&entry.1, limit);
            self.cache.push_back(entry);
            return Ok(ranks);
        }
        let mut response = client.embed(&[text.to_owned()])?;
        ensure!(
            response.vectors.len() == 1,
            "query embedding returned an unexpected number of vectors"
        );
        let mut vector = response
            .vectors
            .pop()
            .ok_or_else(|| anyhow::anyhow!("empty query embedding response"))?;
        ensure!(
            vector.len() == self.vectors.dimensions,
            "query embedding dimensions do not match index"
        );
        normalize(&mut vector)?;
        let ranks = self.vectors.cosine(&vector, limit);
        if self.cache.len() == CACHE_SIZE {
            self.cache.pop_front();
        }
        self.cache.push_back((text.to_owned(), vector));
        Ok(ranks)
    }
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
    let (observed, _) = Fingerprint::sample(client)?;
    ensure!(
        stored.matches(&observed),
        "embedding probe fingerprint does not match the index (cosine below 0.999)"
    );
    Vectors::load(conn, &stored)
}

/// L2 normalize once so cosine ranking needs only dot products.
fn normalize(vector: &mut [f32]) -> Result<()> {
    let norm = vector
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        .sqrt();
    ensure!(norm.is_finite() && norm > 0.0, "invalid embedding norm");
    for value in vector {
        *value = (f64::from(*value) / norm) as f32;
    }
    Ok(())
}

/// Recognize implementation questions without demoting tests in explicit test searches.
fn code_query(question: &str) -> bool {
    let q = question.to_lowercase();
    if q.contains("test ") || q.contains("tests ") || q.contains("fixture") {
        return false;
    }
    q.contains("::")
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
fn rrf(lexical: &[i64], semantic: &[i64]) -> Vec<(i64, f64)> {
    let mut scores = BTreeMap::new();
    for ranking in [lexical, semantic] {
        for (index, id) in ranking.iter().copied().enumerate() {
            *scores.entry(id).or_insert(0.0) += 1.0 / (RRF_OFFSET + (index + 1) as f64);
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
        let ranked = rrf(&[8, 3, 5], &[7, 3]);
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
        let drifted = Fixed {
            drift: true,
            ..client
        };
        let mut fallback = Search::new(&conn, Some(&drifted), &redactor)?;
        assert!(fallback.query("semantic", 1)?.is_empty());
        assert_eq!(fallback.query("different", 1)?[0].hit.reference, "b#1");
        assert_eq!(drifted.calls.load(Ordering::Relaxed), 3);
        Ok(())
    }
}
