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
    let chain = result.chains.first().map(compact_chain);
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

/// Retain typed hops and endpoint keys without repeating the source ref in edge evidence.
fn compact_chain(chain: &Chain) -> String {
    let mut out = format!("chain: ⟨{}⟩", chain.root);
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
    }
    if let Some(reason) = &chain.unresolved {
        let _ = write!(out, " → unresolved [{}]", prefix(reason, 120));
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
