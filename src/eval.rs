//! Evaluate retrieval against verified source coordinates and optional gold graph hops.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Write,
    path::Path,
    time::Instant,
};

use agent_memory_core::{
    embedding::Embedder,
    graph::{self, Chain},
    redact::Redactor,
    reference::{FileRef, Labels, Lines, valid_base},
    search::Search,
    store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::{SourceCache, config::Workspace};

#[derive(Deserialize)]
struct Question {
    id: String,
    #[serde(rename = "type")]
    category: String,
    question: String,
    gold: Vec<Gold>,
    /// Optional exact typed hops using zero-based indices into gold.
    hops: Option<Vec<GoldHop>>,
}

#[derive(Deserialize)]
struct Gold {
    repo: String,
    path: Option<String>,
    commit: Option<String>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    role: Option<String>,
}

#[derive(Deserialize)]
struct GoldHop {
    from: usize,
    to: usize,
    kind: Option<String>,
}

impl Gold {
    fn lines(&self) -> Option<Lines> {
        Some(Lines {
            first: self.start_line?,
            last: self.end_line?,
        })
    }

    fn reference(&self) -> String {
        if let Some(path) = &self.path {
            FileRef {
                repo: &self.repo,
                // The default alias pins to each member's base snapshot, whatever its base.
                rev: self
                    .commit
                    .as_deref()
                    .unwrap_or(agent_memory_core::source::DEFAULT_BASE),
                path,
                lines: self.lines(),
                part: None,
            }
            .to_string()
        } else {
            format!(
                "{}@{}",
                self.repo,
                self.commit.as_deref().unwrap_or_default()
            )
        }
    }

    fn matches(&self, reference: &str, span: bool) -> bool {
        if let Ok(file) = FileRef::parse(reference) {
            file.repo == self.repo
                && Some(file.path) == self.path.as_deref()
                && self
                    .commit
                    .as_ref()
                    .is_none_or(|rev| file.rev.starts_with(rev) || rev.starts_with(file.rev))
                && (!span
                    || self.lines().is_none_or(|expected| {
                        file.lines.is_some_and(|got| {
                            got.first <= expected.last && expected.first <= got.last
                        })
                    }))
        } else if let Some((repo, rev)) = reference.split_once('@') {
            let hash = rev.split('#').next().unwrap_or_default();
            self.path.is_none()
                && self.repo == repo
                && self.commit.as_ref().is_some_and(|rev| {
                    !hash.is_empty() && (rev.starts_with(hash) || hash.starts_with(rev))
                })
        } else {
            false
        }
    }

    fn indexed(&self, conn: &Connection, labels: &Labels) -> Result<bool> {
        let pinned = labels.pin(&self.reference());
        let Ok(file) = FileRef::parse(&pinned) else {
            return Ok(store::by_ref(conn, &pinned)?.is_some());
        };
        let (first, last) = file
            .lines
            .map_or((1, i64::MAX), |line| (line.first as i64, line.last as i64));
        Ok(conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM chunks WHERE repo=?1 AND path=?2
             AND (?6 OR rev LIKE ?3||'%') AND first_line<=?4 AND last_line>=?5)",
            )?
            .query_row(
                params![
                    file.repo,
                    file.path,
                    file.rev,
                    last,
                    first,
                    valid_base(file.rev)
                ],
                |row| row.get(0),
            )?)
    }

    fn nodes(&self, conn: &Connection, labels: &Labels) -> Result<Vec<i64>> {
        let pinned = labels.pin(&self.reference());
        let Ok(file) = FileRef::parse(&pinned) else {
            return Ok(conn
                .prepare_cached("SELECT id FROM nodes WHERE ref=? OR ref LIKE ?||'%'")?
                .query_map(params![pinned, pinned], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?);
        };
        let (first, last) = file
            .lines
            .map_or((1, i64::MAX), |line| (line.first as i64, line.last as i64));
        conn.prepare_cached(
            "SELECT DISTINCT n.id FROM nodes n LEFT JOIN spans s ON n.id=s.node_id
             WHERE n.repo=?1 AND n.path=?2 AND (?6 OR n.rev LIKE ?3||'%')
             AND ((s.first_line<=?4 AND s.last_line>=?5) OR (s.node_id IS NULL AND ?4=9223372036854775807))"
        )?.query_map(params![file.repo,file.path,file.rev,last,first,valid_base(file.rev)], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

#[derive(Default, Serialize)]
struct Retrieval {
    questions: usize,
    hit_at_1: f64,
    hit_at_3: f64,
    hit_at_5: f64,
    hit_at_10: f64,
    mrr_at_10: f64,
}

impl Retrieval {
    fn add(&mut self, rank: Option<usize>) {
        self.questions += 1;
        if let Some(rank) = rank {
            self.hit_at_1 += f64::from(rank <= 1);
            self.hit_at_3 += f64::from(rank <= 3);
            self.hit_at_5 += f64::from(rank <= 5);
            self.hit_at_10 += f64::from(rank <= 10);
            self.mrr_at_10 += 1.0 / rank as f64;
        }
    }

    fn finish(&mut self) {
        let n = self.questions.max(1) as f64;
        for value in [
            &mut self.hit_at_1,
            &mut self.hit_at_3,
            &mut self.hit_at_5,
            &mut self.hit_at_10,
            &mut self.mrr_at_10,
        ] {
            *value /= n;
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct Coverage {
    gold: usize,
    covered: usize,
    shown: usize,
    correct: usize,
    recall: Option<f64>,
    precision: Option<f64>,
}

impl Coverage {
    fn observe(&mut self, row: Self) {
        self.gold += row.gold;
        self.covered += row.covered;
        self.shown += row.shown;
        self.correct += row.correct;
        self.finish();
    }

    fn finish(&mut self) {
        self.recall = (self.gold != 0).then_some(self.covered as f64 / self.gold as f64);
        self.precision = (self.shown != 0).then_some(self.correct as f64 / self.shown as f64);
    }
}

#[derive(Default, Serialize)]
struct SearchMetrics {
    files: Retrieval,
    spans: Retrieval,
    primary_spans: Retrieval,
}

#[derive(Serialize)]
struct Failure {
    tool: &'static str,
    cause: &'static str,
    missing: Vec<String>,
}

#[derive(Serialize)]
struct Case {
    id: String,
    category: String,
    file_rank: Option<usize>,
    span_rank: Option<usize>,
    primary_span_rank: Option<usize>,
    chain: Coverage,
    chain_files: Coverage,
    trace: Coverage,
    trace_files: Coverage,
    show: Coverage,
    pack: Coverage,
    /// Lines on the answer-ready MCP search page.
    answer: Coverage,
    seed_refs: Vec<String>,
    show_bytes: usize,
    pack_bytes: usize,
    answer_bytes: usize,
    failures: Vec<Failure>,
}

#[derive(Serialize)]
struct Latency {
    p50: f64,
    p90: f64,
    p99: f64,
}

#[derive(Default, Serialize)]
struct Report {
    gold_hop_basis: &'static str,
    search: SearchMetrics,
    chain: Coverage,
    chain_files: Coverage,
    show: Coverage,
    pack: Coverage,
    answer: Coverage,
    trace: Coverage,
    trace_files: Coverage,
    latency_ms: BTreeMap<&'static str, Latency>,
    questions: Vec<Case>,
}

/// Report end-to-end search, chain and evidence coverage without indexing or modifying the workspace.
pub(super) fn run(
    output: &mut impl Write,
    workspace: &Workspace,
    redactor: &Redactor,
    client: Option<&dyn Embedder>,
    dataset: &Path,
    json: bool,
) -> Result<()> {
    let inputs: Vec<Question> =
        serde_json::from_slice(&fs::read(dataset)?).context("invalid evaluation set")?;
    ensure!(!inputs.is_empty(), "evaluation set is empty");
    let mut ids = HashSet::new();
    for entry in &inputs {
        ensure!(
            ids.insert(entry.id.as_str()),
            "duplicate evaluation question ID"
        );
        ensure!(
            !entry.gold.is_empty() && !entry.question.trim().is_empty(),
            "missing question or gold"
        );
        for gold in &entry.gold {
            ensure!(
                gold.path.is_some() || gold.commit.is_some(),
                "gold needs a repository path or commit"
            );
            ensure!(
                (gold.start_line.is_none() && gold.end_line.is_none())
                    || gold.lines().is_some_and(|range| gold.path.is_some()
                        && range.first > 0
                        && range.first <= range.last
                        && range.last <= 1_000_000
                        && range.last - range.first <= 100_000),
                "invalid evaluation line range"
            );
        }
        ensure!(
            entry.hops.as_ref().is_none_or(|hops| hops
                .iter()
                .all(|hop| hop.from < entry.gold.len()
                    && hop.to < entry.gold.len()
                    && hop.from != hop.to)),
            "invalid evaluation hop positions"
        );
    }
    let conn = store::readable(&workspace.db)?;
    let snapshot = conn.unchecked_transaction()?;
    let mut search = Search::new(&snapshot, client, redactor)?;
    // A separate session keeps the answer page's query embedding uncached, as for a new MCP question.
    let mut answer = Search::new(&snapshot, client, redactor)?;
    let labels = Labels::from_snapshot(&snapshot)?;
    let mut blobs = SourceCache::default();
    let mut times = BTreeMap::new();
    let mut report = Report {
        gold_hop_basis: "Explicit typed hops when supplied. For chain and impact questions without hops, ordered adjacent gold spans are a proxy.",
        ..Report::default()
    };
    for question in &inputs {
        let mut engine = Evaluation {
            workspace,
            conn: &snapshot,
            labels: &labels,
            redactor,
            times: &mut times,
            blobs: &mut blobs,
        };
        let case = engine
            .question(&mut search, &mut answer, question)
            .with_context(|| format!("evaluate {}", question.id))?;
        report.search.files.add(case.file_rank);
        report.search.spans.add(case.span_rank);
        report.search.primary_spans.add(case.primary_span_rank);
        report.chain.observe(case.chain);
        report.chain_files.observe(case.chain_files);
        report.trace.observe(case.trace);
        report.trace_files.observe(case.trace_files);
        report.show.observe(case.show);
        report.pack.observe(case.pack);
        report.answer.observe(case.answer);
        report.questions.push(case);
    }
    report.search.files.finish();
    report.search.spans.finish();
    report.search.primary_spans.finish();
    for (tool, mut sample) in times {
        sample.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| sample[(p * sample.len()).div_ceil(100) - 1];
        report.latency_ms.insert(
            tool,
            Latency {
                p50: percentile(50),
                p90: percentile(90),
                p99: percentile(99),
            },
        );
    }
    if json {
        serde_json::to_writer_pretty(&mut *output, &report)?;
        writeln!(output)?;
    } else {
        output.write_all(crate::human::eval(&serde_json::to_value(&report)?).as_bytes())?;
    }
    Ok(())
}

struct Evaluation<'a> {
    workspace: &'a Workspace,
    conn: &'a Connection,
    labels: &'a Labels,
    redactor: &'a Redactor,
    blobs: &'a mut SourceCache,
    times: &'a mut BTreeMap<&'static str, Vec<f64>>,
}

impl Evaluation<'_> {
    fn record(&mut self, tool: &'static str, start: Instant) {
        self.times
            .entry(tool)
            .or_default()
            .push(start.elapsed().as_secs_f64() * 1000.0);
    }

    fn question(
        &mut self,
        search: &mut Search<'_>,
        answer: &mut Search<'_>,
        row: &Question,
    ) -> Result<Case> {
        let started = Instant::now();
        let hits = search.query_with_graph(&row.question, 10, true)?;
        let default_hits = &hits[..hits.len().min(5)];
        let related = search.related(&row.question, default_hits, 5)?;
        let chains = search.chains_with_related(&row.question, default_hits, &related)?;
        self.record("search", started);
        let refs: Vec<_> = hits
            .iter()
            .map(|seed| self.labels.display(&seed.hit.reference))
            .collect();
        let rank = |span: bool, primary: bool| {
            refs.iter()
                .position(|reference| {
                    row.gold.iter().any(|g| {
                        (!primary || g.role.as_deref() != Some("supporting"))
                            && g.matches(reference, span)
                    })
                })
                .map(|index| index + 1)
        };
        let mut case = Case {
            id: row.id.clone(),
            category: row.category.clone(),
            file_rank: rank(false, false),
            span_rank: rank(true, false),
            primary_span_rank: rank(true, true),
            seed_refs: refs,
            show_bytes: 0,
            pack_bytes: 0,
            answer_bytes: 0,
            chain: Coverage::default(),
            chain_files: Coverage::default(),
            trace: Coverage::default(),
            trace_files: Coverage::default(),
            show: line_coverage("", None, row),
            pack: line_coverage("", None, row),
            answer: line_coverage("", None, row),
            failures: Vec::new(),
        };
        // The MCP first search: fresh default retrieval and the answer-ready page.
        let started = Instant::now();
        let result = crate::run_query(answer, &row.question, 5, true)?;
        let page = crate::presentation::evidence_search(
            self.conn,
            &result,
            &[],
            &self.redactor.text(&row.question),
            answer.labels(),
            &mut |refs| {
                crate::load_sources(self.workspace, self.conn, self.redactor, refs, self.blobs)
            },
        )?;
        self.record("answer", started);
        case.answer_bytes = page.len();
        case.answer = line_coverage(&page, None, row);
        let missing: Vec<_> = row
            .gold
            .iter()
            .map(|g| {
                g.indexed(self.conn, self.labels)
                    .map(|ok| (!ok).then(|| g.reference()))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        if case.span_rank.is_none() || !missing.is_empty() {
            case.failures.push(Failure {
                tool: "search",
                cause: if missing.is_empty() {
                    "ranked_out"
                } else {
                    "not_indexed"
                },
                missing: if missing.is_empty() {
                    row.gold.iter().map(Gold::reference).collect()
                } else {
                    missing
                },
            });
        }
        let inferred: Vec<_> = if matches!(row.category.as_str(), "cross_project_chain" | "impact")
        {
            (1..row.gold.len())
                .map(|to| GoldHop {
                    from: to - 1,
                    to,
                    kind: None,
                })
                .collect()
        } else {
            Vec::new()
        };
        let gold_hops = row.hops.as_deref().unwrap_or(&inferred);
        let mut chains = chains;
        for chain in &mut chains {
            crate::display_chain(self.labels, chain);
        }
        let best_chain = &chains[..crate::presentation::chain_count(&chains)];
        case.chain = hop_coverage(best_chain, row, gold_hops, true);
        case.chain_files = hop_coverage(best_chain, row, gold_hops, false);
        case.trace = hop_coverage(&[], row, gold_hops, true);
        case.trace_files = hop_coverage(&[], row, gold_hops, false);
        let mut traced = Vec::new();
        if let Some(seed) = case.seed_refs.first() {
            let started = Instant::now();
            let pinned = self.labels.pin(seed);
            traced = graph::trace(self.conn, &[&pinned], &self.redactor.text(&row.question), 4)?;
            for chain in &mut traced {
                crate::display_chain(self.labels, chain);
            }
            self.record("trace", started);
            case.trace = hop_coverage(&traced, row, gold_hops, true);
            case.trace_files = hop_coverage(&traced, row, gold_hops, false);

            let started = Instant::now();
            let mut text = Vec::new();
            crate::render_show(
                &mut text,
                Some(self.conn),
                |r| {
                    self.blobs
                        .load(self.workspace, Some(self.conn), self.redactor, r)
                },
                seed,
                crate::ShowOptions {
                    query: Some(&row.question),
                    full: false,
                    range: None,
                    compact: false,
                    links: crate::LinkMode::Verbose,
                },
            )?;
            let shown = crate::resident::paginate(String::from_utf8(text)?, None)?.text;
            self.record("show", started);
            case.show_bytes = shown.len();
            case.show = line_coverage(&shown, Some(seed), row);

            let started = Instant::now();
            let mut inputs: Vec<_> = case.seed_refs.iter().take(5).cloned().collect();
            inputs.extend(best_chain.iter().map(crate::presentation::compact_chain));
            let pack_refs = crate::pack_sources(
                self.conn,
                crate::pack_reference_order(&inputs),
                &self.redactor.text(&row.question),
                false,
            )?;
            let sources = crate::evidence_sources_cached(
                self.workspace,
                self.conn,
                self.redactor,
                &pack_refs,
                self.blobs,
            )?;
            let packed = graph::evidence_pack(
                self.conn,
                &sources,
                &self.redactor.text(&row.question),
                agent_memory_mcp::MAX_TEXT,
                None,
            )?;
            self.record("pack", started);
            case.pack_bytes = packed.text.len();
            case.pack = line_coverage(&packed.text, None, row);
            for (tool, metric, candidates) in [
                ("show", case.show, std::slice::from_ref(seed)),
                ("pack", case.pack, pack_refs.as_slice()),
            ] {
                if metric.covered < metric.gold {
                    case.failures.push(Failure {
                        tool,
                        cause: if row
                            .gold
                            .iter()
                            .any(|g| candidates.iter().any(|r| g.matches(r, true)))
                        {
                            "window_missed"
                        } else {
                            "ranked_out"
                        },
                        missing: row
                            .gold
                            .iter()
                            .filter(|g| g.lines().is_some())
                            .map(Gold::reference)
                            .collect(),
                    });
                }
            }
        }
        if case.seed_refs.is_empty() {
            let cause = case
                .failures
                .first()
                .map_or("ranked_out", |failure| failure.cause);
            for tool in ["show", "pack"] {
                case.failures.push(Failure {
                    tool,
                    cause,
                    missing: row.gold.iter().map(Gold::reference).collect(),
                });
            }
        }
        let mut candidate_roots: Vec<_> = default_hits
            .iter()
            .map(|seed| seed.parent.as_deref().unwrap_or(&seed.hit.reference))
            .collect();
        candidate_roots.extend(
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
        let mut reach = BTreeMap::new();
        if !gold_hops.is_empty() {
            reach.insert("chain", self.reachable(&candidate_roots)?);
            let trace_root = case.seed_refs.first().map(|seed| self.labels.pin(seed));
            reach.insert(
                "trace",
                self.reachable(&trace_root.as_deref().into_iter().collect::<Vec<_>>())?,
            );
        }
        for (tool, paths) in [("chain", best_chain), ("trace", traced.as_slice())] {
            for hop in gold_hops {
                if !walks(paths, row, hop, true) {
                    let sources = self.hop_sources(row, hop)?;
                    let cause = if hop
                        .kind
                        .as_deref()
                        .is_some_and(|kind| !graph::supported_hop(kind))
                    {
                        "hop_kind_unsupported"
                    } else if sources.is_empty() {
                        "edge_missing"
                    } else if let Some((reachable, complete)) = reach.get(tool) {
                        if sources.iter().any(|id| reachable.contains(id)) {
                            "beam_or_ranking_pruned"
                        } else if *complete {
                            "wrong_start_seed"
                        } else {
                            "reachability_budget"
                        }
                    } else {
                        "wrong_start_seed"
                    };
                    case.failures.push(Failure {
                        tool,
                        cause,
                        missing: vec![format!(
                            "{} -> {}",
                            row.gold[hop.from].reference(),
                            row.gold[hop.to].reference()
                        )],
                    });
                }
            }
        }
        Ok(case)
    }

    fn hop_sources(&self, row: &Question, hop: &GoldHop) -> Result<Vec<i64>> {
        let from = row.gold[hop.from].nodes(self.conn, self.labels)?;
        let to: HashSet<_> = row.gold[hop.to]
            .nodes(self.conn, self.labels)?
            .into_iter()
            .collect();
        let sql = if hop.kind.is_some() {
            "SELECT dst,type FROM edges WHERE src=?1
             UNION ALL SELECT dst,'serves '||protocol FROM contract_hops WHERE src=?1"
        } else {
            "SELECT dst,type FROM edges WHERE src=?1 UNION ALL SELECT src,type FROM edges WHERE dst=?1
             UNION ALL SELECT dst,'serves '||protocol FROM contract_hops WHERE src=?1
             UNION ALL SELECT src,'serves '||protocol FROM contract_hops WHERE dst=?1"
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut sources = Vec::new();
        for id in from {
            let mut edges = stmt.query([id])?;
            while let Some(edge) = edges.next()? {
                if to.contains(&edge.get::<_, i64>(0)?)
                    && kind_matches(hop.kind.as_deref(), edge.get_ref(1)?.as_str()?)
                {
                    sources.push(id);
                    break;
                }
            }
        }
        Ok(sources)
    }

    /// Check typed, unscored reachability before attributing a miss to the beam.
    fn reachable(&self, refs: &[&str]) -> Result<(HashSet<i64>, bool)> {
        let mut queue = std::collections::VecDeque::new();
        let mut visited = HashSet::new();
        for id in graph::trace_roots(self.conn, refs)? {
            if visited.insert(id) {
                queue.push_back((id, 0));
            }
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT n.id,x.kind FROM (
                 SELECT dst AS node,type AS kind FROM edges WHERE src=?1
                 UNION ALL SELECT src,type FROM edges WHERE dst=?1
                 UNION ALL SELECT dst,'serves '||protocol FROM contract_hops WHERE src=?1
                 UNION ALL SELECT src,'serves '||protocol FROM contract_hops WHERE dst=?1
             ) x JOIN nodes n ON n.id=x.node
             WHERE n.kind NOT IN ('repo','external package/module','commit','package','contract endpoint')
             AND NOT EXISTS(SELECT 1 FROM node_roles r WHERE r.node_id=n.id AND r.role='test')
             ORDER BY n.ref,x.kind"
        )?;
        let mut complete = true;
        while let Some((id, depth)) = queue.pop_front() {
            if depth >= 3 {
                continue;
            }
            let mut edges = stmt.query([id])?;
            while let Some(edge) = edges.next()? {
                if !graph::supported_hop(edge.get_ref(1)?.as_str()?) {
                    continue;
                }
                let target = edge.get::<_, i64>(0)?;
                if visited.contains(&target) {
                    continue;
                }
                if visited.len() >= 16384 {
                    complete = false;
                    break;
                }
                visited.insert(target);
                queue.push_back((target, depth + 1));
            }
        }
        Ok((visited, complete))
    }
}

fn kind_matches(expected: Option<&str>, kind: &str) -> bool {
    expected.is_none_or(|wanted| {
        wanted == kind
            || kind
                .split_once(' ')
                .is_some_and(|(type_, _)| type_ == wanted)
    })
}

fn walks(chains: &[Chain], row: &Question, expected: &GoldHop, span: bool) -> bool {
    chains.iter().any(|chain| {
        let mut from = chain.root.as_str();
        chain.hops.iter().any(|hop| {
            let matched = row.gold[expected.from].matches(from, span)
                && row.gold[expected.to].matches(&hop.target, span)
                && kind_matches(expected.kind.as_deref(), &hop.kind)
                && (expected.kind.is_none() || hop.direction == "→");
            from = &hop.target;
            matched
        })
    })
}

fn hop_coverage(chains: &[Chain], row: &Question, hops: &[GoldHop], span: bool) -> Coverage {
    if hops.is_empty() {
        return Coverage::default();
    }
    let mut result = Coverage {
        gold: hops.len(),
        covered: hops
            .iter()
            .filter(|hop| walks(chains, row, hop, span))
            .count(),
        ..Coverage::default()
    };
    for chain in chains {
        let mut from = chain.root.as_str();
        for hop in &chain.hops {
            result.shown += 1;
            result.correct += usize::from(hops.iter().any(|expected| {
                row.gold[expected.from].matches(from, span)
                    && row.gold[expected.to].matches(&hop.target, span)
                    && kind_matches(expected.kind.as_deref(), &hop.kind)
                    && (expected.kind.is_none() || hop.direction == "→")
            }));
            from = &hop.target;
        }
    }
    result.finish();
    result
}

fn line_coverage(text: &str, first_ref: Option<&str>, row: &Question) -> Coverage {
    let expected: BTreeSet<_> = row
        .gold
        .iter()
        .filter_map(|g| Some(((g.repo.as_str(), g.path.as_deref()?), g.lines()?)))
        .flat_map(|(file, range)| (range.first..=range.last).map(move |line| (file, line)))
        .collect();
    if expected.is_empty() {
        return Coverage::default();
    }
    let mut got = HashSet::new();
    let mut result = Coverage {
        gold: expected.len(),
        ..Coverage::default()
    };
    let mut file = first_ref.and_then(|r| FileRef::parse(r).ok());
    for line in text.lines() {
        if let Some((path, _)) = line.strip_prefix('⟨').and_then(|line| line.split_once('⟩')) {
            file = FileRef::parse(path).ok();
            continue;
        }
        let number = line
            .trim_start()
            .split_once("  ")
            .and_then(|(number, _)| number.parse::<usize>().ok());
        let Some(number) = number else {
            // Answer pages name the source of following lines in a seed line or a ⟨ref⟩ heading.
            if let Some(heading) = answer_heading(line) {
                file = FileRef::parse(heading).ok();
            }
            continue;
        };
        result.shown += 1;
        if let Some(file) = &file {
            let at = ((file.repo, file.path), number);
            if expected.contains(&at) {
                result.correct += 1;
                got.insert(at);
            }
        }
    }
    result.covered = got.len();
    result.finish();
    result
}

/// The ref introduced by an answer-page seed line (`N. [role] ref …`) or the last `⟨ref⟩`
/// on a heading line.
fn answer_heading(line: &str) -> Option<&str> {
    if let Some(start) = line.rfind('⟨') {
        return line[start + '⟨'.len_utf8()..]
            .split_once('⟩')
            .map(|(r, _)| r);
    }
    let (rank, rest) = line.split_once(". [")?;
    if rank.is_empty() || !rank.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.split_once("] ")?.1.split_whitespace().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Distinguish an exact typed span hop from a matching-file-only transition.
    #[test]
    fn typed_hop_requires_span_and_kind() -> Result<()> {
        let q: Question = serde_json::from_str(
            r#"{
            "id":"a","type":"cross_project_chain","question":"Where is it stored?",
            "gold":[
              {"repo":"reader","path":"src/client.rs","start_line":11,"end_line":12,"role":"primary"},
              {"repo":"writer","path":"src/store.rs","start_line":21,"end_line":22,"role":"primary"}
            ],
            "hops":[{"from":0,"to":1,"kind":"calls"}]
        }"#,
        )?;
        let mut path = Chain {
            root: "reader@origin/main:src/client.rs:11-12".into(),
            hops: vec![graph::Hop {
                target: "writer@origin/main:src/store.rs:1-3".into(),
                direction: "→",
                kind: "calls".into(),
                evidence: String::new(),
            }],
            unresolved: None,
        };
        let expected = q.hops.as_deref().context("missing typed hops")?;
        assert_eq!(
            hop_coverage(std::slice::from_ref(&path), &q, expected, true).covered,
            0
        );
        assert_eq!(
            hop_coverage(std::slice::from_ref(&path), &q, expected, false).covered,
            1
        );
        path.hops[0].target = "writer@origin/main:src/store.rs:20-23".into();
        assert_eq!(
            hop_coverage(std::slice::from_ref(&path), &q, expected, true).covered,
            1
        );
        path.hops[0].kind = "references".into();
        assert_eq!(
            hop_coverage(std::slice::from_ref(&path), &q, expected, true).covered,
            0
        );
        let coverage = line_coverage(
            "   20  fn handler()\n   21  check()",
            Some(&path.hops[0].target),
            &q,
        );
        assert_eq!((coverage.gold, coverage.covered, coverage.shown), (4, 1, 2));
        Ok(())
    }
}
