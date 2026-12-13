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

use super::view::{Candidate, Neighborhoods, has_contracts, isolated_contracts, neighbors, words};
use crate::reference::{FileRef, Lines};
use crate::scope::Scope;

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
    Regex::new(r"[\w.-]+@(?:HEAD|[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+|[0-9a-f]{7,64}):")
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
         AND (?4 OR rev LIKE ?3||'%') ORDER BY ref LIMIT 1",
        )?
        .query_row(
            params![
                file.repo,
                file.path,
                file.rev,
                crate::reference::valid_base(file.rev)
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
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
                min(s.last_line,?4)-max(s.first_line,?5) DESC,s.last_line-s.first_line,n.ref LIMIT 1")?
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
    files: Vec<String>,
    score: f64,
    in_scope: bool,
    first_contract: bool,
    focus: Option<Lines>,
}

const BEAM: usize = 6;
const FILE_VISITS: usize = 4;

/// Attach directly referenced constants and a topical contract's other endpoint to an evidence pack.
pub fn evidence_dependencies(
    conn: &Connection,
    refs: &[&str],
    query: &str,
    include_predicates: bool,
) -> Result<Vec<String>> {
    let intent = Intent::new(query);
    if intent.topics.is_empty() {
        return Ok(Vec::new());
    }
    let mut known = HashSet::new();
    let mut output = Vec::new();
    for reference in refs.iter().take(6) {
        let Some(node) = locate(conn, reference)? else {
            continue;
        };
        let candidate = neighbors(None, conn, node, reference, 18)?
            .into_iter()
            .filter_map(|row| {
                let item = &row.item;
                let fit = if let Some(key) = &row.contract_key {
                    intent.contract_fit(key, &item.evidence)
                } else if item.edge == "references" && item.title.ends_with("(constant)") {
                    1.0 + intent.overlap(&item.title) as f64
                } else if include_predicates
                    && item.edge == "calls"
                    && item.title.split(['(', ' ']).next().is_some_and(|name| {
                        ["is_", "has_", "can_", "should_", "validate_", "check_"]
                            .iter()
                            .any(|prefix| name.starts_with(prefix))
                    })
                {
                    intent.overlap(&item.title) as f64
                } else {
                    return None;
                };
                (fit >= 0.75 && !row.test && FileRef::parse(&item.reference).is_ok())
                    .then_some((fit * item.confidence, item.reference.clone()))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        if let Some((_, reference)) = candidate
            && known.insert(reference.clone())
        {
            output.push(reference);
            if output.len() == 4 {
                break;
            }
        }
    }
    Ok(output)
}

/// A constant or callee declaration referenced from an evidence source.
#[derive(Debug, Clone)]
pub struct Definition {
    /// Index of the referring ref in the supplied list.
    pub from: usize,
    /// Exact declaration ref.
    pub reference: String,
    /// Declared identifier without its path or kind suffix.
    pub name: String,
    /// `references` for a constant or `calls` for a callee.
    pub edge: String,
    /// Referring line recorded by the graph edge, when the edge carries coordinates.
    pub site: Option<Lines>,
}

/// List the non-test constants and functions that each ref verifiably references or calls,
/// with the referring site, so a caller can attach the definitions its evidence relies on.
pub fn evidence_definitions(conn: &Connection, refs: &[&str]) -> Result<Vec<Definition>> {
    let mut output = Vec::new();
    for (from, reference) in refs.iter().enumerate().take(8) {
        let Some(node) = locate(conn, reference)? else {
            continue;
        };
        let file = file_of(reference);
        for row in neighbors(None, conn, node, reference, 96)? {
            let item = &row.item;
            let title = semantic_title(&item.reference, &item.title);
            let constant = item.edge == "references" && title.ends_with("(constant)");
            let callee = item.edge == "calls"
                && (title.ends_with("(function)") || title.ends_with("(method)"));
            if !(constant || callee) || row.test || FileRef::parse(&item.reference).is_err() {
                continue;
            }
            let declared = title.rsplit_once(" (").map_or(title, |(name, _)| name);
            let name = declared
                .rsplit(['.', ':', ' '])
                .next()
                .unwrap_or(declared)
                .trim();
            if name.is_empty() {
                continue;
            }
            output.push(Definition {
                from,
                reference: item.reference.clone(),
                name: name.to_owned(),
                edge: item.edge.clone(),
                site: evidence_site(&item.evidence, &file),
            });
        }
    }
    Ok(output)
}

/// Resolve an identifier used in a source ref to the constant declared under that name in
/// the same file, or to the only such constant in the same repository snapshot.
pub fn constant_declaration(
    conn: &Connection,
    reference: &str,
    name: &str,
) -> Result<Option<String>> {
    let Ok(file) = FileRef::parse(reference) else {
        return Ok(None);
    };
    let rows = conn
        .prepare_cached(
            // The unary plus keeps the planner on the selective symbol-name index.
            "SELECT ref,path FROM nodes WHERE symbol_key=?1 AND +kind='symbol' AND repo=?2 AND rev=?3
             AND title LIKE '%(constant)' ORDER BY ref LIMIT 8",
        )?
        .query_map(params![name, file.repo, file.rev], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some((found, _)) = rows.iter().find(|(_, path)| path == file.path) {
        return Ok(Some(found.clone()));
    }
    Ok(if rows.len() == 1 {
        rows.into_iter().next().map(|(found, _)| found)
    } else {
        None
    })
}

/// Resolve caller-selected graph roots for evidence diagnostics.
pub fn trace_roots(conn: &Connection, refs: &[&str]) -> Result<Vec<i64>> {
    refs.iter()
        .map(|reference| locate(conn, reference))
        .collect::<Result<Vec<_>>>()
        .map(|roots| roots.into_iter().flatten().collect())
}

/// Traverse at most two directional paths with a bounded typed beam.
pub fn trace(conn: &Connection, refs: &[&str], query: &str, depth: usize) -> Result<Vec<Chain>> {
    trace_scoped(conn, refs, query, depth, None)
}

/// Prefer graph walks that touch the scope, regardless of where their other hops lead.
pub fn trace_scoped(
    conn: &Connection,
    refs: &[&str],
    query: &str,
    depth: usize,
    scope: Option<&Scope>,
) -> Result<Vec<Chain>> {
    trace_ranked(conn, refs, query, depth, |_| None, None, scope)
}

/// Rank lexical evidence and reuse the search session's handler similarity when available.
pub(crate) fn trace_ranked(
    conn: &Connection,
    refs: &[&str],
    query: &str,
    depth: usize,
    cosine: impl Fn(i64) -> Option<f64>,
    graph: Option<&Neighborhoods>,
    scope: Option<&Scope>,
) -> Result<Vec<Chain>> {
    let intent = Intent::new(query);
    let mut roots = roots(conn, refs, &intent, &cosine, scope)?;
    rank(&mut roots);
    roots.truncate(5);
    let mut frontier = roots.clone();
    let mut complete = Vec::new();
    let mut cache = HashMap::<i64, Vec<Candidate>>::new();
    let mut relevance_cache = HashMap::new();
    for level in 0..depth.min(6) {
        let mut onward = Vec::new();
        for current in &frontier {
            let neighbors = match cache.entry(current.id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let mut found = neighbors(graph, conn, current.id, &current.root, 32)?;
                    if level == 0
                        && !intent.topics.is_empty()
                        && found.iter().all(|node| {
                            node.test
                                || !walk_target(node)
                                || edge_kind(&node.item.edge) == "defines"
                                    && intent.overlap(semantic_title(
                                        &node.item.reference,
                                        &node.item.title,
                                    )) == 0
                        })
                    {
                        found.extend(isolated_contracts(conn, current.id, &current.root)?);
                    }
                    entry.insert(found)
                }
            };
            let mut candidates: Vec<_> = neighbors
                .iter()
                .filter_map(|node| {
                    step(
                        current,
                        node,
                        &intent,
                        level,
                        &cosine,
                        &mut relevance_cache,
                        scope,
                    )
                })
                .collect();
            rank(&mut candidates);
            // Give at most one alternative per destination file to a single beam expansion.
            let mut destinations = HashSet::new();
            onward.extend(
                candidates
                    .into_iter()
                    .filter(|choice| {
                        choice.files.last().is_some_and(|file| {
                            let kind = choice
                                .hops
                                .last()
                                .map(|hop| edge_kind(&hop.kind))
                                .unwrap_or_default();
                            destinations.insert((file.clone(), kind.to_owned()))
                        })
                    })
                    .take(4),
            );
        }
        rank(&mut onward);
        let mut file_counts = HashMap::new();
        let mut root_counts = HashMap::new();
        onward.retain(|choice| {
            let file = file_counts.entry(choice.files.last().cloned()).or_insert(0);
            let root = root_counts.entry(choice.root.clone()).or_insert(0);
            if *file >= 2 || *root >= 3 {
                return false;
            }
            *file += 1;
            *root += 1;
            true
        });
        onward.truncate(BEAM);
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
        .map(|path| {
            Ok(Chain {
                root: path.root,
                hops: path.hops,
                unresolved: boundary(conn, path.id, &intent.topics)?,
            })
        })
        .collect()
}

/// Score concrete source anchors before exercising any remote path or fallback.
fn roots(
    conn: &Connection,
    refs: &[&str],
    intent: &Intent,
    cosine: &impl Fn(i64) -> Option<f64>,
    scope: Option<&Scope>,
) -> Result<Vec<Walk>> {
    let mut roots = Vec::new();
    let mut visited = HashSet::new();
    let mut describe = conn.prepare_cached(
        "SELECT n.ref,n.title,substr(coalesce(c.body,n.body,''),1,800),c.id,
            EXISTS(SELECT 1 FROM node_roles WHERE node_id=n.id AND role='test'),
            EXISTS(SELECT 1 FROM node_roles WHERE node_id=n.id AND role='production')
         FROM nodes n LEFT JOIN chunks c ON c.id=(
            SELECT min(chunk_id) FROM chunk_nodes WHERE node_id=n.id)
         WHERE n.id=?",
    )?;
    for (i, reference) in refs.iter().take(12).enumerate() {
        let Some(id) = locate(conn, reference)? else {
            continue;
        };
        if !visited.insert(id) {
            continue;
        }
        let (r, title, body, chunk, test, production) = describe.query_row([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })?;
        if test && refs.len() > 1 {
            continue;
        }
        let filename = file_of(&r);
        let title_match = intent.overlap(semantic_title(&r, &title)) as f64;
        let body_match = intent.overlap(&body) as f64;
        let scope_match = f64::from(
            intent
                .surface
                .iter()
                .any(|term| filename.contains(term.as_str())),
        );
        let handler = chunk.and_then(cosine).unwrap_or_default().clamp(0.0, 1.0);
        let path_match = intent.overlap(&filename).min(3) as f64;
        let score = 1.6 * title_match
            + 0.85 * path_match
            + 0.38 * body_match
            + 1.5 * scope_match
            + 1.5 * handler
            - i as f64 * 0.42
            + if production { 2.25 } else { 0.0 };
        roots.push(Walk {
            id,
            in_scope: scope.is_some_and(|scope| scope.matches(&r)),
            root: r,
            hops: Vec::new(),
            visited: vec![id],
            files: vec![filename],
            score,
            first_contract: false,
            focus: FileRef::parse(reference).ok().and_then(|file| file.lines),
        });
    }
    if !intent.topics.is_empty() && has_contracts(conn)? {
        // Start at a relevant call site declared by the seed's own symbol. A
        // same-file endpoint outside that declaration remains ineligible here.
        let mut anchors = conn.prepare_cached(
            "SELECT a.id,a.ref,h.key,h.evidence FROM edges e
             JOIN nodes a ON a.id=e.dst
             JOIN contract_hops h ON h.src=a.id
             WHERE e.src=? AND e.type='defines' AND a.kind IN ('contract anchor','symbol')
             AND NOT EXISTS(SELECT 1 FROM node_roles r WHERE r.node_id=a.id AND r.role='test')
             ORDER BY h.confidence DESC,a.ref,h.dst LIMIT 12",
        )?;
        let mut inside = Vec::new();
        for root in &roots {
            let entries = anchors.query_map([root.id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            let mut candidates = Vec::new();
            for entry in entries {
                let (id, reference, key, evidence) = entry?;
                let fit = intent.contract_fit(&key, &evidence);
                if fit >= 0.75 && !visited.contains(&id) {
                    candidates.push(Walk {
                        id,
                        files: vec![file_of(&reference)],
                        in_scope: scope.is_some_and(|scope| scope.matches(&reference)),
                        root: reference,
                        hops: Vec::new(),
                        visited: vec![id],
                        score: root.score + fit.min(4.0) - 0.6,
                        first_contract: false,
                        focus: root.focus,
                    });
                }
            }
            rank(&mut candidates);
            for candidate in candidates.into_iter().take(2) {
                if visited.insert(candidate.id) {
                    inside.push(candidate);
                }
            }
        }
        roots.extend(inside);
    }
    if !intent.topics.is_empty() && has_contracts(conn)? {
        let mut outgoing = conn.prepare_cached(
            "SELECT key,evidence FROM contract_hops WHERE src=? ORDER BY confidence DESC,dst LIMIT 12",
        )?;
        for root in &mut roots {
            let mut rows = outgoing.query([root.id])?;
            let mut fit = 0.0_f64;
            while let Some(row) = rows.next()? {
                fit = fit
                    .max(intent.contract_fit(row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?));
            }
            if fit >= 0.75 {
                root.score += fit.min(4.0) + 2.0;
            }
        }
    }
    let mut per_file = HashMap::new();
    rank(&mut roots);
    roots.retain(|node| {
        let count = per_file.entry(node.files[0].clone()).or_insert(0);
        *count += 1;
        *count <= 2
    });
    Ok(roots)
}

/// Edge kinds admitted by the evidence walker.
pub fn supported_hop(kind: &str) -> bool {
    hop_weight(edge_kind(kind)).is_some()
}

fn hop_weight(kind: &str) -> Option<f64> {
    Some(match kind {
        "serves" => 5.5,
        "translates" => 5.2,
        "calls" => 3.4,
        "produced_by" | "discussed_in" | "authored_by" | "changes" => 2.4,
        "implements" | "expands" => 2.8,
        "reads" | "writes" => 3.0,
        "part_of" | "references" | "configures" | "declared_in" | "serializes" | "deserializes"
        | "projects" => 1.9,
        "imports" | "documents" => 1.1,
        "defines" => 0.6,
        _ => return None,
    })
}

/// Keep only real neighbors and contextually justified transitions, tracking scope along the walk.
fn step(
    current: &Walk,
    node: &Candidate,
    intent: &Intent,
    level: usize,
    cosine: &impl Fn(i64) -> Option<f64>,
    relevance_cache: &mut HashMap<i64, usize>,
    scope: Option<&Scope>,
) -> Option<Walk> {
    if current.visited.contains(&node.node) || node.test || !walk_target(node) {
        return None;
    }
    let edge = node.item.edge.trim_start_matches('←');
    let typ = edge_kind(edge);
    let mut weight = hop_weight(typ)?;
    if node.item.kind == "file"
        && matches!(typ, "defines" | "imports" | "references")
        && !intent.imports
    {
        return None;
    }
    let title = semantic_title(&node.item.reference, &node.item.title);
    let relevance = *relevance_cache
        .entry(node.node)
        .or_insert_with(|| intent.overlap(title) * 2 + intent.overlap(&node.body));
    let isolated = node
        .item
        .evidence
        .starts_with("isolated seed same-file endpoint");
    if (typ == "defines" || typ == "documents") && relevance == 0 {
        return None;
    }
    if isolated && !current.hops.is_empty() {
        return None;
    }
    if level == 0
        && let Some(focus) = current.focus
    {
        let start = file_of(&current.root);
        // Prefer evidence in the explicitly selected source range while still
        // allowing a verified call elsewhere in its containing declaration.
        if let Some(lines) = evidence_site(&node.item.evidence, &start) {
            weight += if lines.first <= focus.last && focus.first <= lines.last {
                1.8
            } else {
                -0.9
            };
        }
    }
    let cross = node.cross_repo && matches!(typ, "serves" | "calls" | "translates");
    if let Some(key) = &node.contract_key {
        let fit = intent.contract_fit(key, &node.item.evidence);
        let threshold = if isolated || node.item.edge.starts_with('←') {
            1.0
        } else {
            0.75
        };
        if !intent.topics.is_empty() && fit < threshold {
            return None;
        }
        weight += fit.min(8.0) + f64::from(!current.first_contract) * 0.6;
    }
    let semantic = node
        .chunk
        .and_then(cosine)
        .unwrap_or_default()
        .clamp(0.0, 1.0);
    weight += (relevance as f64).min(8.0) * 0.32 + 0.7 * semantic;
    if cross && (relevance > 0 || node.contract_key.is_some()) {
        weight += 2.2;
    }
    if isolated {
        weight -= 1.4;
    }
    let direction = if node.item.edge.starts_with('←') {
        "←"
    } else {
        "→"
    };
    if matches!(typ, "calls" | "serves" | "translates") {
        weight += if (direction == "←") == intent.incoming {
            0.75
        } else {
            -0.5
        };
    }
    if let Some(previous) = current.hops.last() {
        if previous.direction != direction && matches!(typ, "calls" | "references" | "imports") {
            weight -= 1.8;
        }
        if typ == "serves" && previous.kind.starts_with("serves") {
            if previous.direction != direction {
                return None;
            }
            weight -= 1.9;
        }
    }
    if matches!(typ, "calls" | "references")
        && title
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .is_some_and(|name| {
                ["clone", "default", "new", "fmt", "into", "from", "as_str"].contains(&name)
                    && !intent.topics.contains(name)
            })
    {
        weight -= 2.2;
    }
    if weight < 1.0 {
        return None;
    }
    let file = file_of(&node.item.reference);
    if current.files.iter().filter(|known| **known == file).count() >= FILE_VISITS {
        return None;
    }
    let mut next = current.clone();
    next.id = node.node;
    next.visited.push(node.node);
    next.files.push(file);
    next.first_contract |= node.contract_key.is_some();
    next.in_scope |= scope.is_some_and(|scope| scope.matches(&node.item.reference));
    next.score += weight * node.item.confidence / (1.0 + 0.50 * level as f64);
    next.hops.push(Hop {
        target: node.item.reference.clone(),
        kind: edge.into(),
        direction,
        evidence: node.item.evidence.clone(),
    });
    Some(next)
}

/// Order walks with a one-time bonus for reaching the preferred scope.
fn rank(paths: &mut [Walk]) {
    let score = |path: &Walk| {
        path.score + if path.first_contract { 2.0 } else { 0.0 } + f64::from(path.in_scope)
    };
    paths.sort_by(|a, b| {
        score(b)
            .total_cmp(&score(a))
            .then(a.root.cmp(&b.root))
            .then_with(|| {
                a.hops
                    .iter()
                    .map(|hop| (&hop.target, &hop.kind, hop.direction))
                    .cmp(
                        b.hops
                            .iter()
                            .map(|hop| (&hop.target, &hop.kind, hop.direction)),
                    )
            })
    });
}

/// Repository and package containers are not evidence hops.
fn walk_target(node: &Candidate) -> bool {
    !matches!(
        node.item.kind.as_str(),
        "repo" | "external package/module" | "package"
    ) && (node.item.kind != "commit"
        || matches!(
            edge_kind(&node.item.edge),
            "produced_by" | "discussed_in" | "changes"
        ))
}

/// Parse the actual relation, independently of target direction and protocol name.
fn edge_kind(edge: &str) -> &str {
    edge.trim_start_matches('←')
        .split_whitespace()
        .next()
        .unwrap_or(edge)
}

/// Extract a reference's source coordinates from the evidence that established a hop.
fn evidence_site(evidence: &str, file: &str) -> Option<Lines> {
    let offsets = evidence
        .strip_prefix(file)
        .or_else(|| evidence.split_once(file).map(|(_, tail)| tail))?;
    let range = offsets.strip_prefix(':')?;
    let end = range
        .find(|ch: char| !ch.is_ascii_digit() && ch != '-')
        .unwrap_or(range.len());
    range[..end].parse().ok()
}

/// Extract the coordinates already recorded by the edge, so a copied chain
/// can pack the dispatch line as well as the enclosing declarations.
pub fn proof_sites(evidence: &str) -> impl Iterator<Item = &str> {
    static SITE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"[A-Za-z0-9_.-]+@(?:HEAD|[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+|[0-9a-f]{7,64}):[^\s:<>⟨⟩\[\]|]+:[0-9]+(?:-[0-9]+)?",
        )
        .unwrap_or_else(|error| panic!("checked evidence-site pattern: {error}"))
    });
    SITE.find_iter(evidence)
        .map(|site| site.as_str())
        .filter(|value| FileRef::parse(value).is_ok())
}

fn file_of(reference: &str) -> String {
    FileRef::parse(reference).map_or_else(
        |_| reference.into(),
        |file| format!("{}@{}:{}", file.repo, file.rev, file.path),
    )
}

/// Symbol titles can be prefixed with repository and path, which aren't handler evidence.
fn semantic_title<'a>(reference: &str, title: &'a str) -> &'a str {
    FileRef::parse(reference)
        .ok()
        .and_then(|file| {
            Some(
                title
                    .strip_prefix(file.repo)?
                    .trim_start()
                    .strip_prefix(file.path)?
                    .trim_start(),
            )
        })
        .unwrap_or(title)
}

struct Intent {
    topics: BTreeSet<String>,
    surface: BTreeSet<String>,
    incoming: bool,
    imports: bool,
}

impl Intent {
    /// Keep code surface preferences separate from the terms that qualify a contract.
    fn new(query: &str) -> Self {
        let mut topics = tokens(query);
        let surface = topics
            .extract_if(.., |term| {
                matches!(term.as_str(), "web" | "terminal" | "cli" | "server")
            })
            .collect();
        let lower = query.to_ascii_lowercase();
        let incoming = [
            "who calls",
            "what calls",
            "called by",
            "who imports",
            "imported by",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern));
        let provenance = lower.starts_with("where ")
            && ["come from", "comes from", "originate", "defined"]
                .iter()
                .any(|term| lower.contains(term));
        let imports = lower.contains("import") || lower.contains("module");
        Self {
            topics,
            surface,
            incoming: incoming || provenance,
            imports,
        }
    }

    fn overlap(&self, text: &str) -> usize {
        tokens(text).intersection(&self.topics).count()
    }

    /// Match only the normalized key and the rule annotations, not repository/file names
    /// incidental to the proof. Anchor similarity alone cannot admit a contract.
    fn contract_fit(&self, key: &str, evidence: &str) -> f64 {
        let key_topics = tokens(key);
        let from_key: f64 = key_topics
            .intersection(&self.topics)
            .map(|term| contract_term(term))
            .sum();
        let mut annotations = BTreeSet::new();
        for piece in evidence.split('[').skip(1) {
            if let Some((rule, _)) = piece.split_once(']') {
                annotations.extend(tokens(rule));
            }
        }
        let from_rule: f64 = annotations
            .difference(&key_topics)
            .filter(|term| self.topics.contains(*term))
            .map(|term| contract_term(term))
            .sum();
        from_key * 2.0 + from_rule * 1.1
    }
}

/// An entity match alone is weak evidence for choosing a specific subresource.
fn contract_term(term: &str) -> f64 {
    if matches!(
        term,
        "session" | "pool" | "account" | "record" | "process" | "operation"
    ) {
        0.4
    } else {
        1.0
    }
}

/// Split identifiers and paths into exact terms. Drop generic traversal and UI vocabulary.
fn tokens(value: &str) -> BTreeSet<String> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\p{Lu}?\p{Ll}+|\p{Lu}+|\p{Lo}+|[0-9]+")
            .unwrap_or_else(|error| panic!("checked query token pattern: {error}"))
    });
    WORD.find_iter(value)
        .filter_map(|part| {
            let lower = part.as_str().to_lowercase();
            let word = if lower.len() > 4
                && ["sses", "ches", "shes", "xes"]
                    .iter()
                    .any(|tail| lower.ends_with(tail))
            {
                lower.strip_suffix("es").unwrap_or(&lower)
            } else if lower.len() > 4
                && lower.ends_with('s')
                && !lower.ends_with("ss")
                && !lower.ends_with("us")
            {
                lower.strip_suffix('s').unwrap_or(&lower)
            } else {
                &lower
            };
            if word.len() < 3
                || matches!(
                    word,
                    "the"
                        | "where"
                        | "which"
                        | "what"
                        | "how"
                        | "who"
                        | "doe"
                        | "does"
                        | "when"
                        | "why"
                        | "can"
                        | "from"
                        | "for"
                        | "with"
                        | "and"
                        | "get"
                        | "got"
                        | "via"
                        | "call"
                        | "request"
                        | "response"
                        | "read"
                        | "fetch"
                        | "load"
                        | "data"
                        | "value"
                        | "time"
                        | "source"
                        | "show"
                        | "find"
                        | "api"
                        | "function"
                        | "method"
                        | "handler"
                        | "endpoint"
                        | "client"
                        | "native"
                        | "adapter"
                        | "same"
                        | "file"
                        | "transport"
                        | "route"
                        | "hub"
                        | "agent"
                        | "panel"
                        | "card"
                        | "view"
                        | "list"
                        | "available"
                        | "typed"
                        | "literal"
                        | "reference"
                        | "match"
                        | "dispatch"
                        | "serde"
                        | "socket"
                        | "rpc"
                        | "contract"
                        | "http"
                        | "path"
                        | "observer"
                        | "resource"
                        | "observation"
                        | "wire"
                        | "schema"
                )
            {
                return None;
            }
            Some(word.into())
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    /// Distinguish a domain match from a generic entity or declaration annotation.
    #[test]
    fn contract_relevance_requires_a_topical_key_or_rule() {
        let intent = Intent::new("Which observation resource reads an initial task for a session?");
        assert!(intent.contract_fit("GET /sessions/{} op=session", "[route handler]") < 1.0);
        assert!(intent.contract_fit("bridge.overview", "[serde resource and method map]") < 1.0);
        assert!(
            intent.contract_fit(
                "GET /sessions/{}/initial-task op=initialTask",
                "[route handler]"
            ) >= 1.0
        );
        assert!(tokens("run.processes").contains("process"));
    }

    /// Write one synthetic source node with fixed snapshot coordinates.
    fn declaration(
        conn: &Connection,
        repo: &str,
        path: &str,
        line: i64,
        title: &str,
    ) -> Result<(i64, String)> {
        let rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let reference = format!("{repo}@{rev}:{path}:{line}-{line}");
        conn.execute(
            "INSERT INTO nodes(ref,kind,repo,rev,path,title) VALUES(?,'symbol',?,?,?,?)",
            params![reference, repo, rev, path, title],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO node_roles(node_id,role) VALUES(?,'production')",
            [id],
        )?;
        Ok((id, reference))
    }

    /// A near-tied walk through the preferred repo leads and retains its outside root and hop.
    #[test]
    fn scoped_trace_retains_cross_repository_hops() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::writable(&temp.path().join("scoped.sqlite"))?;
        let (root, root_ref) = declaration(&conn, "client", "request.rs", 1, "request")?;
        let (other, other_ref) = declaration(&conn, "alpha", "other.rs", 1, "handler")?;
        let (wanted, wanted_ref) = declaration(&conn, "server", "handler.rs", 1, "handler")?;
        let (storage, storage_ref) = declaration(&conn, "storage", "data.rs", 1, "persist")?;
        for (src, dst) in [
            (root, other),
            (root, wanted),
            (wanted, storage),
            (other, storage),
        ] {
            conn.execute(
                "INSERT INTO edges(src,dst,type,confidence,evidence) VALUES(?,?,'calls',1.0,'call')",
                params![src, dst],
            )?;
        }
        let unscoped = trace(&conn, &[&root_ref], "handler persist", 2)?;
        assert_eq!(unscoped[0].hops[0].target, other_ref);
        let scope = Scope::compile(Some("server"), None)?;
        let paths = trace_scoped(&conn, &[&root_ref], "handler persist", 2, Some(&scope))?;
        assert_eq!(paths[0].root, root_ref);
        assert_eq!(paths[0].hops[0].target, wanted_ref);
        assert_eq!(paths[0].hops[1].target, storage_ref);
        assert_eq!(paths[1].hops[0].target, other_ref);
        Ok(())
    }

    /// Register the consumer/provider projection at one exact protocol key.
    fn contract(conn: &Connection, src: i64, dst: i64, key: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO contract_hops(src,dst,protocol,key,confidence,evidence)
            VALUES(?,?,'http-route',?,0.97,?)",
            params![
                src,
                dst,
                key,
                format!(
                    "http-route {key} | source.ts:1 [client.get] → server.ts:2 [route handler]"
                )
            ],
        )?;
        Ok(())
    }

    /// Follow the actual caller and discard unrelated contracts, including those whose key matches.
    #[test]
    fn chains_require_reachability_and_contract_relevance() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::writable(&temp.path().join("chains.sqlite"))?;
        let (root, reference) = declaration(&conn, "ui", "terminal.ts", 20, "renderModelPicker")?;
        let (load, load_ref) = declaration(&conn, "ui", "terminal.ts", 40, "loadModels")?;
        let (other, _) = declaration(&conn, "ui", "terminal.ts", 70, "reloadDiagnosticModels")?;
        let (wanted, wanted_ref) = declaration(&conn, "run", "api.rs", 110, "listModels")?;
        let (wrong, wrong_ref) = declaration(&conn, "bridge", "api.rs", 150, "heldMessages")?;
        let (shadow, shadow_ref) = declaration(&conn, "diagnostics", "api.rs", 170, "listModels")?;
        conn.execute("INSERT INTO edges(src,dst,type,confidence,evidence) VALUES(?,?,'calls',1.0,'loads models')",[root,load])?;
        contract(&conn, root, wrong, "GET /bridge/held")?;
        contract(&conn, load, wanted, "GET /models op=listModels")?;
        contract(&conn, other, shadow, "GET /models op=listModels")?;
        let paths = trace(
            &conn,
            &[&reference],
            "Where does the model picker load available models?",
            4,
        )?;
        assert!(paths.iter().any(|chain| chain.hops.len() >= 2
            && chain.hops[0].target == load_ref
            && chain.hops[1].target == wanted_ref));
        assert!(
            paths
                .iter()
                .flat_map(|chain| &chain.hops)
                .all(|hop| hop.target != wrong_ref && hop.target != shadow_ref)
        );
        Ok(())
    }

    /// Allow a relevant orphan anchor in a small file and reject arbitrary choices in larger ones.
    #[test]
    fn isolated_file_fallback_is_relevant_and_bounded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::writable(&temp.path().join("isolated.sqlite"))?;
        let (_, orphan) = declaration(&conn, "ui", "isolated.ts", 10, "renderModels")?;
        let (near, _) = declaration(&conn, "ui", "isolated.ts", 20, "loadModels")?;
        let (target, target_ref) = declaration(&conn, "run", "api.rs", 70, "models")?;
        contract(&conn, near, target, "GET /models")?;
        let paths = trace(&conn, &[&orphan], "load models", 2)?;
        assert!(
            paths
                .iter()
                .any(|chain| chain.hops.iter().any(|hop| hop.target == target_ref
                    && hop.evidence.starts_with("isolated seed same-file endpoint")))
        );
        let irrelevant = trace(&conn, &[&orphan], "read delivery incidents", 2)?;
        assert!(irrelevant.iter().all(|chain| chain.hops.is_empty()));
        for line in 30..37 {
            let (peer, _) = declaration(&conn, "ui", "isolated.ts", line, "otherEndpoint")?;
            contract(&conn, peer, target, "GET /models")?;
        }
        let crowded = trace(&conn, &[&orphan], "load models", 2)?;
        assert!(crowded.iter().all(|chain| chain.hops.is_empty()));
        Ok(())
    }

    /// Prefer semantic seed overlap over a higher-ranked weak anchor that shares a route.
    #[test]
    fn strongest_production_seed_starts_first() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::writable(&temp.path().join("roots.sqlite"))?;
        let (weak, weak_ref) = declaration(&conn, "ui", "generic.ts", 10, "initialize")?;
        let (strong, strong_ref) = declaration(&conn, "ui", "catalog.ts", 15, "loadModelCatalog")?;
        let (target, _) = declaration(&conn, "run", "api.rs", 30, "listModels")?;
        contract(&conn, weak, target, "GET /models")?;
        contract(&conn, strong, target, "GET /models")?;
        let paths = trace(
            &conn,
            &[&weak_ref, &strong_ref],
            "load available model catalog",
            2,
        )?;
        assert_eq!(
            paths.first().map(|chain| chain.root.as_str()),
            Some(strong_ref.as_str())
        );
        Ok(())
    }
}
