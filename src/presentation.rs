//! Human search output using the family template conventions.

use std::{collections::BTreeMap, fmt::Write};

use agent_memory_core::{
    chunk::prefix,
    graph::{self, Chain, EvidenceSource, Excerpt},
    reference::{FileRef, Labels, Lines},
};
use anyhow::Result;
use serde::Serialize;

use crate::QueryResult;

const DEFAULT_BYTES: usize = 3 * 1024;
/// Width of one preview line on the plain page.
const PREVIEW_BYTES: usize = 96;
/// Largest note body shown whole on a result page instead of a preview.
const NOTE_BYTES: usize = 700;
/// Said wherever the page cannot be read as a complete list of matches.
const TOP_ONLY: &str = "Best matches only, not every occurrence; use rg for a complete list.";

/// List the ranked sources first, then any requested relations, within the output budget.
pub(crate) fn search(
    conn: &rusqlite::Connection,
    result: &QueryResult,
    query: &str,
    mcp: bool,
) -> Result<String> {
    let env = crate::reply::environment()?;
    let template = env.get_template("search")?;
    let mut hits: Vec<_> = result
        .hits
        .iter()
        .filter(|row| readable(row))
        .map(|row| {
            let file = FileRef::parse(&row.hit.reference).is_ok();
            let (role, title) = if row.role == "note" {
                let (category, claim) = note_title(&row.hit.title);
                let detail = note_detail(conn, &row.hit.reference);
                let marker = note_marker(row);
                (
                    format!("note:{category}"),
                    format!("{claim}{detail}{marker}"),
                )
            } else if file {
                (row.role.clone(), String::new())
            } else {
                (row.role.clone(), graph::clip_line(&row.hit.title, "", 80))
            };
            Hit {
                reference: &row.hit.reference,
                file,
                role,
                title,
                branch: row.branch.as_deref(),
                also_in: row.also_in.join(", "),
                preview: preview(row, query),
                parent: row
                    .parent
                    .as_deref()
                    .filter(|_| row.kind.as_deref() == Some("source span")),
            }
        })
        .collect();
    let terms = query_terms(query);
    let weak = !terms.is_empty()
        && !hits.is_empty()
        && !hits.iter().any(|hit| {
            let text = format!("{}\n{}\n{}", hit.reference, hit.title, hit.preview).to_lowercase();
            terms.iter().any(|term| text.contains(term.as_str()))
        });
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
        let first = hits.first().map(|hit| shell(hit.reference));
        template.render(minijinja::context! {hits=>hits,related=>links,chain=>chain,mcp=>mcp,weak=>weak,top_only=>TOP_ONLY,first=>first})
    };
    let mut output = render(&hits, &related, chain.as_deref())?;
    if hits.len() <= 5 && output.len() > DEFAULT_BYTES {
        while related.len() > 2 && output.len() > DEFAULT_BYTES {
            related.pop();
            output = render(&hits, &related, chain.as_deref())?;
        }
        if output.len() > DEFAULT_BYTES {
            for hit in &mut hits {
                hit.preview = best_line(&hit.preview, &terms).to_owned();
            }
            output = render(&hits, &related, chain.as_deref())?;
        }
        while !related.is_empty() && output.len() > DEFAULT_BYTES {
            related.pop();
            output = render(&hits, &related, chain.as_deref())?;
        }
        // Long table rows give up their width before any ref gives up its text. The top
        // hit keeps its full row while the rest can make the page fit.
        for keep in [1, 0] {
            if output.len() > DEFAULT_BYTES {
                for hit in hits.iter_mut().skip(keep) {
                    hit.preview = graph::cut_line(&hit.preview, query, PREVIEW_BYTES);
                }
                output = render(&hits, &related, chain.as_deref())?;
            }
        }
        if output.len() > DEFAULT_BYTES {
            // A ref without a path says nothing by itself, so it keeps its line.
            for hit in &mut hits {
                if hit.file {
                    hit.preview.clear();
                }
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
    Ok(with_dependency_warnings(result, output))
}

fn with_dependency_warnings(result: &QueryResult, output: String) -> String {
    if result.dependency_warnings.is_empty() {
        return output;
    }
    let mut text = String::new();
    for (reference, warnings) in &result.dependency_warnings {
        for warning in warnings {
            let _ = writeln!(text, "{reference} · {warning}");
        }
    }
    text.push('\n');
    text.push_str(&output);
    text
}

/// A row is worth a slot when its ref names a file or it has text to show.
fn readable(row: &agent_memory_core::search::RankedHit) -> bool {
    FileRef::parse(&row.hit.reference).is_ok()
        || !row.hit.body.trim().is_empty()
        || (row.role == "note" && !row.hit.title.trim().is_empty())
}

/// A short note whole, otherwise the lines that match the question best.
fn preview(row: &agent_memory_core::search::RankedHit, query: &str) -> String {
    let body = &row.hit.body;
    let lines: Vec<String> = if row.role == "note" && body.len() <= NOTE_BYTES {
        body.lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        decisive_lines(body, query)
            .into_iter()
            .map(|(_, line)| graph::clip_line(line.trim(), query, PREVIEW_BYTES))
            .filter(|line| !line.is_empty())
            .collect()
    };
    lines.join("\n   ")
}

/// The preview line with most query terms, the first of equals.
fn best_line<'a>(preview: &'a str, terms: &[String]) -> &'a str {
    preview
        .lines()
        .map(str::trim_start)
        .rev()
        .max_by_key(|line| {
            let lower = line.to_lowercase();
            terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .count()
        })
        .unwrap_or_default()
}

/// The ` UNVERIFIED …` or ` STALE …` warning of a note hit, empty for a trusted one.
fn note_marker(row: &agent_memory_core::search::RankedHit) -> String {
    row.tag
        .as_deref()
        .filter(|tag| tag.starts_with("UNVERIFIED") || tag.starts_with("STALE"))
        .map(|tag| format!(" {tag}"))
        .unwrap_or_default()
}

/// Category and claim of a projected note title, `[category] claim`.
fn note_title(title: &str) -> (&str, String) {
    let (category, claim) = title
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .unwrap_or(("note", title));
    (category, graph::clip_line(claim, "", 160))
}

/// Status and date of a projected note, such as ` (accepted, 2026-12-01)`. A note that is
/// not projected yet has neither.
fn note_detail(conn: &rusqlite::Connection, reference: &str) -> String {
    let note = reference
        .split_once('#')
        .map_or(reference, |(note, _)| note);
    let body: Option<String> = conn
        .prepare_cached("SELECT body FROM nodes WHERE ref=? AND kind LIKE 'note:%'")
        .and_then(|mut statement| statement.query_row([note], |row| row.get(0)))
        .ok();
    let Some(meta) = agent_memory_core::notes::project::NoteMeta::parse(body.as_deref()) else {
        return String::new();
    };
    let parts: Vec<_> = meta
        .status
        .into_iter()
        .chain((!meta.date.is_empty()).then_some(meta.date))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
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
    /// Whether the ref names a file path, which is readable on its own.
    #[serde(skip)]
    file: bool,
    role: String,
    /// Note claim with status and date, or the title of a record without a path.
    title: String,
    /// Branch label of an active work branch overlay hit.
    branch: Option<&'a str>,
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

/// Name the shell command in the outline line of a note page. Only its header, which ends
/// at the first empty line, is generated: the body below is the author's text and may quote
/// any pointer.
pub(crate) fn cli_note_pointers(page: &str) -> std::borrow::Cow<'_, str> {
    const OUTLINE: &str = "\nOutline (memory_show ";
    let header = page.find("\n\n").unwrap_or(page.len());
    match page[..header].find(OUTLINE) {
        Some(at) => format!(
            "{}\nOutline (agent-memory show {}",
            &page[..at],
            &page[at + OUTLINE.len()..]
        )
        .into(),
        None => page.into(),
    }
}

/// Name the shell command wherever a search or pack page printed by the CLI points at an
/// MCP tool. Pages are built for agents and rewritten as they are printed. Source lines are
/// numbered or indented there, so none starts like a pointer. Note pages print their body
/// as written and use [`cli_note_pointers`].
pub(crate) fn cli_pointers(page: &str) -> String {
    let mut lines = page.lines().peekable();
    let mut out = String::new();
    while let Some(line) = lines.next() {
        if let Some(target) = line
            .strip_prefix(CUT_POINTER)
            .or_else(|| line.strip_prefix("Nearby lines: memory_show "))
        {
            let reference = target.trim_end().trim_end_matches(" full=true");
            let reference = reference.trim_start_matches('⟨').trim_end_matches('⟩');
            let label = line.split(':').next().unwrap_or_default();
            let label = if line.starts_with(CUT_POINTER) {
                "Cut lines; read them whole"
            } else {
                label
            };
            let _ = writeln!(
                out,
                "{label}: agent-memory show {} --full",
                shell(reference)
            );
        } else if let Some(reference) = line
            .strip_prefix("Next memory_show ")
            .and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok())
            .and_then(|args| args["reference"].as_str().map(str::to_owned))
        {
            let _ = writeln!(out, "Next: agent-memory show {} --full", shell(&reference));
        } else if line == "Next `memory_pack`" {
            let (mut refs, mut query) = (Vec::new(), String::new());
            lines.next_if(|line| line.is_empty());
            while let Some(line) = lines.next_if(|line| line.starts_with("- `")) {
                if let Some(value) = line.strip_prefix("- `query`: ") {
                    query = code_values(value).concat();
                } else if let Some(values) = line.strip_prefix("- `refs`: ") {
                    refs = code_values(values);
                }
                // The command line has no `seen`; a repeated window costs only space.
            }
            let refs: Vec<_> = refs.iter().map(|reference| shell(reference)).collect();
            let _ = writeln!(
                out,
                "Next: agent-memory pack {} --query {}",
                refs.join(" "),
                shell(&query)
            );
        } else if let Some(lead) = line.strip_suffix("Next `memory_search`") {
            let mut command = String::from("agent-memory search --evidence");
            lines.next_if(|line| line.is_empty());
            while let Some(line) = lines.next_if(|line| {
                line.starts_with("- `query`: ")
                    || *line == "- `facets`:"
                    || line.starts_with("  - `query`: ")
            }) {
                if let Some(value) = line.strip_prefix("- `query`: ") {
                    let _ = write!(command, " {}", shell(&code_values(value).concat()));
                } else if let Some(facet) = line.strip_prefix("  - ") {
                    let _ = write!(command, " --facet {}", shell(&facet_text(facet)));
                }
            }
            let _ = writeln!(out, "{lead}Next: {command}");
        } else if let Some((lead, id)) = line
            .starts_with("External id ")
            .then(|| line.strip_suffix(')')?.rsplit_once(" (memory_show "))
            .flatten()
        {
            let _ = writeln!(out, "{lead} (agent-memory show {id})");
        } else if line.trim_start() == CUT_SHOW_HINT {
            let _ = writeln!(out, "{}", line.replace("full=true", "--full"));
        } else {
            let line = match line.strip_prefix("Weak evidence:") {
                Some(_) => line.replace("with facets naming", "with --facet naming"),
                None => line.to_owned(),
            };
            out.push_str(&line);
            out.push('\n');
        }
    }
    if !page.ends_with('\n') {
        out.pop();
    }
    out
}

/// Quote one shell argument.
fn shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The arguments of a list of inline code spans as [`follow_up_value`] wrote them.
fn code_values(mut list: &str) -> Vec<String> {
    let mut values = Vec::new();
    while let Some((value, rest)) = code_span(list) {
        values.push(value);
        list = rest.strip_prefix(", ").unwrap_or(rest);
    }
    values
}

/// The leading inline code span of `text` and what follows it.
fn code_span(text: &str) -> Option<(String, &str)> {
    let fence = &text[..text.len() - text.trim_start_matches('`').len()];
    if fence.is_empty() {
        return None;
    }
    let (value, rest) = text[fence.len()..]
        .strip_prefix(' ')?
        .split_once(&format!(" {fence}"))?;
    // A value with control characters was written escaped.
    let escaped = value.starts_with('"') && ["\\n", "\\r", "\\t"].iter().any(|e| value.contains(e));
    let value = escaped
        .then(|| serde_json::from_str::<String>(value).ok())
        .flatten()
        .unwrap_or_else(|| value.to_owned());
    Some((value, rest))
}

/// One facet line as the single text `--facet` takes: its query, symbol and repository.
fn facet_text(mut line: &str) -> String {
    let (mut query, mut repo, mut symbol) = (String::new(), String::new(), String::new());
    while let Some((name, rest)) = line
        .strip_prefix('`')
        .and_then(|line| line.split_once("`: "))
    {
        let Some((value, rest)) = code_span(rest) else {
            break;
        };
        match name {
            "query" => query = value,
            "repo" => repo = format!(" in {value}"),
            _ => symbol = format!(" {value}"),
        }
        line = rest.strip_prefix(", ").unwrap_or(rest);
    }
    format!("{query}{symbol}{repo}")
}

/// Bytes for the whole answer-ready search page.
const ANSWER_BYTES: usize = 4400;
/// Size of the shortest text of a listed row without a source window. Every row gets at
/// least this, so a long result list can pass [`ANSWER_BYTES`] by about that much per row.
const SNIPPET_BYTES: usize = 64;
/// Start of the line that names how to read cut lines, as an MCP call.
const CUT_POINTER: &str = "Cut lines; read them whole: memory_show ";
/// The note compact `show` leaves under lines it cut.
pub(crate) const CUT_SHOW_HINT: &str =
    "… cut lines: show the same ref with their range and full=true";
/// Leading seeds whose source windows compete for evidence slots.
const EVIDENCE_CANDIDATES: usize = 8;
/// Distinct refs given numbered source lines on one page, beyond reserved facet seeds that
/// leave room for one more. Three longer windows showed more gold lines in fewer bytes than
/// five shorter ones on the development set.
const EVIDENCE_REFS: usize = 3;
/// Most bytes the numbered windows of one page share.
const WINDOW_BYTES: usize = 2400;
/// Referenced constant and callee definitions attached to one page.
const DEFINITIONS: usize = 3;

/// A requested search facet as shown on the answer page.
pub(crate) struct FacetView<'a> {
    /// Facet subquery.
    pub(crate) query: &'a str,
    /// Repository hint.
    pub(crate) repo: Option<&'a str>,
    /// Exact identifier hint.
    pub(crate) symbol: Option<&'a str>,
}

/// Load evidence for display refs. `None` marks a ref whose source could not be read.
pub(crate) type SourceLoader<'a> = dyn FnMut(&[String]) -> Result<Vec<Option<EvidenceSource>>> + 'a;

/// One seed listed on the answer page.
struct Seed<'a> {
    /// Copyable ref frozen to the indexed revision.
    reference: String,
    row: &'a agent_memory_core::search::RankedHit,
    facet: Option<usize>,
}

/// Numbered source lines rendered under one seed.
struct Shown {
    seed: usize,
    source: usize,
    lines: Vec<Lines>,
    text: String,
    substantive: bool,
}

/// Render the answer-ready MCP search page: ranked refs with numbered source lines for the
/// best distinct refs and facets, the constant and callee definitions those lines verifiably
/// use, one bridging path when it connects two relevant facets, and the smallest follow-up.
pub(crate) fn evidence_search(
    conn: &rusqlite::Connection,
    result: &QueryResult,
    facets: &[FacetView<'_>],
    query: &str,
    labels: &Labels,
    load: &mut SourceLoader<'_>,
) -> Result<String> {
    let seeds = list_seeds(result, labels);
    let candidates: Vec<usize> = seeds
        .iter()
        .enumerate()
        .filter(|(at, seed)| {
            (*at < EVIDENCE_CANDIDATES || seed.facet.is_some())
                && FileRef::parse(&seed.row.hit.reference).is_ok()
        })
        .map(|(at, _)| at)
        .collect();
    let requested: Vec<String> = candidates
        .iter()
        .map(|&at| seeds[at].row.hit.reference.clone())
        .collect();
    let mut owners = Vec::new();
    let mut sources = Vec::new();
    for (&at, source) in candidates.iter().zip(load(&requested)?) {
        if let Some(source) = source {
            owners.push(at);
            sources.push(source);
        }
    }
    let queries: Vec<String> = owners
        .iter()
        .map(|&at| seed_query(&seeds[at], facets, query))
        .collect();
    let borrowed: Vec<&str> = queries.iter().map(String::as_str).collect();
    let excerpts = graph::excerpt_candidates(conn, &sources, &borrowed, 2)?;
    let order = evidence_order(&seeds, &owners, &excerpts, &sources);

    let headers: Vec<String> = seeds
        .iter()
        .enumerate()
        .map(|seed| header(conn, seed))
        .collect();
    let related = related_lines(result, labels, &seeds, query);
    // Source windows are sized before the other rows' text, which only takes what is left:
    // reserving for every row here would starve the windows on a long result list.
    let fixed = headers.iter().map(String::len).sum::<usize>()
        + related.iter().map(|row| row.0.len()).sum::<usize>()
        + 300
        + query.len().min(300)
        + 4 * 72;
    let mut room = ANSWER_BYTES.saturating_sub(fixed).clamp(900, WINDOW_BYTES);

    let mut shown: Vec<Shown> = Vec::new();
    for (k, &source) in order.iter().enumerate() {
        let slice = (room / (order.len() - k)).min(1100);
        let excerpt = &excerpts[source][0];
        let (lines, text) =
            graph::render_excerpt(&sources[source], excerpt, &queries[source], slice);
        room = room.saturating_sub(text.len());
        shown.push(Shown {
            seed: owners[source],
            source,
            lines: vec![lines],
            text,
            substantive: excerpt.substantive,
        });
    }
    // Give the strongest ref one complementary window, such as a second guard.
    if room > 320
        && let Some(first) = shown.iter_mut().find(|item| item.substantive)
        && let Some(second) = excerpts[first.source].get(1).filter(|excerpt| {
            excerpt.substantive
                && !first
                    .lines
                    .iter()
                    .any(|lines| overlaps(*lines, excerpt.lines))
        })
    {
        let (lines, text) = graph::render_excerpt(
            &sources[first.source],
            second,
            &queries[first.source],
            room.min(600),
        );
        room = room.saturating_sub(text.len() + 10);
        if lines.first < first.lines[0].first {
            first.text = format!("{text}      …\n{}", first.text);
        } else {
            first.text.push_str("      …\n");
            first.text.push_str(&text);
        }
        first.lines.push(lines);
    }
    let mut displayed = attach_definitions(
        conn, labels, &mut shown, &sources, &queries, load, &mut room,
    )?;
    let definitions = displayed.len();
    let (path, bridge_refs, path_refs) = bridge(
        conn, result, labels, &seeds, &shown, &sources, facets, query, load, &mut room,
    )?;
    displayed.extend(path_refs);
    for item in &shown {
        let file = labels.canonical(&sources[item.source].reference);
        if let Ok(parsed) = FileRef::parse(&file) {
            for lines in &item.lines {
                displayed.push(
                    FileRef {
                        lines: Some(*lines),
                        part: None,
                        ..parsed
                    }
                    .to_string(),
                );
            }
        }
    }
    let related: Vec<_> = related
        .into_iter()
        .filter(|(_, reference, _)| !visible(&displayed, reference))
        .collect();

    // The footer and source windows are fixed first; the other rows' text shares the rest.
    let mut tail = String::new();
    footer(
        &mut tail,
        &FooterInputs {
            seeds: &seeds,
            shown: &shown,
            sources: &sources,
            queries: &queries,
            owners: &owners,
            excerpts: &excerpts,
            facets,
            related: &related,
            bridge_refs: &bridge_refs,
            displayed: &displayed,
            definitions,
            labels,
            query,
            full: result.hits.len() >= result.limit,
        },
    )?;
    let texts: Vec<Vec<String>> = seeds
        .iter()
        .enumerate()
        .map(
            |(at, seed)| match shown.iter().find(|item| item.seed == at) {
                Some(item) => Ok(vec![item.text.clone()]),
                None => fallback_texts(seed, query, at < 3 && !owners.contains(&at)),
            },
        )
        .collect::<Result<_>>()?;
    // Ranks take their longest text that leaves every later row its shortest one.
    let mut reserved: usize = texts
        .iter()
        .map(|forms| forms.last().map_or(0, String::len))
        .sum();
    let mut room = ANSWER_BYTES
        .saturating_sub(headers.iter().map(String::len).sum::<usize>() + path.len() + tail.len());
    let mut out = String::new();
    for (header, forms) in headers.iter().zip(&texts) {
        out.push_str(header);
        reserved -= forms.last().map_or(0, String::len);
        let spare = room.saturating_sub(reserved);
        if let Some(text) = forms
            .iter()
            .find(|text| text.len() <= spare)
            .or_else(|| forms.last())
        {
            room = room.saturating_sub(text.len());
            out.push_str(text);
        }
    }
    out.push_str(&path);
    for (line, _, _) in &related {
        if out.len() + line.len() + tail.len() <= ANSWER_BYTES {
            out.push_str(line);
        }
    }
    out.push_str(&tail);
    Ok(with_dependency_warnings(result, out))
}

/// List openable seeds with their reserved facets.
fn list_seeds<'a>(result: &'a QueryResult, labels: &Labels) -> Vec<Seed<'a>> {
    result
        .hits
        .iter()
        .enumerate()
        .filter(|(_, row)| readable(row))
        .filter_map(|(hit, row)| {
            let reference = labels.canonical(&row.hit.reference);
            agent_memory_core::reference::openable(&reference).then(|| Seed {
                reference,
                row,
                facet: result.facets.iter().position(|seed| *seed == Some(hit)),
            })
        })
        .collect()
}

/// Score a facet seed's windows with its facet terms ahead of the whole question.
fn seed_query(seed: &Seed<'_>, facets: &[FacetView<'_>], query: &str) -> String {
    match seed.facet.and_then(|at| facets.get(at)) {
        Some(facet) => format!(
            "{} {} {query}",
            facet.query,
            facet.symbol.unwrap_or_default()
        ),
        None => query.to_owned(),
    }
}

/// Choose distinct sources for evidence: reserved facet seeds first, then substantive
/// windows in rank order up to [`EVIDENCE_REFS`] (one more than the facet seeds), then
/// matched windows until three refs carry source lines.
fn evidence_order(
    seeds: &[Seed<'_>],
    owners: &[usize],
    excerpts: &[Vec<Excerpt>],
    sources: &[EvidenceSource],
) -> Vec<usize> {
    let mut chosen: Vec<usize> = Vec::new();
    let distinct = |chosen: &[usize], source: usize| {
        let Some(excerpt) = excerpts[source].first() else {
            return false;
        };
        !chosen.contains(&source)
            && !chosen.iter().any(|&other| {
                same_file(&sources[other].reference, &sources[source].reference)
                    && excerpts[other]
                        .first()
                        .is_some_and(|known| overlaps(known.lines, excerpt.lines))
            })
    };
    let mut reserved: Vec<(usize, usize)> = owners
        .iter()
        .enumerate()
        .filter_map(|(source, &at)| seeds[at].facet.map(|facet| (facet, source)))
        .collect();
    reserved.sort_unstable();
    for (_, source) in reserved {
        if distinct(&chosen, source) {
            chosen.push(source);
        }
    }
    let limit = EVIDENCE_REFS.max(chosen.len() + 1);
    for (source, found) in excerpts.iter().enumerate() {
        if chosen.len() >= limit {
            break;
        }
        if found.first().is_some_and(|excerpt| excerpt.substantive) && distinct(&chosen, source) {
            chosen.push(source);
        }
    }
    for (source, (found, &at)) in excerpts.iter().zip(owners).enumerate() {
        if chosen.len() >= 3 {
            break;
        }
        if found
            .first()
            .is_some_and(|excerpt| excerpt.score > 0.0 || at == 0)
            && distinct(&chosen, source)
        {
            chosen.push(source);
        }
    }
    chosen
}

/// The seed's list line with its role, current marker, facet and collapsed revisions.
fn header(conn: &rusqlite::Connection, (at, seed): (usize, &Seed<'_>)) -> String {
    // A note seed names its category and claim; unverified and stale notes say so.
    if seed.row.role == "note" {
        let (category, claim) = note_title(&seed.row.hit.title);
        let detail = note_detail(conn, &seed.reference);
        let marker = note_marker(seed.row);
        return format!(
            "{}. [note:{category}] {} {claim}{detail}{marker}\n",
            at + 1,
            seed.reference
        );
    }
    // Displayed refs name the pinned base snapshot by its alias rather than a hash.
    let current = if seed.row.role == "production"
        && agent_memory_core::reference::FileRef::parse(&seed.row.hit.reference)
            .is_ok_and(|file| agent_memory_core::reference::valid_base(file.rev))
    {
        " (current)"
    } else {
        ""
    };
    let facet = seed
        .facet
        .map(|facet| format!(" [facet {}]", facet + 1))
        .unwrap_or_default();
    // An overlay hit names its active work branch; its ref is the branch head's commit.
    let branch = seed
        .row
        .branch
        .as_deref()
        .map(|name| format!(" (branch {name})"))
        .unwrap_or_default();
    let variants = if seed.row.variants.is_empty() {
        String::new()
    } else {
        format!(" (also changed in {})", seed.row.variants.join(", "))
    };
    // A report or turn id says nothing by itself, so name the record.
    let title = match FileRef::parse(&seed.reference) {
        Ok(_) => String::new(),
        Err(_) if seed.row.hit.title.is_empty() => String::new(),
        Err(_) => format!(" {}", graph::clip_line(&seed.row.hit.title, "", 80)),
    };
    format!(
        "{}. [{}] {}{title}{current}{branch}{facet}{variants}\n",
        at + 1,
        seed.row.role,
        seed.reference
    )
}

/// The text of a seed without a source window, longest first: a short note whole, then the
/// best indexed lines in ever narrower cuts. A leading seed may take two lines.
fn fallback_texts(seed: &Seed<'_>, query: &str, leading: bool) -> Result<Vec<String>> {
    let note = seed.row.role == "note";
    let mut forms = Vec::new();
    if note && seed.row.hit.body.len() <= NOTE_BYTES {
        let mut whole = String::new();
        for line in seed.row.hit.body.lines().map(str::trim_end) {
            if !line.is_empty() {
                writeln!(whole, "     {line}")?;
            }
        }
        forms.push(whole);
    }
    if leading || note {
        forms.push(fallback_lines(seed, query, 2, |line| {
            graph::clip_line(line, query, 144)
        })?);
    }
    forms.push(fallback_lines(seed, query, 1, |line| {
        graph::clip_line(line, query, 144)
    })?);
    for width in [96, SNIPPET_BYTES - 16] {
        forms.push(fallback_lines(seed, query, 1, |line| {
            graph::cut_line(line, query, width)
        })?);
    }
    Ok(forms)
}

/// The best `count` indexed lines of a seed, numbered when its ref names lines.
fn fallback_lines(
    seed: &Seed<'_>,
    query: &str,
    count: usize,
    clip: impl Fn(&str) -> String,
) -> Result<String> {
    let first = FileRef::parse(&seed.reference)
        .ok()
        .and_then(|file| file.lines)
        .map(|lines| lines.first);
    let mut lines = decisive_lines(&seed.row.hit.body, query);
    if count == 1 {
        let terms = query_terms(query);
        lines.sort_by_key(|(_, line)| {
            let lower = line.to_ascii_lowercase();
            std::cmp::Reverse(
                terms
                    .iter()
                    .filter(|term| lower.contains(term.as_str()))
                    .count(),
            )
        });
    }
    let mut out = String::new();
    for (relative, line) in lines.into_iter().take(count) {
        let line = clip(line);
        if let Some(first) = first {
            writeln!(out, "   {:>5}  {line}", first + relative)?;
        } else {
            writeln!(out, "     {line}")?;
        }
    }
    Ok(out)
}

/// Up to two related refs outside the seeds, follow-up candidates first. A candidate is a
/// non-test behavioral link (call, contract, reference or data flow) whose title or proof
/// mentions the question.
fn related_lines(
    result: &QueryResult,
    labels: &Labels,
    seeds: &[Seed<'_>],
    query: &str,
) -> Vec<(String, String, bool)> {
    let terms = query_terms(query);
    let mut rows: Vec<(String, String, bool)> = Vec::new();
    for row in &result.related {
        let reference = labels.canonical(&row.reference);
        if !agent_memory_core::reference::openable(&reference)
            || reference.len() > 200
            || seeds.iter().any(|seed| seed.reference == reference)
            || rows.iter().any(|known| known.1 == reference)
        {
            continue;
        }
        let text = format!("{} {}", row.title, row.evidence).to_lowercase();
        let topical = terms.iter().any(|term| text.contains(term.as_str()));
        let behavioral = matches!(
            row.edge.trim_start_matches('←').split(' ').next(),
            Some(
                "calls"
                    | "serves"
                    | "translates"
                    | "references"
                    | "reads"
                    | "writes"
                    | "implements"
                    | "consumes"
                    | "provides"
                    | "configures"
                    | "serializes"
                    | "deserializes"
            )
        );
        let suggest = topical && behavioral && !test_path(&reference);
        // Name a related declaration so the reader can tell which ref to open.
        let name = (row.kind == "symbol")
            .then(|| row.title.rsplit_once(" (")?.0.rsplit(' ').next())
            .flatten()
            .filter(|name| {
                (1..=60).contains(&name.len())
                    && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
            });
        let line = match name {
            Some(name) => format!("{} `{name}` {reference}\n", row.edge),
            None => format!("{} {reference}\n", row.edge),
        };
        rows.push((line, reference, suggest));
    }
    rows.sort_by_key(|row| !row.2);
    rows.truncate(2);
    rows
}

/// Attach constant values and relevant callees that the shown refs verifiably use, and
/// return the refs of the attached definitions. A topical constant used outside the shown
/// window also brings its use-site line into the seed's block.
fn attach_definitions(
    conn: &rusqlite::Connection,
    labels: &Labels,
    shown: &mut [Shown],
    sources: &[EvidenceSource],
    queries: &[String],
    load: &mut SourceLoader<'_>,
    room: &mut usize,
) -> Result<Vec<String>> {
    if shown.is_empty() || *room < 200 {
        return Ok(Vec::new());
    }
    let pinned: Vec<String> = shown
        .iter()
        .map(|item| labels.pin(&sources[item.source].reference))
        .collect();
    let borrowed: Vec<&str> = pinned.iter().map(String::as_str).collect();
    let mut candidates = graph::evidence_definitions(conn, &borrowed)?;
    // Constants named in the seed's own span resolve through the index even without an edge.
    for (from, item) in shown.iter().enumerate() {
        let seed_lines = FileRef::parse(&sources[item.source].reference)
            .ok()
            .and_then(|file| file.lines);
        let Some(scope) = seed_lines else {
            continue;
        };
        let terms = query_terms(&queries[item.source]);
        let mut names: Vec<(String, usize)> = Vec::new();
        for (at, line) in sources[item.source]
            .body
            .lines()
            .enumerate()
            .skip(scope.first.saturating_sub(1))
            .take((scope.last + 1).saturating_sub(scope.first).min(300))
        {
            for token in line.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')) {
                let constant_like = token.len() >= 4
                    && token.starts_with(|ch: char| ch.is_ascii_uppercase())
                    && token
                        .chars()
                        .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
                    && (token.contains('_') || token.len() >= 5);
                if constant_like && !names.iter().any(|(known, _)| known == token) {
                    names.push((token.to_owned(), at + 1));
                }
            }
        }
        for (name, site) in names.into_iter().take(12) {
            let topical = name
                .split('_')
                .any(|part| terms.contains(&part.to_ascii_lowercase()));
            if candidates.iter().any(|known| known.name == name)
                || !(topical || mentions(&item.text, &name))
            {
                continue;
            }
            if let Some(reference) = graph::constant_declaration(conn, &pinned[from], &name)? {
                candidates.push(graph::Definition {
                    from,
                    reference,
                    name,
                    edge: "references".into(),
                    site: Some(Lines {
                        first: site,
                        last: site,
                    }),
                });
            }
        }
    }
    let mut picked: Vec<(u8, graph::Definition)> = Vec::new();
    for definition in candidates {
        let item = &shown[definition.from];
        let terms = query_terms(&queries[item.source]);
        let mentioned = mentions(&item.text, &definition.name);
        let named = definition
            .name
            .split(|ch: char| !ch.is_alphanumeric())
            .flat_map(split_camel)
            .any(|part| terms.contains(&part));
        let constant = definition.edge == "references";
        if !(mentioned || (constant && named && definition.site.is_some()))
            || picked
                .iter()
                .any(|(_, known)| known.reference == definition.reference)
            || shown.iter().any(|other| {
                same_file(&sources[other.source].reference, &definition.reference)
                    && FileRef::parse(&definition.reference)
                        .ok()
                        .and_then(|file| file.lines)
                        .is_some_and(|lines| {
                            other.lines.iter().any(|known| overlaps(*known, lines))
                        })
            })
        {
            continue;
        }
        let at_site = definition.site.is_some_and(|site| {
            item.lines
                .iter()
                .any(|lines| lines.first <= site.first && site.first <= lines.last)
        });
        let priority = if constant {
            if mentioned { u8::from(!at_site) } else { 2 }
        } else {
            // A callee earns space when a shown guard depends on it: a predicate, or a
            // topical call inside a condition at its recorded site.
            let name = definition.name.to_ascii_lowercase();
            let predicate = [
                "is_", "has_", "can_", "should_", "check", "validate", "verify", "ensure", "allow",
                "is", "has", "can",
            ]
            .iter()
            .any(|stem| {
                name.starts_with(stem)
                    && definition.name[stem.len()..]
                        .chars()
                        .next()
                        .is_some_and(|next| {
                            next == '_' || next.is_uppercase() || stem.ends_with('_')
                        })
            });
            let guard = definition.site.is_some_and(|site| {
                sources[item.source]
                    .body
                    .lines()
                    .nth(site.first.saturating_sub(1))
                    .is_some_and(|line| {
                        let line = line.to_ascii_lowercase();
                        [
                            "if ", "if(", "while ", "match ", "assert", "ensure", "guard", "?;",
                            "? {",
                        ]
                        .iter()
                        .any(|token| line.contains(token))
                    })
            });
            let topical = terms.iter().any(|term| name.contains(term.as_str()));
            if !at_site || !(predicate || (guard && topical)) {
                continue;
            }
            3
        };
        picked.push((priority, definition));
    }
    picked.sort_by_key(|(priority, _)| *priority);
    picked.truncate(DEFINITIONS);
    if picked.is_empty() {
        return Ok(Vec::new());
    }
    let refs: Vec<String> = picked
        .iter()
        .map(|(_, definition)| labels.display(&definition.reference))
        .collect();
    let loaded = load(&refs)?;
    let mut attached = Vec::new();
    for ((_, definition), source) in picked.iter().zip(loaded) {
        let Some(source) = source else {
            continue;
        };
        let Some(range) = source.range else {
            continue;
        };
        let query = queries[shown[definition.from].source].as_str();
        let constant = definition.edge == "references";
        let excerpt = if constant {
            Excerpt {
                source: 0,
                lines: Lines {
                    first: range.first,
                    last: range.last.min(range.first + 2),
                },
                center: range.first,
                score: 1.0,
                substantive: true,
                scope: range,
            }
        } else {
            let Some(best) =
                graph::excerpt_candidates(conn, std::slice::from_ref(&source), &[query], 1)?
                    .into_iter()
                    .flatten()
                    .next()
            else {
                continue;
            };
            best
        };
        let limit = if constant { 300 } else { 380 };
        let (_, lines) = graph::render_excerpt(&source, &excerpt, query, limit);
        let reference = labels.canonical(&definition.reference);
        let item = &mut shown[definition.from];
        // A constant used outside the shown window brings its use-site line first.
        let mut site_line = String::new();
        if let Some(site) = definition.site
            && !mentions(&item.text, &definition.name)
            && let Some(text) = sources[item.source]
                .body
                .lines()
                .nth(site.first.saturating_sub(1))
        {
            site_line = format!(
                "      …\n   {:>5}  {}\n",
                site.first,
                graph::clip_line(text.trim(), query, 150)
            );
        }
        let block = format!("{site_line}   = {} ⟨{reference}⟩\n{lines}", definition.name);
        if block.len() > *room {
            continue;
        }
        *room -= block.len();
        if let Some(site) = definition.site.filter(|_| !site_line.is_empty()) {
            item.lines.push(Lines {
                first: site.first,
                last: site.first,
            });
        }
        item.text.push_str(&block);
        attached.push(reference);
    }
    Ok(attached)
}

/// Show one typed path whose proof site connects two relevant facets, with its call site
/// and target lines, or fall back to a one-line verified boundary. Returns the block, refs
/// worth a follow-up read, and the refs it displayed.
#[expect(
    clippy::too_many_arguments,
    reason = "One page renderer shares its inputs"
)]
fn bridge(
    conn: &rusqlite::Connection,
    result: &QueryResult,
    labels: &Labels,
    seeds: &[Seed<'_>],
    shown: &[Shown],
    sources: &[EvidenceSource],
    facets: &[FacetView<'_>],
    query: &str,
    load: &mut SourceLoader<'_>,
    room: &mut usize,
) -> Result<(String, Vec<String>, Vec<String>)> {
    let tag = |reference: &str| {
        shown
            .iter()
            .find(|item| same_file(&sources[item.source].reference, reference))
            .map(|item| seeds[item.seed].facet.map_or(0, |facet| facet + 1))
    };
    for chain in result.chains.iter().take(2) {
        let mut origin = chain.root.as_str();
        for hop in &chain.hops {
            let from = origin;
            origin = &hop.target;
            let typed = matches!(
                hop.kind.split(' ').next(),
                Some("calls" | "serves" | "translates")
            );
            if !typed || same_file(from, &hop.target) || *room < 240 {
                continue;
            }
            let Some(from_tag) = tag(from) else {
                continue;
            };
            let target_lines = if let Some(to_tag) = tag(&hop.target) {
                if !facets.is_empty() && to_tag == from_tag {
                    continue;
                }
                None
            } else {
                let Some(Some(target)) = load(std::slice::from_ref(&hop.target))?.pop() else {
                    continue;
                };
                let terms = facets
                    .iter()
                    .map(|facet| format!("{} {}", facet.query, facet.symbol.unwrap_or_default()))
                    .chain([query.to_owned()])
                    .collect::<Vec<_>>()
                    .join(" ");
                let Some(best) =
                    graph::excerpt_candidates(conn, std::slice::from_ref(&target), &[&terms], 1)?
                        .into_iter()
                        .flatten()
                        .next()
                else {
                    continue;
                };
                if !best.substantive || best.score < 2.0 {
                    continue;
                }
                let (_, text) = graph::render_excerpt(&target, &best, &terms, (*room / 2).min(700));
                if !facets.is_empty()
                    && !facets.iter().enumerate().any(|(at, facet)| {
                        at + 1 != from_tag && coverage(&text, &query_terms(facet.query)) >= 0.5
                    })
                {
                    continue;
                }
                Some(text)
            };
            let key = hop
                .evidence
                .rsplit_once(" [")
                .and_then(|(_, suffix)| suffix.strip_suffix(']'))
                .map(|key| format!(" [{}]", prefix(key, 76)))
                .unwrap_or_default();
            let mut block = format!(
                "Path ⟨{}⟩ → {}{key} → ⟨{}⟩\n",
                labels.canonical(from),
                hop.kind,
                labels.canonical(&hop.target)
            );
            if let Some(site) = graph::proof_sites(&hop.evidence)
                .find(|site| same_file(site, from))
                .and_then(|site| {
                    FileRef::parse(site)
                        .ok()
                        .and_then(|file| file.lines)
                        .map(|lines| (site, lines))
                })
                && let Some(item) = shown
                    .iter()
                    .find(|item| same_file(&sources[item.source].reference, from))
                && !item.lines.iter().any(|lines| overlaps(*lines, site.1))
            {
                let excerpt = Excerpt {
                    source: 0,
                    lines: Lines {
                        first: site.1.first,
                        last: site.1.last.min(site.1.first + 1),
                    },
                    center: site.1.first,
                    score: 1.0,
                    substantive: true,
                    scope: site.1,
                };
                let (_, lines) = graph::render_excerpt(&sources[item.source], &excerpt, query, 320);
                let _ = write!(block, "   at ⟨{}⟩\n{lines}", labels.canonical(site.0));
            }
            let mut displayed = Vec::new();
            if let Some(text) = &target_lines {
                let target = labels.canonical(&hop.target);
                let _ = write!(block, "   ⟨{target}⟩\n{text}");
                displayed.push(target);
            }
            if block.len() > *room + 200 {
                continue;
            }
            *room = room.saturating_sub(block.len());
            return Ok((block, Vec::new(), displayed));
        }
    }
    // No bridging path: keep the single verified cross-layer boundary as navigation.
    let boundary = result.chains.iter().find_map(|chain| {
        let mut from = chain.root.as_str();
        for hop in &chain.hops {
            let here = FileRef::parse(from).ok();
            let there = FileRef::parse(&hop.target).ok();
            let typed = hop.kind.starts_with("serves ") || hop.kind == "translates";
            let cross = matches!((&here, &there), (Some(a), Some(b)) if a.repo != b.repo);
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
    Ok(boundary.map_or_else(
        || (String::new(), Vec::new(), Vec::new()),
        |(from, kind, to)| {
            let shown_refs: Vec<_> = [&from, &to]
                .into_iter()
                .filter(|reference| {
                    !shown
                        .iter()
                        .any(|item| same_file(&sources[item.source].reference, reference))
                })
                .cloned()
                .collect();
            (
                format!("Boundary {from} → {kind} → {to}\n"),
                shown_refs,
                Vec::new(),
            )
        },
    ))
}

/// Everything the footer needs to report shown and missing evidence.
struct FooterInputs<'a> {
    seeds: &'a [Seed<'a>],
    shown: &'a [Shown],
    sources: &'a [EvidenceSource],
    /// Query each source's window was scored and clipped with.
    queries: &'a [String],
    owners: &'a [usize],
    excerpts: &'a [Vec<Excerpt>],
    facets: &'a [FacetView<'a>],
    related: &'a [(String, String, bool)],
    bridge_refs: &'a [String],
    displayed: &'a [String],
    definitions: usize,
    labels: &'a Labels,
    query: &'a str,
    /// The search returned as many matches as were asked for, so more may exist.
    full: bool,
}

/// Display a tool argument as inline code, with control characters escaped.
fn follow_up_value(value: &str) -> String {
    let escaped;
    let value = if value.trim().is_empty() || value.chars().any(char::is_control) {
        escaped = format!("{value:?}");
        escaped.as_str()
    } else {
        value
    };
    let longest_run = value
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest_run + 1);
    format!("{fence} {value} {fence}")
}

/// Report what is already shown, which facet evidence is missing, and the smallest follow-up.
fn footer(out: &mut String, page: &FooterInputs<'_>) -> Result<()> {
    let mut complete = Vec::new();
    let mut partial = Vec::new();
    for item in page.shown {
        let seed = &page.seeds[item.seed];
        let whole = FileRef::parse(&seed.reference)
            .ok()
            .and_then(|file| file.lines)
            .is_some_and(|range| {
                (range.first..=range.last).all(|line| {
                    item.lines
                        .iter()
                        .any(|lines| lines.first <= line && line <= lines.last)
                })
            });
        if whole {
            complete.push(item.seed + 1);
        } else {
            partial.push(item.seed + 1);
        }
    }
    complete.sort_unstable();
    partial.sort_unstable();
    let join = |values: &[usize]| {
        values
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    if !page.shown.is_empty() {
        let mut parts = Vec::new();
        if !complete.is_empty() {
            parts.push(format!("{} complete", join(&complete)));
        }
        if !partial.is_empty() {
            parts.push(format!("{} excerpts", join(&partial)));
        }
        let definitions = match page.definitions {
            0 => String::new(),
            1 => " and 1 definition".into(),
            count => format!(" and {count} definitions"),
        };
        writeln!(out, "Already shown: {}{definitions}.", parts.join("; "))?;
    }
    // An excerpt cut short by the page budget points at the full range in one call.
    let truncated = partial.iter().find_map(|&at| {
        let seed = &page.seeds[at - 1];
        FileRef::parse(&seed.reference)
            .ok()
            .and_then(|file| file.lines)
            .map(|_| seed)
    });
    if let Some(seed) = truncated {
        writeln!(
            out,
            "Nearby lines: memory_show {} full=true",
            seed.reference
        )?;
    }
    // A clipped line names the exact range that reads it whole.
    if let Some((reference, lines)) = page.shown.iter().find_map(|item| {
        let source = &page.sources[item.source];
        let query = &page.queries[item.source];
        let cut: Vec<usize> = source
            .body
            .lines()
            .enumerate()
            .map(|(at, line)| (at + 1, line.trim()))
            .filter(|(number, line)| {
                item.lines
                    .iter()
                    .any(|lines| lines.first <= *number && *number <= lines.last)
                    && graph::clip_line(line, query, 150) != *line
            })
            .map(|(number, _)| number)
            .collect();
        let lines = Lines {
            first: *cut.first()?,
            last: *cut.last()?,
        };
        Some((page.labels.canonical(&source.reference), lines))
    }) && let Ok(file) = FileRef::parse(&reference)
    {
        let range = FileRef {
            lines: Some(lines),
            part: None,
            ..file
        };
        writeln!(out, "{CUT_POINTER}{range} full=true")?;
    }
    // A facet is answered when any substantive block on the page covers it, not only the
    // block of the seed reserved for it.
    let weak: Vec<usize> = page
        .facets
        .iter()
        .enumerate()
        .filter(|(_, facet)| {
            let terms = query_terms(facet.query);
            !page.shown.iter().any(|item| {
                let seed = &page.seeds[item.seed];
                let located = format!("{}\n{}", seed.row.hit.title, item.text);
                item.substantive
                    && coverage(&located, &terms) >= 0.5
                    && facet.symbol.is_none_or(|symbol| located.contains(symbol))
            })
        })
        .map(|(at, _)| at)
        .collect();
    if let Some(&first) = weak.first() {
        let names: Vec<String> = weak
            .iter()
            .map(|&at| {
                format!(
                    "{} {}",
                    at + 1,
                    follow_up_value(prefix(page.facets[at].query, 80))
                )
            })
            .collect();
        let facet = &page.facets[first];
        let mut targeted = facet.query.to_owned();
        if let Some(symbol) = facet.symbol {
            targeted.push(' ');
            targeted.push_str(symbol);
        }
        if let Some(repo) = facet.repo {
            targeted.push_str(" in ");
            targeted.push_str(repo);
        }
        writeln!(
            out,
            "\nMissing evidence for facet {}. Next `memory_search`\n\n- `query`: {}",
            names.join(", "),
            follow_up_value(prefix(&targeted, 300))
        )?;
        if weak.len() > 1 {
            writeln!(out, "- `facets`:")?;
            for &at in &weak[1..] {
                let facet = &page.facets[at];
                write!(out, "  - `query`: {}", follow_up_value(facet.query))?;
                if let Some(repo) = facet.repo {
                    write!(out, ", `repo`: {}", follow_up_value(repo))?;
                }
                if let Some(symbol) = facet.symbol {
                    write!(out, ", `symbol`: {}", follow_up_value(symbol))?;
                }
                writeln!(out)?;
            }
        }
    }
    if !page.shown.iter().any(|item| item.substantive) {
        out.push_str("Weak evidence: no shown line is a code match.");
        if page.facets.is_empty() {
            out.push_str(" Search again with facets naming the distinct parts or exact symbols.");
        }
        out.push('\n');
    }
    if page.full {
        writeln!(out, "{TOP_ONLY}")?;
    }
    // Outstanding refs: topical related refs, unshown path endpoints and substantive seeds
    // that did not fit. Generic hits without evidence are not worth a follow-up read.
    let mut outstanding: Vec<String> = Vec::new();
    let add = |reference: &str, outstanding: &mut Vec<String>| {
        if outstanding.len() < 4
            && !outstanding.iter().any(|known| known == reference)
            && !visible(page.displayed, reference)
        {
            outstanding.push(reference.to_owned());
        }
    };
    for (_, reference, topical) in page.related {
        if *topical {
            add(reference, &mut outstanding);
        }
    }
    for reference in page.bridge_refs {
        add(reference, &mut outstanding);
    }
    for (source, &at) in page.owners.iter().enumerate() {
        let visible = FileRef::parse(&page.seeds[at].reference)
            .ok()
            .and_then(|file| file.lines)
            .is_some_and(|range| {
                page.shown.iter().any(|item| {
                    same_file(
                        &page.sources[item.source].reference,
                        &page.seeds[at].reference,
                    ) && item.lines.iter().any(|lines| overlaps(*lines, range))
                })
            });
        if !visible
            && !page.shown.iter().any(|item| item.seed == at)
            && page.excerpts[source]
                .first()
                .is_some_and(|excerpt| excerpt.substantive)
        {
            add(&page.seeds[at].reference, &mut outstanding);
        }
    }
    if !outstanding.is_empty() {
        let seen: Vec<String> = page
            .shown
            .iter()
            .filter(|item| {
                outstanding
                    .iter()
                    .any(|reference| same_file(reference, &page.sources[item.source].reference))
            })
            .flat_map(|item| {
                let file = page.labels.canonical(&page.sources[item.source].reference);
                item.lines.iter().filter_map(move |lines| {
                    FileRef::parse(&file).ok().map(|parsed| {
                        FileRef {
                            lines: Some(*lines),
                            part: None,
                            ..parsed
                        }
                        .to_string()
                    })
                })
            })
            .collect();
        writeln!(
            out,
            "\nNext `memory_pack`\n\n- `query`: {}",
            follow_up_value(prefix(page.query, 300))
        )?;
        for (field, values) in [("refs", &outstanding), ("seen", &seen)] {
            if !values.is_empty() {
                let spans: Vec<_> = values.iter().map(|value| follow_up_value(value)).collect();
                writeln!(out, "- `{field}`: {}", spans.join(", "))?;
            }
        }
    }
    Ok(())
}

/// Test and fixture paths are rarely the behavior a question asks about.
fn test_path(reference: &str) -> bool {
    FileRef::parse(reference).is_ok_and(|file| {
        let path = file.path.to_ascii_lowercase();
        path.starts_with("test")
            || path.contains("/test")
            || path.contains(".test.")
            || path.contains("_test.")
            || path.contains(".spec.")
            || path.contains("fixture")
    })
}

/// A ref whose lines overlap source already displayed on the page.
fn visible(displayed: &[String], reference: &str) -> bool {
    let Some(range) = FileRef::parse(reference).ok().and_then(|file| file.lines) else {
        return false;
    };
    displayed.iter().any(|known| {
        same_file(known, reference)
            && FileRef::parse(known)
                .ok()
                .and_then(|file| file.lines)
                .is_some_and(|lines| overlaps(lines, range))
    })
}

/// Compare refs by repository and path, ignoring revision and lines.
fn same_file(a: &str, b: &str) -> bool {
    match (FileRef::parse(a), FileRef::parse(b)) {
        (Ok(a), Ok(b)) => a.repo == b.repo && a.path == b.path,
        _ => false,
    }
}

fn overlaps(a: Lines, b: Lines) -> bool {
    a.first <= b.last && b.first <= a.last
}

/// Whole-identifier occurrence of `name` in rendered source.
fn mentions(text: &str, name: &str) -> bool {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    text.match_indices(name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(word)
            && !text[at + name.len()..].chars().next().is_some_and(word)
    })
}

/// Meaningful lowercase query terms of four or more bytes.
fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|term| term.len() > 3)
        .map(str::to_ascii_lowercase)
        .filter(|term| {
            !matches!(
                term.as_str(),
                "what" | "which" | "where" | "does" | "when" | "with" | "from" | "that" | "this"
            )
        })
        .collect();
    terms.sort_unstable();
    terms.dedup();
    terms
}

/// Lowercase camelCase parts of an identifier, such as `pollInterval` → `poll`, `interval`.
fn split_camel(word: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    for ch in word.chars() {
        if ch.is_uppercase() && !current.is_empty() && !current.chars().all(char::is_uppercase) {
            parts.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
        .into_iter()
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

/// Fraction of terms present in text.
fn coverage(text: &str, terms: &[String]) -> f64 {
    if terms.is_empty() {
        return 1.0;
    }
    let lower = text.to_ascii_lowercase();
    terms
        .iter()
        .filter(|term| lower.contains(term.as_str()))
        .count() as f64
        / terms.len() as f64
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_renders_follow_up_arguments_as_markdown() -> Result<()> {
        let mut out = String::new();
        let reference = "demo@abcdef123456:src/a.rs:10-20";
        footer(
            &mut out,
            &FooterInputs {
                seeds: &[],
                shown: &[],
                sources: &[],
                queries: &[],
                owners: &[],
                excerpts: &[],
                facets: &[
                    FacetView {
                        query: "read the queue",
                        repo: Some("demo"),
                        symbol: Some("read"),
                    },
                    FacetView {
                        query: "retry `later`",
                        repo: None,
                        symbol: Some("retry"),
                    },
                ],
                related: &[],
                bridge_refs: &[reference.to_owned()],
                displayed: &[],
                definitions: 0,
                labels: &Labels::default(),
                query: "queue recovery\nwith retries",
                full: false,
            },
        )?;
        assert!(out.contains(
            "Next `memory_search`\n\n- `query`: ` read the queue read in demo `\n\
             - `facets`:\n  - `query`: `` retry `later` ``, `symbol`: ` retry `\n"
        ));
        assert!(out.contains(&format!(
            "Next `memory_pack`\n\n- `query`: ` \"queue recovery\\nwith retries\" `\n\
             - `refs`: ` {reference} `\n"
        )));
        assert!(!out.contains("`seen`"));
        Ok(())
    }

    /// Definitions attach only for whole identifiers, and camelCase names split into terms.
    #[test]
    fn identifier_helpers() {
        assert!(mentions("if idle > STALL_LIMIT {", "STALL_LIMIT"));
        assert!(!mentions("if idle > STALL_LIMIT_MS {", "STALL_LIMIT"));
        assert_eq!(split_camel("pollIntervalMs"), ["poll", "interval", "ms"]);
        assert_eq!(split_camel("HTTP"), ["http"]);
        let shown = ["demo@abcdef123456:src/a.rs:10-20".to_owned()];
        assert!(visible(&shown, "demo@abcdef123456:src/a.rs:18-30"));
        assert!(!visible(&shown, "demo@abcdef123456:src/a.rs:21-30"));
        assert!(!visible(&shown, "demo@abcdef123456:src/b.rs:10-20"));
        assert!(test_path("demo@abcdef123456:src/web/test/tables.test.tsx"));
    }

    /// A hit on a record without a file path, such as an archived turn.
    fn hit(
        reference: &str,
        role: &str,
        title: &str,
        body: &str,
    ) -> agent_memory_core::search::RankedHit {
        agent_memory_core::search::RankedHit {
            score: 1.0,
            hit: agent_memory_core::store::Hit {
                reference: reference.into(),
                source: role.into(),
                title: title.into(),
                body: body.into(),
            },
            role: role.into(),
            kind: None,
            tag: None,
            parent: None,
            also_in: Vec::new(),
            variants: Vec::new(),
            branch: None,
        }
    }

    /// Both pages give every listed row its own text, drop rows without any, show a matching
    /// table row and a short note whole, and keep relations after the sources.
    #[test]
    fn pages_list_readable_sources_before_relations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = agent_memory_core::store::writable(&dir.path().join("page.sqlite"))?;
        conn.execute(
            "INSERT INTO nodes(ref,kind,title,body) VALUES('note-7','note:decision','Retention',?1)",
            [r#"{"category":"decision","state":"active","status":"accepted","seq":1,"date":"2026-12-01"}"#],
        )?;
        let row = format!("| retention | {} | 4000 bytes |", "reason ".repeat(30));
        let note = format!(
            "Retention stays short. {}\nstatus: accepted",
            "why ".repeat(60)
        );
        let turn = |n: usize| format!("ag-turn-{}", n.to_string().repeat(64));
        let result = QueryResult {
            elapsed_ms: 0.0,
            embedding_ms: None,
            hits: vec![
                hit("demo@abcdef123456:docs/table.md:1-3", "doc", "table", &row),
                hit("note-7", "note", "[decision] Retention", &note),
                hit(&turn(1), "agent", "scout", "Checked the retention limit."),
                hit(
                    &turn(2),
                    "agent",
                    "scout",
                    "Retention agreed with the owner.",
                ),
                hit(&turn(3), "agent", "", ""),
            ],
            dependency_warnings: BTreeMap::new(),
            related: Vec::new(),
            chains: vec![Chain {
                root: "demo@abcdef123456:src/a.rs:1-2".into(),
                hops: Vec::new(),
                unresolved: Some("none".into()),
            }],
            facets: Vec::new(),
            limit: 5,
        };
        let page = search(&conn, &result, "retention", false)?;
        assert!(page.starts_with("1. [doc] "), "{page}");
        assert!(page.contains(&row), "{page}");
        assert!(
            page.contains("note-7 Retention (accepted, 2026-12-01)"),
            "{page}"
        );
        assert!(
            page.contains(note.lines().next().unwrap_or_default().trim_end()),
            "{page}"
        );
        assert!(
            page.contains("scout\n   Checked the retention limit."),
            "{page}"
        );
        assert!(!page.contains(&turn(3)), "{page}");
        assert!(page.find("chain:") > page.find("4. ["), "{page}");
        assert!(page.contains("not every occurrence"), "{page}");

        let page = evidence_search(
            &conn,
            &result,
            &[],
            "retention",
            &Labels::default(),
            &mut |refs| Ok(refs.iter().map(|_| None).collect()),
        )?;
        assert!(page.contains(&row), "{page}");
        assert!(
            page.contains("[note:decision] note-7 Retention (accepted, 2026-12-01)"),
            "{page}"
        );
        assert!(page.contains("status: accepted"), "{page}");
        assert!(
            page.contains("scout\n     Retention agreed with the owner."),
            "{page}"
        );
        assert!(!page.contains(&turn(3)), "{page}");
        Ok(())
    }

    /// A result of `count` table-row hits, each about `width` bytes, asked for as `count`.
    fn table_rows(count: usize, width: usize) -> QueryResult {
        let hits = (1..=count)
            .map(|n| {
                let row = format!(
                    "| retention {n} | {} | {n}000 bytes |",
                    "why ".repeat(width / 4)
                );
                hit(
                    &format!("demo@abcdef123456:docs/table{n}.md:1-3"),
                    "doc",
                    "table",
                    &row,
                )
            })
            .collect();
        QueryResult {
            elapsed_ms: 0.0,
            embedding_ms: None,
            hits,
            dependency_warnings: BTreeMap::new(),
            related: Vec::new(),
            chains: Vec::new(),
            facets: Vec::new(),
            limit: count,
        }
    }

    /// Long table rows are re-cut on a crowded plain page, never dropped to bare refs.
    #[test]
    fn crowded_plain_page_keeps_every_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = agent_memory_core::store::writable(&dir.path().join("page.sqlite"))?;
        let result = table_rows(5, 640);
        let page = search(&conn, &result, "retention", false)?;
        assert!(page.len() <= DEFAULT_BYTES, "{}", page.len());
        assert!(page.contains(&result.hits[0].hit.body), "{page}");
        for n in 1..=5 {
            assert!(page.contains(&format!("| retention {n} |")), "{page}");
        }
        Ok(())
    }

    /// A trust warning follows a note on both pages.
    #[test]
    fn untrusted_notes_are_tagged_on_both_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = agent_memory_core::store::writable(&dir.path().join("page.sqlite"))?;
        let mut result = table_rows(1, 40);
        result.hits = vec![hit(
            "note-7",
            "note",
            "[decision] Retention",
            "Keep it short.",
        )];
        result.hits[0].tag = Some("STALE: code changed".into());
        let plain = search(&conn, &result, "retention", false)?;
        assert!(plain.contains("Retention STALE: code changed"), "{plain}");
        let evidence = evidence_search(
            &conn,
            &result,
            &[],
            "retention",
            &Labels::default(),
            &mut |refs| Ok(refs.iter().map(|_| None).collect()),
        )?;
        assert!(
            evidence.contains("Retention STALE: code changed"),
            "{evidence}"
        );
        Ok(())
    }

    /// Twenty long rows share the answer budget, each keeps its own text, and a full page
    /// says it is weak and partial also when facets were asked for.
    #[test]
    fn full_answer_page_stays_in_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = agent_memory_core::store::writable(&dir.path().join("page.sqlite"))?;
        let mut result = table_rows(20, 640);
        let facets = [FacetView {
            query: "retention",
            repo: None,
            symbol: None,
        }];
        let mut load = |refs: &[String]| Ok(refs.iter().map(|_| None).collect());
        let labels = Labels::default();
        let page = evidence_search(&conn, &result, &facets, "retention", &labels, &mut load)?;
        assert!(page.len() <= ANSWER_BYTES, "{}: {page}", page.len());
        for n in 1..=20 {
            assert!(page.contains(&format!("| retention {n} |")), "{page}");
        }
        assert!(page.contains("Weak evidence: no shown line"), "{page}");
        assert!(page.contains(TOP_ONLY), "{page}");
        result.limit = 21;
        let page = evidence_search(&conn, &result, &facets, "retention", &labels, &mut load)?;
        assert!(!page.contains(TOP_ONLY), "{page}");
        Ok(())
    }

    /// Every tool pointer a page can carry becomes a shell command, from the footer's own text.
    #[test]
    fn cli_pages_name_shell_commands() -> Result<()> {
        let reference = "demo@abcdef123456:src/a.rs:10-20";
        let mut page = format!(
            "   5  Next `memory_pack`\n{CUT_POINTER}{reference} full=true\n\
             {CUT_POINTER}⟨demo@abcdef123456:b.md:1-2⟩ full=true\n\
             Nearby lines: memory_show {reference} full=true\n\
             Next memory_show {{\"full\":true,\"reference\":\"{reference}\"}}\n"
        );
        footer(
            &mut page,
            &FooterInputs {
                seeds: &[],
                shown: &[],
                sources: &[],
                queries: &[],
                owners: &[],
                excerpts: &[],
                facets: &[
                    FacetView {
                        query: "read the queue",
                        repo: Some("demo"),
                        symbol: Some("read"),
                    },
                    FacetView {
                        query: "retry `later`",
                        repo: None,
                        symbol: Some("retry"),
                    },
                ],
                related: &[],
                bridge_refs: &[reference.to_owned()],
                displayed: &[],
                definitions: 0,
                labels: &Labels::default(),
                query: "queue's recovery\nwith retries",
                full: false,
            },
        )?;
        let page = cli_pointers(&page);
        for command in [
            format!("Cut lines; read them whole: agent-memory show '{reference}' --full\n"),
            "read them whole: agent-memory show 'demo@abcdef123456:b.md:1-2' --full\n".into(),
            format!("Nearby lines: agent-memory show '{reference}' --full\n"),
            format!("Next: agent-memory show '{reference}' --full\n"),
            "Next: agent-memory search --evidence 'read the queue read in demo' \
             --facet 'retry `later` retry'\n"
                .into(),
            format!(
                "Next: agent-memory pack '{reference}' --query 'queue'\\''s recovery\nwith retries'\n"
            ),
        ] {
            assert!(page.contains(&command), "{command}: {page}");
        }
        assert!(page.starts_with("   5  Next `memory_pack`\n"), "{page}");
        assert_eq!(page.matches("memory_").count(), 1, "{page}");
        Ok(())
    }

    /// Only the header of a note page is generated; its body stays as the author wrote it.
    #[test]
    fn note_bodies_keep_quoted_pointers() {
        let body = "\n\nNext `memory_pack`\n\n- `refs`: ` a `\n- `rollback`: keep\n\
                    Outline (memory_show note-9#<slug> reads one section):\n";
        let head =
            "note-3 · document\nOutline (memory_show note-3#<slug> reads one section):\n  #a A";
        assert_eq!(
            cli_note_pointers(&format!("{head}{body}")),
            format!("{}{body}", head.replace("memory_show", "agent-memory show"))
        );
        let plain = format!("note-3 · fact{body}");
        assert_eq!(cli_note_pointers(&plain), plain);
    }
}
