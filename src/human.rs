//! Human-readable CLI reports: aligned key/value blocks and small tables with sizes,
//! durations, local times, thousands separators and money in dollars.
//!
//! The renderers read the same JSON documents the commands print with `--json`, so the two
//! views cannot drift: a field either appears in both or the human view omits it. All text is
//! English. MCP tools do not use this module.

use std::fmt::Write as _;

use chrono::{DateTime, TimeZone};
use serde_json::Value;

use crate::progress::{self, count};

/// `812 B`, `34 KB`, `1.3 MB`, `2.0 GB`: binary multiples, one decimal under 10.
pub(crate) fn bytes(value: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if value < 1024 {
        return format!("{value} B");
    }
    let mut size = value as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if size < 10.0 {
        format!("{size:.1} {}", UNITS[unit])
    } else {
        format!("{size:.0} {}", UNITS[unit])
    }
}

/// `$0.34`; amounts under a cent keep four decimals so they do not read as free.
pub(crate) fn usd(value: f64) -> String {
    if value >= 0.01 || value <= 0.0 {
        format!("${value:.2}")
    } else {
        format!("${value:.4}")
    }
}

/// `3m 12s ago`-style age of a past instant, in the two largest units.
pub(crate) fn age(seconds: u64) -> String {
    match seconds {
        0..5 => "just now".into(),
        5..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86_400 => format!("{}h {}m ago", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d {}h ago", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

/// `2026-12-09 21:40 CET` in `zone`, or `unknown` for an unrepresentable time.
pub(crate) fn time<Tz: TimeZone>(unix: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    i64::try_from(unix)
        .ok()
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map_or_else(
            || "unknown".into(),
            |utc| {
                utc.with_timezone(zone)
                    .format("%Y-%m-%d %H:%M %Z")
                    .to_string()
            },
        )
}

/// A seconds value as `0.4s`, `12s`, `2m10s`.
pub(crate) fn seconds(value: f64) -> String {
    if value < 10.0 {
        format!("{value:.1}s")
    } else {
        progress::duration(std::time::Duration::from_secs_f64(value.round()))
    }
}

/// Key/value rows printed as `Key  value` with the values aligned.
#[derive(Default)]
pub(crate) struct Block(Vec<(String, String)>);

impl Block {
    /// Add one row.
    pub(crate) fn row(&mut self, key: &str, value: impl Into<String>) -> &mut Self {
        self.0.push((key.to_owned(), value.into()));
        self
    }

    /// The aligned text, one line per row; multi-line values indent under the first.
    pub(crate) fn render(&self) -> String {
        let width = self
            .0
            .iter()
            .map(|(key, _)| key.chars().count())
            .max()
            .unwrap_or(0);
        let mut out = String::new();
        for (key, value) in &self.0 {
            for (i, line) in value.lines().enumerate() {
                let label = if i == 0 { key.as_str() } else { "" };
                let _ = writeln!(out, "{label:<width$}  {line}");
            }
            if value.is_empty() {
                let _ = writeln!(out, "{key}");
            }
        }
        out
    }
}

/// A table with a header row and per-column alignment; columns past the left one are
/// right-aligned when `numeric`.
pub(crate) fn table(headers: &[&str], rows: &[Vec<String>], numeric: bool) -> String {
    let columns = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().take(columns).enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut out = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if i > 0 && numeric {
                let _ = write!(out, "{cell:>width$}", width = widths[i]);
            } else if i + 1 == columns {
                out.push_str(cell);
            } else {
                let _ = write!(out, "{cell:<width$}", width = widths[i]);
            }
        }
        out.push('\n');
        out
    };
    let mut out = line(headers.to_vec());
    for row in rows {
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Map entries as `(key, count)` in key order.
fn tally(value: &Value) -> Vec<(String, u64)> {
    value
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value.as_u64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default()
}

/// `a 12, b 3` for a tally, largest first.
fn breakdown(value: &Value) -> String {
    let mut entries = tally(value);
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
        .iter()
        .map(|(key, n)| format!("{key} {}", count(*n)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Members with their base alias and snapshot revisions, one per line.
fn members(report: &Value) -> String {
    let Some(revisions) = report["revisions"].as_object() else {
        return String::new();
    };
    revisions
        .iter()
        .map(|(name, revs)| {
            let revs: Vec<_> = revs
                .as_array()
                .map(|revs| {
                    revs.iter()
                        .filter_map(Value::as_str)
                        .map(|rev| rev.chars().take(10).collect::<String>())
                        .collect()
                })
                .unwrap_or_default();
            let base = report["bases"][name].as_str().unwrap_or("origin/main");
            format!("{name}  base {base}  at {}", revs.join(", "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Active work branch overlays: member, branch label and head, one per line.
fn branches(report: &Value) -> String {
    let Some(worktrees) = report["worktrees"].as_object() else {
        return String::new();
    };
    worktrees
        .iter()
        .flat_map(|(repo, heads)| {
            heads
                .as_object()
                .into_iter()
                .flatten()
                .map(move |(rev, name)| {
                    let head: String = rev.chars().take(10).collect();
                    format!("{repo}  {}  at {head}", name.as_str().unwrap_or_default())
                })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The embedding line: model, coverage and approximate cost.
fn embeddings(report: &Value) -> String {
    let provider = &report["embedding_provider"];
    let chunks = number(report, "chunks");
    let embedded = number(report, "embedded_chunks");
    if embedded == 0 {
        return "off (lexical search only)".into();
    }
    let mut out = format!(
        "{} ({} dimensions), {} of {} chunks embedded",
        text(provider, "model"),
        number(provider, "dimensions"),
        count(embedded),
        count(chunks)
    );
    let reused = number(report, "reused_vectors");
    if reused > 0 {
        let _ = write!(out, ", {} reused", count(reused));
    }
    let tokens = number(report, "embedding_tokens");
    if tokens > 0 {
        let _ = write!(out, "; this build used ~{} tokens", count(tokens));
        if let Some(cost) = report["estimated_embedding_usd"].as_f64() {
            let _ = write!(out, ", ~{}", usd(cost));
        }
    }
    out
}

/// The report block shared by `build` and `status`.
fn report_rows(block: &mut Block, report: &Value, size: u64) {
    let chunks = number(report, "chunks");
    let mut contents = format!("{} chunks", count(chunks));
    if number(report, "files") > 0 {
        let _ = write!(contents, ", {} files", count(number(report, "files")));
    }
    block.row("Contents", contents);
    let sources = breakdown(&report["sources"]);
    if !sources.is_empty() {
        block.row("Chunk kinds", sources);
    }
    let history = number(report, "history_commits_read");
    if history > 0 {
        block.row("Commits read", count(history));
    }
    let reports = number(report, "archived_reports");
    if reports > 0 {
        block.row("Run reports", count(reports));
    }
    let pool = number(report, "pool_records");
    if pool > 0 {
        block.row("Pool records", count(pool));
    }
    if let Some(line) = pool_source(&report["pool_health"]) {
        block.row("Pool source", line);
    }
    block.row("Index size", bytes(size));
    block.row("Embeddings", embeddings(report));
    let members = members(report);
    if !members.is_empty() {
        block.row("Members", members);
    }
    let branches = branches(report);
    if !branches.is_empty() {
        block.row("Branches", branches);
    }
    let warnings: Vec<&str> = report["warnings"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !warnings.is_empty() {
        block.row("Warnings", warnings.join("\n"));
    }
}

/// The Pool observer line: reachability and how many pools it could tie to the workspace.
/// Absent when the build did not read the Pool source.
fn pool_source(health: &Value) -> Option<String> {
    if !health.is_object() {
        return None;
    }
    if health["reachable"] != true {
        return Some("unreachable".into());
    }
    let mut out = format!(
        "reachable, {} pools seen, {} in scope, {} linked",
        count(number(health, "pools_seen")),
        count(number(health, "pools_in_scope")),
        count(number(health, "pools_linked")),
    );
    let attested = number(health, "run_attestations");
    if attested > 0 {
        let _ = write!(out, "; Run attests {} seats", count(attested));
        for (key, label) in [
            ("run_attestations_other_store", "for another Pool store"),
            ("run_attestations_missing_pool", "pools no longer retained"),
        ] {
            let n = number(health, key);
            if n > 0 {
                let _ = write!(out, ", {} {label}", count(n));
            }
        }
    }
    Some(out)
}

/// The three slowest build phases, for `build`.
fn slowest(report: &Value) -> String {
    let mut phases: Vec<_> = report["timings"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(name, value)| value.as_f64().map(|v| (name.clone(), v)))
                .collect()
        })
        .unwrap_or_default();
    phases.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    phases
        .iter()
        .take(3)
        .map(|(name, secs)| format!("{} {}", name.replace('_', " "), seconds(*secs)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What `agent-memory build` prints: a summary of the snapshot it published.
pub(crate) fn build<Tz: TimeZone>(report: &Value, size: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut block = Block::default();
    let mode = text(report, "mode");
    let headline = if mode == "unchanged" {
        "Index is up to date".to_owned()
    } else {
        format!("Built {mode} index")
    };
    block.row("Workspace", text(report, "workspace"));
    block.row(
        "Result",
        format!(
            "{headline} in {}",
            seconds(report["seconds"].as_f64().unwrap_or(0.0))
        ),
    );
    block.row("Built", time(number(report, "built_at_unix"), zone));
    report_rows(&mut block, report, size);
    let phases = slowest(report);
    if !phases.is_empty() {
        block.row("Slowest steps", phases);
    }
    block.render()
}

/// How the service describes the workspace, taken from the `Progress` line.
pub(crate) struct Service<'a> {
    /// The status page's `Service` line, when the page came from a resident.
    pub line: Option<&'a str>,
    /// The structured reading, when the resident sent one.
    pub progress: Option<&'a progress::Snapshot>,
    /// The notes summary line, when the workspace has notes.
    pub notes: Option<&'a str>,
}

/// What `agent-memory status` prints. `now` is the current Unix time.
pub(crate) fn status<Tz: TimeZone>(
    name: &str,
    report: Option<(&Value, u64)>,
    service: &Service<'_>,
    now: u64,
    zone: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut block = Block::default();
    block.row("Workspace", name);
    let snapshot = service.progress;
    let state = match (snapshot, report) {
        (Some(s), _) if s.running => {
            format!("building: {}", progress::render(s, usize::MAX, false))
        }
        (Some(s), Some(_)) if s.failed => "ready, but the last refresh failed".into(),
        (Some(s), None) if s.failed => "failed, no index yet".into(),
        (_, Some(_)) => "ready".into(),
        (_, None) => "no completed build yet".into(),
    };
    block.row("State", state);
    if let Some((report, size)) = report {
        let built = number(report, "built_at_unix");
        block.row(
            "Last build",
            format!(
                "{} ({}), {} {}",
                time(built, zone),
                age(now.saturating_sub(built)),
                text(report, "mode"),
                seconds(report["seconds"].as_f64().unwrap_or(0.0)),
            ),
        );
        report_rows(&mut block, report, size);
    }
    if let Some(s) = snapshot.filter(|s| !s.last.is_empty()) {
        block.row("Last refresh", s.last.clone());
    } else if let Some(line) = service.line {
        block.row("Service", line);
    }
    if let Some(notes) = service.notes {
        block.row("Notes", notes.strip_prefix("Notes: ").unwrap_or(notes));
    }
    block.render()
}

/// What `agent-memory status` prints for a resident's status page: the header lines, the
/// `Progress` line and the pretty-printed last-build report that follow.
pub(crate) fn status_page<Tz: TimeZone>(page: &str, now: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut lines = page.lines();
    let name = lines
        .next()
        .and_then(|line| line.strip_prefix("Workspace "))
        .unwrap_or("unknown");
    let line = lines.next().and_then(|line| line.strip_prefix("Service "));
    let snapshot = progress::Snapshot::find(page);
    // The report is the first JSON value after the header; a notes line may follow it.
    let report = page.find("\n{\n").and_then(|at| {
        serde_json::Deserializer::from_str(&page[at + 1..])
            .into_iter::<Value>()
            .next()
            .and_then(Result::ok)
    });
    let notes = page.lines().find_map(|line| line.strip_prefix("Notes: "));
    let size = report
        .as_ref()
        .map_or(0, |report| number(report, "database_bytes"));
    status(
        name,
        report.as_ref().map(|report| (report, size)),
        &Service {
            line,
            progress: snapshot.as_ref(),
            notes,
        },
        now,
        zone,
    )
}

/// The MCP reply to `memory_status`: the human summary as text, the structured status in
/// `data`. A resident that sends no structured status (an older build) gets its text page
/// summarized instead, as long as the page is complete.
pub(crate) fn status_reply(mut page: agent_memory_mcp::Page) -> agent_memory_mcp::Page {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let Some(data) = page.data.take() else {
        if page.cursor.is_none() {
            page.text = status_page(&page.text, now, &chrono::Utc);
        }
        return page;
    };
    let snapshot = progress::Snapshot::find(&page.text);
    let report = data.get("built_at_unix").map(|_| &data);
    let text = status(
        data["workspace"].as_str().unwrap_or("unknown"),
        report.map(|report| (report, number(report, "database_bytes"))),
        &Service {
            line: data["service"].as_str(),
            progress: snapshot.as_ref(),
            notes: data["notes"].as_str(),
        },
        now,
        &chrono::Utc,
    );
    agent_memory_mcp::Page {
        text,
        cursor: None,
        data: Some(data),
    }
}

/// What `agent-memory graph-stats` prints: one small table per tally.
pub(crate) fn graph_stats(stats: &Value) -> String {
    let mut out = String::new();
    let section = |out: &mut String, title: &str, value: &Value| {
        let rows: Vec<Vec<String>> = tally(value)
            .into_iter()
            .map(|(key, n)| vec![key, count(n)])
            .collect();
        if rows.is_empty() {
            return;
        }
        let _ = writeln!(out, "{title}");
        for line in table(&["name", "count"], &rows, true).lines() {
            let _ = writeln!(out, "  {line}");
        }
        out.push('\n');
    };
    section(&mut out, "Nodes by kind", &stats["nodes"]);
    section(&mut out, "Edges by type", &stats["edges"]);
    section(&mut out, "Edges across repositories", &stats["cross_repo"]);
    section(&mut out, "Node roles", &stats["roles"]);
    section(&mut out, "Unresolved links", &stats["unresolved"]);
    if let Some(endpoints) = stats["endpoints"].as_array().filter(|e| !e.is_empty()) {
        let rows: Vec<Vec<String>> = endpoints
            .iter()
            .map(|row| {
                vec![
                    format!("{} {}", text(row, "protocol"), text(row, "role")),
                    count(number(row, "total")),
                    count(number(row, "resolved")),
                    count(number(row, "unresolved")),
                ]
            })
            .collect();
        let _ = writeln!(out, "Contract endpoints");
        for line in table(
            &["endpoint", "total", "resolved", "unresolved"],
            &rows,
            true,
        )
        .lines()
        {
            let _ = writeln!(out, "  {line}");
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("The graph is empty. Run `agent-memory build` first.\n");
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

fn percent(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| "-".into(), |v| format!("{:.0}%", v * 100.0))
}

/// What `agent-memory eval` prints: retrieval and coverage tables, latency and failures.
pub(crate) fn eval(report: &Value) -> String {
    let mut out = String::new();
    let questions = report["questions"].as_array().map_or(0, Vec::len);
    let _ = writeln!(out, "Evaluated {} questions\n", count(questions as u64));
    let rows: Vec<Vec<String>> = [
        ("files", "files"),
        ("spans", "spans"),
        ("primary spans", "primary_spans"),
    ]
    .iter()
    .map(|(label, key)| {
        let r = &report["search"][*key];
        vec![
            (*label).to_owned(),
            percent(&r["hit_at_1"]),
            percent(&r["hit_at_3"]),
            percent(&r["hit_at_5"]),
            percent(&r["hit_at_10"]),
            r["mrr_at_10"]
                .as_f64()
                .map_or_else(|| "-".into(), |v| format!("{v:.2}")),
        ]
    })
    .collect();
    let _ = writeln!(out, "Search retrieval");
    for line in table(
        &["match", "hit@1", "hit@3", "hit@5", "hit@10", "MRR@10"],
        &rows,
        true,
    )
    .lines()
    {
        let _ = writeln!(out, "  {line}");
    }
    let rows: Vec<Vec<String>> = [
        ("chain", "chain"),
        ("chain files", "chain_files"),
        ("trace", "trace"),
        ("trace files", "trace_files"),
        ("show", "show"),
        ("pack", "pack"),
        ("answer page", "answer"),
    ]
    .iter()
    .map(|(label, key)| {
        let c = &report[*key];
        vec![
            (*label).to_owned(),
            format!(
                "{}/{}",
                count(number(c, "covered")),
                count(number(c, "gold"))
            ),
            percent(&c["recall"]),
            percent(&c["precision"]),
        ]
    })
    .collect();
    let _ = writeln!(out, "\nEvidence coverage");
    for line in table(
        &["tool", "gold covered", "recall", "precision"],
        &rows,
        true,
    )
    .lines()
    {
        let _ = writeln!(out, "  {line}");
    }
    if let Some(latency) = report["latency_ms"].as_object().filter(|l| !l.is_empty()) {
        let rows: Vec<Vec<String>> = latency
            .iter()
            .map(|(tool, l)| {
                let ms = |key: &str| format!("{:.0} ms", l[key].as_f64().unwrap_or(0.0));
                vec![tool.clone(), ms("p50"), ms("p90"), ms("p99")]
            })
            .collect();
        let _ = writeln!(out, "\nLatency");
        for line in table(&["tool", "p50", "p90", "p99"], &rows, true).lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
    let failures: Vec<String> = report["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|case| {
            case["failures"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |f| {
                    format!(
                        "  {}  {}: {} ({})",
                        text(case, "id"),
                        text(f, "tool"),
                        text(f, "cause"),
                        f["missing"]
                            .as_array()
                            .map(|m| m
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", "))
                            .unwrap_or_default()
                    )
                })
        })
        .collect();
    if failures.is_empty() {
        let _ = writeln!(out, "\nNo failing questions.");
    } else {
        let _ = writeln!(out, "\nFailures ({})", count(failures.len() as u64));
        for failure in failures {
            let _ = writeln!(out, "{failure}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use serde_json::json;

    use super::*;

    fn zone() -> FixedOffset {
        FixedOffset::east_opt(3600)
            .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap_or_else(|| unreachable!()))
    }

    fn report() -> Value {
        json!({
            "workspace": "sampledb", "mode": "full", "reused_vectors": 0,
            "timings": {"graph_and_stage": 61.2, "embedding_tail": 3.4, "sources": 12.0, "stage": 0.4},
            "built_at_unix": 1_796_848_800u64, "seconds": 252.4, "chunks": 97324, "files": 4214,
            "sources": {"code": 80000, "doc": 12324, "commit": 5000},
            "revisions": {"api": ["0123456789abcdef"], "web": ["fedcba9876543210"]},
            "bases": {"web": "origin/master"},
            "history_commits_read": 1212, "archived_reports": 7, "pool_records": 0,
            "embedding_provider": {"base_url": "https://api.example", "host": "api.example",
                "model": "text-embedding-3-small", "dimensions": 1536},
            "embedded_chunks": 97324, "embedding_tokens": 38_112_044u64,
            "estimated_embedding_usd": 0.762, "database_bytes": 1_395_864_371u64,
        })
    }

    /// Sizes pick a binary unit, money keeps cents, ages use two units.
    #[test]
    fn formats_sizes_money_and_ages() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(34 * 1024 * 1024 + 300_000), "34 MB");
        assert_eq!(bytes(1_395_864_371), "1.3 GB");
        assert_eq!(usd(0.762), "$0.76");
        assert_eq!(usd(0.34), "$0.34");
        assert_eq!(usd(0.0042), "$0.0042");
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(age(2), "just now");
        assert_eq!(age(125), "2m ago");
        assert_eq!(age(11_520), "3h 12m ago");
        assert_eq!(age(200_000), "2d 7h ago");
        assert_eq!(seconds(0.4), "0.4s");
        assert_eq!(seconds(252.4), "4m12s");
        assert_eq!(time(1_796_848_800, &zone()), "2026-12-09 21:40 +01:00");
    }

    /// The Pool line shows reachability, scope and why Run admissions did not link.
    #[test]
    fn pool_source_line_explains_empty_links() {
        assert_eq!(pool_source(&Value::Null), None);
        assert_eq!(
            pool_source(
                &json!({"reachable": true, "pools_seen": 48, "pools_in_scope": 0,
                "pools_linked": 0, "run_attestations": 0})
            ),
            Some("reachable, 48 pools seen, 0 in scope, 0 linked".into())
        );
        assert_eq!(
            pool_source(
                &json!({"reachable": true, "pools_seen": 1200, "pools_in_scope": 2,
                "pools_linked": 1, "run_attestations": 5, "run_attestations_other_store": 3,
                "run_attestations_missing_pool": 1})
            ),
            Some(
                "reachable, 1 200 pools seen, 2 in scope, 1 linked; Run attests 5 seats, \
                 3 for another Pool store, 1 pools no longer retained"
                    .into()
            )
        );
    }

    /// Golden text of `build` for a fixed report and zone.
    #[test]
    fn build_text_is_stable() {
        let text = build(&report(), 1_395_864_371, &zone());
        let golden = "\
Workspace      sampledb
Result         Built full index in 4m12s
Built          2026-12-09 21:40 +01:00
Contents       97 324 chunks, 4 214 files
Chunk kinds    code 80 000, doc 12 324, commit 5 000
Commits read   1 212
Run reports    7
Index size     1.3 GB
Embeddings     text-embedding-3-small (1536 dimensions), 97 324 of 97 324 chunks embedded; this build used ~38 112 044 tokens, ~$0.76
Members        api  base origin/main  at 0123456789
               web  base origin/master  at fedcba9876
Slowest steps  graph and stage 1m01s, sources 12s, embedding tail 3.4s
";
        assert_eq!(text, golden);
    }

    /// Golden text of `status` while a build runs and after it settles.
    #[test]
    fn status_text_is_stable() {
        let report = report();
        let running = progress::Snapshot {
            v: 1,
            running: true,
            phase: "embed".into(),
            percent: 63,
            elapsed_ms: 130_000,
            files_done: 4214,
            files_total: 4214,
            inputs_done: 61_202,
            inputs_total: 97_324,
            eta_ms: Some(75_000),
            settled: 1,
            last: "full refresh, 97324 chunks".into(),
            ..progress::Snapshot::default()
        };
        let service = Service {
            line: Some("building: indexing, 130 s elapsed"),
            progress: Some(&running),
            notes: None,
        };
        let now = 1_796_848_800 + 11_520;
        let text = status(
            "sampledb",
            Some((&report, 1_395_864_371)),
            &service,
            now,
            &zone(),
        );
        let golden = "\
Workspace     sampledb
State         building: 63%  embed  4 214/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s
Last build    2026-12-09 21:40 +01:00 (3h 12m ago), full 4m12s
Contents      97 324 chunks, 4 214 files
Chunk kinds   code 80 000, doc 12 324, commit 5 000
Commits read  1 212
Run reports   7
Index size    1.3 GB
Embeddings    text-embedding-3-small (1536 dimensions), 97 324 of 97 324 chunks embedded; this build used ~38 112 044 tokens, ~$0.76
Members       api  base origin/main  at 0123456789
              web  base origin/master  at fedcba9876
Last refresh  full refresh, 97324 chunks
";
        assert_eq!(text, golden);
        let idle = progress::Snapshot {
            failed: true,
            last: "refresh failed, previous committed index retained: boom".into(),
            settled: 2,
            ..progress::Snapshot::default()
        };
        let service = Service {
            line: None,
            progress: Some(&idle),
            notes: None,
        };
        let text = status("sampledb", Some((&report, 0)), &service, now, &zone());
        assert!(
            text.contains("State         ready, but the last refresh failed\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "Last refresh  refresh failed, previous committed index retained: boom\n"
            ),
            "{text}"
        );
        let text = status(
            "new",
            None,
            &Service {
                line: None,
                progress: None,
                notes: None,
            },
            now,
            &zone(),
        );
        assert_eq!(text, "Workspace  new\nState      no completed build yet\n");
    }

    /// Skipped inputs appear as an aligned Warnings row, one line each.
    #[test]
    fn status_lists_build_warnings() {
        let mut report = report();
        report["warnings"] = serde_json::json!([
            "api: skipped worktree /w/a: resolve HEAD in /w/a: exit status: 128",
            "web: skipped worktree /w/b: resolve HEAD in /w/b: exit status: 128"
        ]);
        let text = status(
            "sampledb",
            Some((&report, 0)),
            &Service {
                line: None,
                progress: None,
                notes: None,
            },
            1_796_848_800,
            &zone(),
        );
        assert!(
            text.contains(
                "Warnings      api: skipped worktree /w/a: resolve HEAD in /w/a: exit status: 128\n              web: skipped worktree /w/b"
            ),
            "{text}"
        );
    }

    /// A resident status page, with and without a report, renders without JSON.
    #[test]
    fn resident_page_renders_as_text() {
        let mut page = String::from("Workspace sampledb\nService full refresh, 97324 chunks\n");
        page.push_str(
            &progress::Snapshot {
                v: 1,
                settled: 1,
                last: "full refresh, 97324 chunks".into(),
                ..progress::Snapshot::default()
            }
            .line(),
        );
        page.push('\n');
        page.push_str(&serde_json::to_string_pretty(&report()).unwrap_or_default());
        page.push('\n');
        let text = status_page(&page, 1_796_848_800 + 60, &zone());
        assert!(text.starts_with("Workspace     sampledb\nState         ready\nLast build    2026-12-09 21:40 +01:00 (1m ago), full 4m12s\n"), "{text}");
        assert!(text.contains("Index size    1.3 GB\n"), "{text}");
        assert!(!text.contains('{') && !text.contains("Progress"), "{text}");
        let unbuilt = "Workspace app\nService building: scan\nProgress {\"running\":true,\"phase\":\"scan\",\"percent\":4,\"elapsed_ms\":5000}\nNo completed build yet.\n";
        let text = status_page(unbuilt, 0, &zone());
        assert!(
            text.contains("State      building: 4%  scan sources  5s\n"),
            "{text}"
        );
    }

    /// Graph stats and eval render tables instead of JSON.
    #[test]
    fn graph_stats_and_eval_render_tables() {
        let stats = json!({"nodes": {"file": 12, "symbol": 1200}, "edges": {"defines": 1212},
            "cross_repo": {}, "roles": {"production": 10}, "unresolved": {},
            "endpoints": [{"protocol": "http", "role": "client", "total": 4, "resolved": 3, "unresolved": 1}]});
        let text = graph_stats(&stats);
        let golden = "\
Nodes by kind
  name    count
  file       12
  symbol  1 200

Edges by type
  name     count
  defines  1 212

Node roles
  name        count
  production     10

Contract endpoints
  endpoint     total  resolved  unresolved
  http client      4         3           1
";
        assert_eq!(text, golden);
        assert_eq!(
            graph_stats(&json!({})),
            "The graph is empty. Run `agent-memory build` first.\n"
        );
        let eval = eval(&json!({
            "search": {"files": {"hit_at_1": 0.5, "hit_at_3": 0.75, "hit_at_5": 1.0, "hit_at_10": 1.0, "mrr_at_10": 0.7},
                       "spans": {}, "primary_spans": {}},
            "chain": {"gold": 4, "covered": 3, "recall": 0.75, "precision": null},
            "latency_ms": {"search": {"p50": 12.3, "p90": 40.0, "p99": 90.9}},
            "questions": [{"id": "q1", "failures": [{"tool": "show", "cause": "not shown", "missing": ["a.rs:1-2"]}]}],
        }));
        assert!(
            eval.starts_with("Evaluated 1 questions\n\nSearch retrieval\n  match"),
            "{eval}"
        );
        assert!(
            eval.contains("  files            50%    75%   100%    100%    0.70"),
            "{eval}"
        );
        assert!(
            eval.contains("  chain                 3/4     75%          -"),
            "{eval}"
        );
        assert!(eval.contains("  search  12 ms  40 ms  91 ms"), "{eval}");
        assert!(
            eval.contains("Failures (1)\n  q1  show: not shown (a.rs:1-2)\n"),
            "{eval}"
        );
    }
}
