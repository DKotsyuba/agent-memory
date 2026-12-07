//! Human search output using the family template conventions.

use std::{collections::BTreeMap, fmt::Write};

use agent_memory_core::{chunk::prefix, graph::Chain};
use anyhow::Result;
use serde::Serialize;

use crate::QueryResult;

const DEFAULT_BYTES: usize = 3 * 1024;

/// Keep the ranked seeds, then spend the remaining output budget on evidence and links.
pub(crate) fn search(result: &QueryResult, mcp: bool) -> Result<String> {
    let mut env = minijinja::Environment::empty();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_formatter(agent_mcp_presentation::json_bool_formatter);
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.set_keep_trailing_newline(true);
    env.set_fuel(Some(100_000));
    env.add_template("search", include_str!("templates/search.txt.j2"))?;
    let template = env.get_template("search")?;
    let mut hits: Vec<_> = result
        .hits
        .iter()
        .map(|row| Hit {
            reference: &row.hit.reference,
            role: &row.role,
            also_in: row.also_in.join(", "),
            preview: preview(&row.hit.body),
            parent: row
                .parent
                .as_deref()
                .filter(|_| row.kind.as_deref() == Some("source span")),
        })
        .collect();
    let mut positions = BTreeMap::new();
    let mut related: Vec<Related<'_>> = Vec::new();
    for row in &result.related {
        let index = *positions.entry(&row.reference).or_insert_with(|| {
            let at = related.len();
            related.push(Related {
                reference: &row.reference,
                edges: Vec::new(),
            });
            at
        });
        let edges = &mut related[index].edges;
        if !edges.contains(&row.edge.as_str()) {
            edges.push(&row.edge);
        }
    }
    let chain = (!result.chains.is_empty()).then(|| {
        result.chains[..chain_count(&result.chains)]
            .iter()
            .map(compact_chain)
            .collect::<Vec<_>>()
            .join("\n")
    });
    let render = |hits: &[Hit<'_>], related: &[Related<'_>], chain: Option<&str>| {
        let links: Vec<_> = related
            .iter()
            .map(|row| (row.edges.join(", "), row.reference))
            .collect();
        template.render(minijinja::context! {hits=>hits,related=>links,chain=>chain,mcp=>mcp})
    };
    let mut output = render(&hits, &related, chain.as_deref())?;
    if hits.len() <= 5 && output.len() > DEFAULT_BYTES {
        while related.len() > 2 && output.len() > DEFAULT_BYTES {
            related.pop();
            output = render(&hits, &related, chain.as_deref())?;
        }
        if output.len() > DEFAULT_BYTES {
            for hit in &mut hits {
                hit.preview
                    .truncate(hit.preview.find('\n').unwrap_or(hit.preview.len()));
            }
            output = render(&hits, &related, chain.as_deref())?;
        }
        while !related.is_empty() && output.len() > DEFAULT_BYTES {
            related.pop();
            output = render(&hits, &related, chain.as_deref())?;
        }
        if output.len() > DEFAULT_BYTES {
            for hit in &mut hits {
                hit.preview.clear();
                hit.parent = None;
                hit.also_in.truncate(prefix(&hit.also_in, 96).len());
            }
            output = render(&hits, &[], chain.as_deref())?;
        }
        // Preserve the full seed refs even for unusually long repository paths.
        if output.len() > DEFAULT_BYTES {
            output = render(&hits, &[], None)?;
        }
    }
    Ok(output)
}

/// Use the first two meaningful lines, with bounded UTF-8 snippets.
fn preview(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(2)
        .map(|line| prefix(line, 96))
        .collect::<Vec<_>>()
        .join("\n   ")
}

/// Keep the alternate route when both compact paths fit the chain allowance.
pub(crate) fn chain_count(paths: &[Chain]) -> usize {
    if paths.len() < 2 {
        return paths.len();
    }
    let bytes = paths[..2]
        .iter()
        .map(|chain| compact_chain(chain).len())
        .sum::<usize>();
    if bytes <= 1500 { 2 } else { 1 }
}

/// Retain typed hops and endpoint keys without repeating the source ref in edge evidence.
pub(crate) fn compact_chain(chain: &Chain) -> String {
    let mut out = format!("chain: ⟨{}⟩", chain.root);
    let mut origin = chain.root.as_str();
    let mut sites = Vec::new();
    for hop in &chain.hops {
        let key = hop
            .evidence
            .rsplit_once(" [")
            .and_then(|(_, suffix)| suffix.strip_suffix(']'));
        let _ = write!(out, " {} {}", hop.direction, hop.kind);
        if let Some(key) = key {
            let _ = write!(out, " [{}]", prefix(key, 76));
        }
        let _ = write!(out, " ⟨{}⟩", hop.target);
        if sites.len() < 2
            && matches!(
                hop.kind.split(' ').next(),
                Some("calls" | "serves" | "translates")
            )
        {
            for site in agent_memory_core::graph::proof_sites(&hop.evidence) {
                if site == origin || site == hop.target || sites.contains(&site) {
                    continue;
                }
                sites.push(site);
                if sites.len() == 2 {
                    break;
                }
            }
        }
        origin = &hop.target;
    }
    if let Some(reason) = &chain.unresolved {
        let _ = write!(out, " → unresolved [{}]", prefix(reason, 120));
    }
    if !sites.is_empty() {
        out.push_str(" | sites");
        for site in sites {
            let _ = write!(out, " ⟨{site}⟩");
        }
    }
    out
}

#[derive(Serialize)]
struct Hit<'a> {
    reference: &'a str,
    role: &'a str,
    also_in: String,
    preview: String,
    parent: Option<&'a str>,
}

#[derive(Serialize)]
struct Related<'a> {
    reference: &'a str,
    edges: Vec<&'a str>,
}

/// Rank navigable cross-repository links before local links and mark other endpoints.
pub(crate) fn show_navigation(
    out: &mut impl std::io::Write,
    labels: &agent_memory_core::reference::Labels,
    mut links: Vec<agent_memory_core::graph::Related>,
    unresolved: Vec<(String, String, String)>,
) -> Result<()> {
    use agent_memory_core::reference::{FileRef, openable};
    links.sort_by_key(|link| {
        let cross = match (FileRef::parse(&link.from), FileRef::parse(&link.reference)) {
            (Ok(a), Ok(b)) => a.repo != b.repo,
            _ => false,
        };
        (
            !openable(&link.reference),
            !cross,
            !link.edge.contains("serves"),
        )
    });
    let mut shown = std::collections::BTreeSet::new();
    let mut count = 0;
    for link in &links {
        let reference = labels.canonical(&link.reference);
        if !openable(&reference) || !shown.insert(reference.clone()) || reference.len() > 200 {
            continue;
        }
        writeln!(out, "  {} {reference}", link.edge)?;
        count += 1;
        if count == 3 {
            break;
        }
    }
    let external = links
        .iter()
        .filter(|link| !openable(&link.reference))
        .count();
    if external + unresolved.len() > 0 {
        writeln!(
            out,
            "  {external} external and {} unresolved endpoints (non-openable)",
            unresolved.len()
        )?;
    }
    Ok(())
}

/// Render MCP seeds as source evidence before suggesting the next tool call.
pub(crate) fn evidence_search(
    result: &QueryResult,
    query: &str,
    labels: &agent_memory_core::reference::Labels,
) -> Result<String> {
    use agent_memory_core::reference::{FileRef, openable};
    let mut out = String::new();
    let mut refs = Vec::new();
    let mut seeds: Vec<_> = result.hits.iter().collect();
    // Prefer a current production seed to an old revision of the same evidence.
    // Keep distinct spans and repositories in their retrieval order.
    for i in 0..seeds.len() {
        let old = seeds[i];
        let Ok(file) = FileRef::parse(&old.hit.reference) else {
            continue;
        };
        if file.rev == "origin/main" || old.role != "production" {
            continue;
        }
        if let Some(after) = seeds[i + 1..].iter().position(|row| {
            row.role == "production"
                && FileRef::parse(&row.hit.reference).is_ok_and(|candidate| {
                    candidate.repo == file.repo
                        && candidate.path == file.path
                        && candidate.rev == "origin/main"
                        && candidate.lines == file.lines
                })
        }) {
            seeds.swap(i, i + 1 + after);
        }
    }
    for (i, row) in seeds.into_iter().enumerate() {
        let reference = labels.canonical(&row.hit.reference);
        if !openable(&reference) {
            continue;
        }
        let current = if row.role == "production" && row.hit.reference.contains("@origin/main:") {
            " (current)"
        } else {
            ""
        };
        writeln!(out, "{}. [{}] {reference}{current}", i + 1, row.role)?;
        if i < 3 {
            let first = FileRef::parse(&reference)
                .ok()
                .and_then(|f| f.lines)
                .map(|r| r.first);
            for (relative, line) in decisive_lines(&row.hit.body, query) {
                if let Some(first) = first {
                    writeln!(out, "   {:>5}  {}", first + relative, prefix(line, 144))?;
                } else {
                    writeln!(out, "   {}", prefix(line, 144))?;
                }
            }
        }
        if refs.len() < 3 {
            refs.push(reference);
        }
    }
    let boundary = result.chains.iter().find_map(|chain| {
        let mut from = chain.root.as_str();
        for hop in &chain.hops {
            let here = FileRef::parse(from).ok();
            let there = FileRef::parse(&hop.target).ok();
            let typed = hop.kind.starts_with("serves ") || hop.kind == "translates";
            let cross = matches!((&here,&there),(Some(a),Some(b)) if a.repo != b.repo);
            if here.is_some()
                && there.is_some()
                && (typed || (cross && hop.kind == "calls"))
                && !hop.evidence.trim().is_empty()
            {
                return Some((
                    labels.canonical(from),
                    &hop.kind,
                    labels.canonical(&hop.target),
                ));
            }
            from = &hop.target;
        }
        None
    });
    if let Some((from, kind, to)) = boundary {
        let line = format!("Boundary {from} → {kind} → {to}\n");
        if out.len() + line.len() <= 2400 {
            out.push_str(&line);
            for reference in [from, to] {
                if !refs.contains(&reference) && refs.len() < 5 {
                    refs.push(reference);
                }
            }
        }
    }
    let mut linked = std::collections::BTreeSet::new();
    for row in &result.related {
        let reference = labels.canonical(&row.reference);
        if openable(&reference) && !refs.contains(&reference) && linked.insert(reference.clone()) {
            let line = format!("{} {reference}\n", row.edge);
            if out.len() + line.len() > 2450 {
                break;
            }
            out.push_str(&line);
            if linked.len() == 2 {
                break;
            }
        }
    }
    if refs.len() > 1 && query.len() <= 600 {
        // Keep the action copyable without forcing agents to reconstruct the query.
        while refs.len() > 1 {
            let args = serde_json::json!({"refs":refs,"query":query});
            let footer = format!("Next memory_pack {args}\n");
            if out.len() + footer.len() <= 3500 {
                out.push_str(&footer);
                break;
            }
            refs.pop();
        }
    }
    Ok(out)
}

fn decisive_lines<'a>(body: &'a str, query: &str) -> Vec<(usize, &'a str)> {
    let terms = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|s| {
            s.len() > 3
                && !matches!(
                    *s,
                    "what"
                        | "which"
                        | "where"
                        | "does"
                        | "when"
                        | "with"
                        | "from"
                        | "that"
                        | "this"
                )
        })
        .map(str::to_ascii_lowercase)
        .collect::<std::collections::BTreeSet<_>>();
    let rows: Vec<_> = body.lines().collect();
    let best = rows
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .max_by_key(|(at, line)| {
            let lower = line.to_ascii_lowercase();
            let matches = terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .count();
            let condition = lower.contains("if ")
                || lower.contains("match ")
                || lower.contains("return ")
                || lower.contains("const ")
                || lower.contains("#[serde");
            (matches, condition, std::cmp::Reverse(*at))
        })
        .map(|(i, _)| i);
    let Some(best) = best else { return Vec::new() };
    let from = best.saturating_sub(usize::from(best + 1 == rows.len()));
    rows.into_iter().enumerate().skip(from).take(2).collect()
}
