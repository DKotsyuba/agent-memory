//! Bounded neighborhood queries and source evidence presentation.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::LazyLock,
};

use anyhow::Result;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{reference::Lines, search::RankedHit};

/// A related node with an explicit one-hop provenance path.
#[derive(Clone, Debug, Serialize)]
pub struct Related {
    /// Seed or explicit file reference that led to this node.
    pub from: String,
    /// Related ref valid for show.
    pub reference: String,
    /// Graph type when available.
    pub kind: String,
    /// Short description.
    pub title: String,
    /// Direction-qualified edge label.
    pub edge: String,
    /// Edge confidence.
    pub confidence: f64,
    /// Exact referring evidence.
    pub evidence: String,
    /// Own relevance multiplied by edge confidence.
    pub score: f64,
}

/// Resolved and unresolved evidence attached to a displayed node.
#[derive(Debug, Default, Serialize)]
pub struct ShowLinks {
    /// Syntax-parent ref for a source span.
    pub parent: Option<String>,
    /// Incoming and outgoing resolved edges.
    pub links: Vec<Related>,
    /// A bounded list of unresolved names with reasons.
    pub unresolved: Vec<(String, String, String)>,
}

/// Inspect one typed reference or the corresponding file node.
pub fn show_links(
    conn: &Connection,
    reference: &str,
    file: Option<(&str, &str, &str)>,
) -> Result<ShowLinks> {
    let id = super::chains::locate(conn, reference)?;
    let id=match (id,file){
        (None,Some((repo,rev,path)))=>conn.query_row(
            "SELECT id FROM nodes WHERE repo=? AND rev=? AND path=? AND kind IN ('file','migration')",
            params![repo,rev,path],|row|row.get(0)).optional()?,
        _=>id,
    };
    let Some(id) = id else {
        return Ok(ShowLinks::default());
    };
    let parent=conn.query_row(
        "SELECT n.ref FROM edges e JOIN nodes n ON n.id=e.dst WHERE e.src=? AND e.type='part_of' LIMIT 1",
        [id],|r|r.get(0)).optional()?;
    let links = adjacent(conn, id, reference, 25)?
        .into_iter()
        .map(|candidate| candidate.item)
        .collect();
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='unresolved_links')",
        [],
        |r| r.get(0),
    )?;
    let mut unresolved = if exists {
        let mut query=conn.prepare_cached("SELECT type,target,reason FROM unresolved_links WHERE owner=? ORDER BY type,target LIMIT 8")?;
        query
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    } else {
        Vec::new()
    };
    let mut protocol=conn.prepare_cached(
        "SELECT protocol,coalesce(key,'(dynamic)'),coalesce({resolution},unresolved_reason)
         FROM endpoints WHERE owner_id=? AND coalesce({resolution},unresolved_reason) IS NOT NULL LIMIT 8"
            .replace("{resolution}",if has_contracts(conn)?{"resolution"}else{"NULL"}).as_str(),
    )?;
    unresolved.extend(
        protocol
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(ShowLinks {
        parent,
        links,
        unresolved,
    })
}

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub(super) node: i64,
    pub(super) chunk: Option<i64>,
    pub(super) body: String,
    pub(super) item: Related,
    pub(super) contract_key: Option<String>,
    pub(super) cross_repo: bool,
    pub(super) test: bool,
}

/// Rank each bounded one-hop neighborhood using candidate similarity and confidence.
pub fn related(
    conn: &Connection,
    seeds: &[RankedHit],
    query: &str,
    limit: usize,
    cosine: impl Fn(i64) -> Option<f64>,
) -> Result<Vec<Related>> {
    related_cached(conn, seeds, query, limit, cosine, None, None)
}

/// Expand using cached neighborhoods, with a soft location preference for reachable context.
pub(crate) fn related_cached(
    conn: &Connection,
    seeds: &[RankedHit],
    query: &str,
    limit: usize,
    cosine: impl Fn(i64) -> Option<f64>,
    graph: Option<&Neighborhoods>,
    scope: Option<&crate::scope::Scope>,
) -> Result<Vec<Related>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut roots = BTreeMap::<i64, String>::new();
    let mut excluded = HashSet::new();
    let import_query = query.to_ascii_lowercase().contains("import");
    let mut seed_stmt = conn.prepare_cached(
        "SELECT n.id,n.repo,n.rev,n.path,n.kind FROM chunks c JOIN chunk_nodes j ON c.id=j.chunk_id
         JOIN nodes n ON j.node_id=n.id WHERE c.ref=? LIMIT 4",
    )?;
    let mut family = conn.prepare_cached(
        "SELECT e.src FROM edges e JOIN nodes sibling ON sibling.id=e.src
         WHERE e.dst=?1 AND e.type IN ('documents','part_of')
           AND sibling.kind IN ('doc comment','source span')",
    )?;
    for seed in seeds.iter().take(24) {
        let rows = seed_stmt.query_map([&seed.hit.reference], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, repo, rev, path, kind) = row?;
            roots
                .entry(id)
                .or_insert_with(|| seed.hit.reference.clone());
            excluded.insert(id);
            let parent = seed
                .parent
                .as_deref()
                .map(|reference| super::chains::locate(conn, reference))
                .transpose()?
                .flatten();
            let owner = parent.unwrap_or(id);
            if let Some(parent) = parent {
                excluded.insert(parent);
                roots.remove(&id);
                roots
                    .entry(parent)
                    .or_insert_with(|| seed.hit.reference.clone());
            }
            for linked in family.query_map([owner], |row| row.get::<_, i64>(0))? {
                excluded.insert(linked?);
            }

            if import_query && kind!="file" && let (Some(repo),Some(rev),Some(path))=(repo,rev,path)
                && let Some(file)=conn.query_row(
                    "SELECT id FROM nodes WHERE repo=? AND rev=? AND path=? AND kind='file' LIMIT 1",
                    params![repo,rev,path],|r|r.get::<_,i64>(0)).optional()?
            {roots.entry(file).or_insert_with(||format!("{repo}@{rev}:{path}"));}
        }
    }
    if import_query {
        let mut stmt = conn.prepare_cached(
            "SELECT id,ref FROM nodes WHERE path=? AND kind='file' ORDER BY id LIMIT 4",
        )?;
        for path in query
            .split_whitespace()
            .map(|s| s.trim_matches(['?', '.', ',', '\x60', '\'', '"']))
        {
            if path.contains('.') && path.len() > 3 {
                for row in stmt.query_map([path], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })? {
                    let (id, reference) = row?;
                    roots.entry(id).or_insert(reference);
                }
            }
        }
    }
    let terms = words(query);
    let incoming = query.to_ascii_lowercase().contains("who imports")
        || query.to_ascii_lowercase().contains("imported by");
    let mut pool = HashMap::<i64, Related>::new();
    for (node, reference) in roots {
        let mut nearby = neighbors(graph, conn, node, &reference, 56)?;
        for cand in &mut nearby {
            let title = format!("{} {}", cand.item.title, cand.body).to_ascii_lowercase();
            let lexical = terms
                .iter()
                .filter(|term| title.contains(term.as_str()))
                .count() as f64
                / terms.len().max(1) as f64;
            let semantic = cand.chunk.and_then(&cosine).unwrap_or(lexical).max(0.0);
            let edge = cand.item.edge.trim_start_matches('←');
            let bias = if edge.starts_with("serves ") || edge == "translates" {
                0.28
            } else if import_query
                && (incoming && cand.item.edge == "←imports"
                    || !incoming && cand.item.edge == "imports")
            {
                0.35
            } else if crate::search::rationale_query(query)
                && matches!(
                    edge,
                    "produced_by" | "discussed_in" | "changes" | "authored_by"
                )
            {
                0.36
            } else if matches!(edge, "calls" | "imports" | "styles" | "references") {
                0.12
            } else if edge == "defines" {
                -0.18
            } else {
                0.0
            };
            cand.item.score =
                (0.10 + 0.60 * semantic + 0.30 * lexical + bias) * cand.item.confidence;
            if let Some(scope) = scope {
                cand.item.score *= scope.weight(&cand.item.reference);
            }
        }
        nearby.sort_by(|a, b| {
            b.item
                .score
                .total_cmp(&a.item.score)
                .then(a.item.reference.cmp(&b.item.reference))
                .then(a.item.edge.cmp(&b.item.edge))
        });
        let mut mentions = 0;
        for cand in nearby
            .into_iter()
            .filter(|cand| {
                !excluded.contains(&cand.node)
                    && !matches!(cand.item.edge.trim_start_matches('←'), "part_of")
                    && !matches!(cand.item.kind.as_str(), "repo" | "external package/module")
            })
            .take(10)
        {
            if cand.item.edge.ends_with("mentions") {
                if mentions >= 2 {
                    continue;
                }
                mentions += 1;
            }
            pool.entry(cand.node)
                .and_modify(|current| {
                    if current.score < cand.item.score {
                        *current = copy_related(&cand.item);
                    }
                })
                .or_insert(cand.item);
        }
    }
    let mut ranked: Vec<_> = pool.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.reference.cmp(&b.reference))
    });
    ranked.truncate(limit);
    Ok(ranked)
}

/// Bounded exact adjacency from a search session's pinned SQLite snapshot.
#[derive(Default)]
pub(crate) struct Neighborhoods(std::cell::RefCell<HashMap<(i64, usize), Vec<Candidate>>>);

impl Neighborhoods {
    /// Warm a few likely lexical roots while the provider processes the query.
    pub(crate) fn warm(&self, conn: &Connection, lexical: &[i64]) -> Result<()> {
        let mut lookup = conn.prepare_cached(
            "SELECT node_id FROM chunk_nodes WHERE chunk_id=? ORDER BY node_id LIMIT 2",
        )?;
        let mut nodes = HashSet::new();
        for chunk in lexical.iter().take(6) {
            for node in lookup.query_map([chunk], |row| row.get::<_, i64>(0))? {
                nodes.insert(node?);
            }
        }
        for node in nodes {
            neighbors(Some(self), conn, node, "", 32)?;
            neighbors(Some(self), conn, node, "", 56)?;
        }
        Ok(())
    }
}

pub(super) fn neighbors(
    cache: Option<&Neighborhoods>,
    conn: &Connection,
    node: i64,
    from: &str,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let Some(cache) = cache else {
        return adjacent(conn, node, from, limit);
    };
    let mut cache = cache.0.borrow_mut();
    let mut found = if let Some(known) = cache.get(&(node, limit)) {
        known.clone()
    } else {
        if cache.len() >= 128 {
            cache.clear();
        }
        let items = adjacent(conn, node, "", limit)?;
        cache.insert((node, limit), items.clone());
        items
    };
    for candidate in &mut found {
        candidate.item.from = from.into();
    }
    Ok(found)
}

/// Query both directions in one bounded statement.
/// The explicit loop order keeps endpoint lookup anchored to candidate IDs instead
/// of letting SQLite scan the full node/contract index for a small neighborhood.
pub(super) fn adjacent(
    conn: &Connection,
    node: i64,
    from: &str,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let contracts = has_contracts(conn)?;
    let contract_edges = if contracts {
        "UNION ALL SELECT dst,'serves '||protocol,confidence,evidence,key FROM contract_hops WHERE src=?1
         UNION ALL SELECT src,'←serves '||protocol,confidence,evidence,key FROM contract_hops WHERE dst=?1"
    } else {
        ""
    };
    let sql=format!(
        "WITH candidates AS (
           SELECT dst AS node,type AS label,confidence,evidence,NULL AS contract_key FROM edges WHERE src=?1
           UNION ALL
           SELECT src,'←'||type,confidence,evidence,NULL FROM edges WHERE dst=?1
           {contract_edges}
         ), grouped AS (
           SELECT c.node,c.label,max(c.confidence) confidence,min(c.evidence) evidence,c.contract_key,
                  coalesce(n.repo<>root.repo,0) cross_repo
           FROM candidates c CROSS JOIN nodes n ON n.id=c.node CROSS JOIN nodes root ON root.id=?1
           WHERE n.kind<>'contract endpoint' AND c.node<>?1
           GROUP BY c.node,c.label,c.contract_key ORDER BY cross_repo DESC,
               CASE WHEN label LIKE '%serves%' THEN 0 WHEN label LIKE '%translates' THEN 1
               WHEN label LIKE '%calls' THEN 2 WHEN label LIKE '%defines' THEN 7 ELSE 4 END,
               confidence DESC,n.ref,c.label,c.contract_key LIMIT ?2
         ), reps AS (
           SELECT g.*, (SELECT min(chunk_id) FROM chunk_nodes WHERE node_id=g.node) chunk FROM grouped g
         )
         SELECT n.id,n.ref,n.kind,n.title,r.label,r.confidence,r.evidence,r.chunk,
                substr(coalesce(c.body,n.body,''),1,1000),r.cross_repo,
                EXISTS(SELECT 1 FROM node_roles WHERE node_id=n.id AND role='test'),r.contract_key
         FROM reps r JOIN nodes n ON n.id=r.node LEFT JOIN chunks c ON c.id=r.chunk
         ORDER BY r.cross_repo DESC,(r.label LIKE '%defines'),r.confidence DESC,n.ref,r.label"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt
        .query_map(params![node, limit as i64], |r| {
            Ok(Candidate {
                node: r.get(0)?,
                chunk: r.get(7)?,
                body: r.get(8)?,
                cross_repo: r.get(9)?,
                test: r.get(10)?,
                contract_key: r.get(11)?,
                item: Related {
                    from: from.into(),
                    reference: r.get(1)?,
                    kind: r.get(2)?,
                    title: r.get(3)?,
                    edge: r.get(4)?,
                    confidence: r.get(5)?,
                    evidence: r.get(6)?,
                    score: 0.0,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// A low-confidence fallback for a genuinely isolated seed in a small endpoint neighborhood.
/// Stop before choosing arbitrarily from a larger file.
pub(super) fn isolated_contracts(
    conn: &Connection,
    node: i64,
    from: &str,
) -> Result<Vec<Candidate>> {
    const PEERS: usize = 6;
    if !has_contracts(conn)? {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare_cached(
        "SELECT peer.id FROM nodes root CROSS JOIN nodes peer
         ON peer.repo=root.repo AND peer.rev=root.rev AND peer.path=root.path
         WHERE root.id=? AND peer.id<>root.id
           AND NOT EXISTS(SELECT 1 FROM node_roles WHERE node_id=peer.id AND role='test')
           AND (EXISTS(SELECT 1 FROM contract_hops WHERE src=peer.id)
                OR EXISTS(SELECT 1 FROM contract_hops WHERE dst=peer.id)) LIMIT ?",
    )?;
    let peers = statement
        .query_map(params![node, (PEERS + 1) as i64], |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if peers.len() > PEERS {
        return Ok(Vec::new());
    }
    let mut output = Vec::new();
    for peer in peers {
        for mut candidate in adjacent(conn, peer, from, 12)?
            .into_iter()
            .filter(|item| item.contract_key.is_some())
            .take(3)
        {
            candidate.item.confidence *= 0.55;
            candidate.item.evidence = format!(
                "isolated seed same-file endpoint | {}",
                candidate.item.evidence
            );
            output.push(candidate);
        }
    }
    Ok(output)
}

/// Older indexes can still serve file and language edges before rebuilding.
pub(super) fn has_contracts(conn: &Connection) -> Result<bool> {
    let mut s = conn.prepare_cached("SELECT user_version FROM pragma_user_version")?;
    Ok(s.query_row([], |row| row.get::<_, i64>(0))? >= 4)
}

/// Clone a selected provenance result when a seed finds a stronger route.
fn copy_related(result: &Related) -> Related {
    Related {
        from: result.from.clone(),
        reference: result.reference.clone(),
        kind: result.kind.clone(),
        title: result.title.clone(),
        edge: result.edge.clone(),
        confidence: result.confidence,
        evidence: result.evidence.clone(),
        score: result.score,
    }
}

/// Compute deterministic graph coverage without involving the embedding provider.
pub fn stats(conn: &Connection) -> Result<serde_json::Value> {
    let tally = |sql: &str| -> Result<BTreeMap<String, i64>> {
        let mut query = conn.prepare(sql)?;
        Ok(query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let nodes = tally("SELECT kind,count(*) FROM nodes GROUP BY kind")?;
    let edges = tally("SELECT type,count(*) FROM edges GROUP BY type")?;
    let cross_repo = tally(
        "SELECT e.type,count(*) FROM edges e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
        WHERE a.repo<>b.repo GROUP BY e.type",
    )?;
    let roles = tally("SELECT role,count(*) FROM node_roles GROUP BY role")?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='unresolved_links')",
        [],
        |r| r.get(0),
    )?;
    let unresolved = if exists {
        tally("SELECT type,count(*) FROM unresolved_links GROUP BY type")?
    } else {
        BTreeMap::new()
    };
    let mut endpoints = Vec::new();
    if has_contracts(conn)? {
        let mut stmt=conn.prepare(
            "SELECT protocol,role,count(*),sum(resolution IS NULL) FROM endpoints GROUP BY protocol,role ORDER BY protocol,role")?;
        endpoints=stmt.query_map([],|row|{
            let total:i64=row.get(2)?;
            let resolved:i64=row.get(3)?;
            Ok(serde_json::json!({"protocol":row.get::<_,String>(0)?,"role":row.get::<_,String>(1)?,
                "total":total,"resolved":resolved,"unresolved":total-resolved}))
        })?.collect::<rusqlite::Result<_>>()?;
    }
    Ok(
        serde_json::json!({ "nodes":nodes, "edges":edges, "cross_repo":cross_repo, "roles":roles,
        "unresolved":unresolved, "endpoints":endpoints }),
    )
}

static WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{L}\d_]{3,}").unwrap_or_else(|e| panic!("checked query words: {e}"))
});

/// Retain meaningful query terms for local evidence scoring.
pub(super) fn words(query: &str) -> BTreeSet<String> {
    WORDS
        .find_iter(query)
        .map(|m| m.as_str().to_lowercase())
        .filter(|term| {
            ![
                "what", "where", "which", "who", "the", "for", "does", "with", "that", "and",
                "are", "how",
            ]
            .contains(&term.as_str())
        })
        .collect()
}

/// Return up to three non-overlapping source windows with exact line numbers.
pub fn evidence_windows(
    source: &str,
    question: &str,
    range: Option<Lines>,
) -> Vec<(usize, String)> {
    let rows: Vec<_> = source.lines().collect();
    let low = range.map_or(1, |r| r.first).max(1);
    let high = range.map_or(rows.len(), |r| r.last).min(rows.len());
    if low > high {
        return Vec::new();
    }
    let terms = words(question);
    let mut ranked: Vec<_> = (low..=high)
        .map(|line| {
            let text = rows[line - 1].to_lowercase();
            let hits = terms
                .iter()
                .filter(|term| text.contains(term.as_str()))
                .count();
            (line, hits)
        })
        .filter(|&(_, hits)| hits > 0)
        .collect();
    ranked.sort_by_key(|&(line, hits)| (std::cmp::Reverse(hits), line));
    let mut selected = Vec::<usize>::new();
    for (line, _) in ranked {
        if selected.iter().all(|other| other.abs_diff(line) > 6) {
            selected.push(line);
        }
        if selected.len() == 3 {
            break;
        }
    }
    if selected.is_empty() {
        selected.push(low);
    }
    let mut lines = BTreeSet::new();
    for line in selected {
        lines.extend(line.saturating_sub(3).max(low)..=line.saturating_add(3).min(high));
    }
    lines
        .into_iter()
        .map(|i| (i, rows[i - 1].to_owned()))
        .collect()
}
