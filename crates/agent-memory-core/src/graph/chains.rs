//! Typed, direction-preserving walks over the same graph as related retrieval.

use anyhow::Result;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::sync::LazyLock;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
};

use super::view::{Candidate, adjacent, has_contracts, words};
use crate::reference::FileRef;

/// One ranked path with source-backed directional hops and an optional stopping reason.
#[derive(Debug, Clone, Serialize)]
pub struct Chain {
    /// Canonical seed ref.
    pub root: String,
    /// Ordered traversal steps.
    pub hops: Vec<Hop>,
    /// Relevant unresolved endpoint or call at the boundary.
    pub unresolved: Option<String>,
}

/// Evidence for a single typed graph neighbor.
#[derive(Debug, Clone, Serialize)]
pub struct Hop {
    /// Machine-readable target source ref.
    pub target: String,
    /// Edge kind and contract protocol, if applicable.
    pub kind: String,
    /// Direction from the previous source.
    pub direction: &'static str,
    /// Proven source coordinates and optional contract key.
    pub evidence: String,
}

static EVIDENCE_REV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\w.-]+@(?:origin/main|[0-9a-f]{7,64}):")
        .unwrap_or_else(|e| panic!("checked evidence revision pattern: {e}"))
});

impl Chain {
    /// Render a compact copyable path; refs are never truncated.
    pub fn render(&self, label: &str) -> String {
        let mut out = format!("{label} ⟨{}⟩", self.root);
        for hop in &self.hops {
            let proof = hop
                .evidence
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let proof = EVIDENCE_REV.replace_all(&proof, "");
            let proof = crate::chunk::prefix(&proof, 135);
            let _ = write!(
                out,
                " {} {} [{}] {} ⟨{}⟩",
                hop.direction, hop.kind, proof, hop.direction, hop.target
            );
        }
        if let Some(reason) = &self.unresolved {
            let _ = write!(out, " → unresolved [{reason}]");
        }
        out
    }
}

/// Accept exact refs, prose chunks, and arbitrary line ranges within an indexed source file.
pub(super) fn locate(conn: &Connection, reference: &str) -> Result<Option<i64>> {
    let exact=conn.prepare_cached("SELECT id FROM nodes WHERE ref=?1
        UNION ALL SELECT j.node_id FROM chunks c JOIN chunk_nodes j ON c.id=j.chunk_id WHERE c.ref=?1 LIMIT 1")?
        .query_row([reference],|r|r.get(0)).optional()?;
    if exact.is_some() {
        return Ok(exact);
    }
    if let Some(commit) = crate::store::commit_ref(conn, reference)? {
        return Ok(conn.prepare_cached("SELECT j.node_id FROM chunks c JOIN chunk_nodes j ON c.id=j.chunk_id WHERE c.ref=? LIMIT 1")?
            .query_row([commit],|r|r.get(0)).optional()?);
    }
    let Ok(file) = FileRef::parse(reference) else {
        return Ok(None);
    };
    let base: Option<(i64, String)> = conn
        .prepare_cached(
            "SELECT id,rev FROM nodes WHERE repo=?1 AND path=?2 AND kind IN ('file','migration')
         AND (?3='origin/main' OR rev LIKE ?3||'%') ORDER BY id LIMIT 1",
        )?
        .query_row(params![file.repo, file.path, file.rev], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let Some((id, rev)) = base else {
        return Ok(None);
    };
    if let Some(lines) = file.lines {
        let smallest=conn.prepare_cached(
            "SELECT n.id FROM nodes n JOIN spans s ON n.id=s.node_id
             WHERE n.repo=? AND n.rev=? AND n.path=? AND n.kind IN ('symbol','source span','contract anchor')
             AND s.first_line<=?4 AND s.last_line>=?5
             ORDER BY (s.first_line<=?5 AND s.last_line>=?4) DESC,
                min(s.last_line,?4)-max(s.first_line,?5) DESC,s.last_line-s.first_line,n.id LIMIT 1")?
            .query_row(params![file.repo,rev,file.path,lines.last as i64,lines.first as i64],|r|r.get(0)).optional()?;
        return Ok(smallest.or(Some(id)));
    }
    Ok(Some(id))
}

#[derive(Clone)]
struct Walk {
    id: i64,
    root: String,
    hops: Vec<Hop>,
    visited: Vec<i64>,
    score: f64,
    crosses: bool,
}

/// Traverse at most two directional paths with a bounded typed beam.
pub fn trace(conn: &Connection, refs: &[&str], query: &str, depth: usize) -> Result<Vec<Chain>> {
    let terms = words(query);
    let mut roots = Vec::new();
    let mut locations = HashSet::new();
    let mut describe=conn.prepare_cached(
        "SELECT ref,repo,path,EXISTS(SELECT 1 FROM node_roles WHERE node_id=n.id AND role='test') FROM nodes n WHERE id=?",
    )?;
    for (i, reference) in refs.iter().take(12).enumerate() {
        let Some(id) = locate(conn, reference)? else {
            continue;
        };
        let (r, repo, path, test) = describe.query_row([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?;
        if test && refs.len() > 1 {
            continue;
        }
        if !locations.insert((repo, path.unwrap_or_else(|| r.clone()))) {
            continue;
        }
        roots.push(Walk {
            id,
            root: r,
            hops: Vec::new(),
            visited: vec![id],
            score: -0.2 * i as f64,
            crosses: false,
        });
        if roots.len() == 4 {
            break;
        }
    }
    let mut frontier = roots.clone();
    let mut complete = Vec::new();
    let mut cache = HashMap::<i64, Vec<Candidate>>::new();
    for level in 0..depth.min(6) {
        let mut onward = Vec::new();
        for current in &frontier {
            let adjacent = match cache.entry(current.id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(adjacent(conn, current.id, &current.root, 32)?)
                }
            };
            let mut candidates = Vec::new();
            for node in adjacent {
                if current.visited.contains(&node.node)
                    || node.test
                    || matches!(
                        node.item.kind.as_str(),
                        "repo" | "external package/module" | "commit" | "package"
                    )
                {
                    continue;
                }
                let edge = node.item.edge.trim_start_matches('←');
                let typ = edge.split_whitespace().next().unwrap_or(edge);
                let mut weight = match typ {
                    "serves" => 6.0,
                    "translates" => 5.5,
                    "calls" => 4.0,
                    "reads" | "writes" => 3.4,
                    "part_of" | "references" | "configures" | "declared_in" => 2.0,
                    "imports" | "documents" => 1.2,
                    "defines" => 0.6,
                    _ => continue,
                };
                let title = node.item.title.to_ascii_lowercase();
                let text =
                    format!("{title} {} {}", node.body, node.item.evidence).to_ascii_lowercase();
                let relevance = terms
                    .iter()
                    .filter(|term| text.contains(term.as_str()))
                    .count()
                    .min(7);
                if typ == "defines" && relevance == 0 && level > 0 {
                    continue;
                }
                let cross = node.cross_repo && matches!(typ, "serves" | "calls" | "translates");
                weight += relevance as f64 * 0.48 + if cross { 3.5 } else { 0.0 };
                if typ == "defines" || typ == "documents" {
                    weight -= 0.5;
                }
                if node.item.evidence.starts_with("same-file endpoint") {
                    weight -= 1.4;
                }
                if matches!(typ, "calls" | "references")
                    && ["clone", "default", "new", "fmt", "into", "from", "as_str"]
                        .iter()
                        .any(|helper| {
                            title.contains(&format!(" {helper} (")) && !terms.contains(*helper)
                        })
                {
                    weight -= 2.2;
                }
                let direction = if node.item.edge.starts_with('←') {
                    "←"
                } else {
                    "→"
                };
                if current
                    .hops
                    .last()
                    .is_some_and(|last| last.direction != direction)
                    && matches!(typ, "calls" | "references" | "imports")
                {
                    weight -= 1.8;
                }
                if typ == "serves"
                    && current.hops.last().is_some_and(|last| {
                        last.kind.starts_with("serves") && last.direction != direction
                    })
                {
                    continue;
                }
                if typ == "serves"
                    && current
                        .hops
                        .last()
                        .is_some_and(|last| last.kind.starts_with("serves"))
                {
                    weight -= 1.9;
                }
                if weight < 1.0 {
                    continue;
                }
                let mut choice = current.clone();
                choice.id = node.node;
                choice.visited.push(node.node);
                choice.crosses |= cross;
                choice.score += weight * node.item.confidence / (1.0 + 0.45 * level as f64);
                choice.hops.push(Hop {
                    target: node.item.reference.clone(),
                    kind: edge.into(),
                    direction,
                    evidence: node.item.evidence.clone(),
                });
                candidates.push(choice);
            }
            rank(&mut candidates);
            onward.extend(candidates.into_iter().take(2));
        }
        rank(&mut onward);
        onward.truncate(4);
        if onward.is_empty() {
            break;
        }
        complete.extend(onward.iter().cloned());
        frontier = onward;
    }
    if complete.is_empty() {
        complete = roots;
    }
    rank(&mut complete);
    let mut shown = HashSet::new();
    complete
        .into_iter()
        .filter(|path| {
            shown.insert((
                path.root.clone(),
                path.hops.first().map(|hop| hop.target.clone()),
            ))
        })
        .take(2)
        .map(|p| {
            Ok(Chain {
                root: p.root,
                hops: p.hops,
                unresolved: boundary(conn, p.id, &terms)?,
            })
        })
        .collect()
}

fn rank(paths: &mut [Walk]) {
    paths.sort_by(|a, b| {
        b.crosses
            .cmp(&a.crosses)
            .then_with(|| b.score.total_cmp(&a.score))
            .then(a.id.cmp(&b.id))
    });
}

/// Surface a bounded unresolved consumer at the terminal node.
fn boundary(conn: &Connection, id: i64, terms: &BTreeSet<String>) -> Result<Option<String>> {
    if !has_contracts(conn)? {
        return Ok(None);
    }
    let mut stmt=conn.prepare_cached(
        "SELECT protocol,coalesce(key,'(dynamic)'),resolution,evidence FROM endpoints
         WHERE owner_id=? AND role='consumer' AND resolution IS NOT NULL ORDER BY key IS NULL,node_id LIMIT 12")?;
    let rows = stmt.query_map([id], |r| {
        Ok(format!(
            "{} {} at {} ({})",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(2)?
        ))
    })?;
    let mut best = None;
    for row in rows {
        let text = row?;
        let score = words(&text).intersection(terms).count();
        if best.as_ref().is_none_or(|(old, _)| score > *old) {
            best = Some((score, text));
        }
    }
    Ok(best.map(|(_, text)| text))
}
