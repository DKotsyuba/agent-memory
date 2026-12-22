//! Shared-budget evidence windows with deterministic continuation.

use anyhow::{Result, ensure};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    sync::LazyLock,
};

use super::{chains::locate, view::words};
use crate::reference::{FileRef, Labels, Lines};
use crate::scope::Scope;

/// Leading modifiers and keywords of a declaration line across the indexed languages.
static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:pub(?:\([^)]*\))?|export|default|async|unsafe|extern|readonly|private|protected|public|abstract|override)\s+)*(?:const|static|let|var|fn|function|def|class|struct|enum|type|interface|trait|impl|func)\b",
    )
    .unwrap_or_else(|error| panic!("checked declaration pattern: {error}"))
});

/// A named constant whose value is usually decisive evidence.
static CONSTANT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:pub(?:\([^)]*\))?|export)\s+)?(?:const|static)\s+(?:mut\s+)?[A-Z][A-Z0-9_]+\b|^[A-Z][A-Z0-9_]{2,}\s*(?::[^=]*)?=",
    )
    .unwrap_or_else(|error| panic!("checked constant pattern: {error}"))
});

/// Module imports name a symbol without showing its behavior.
static IMPORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:pub\s+)?(?:use\s|import\s|from\s+\S+\s+import\s|#include\b)|require\(")
        .unwrap_or_else(|error| panic!("checked import pattern: {error}"))
});

/// Recognize source paths whose comment syntax and declarations can be classified.
pub(crate) fn code_path(path: &str) -> bool {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        extension.as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "go"
            | "css"
            | "scss"
            | "html"
            | "sql"
            | "toml"
            | "yaml"
            | "yml"
            | "sh"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "cs"
            | "java"
            | "kt"
            | "swift"
            | "rb"
            | "php"
            | "scala"
            | "mts"
            | "cts"
            | "pyi"
    )
}

/// A code line that only carries commentary, where a query term is weaker evidence than code.
pub(crate) fn comment_line(line: &str) -> bool {
    let text = line.trim_start();
    text.starts_with("//")
        || text.starts_with("/*")
        || text.starts_with("*/")
        || text.starts_with("* ")
        || text == "*"
        || text.starts_with("# ")
        || text == "#"
        || text.starts_with("##")
        || text.starts_with("-- ")
        || text.starts_with("<!--")
        || text.starts_with("\"\"\"")
        || text.starts_with("'''")
}

/// Evidence class of one matched source line.
#[derive(Clone, Copy, Default)]
struct LineClass {
    comment: bool,
    import: bool,
    declaration: bool,
    constant: bool,
}

impl LineClass {
    /// Classify code lines; prose and archived records keep a neutral class.
    fn of(line: &str, code: bool) -> Self {
        if !code {
            return Self::default();
        }
        let comment = comment_line(line);
        let declaration = !comment && DECLARATION.is_match(line);
        Self {
            comment,
            import: !comment && IMPORT.is_match(line),
            declaration,
            constant: !comment && CONSTANT.is_match(line),
        }
    }
}

/// Committed or archived source and the selected ref's coordinates.
pub struct EvidenceSource {
    /// Source reference attached to each evidence window.
    pub reference: String,
    /// Full redacted text.
    pub body: std::sync::Arc<str>,
    /// Limit candidate hits to a selected declaration or range.
    pub range: Option<Lines>,
}

/// One globally relevance-ranked page.
pub struct EvidencePage {
    /// Formatted evidence within the requested UTF-8 byte budget.
    pub text: String,
    /// Continuation position bound to matching inputs and snapshot.
    pub next: Option<String>,
}

/// Extract exact refs from copied chain output or separately supplied CLI arguments.
pub fn pack_refs(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .iter()
        .flat_map(|value| {
            let copied = crate::reference::normalize_copy(value);
            if crate::reference::openable(&copied) {
                vec![copied.into_owned()]
            } else if value.contains('⟨') {
                value
                    .split('⟨')
                    .skip(1)
                    .filter_map(|piece| piece.split_once('⟩').map(|(r, _)| r.to_owned()))
                    .collect()
            } else {
                value
                    .split(',')
                    .map(|part| part.trim().to_owned())
                    .collect()
            }
        })
        .filter(|reference| !reference.is_empty() && seen.insert(reference.clone()))
        .take(20)
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Window {
    source: usize,
    lines: Lines,
    center: usize,
    score: f64,
    /// Holds a code, data, guard or declaration match rather than only a comment or import.
    substantive: bool,
}

/// Inputs that shape one evidence pack page.
#[derive(Clone, Copy, Debug, Default)]
pub struct PackOptions<'a> {
    /// Text byte budget for the page, including the coverage summary.
    pub budget: usize,
    /// Number of leading sources the caller requested explicitly.
    pub explicit: usize,
    /// Continuation from an earlier page with identical inputs.
    pub cursor: Option<&'a str>,
    /// Refs with line ranges the caller already displayed. Their lines are skipped.
    pub seen: &'a [String],
}

/// A ranked source window selected for a compact answer page.
#[derive(Clone, Copy, Debug)]
pub struct Excerpt {
    /// Index of the source in the supplied slice.
    pub source: usize,
    /// One-based selected lines.
    pub lines: Lines,
    /// Highest-scoring line inside the window.
    pub center: usize,
    /// Query relevance of the best line, or zero for an unmatched fallback window.
    pub score: f64,
    /// The window holds code or data evidence rather than only a comment or import match.
    pub substantive: bool,
    /// Lines considered for this source after expanding narrow refs.
    pub scope: Lines,
}

/// Candidate windows of one source and the scope they were drawn from.
struct SourceWindows {
    windows: Vec<Window>,
    scope: Option<Lines>,
}

/// The continuation does not match the evidence inputs or a valid position.
#[derive(Debug)]
pub struct PackCursorError;

impl std::fmt::Display for PackCursorError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Invalid evidence cursor. Repeat the same pack without a cursor, then use its Next cursor.")
    }
}

impl std::error::Error for PackCursorError {}

/// Rank, merge, and paginate decisive windows across all supplied source refs.
pub fn evidence_pack(
    conn: &Connection,
    sources: &[EvidenceSource],
    query: &str,
    budget: usize,
    cursor: Option<&str>,
) -> Result<EvidencePage> {
    evidence_pack_with(
        conn,
        sources,
        query,
        PackOptions {
            budget,
            cursor,
            ..PackOptions::default()
        },
    )
}

/// Allocate the first evidence page across explicit refs before spending on other windows.
pub fn evidence_pack_prioritized(
    conn: &Connection,
    sources: &[EvidenceSource],
    query: &str,
    budget: usize,
    explicit: usize,
    cursor: Option<&str>,
) -> Result<EvidencePage> {
    evidence_pack_with(
        conn,
        sources,
        query,
        PackOptions {
            budget,
            explicit,
            cursor,
            seen: &[],
        },
    )
}

/// Pack ranked windows, give explicit refs first-page slots, skip lines the caller already
/// saw, and summarize which requested refs carry substantive evidence on this page.
pub fn evidence_pack_with(
    conn: &Connection,
    sources: &[EvidenceSource],
    query: &str,
    options: PackOptions<'_>,
) -> Result<EvidencePage> {
    evidence_pack_scoped(conn, sources, query, options, None)
}

/// Prefer relevant windows within the scope while preserving coverage and continuation
/// over all of the supplied sources.
pub fn evidence_pack_scoped(
    conn: &Connection,
    sources: &[EvidenceSource],
    query: &str,
    options: PackOptions<'_>,
    scope: Option<&Scope>,
) -> Result<EvidencePage> {
    let PackOptions {
        budget,
        explicit,
        cursor,
        seen,
    } = options;
    let explicit = explicit.min(sources.len());
    let terms = words(query);
    let mut signature = Sha256::new();
    if let Some(scope) = scope {
        scope.update_digest(&mut signature);
        signature.update([0]);
    }
    signature.update(b"agent-memory/pack/v7\0");
    signature.update(budget.to_le_bytes());
    signature.update(explicit.to_le_bytes());
    signature.update(query.as_bytes());
    for source in sources {
        signature.update([0]);
        signature.update(source.reference.as_bytes());
        signature.update(Sha256::digest(source.body.as_bytes()));
    }
    for span in seen {
        signature.update([1]);
        signature.update(span.as_bytes());
    }
    let signature = format!("{:x}", signature.finalize());
    let (offset, start) = if let Some(cursor) = cursor {
        let (position, key) = cursor.split_once(':').ok_or(PackCursorError)?;
        if key != signature {
            return Err(PackCursorError.into());
        }
        let (window, byte) = position.split_once('.').unwrap_or((position, "0"));
        (
            window.parse::<usize>().map_err(|_| PackCursorError)?,
            byte.parse::<usize>().map_err(|_| PackCursorError)?,
        )
    } else {
        (0, 0)
    };
    ensure!(budget >= 128, "evidence budget must be at least 128 bytes");
    let labels = Labels::from_snapshot(conn)?;
    let mut windows = Vec::new();
    let mut scoped_match = false;
    for (index, source) in sources.iter().enumerate() {
        let mut candidates = source_windows(conn, &labels, sources, index, &terms)?.windows;
        if let Some(scope) = scope {
            let weight = scope.weight(&source.reference);
            scoped_match |= weight > 1.0 && candidates.iter().any(|window| window.score > 0.0);
            for window in &mut candidates {
                window.score *= weight;
            }
        }
        windows.extend(candidates);
    }
    windows.sort_by(|a, b| {
        (scoped_match && b.substantive)
            .cmp(&(scoped_match && a.substantive))
            .then_with(|| b.score.total_cmp(&a.score))
            .then(a.source.cmp(&b.source))
            .then(a.lines.cmp(&b.lines))
    });
    // Combine overlapping fragments from separate refs on the same immutable file.
    // Keep distinct long guards whole and let the existing shared budget decide what fits.
    let keys: Vec<_> = sources
        .iter()
        .map(|source| file_key(&labels, &source.reference, explicit > 0))
        .collect();
    let mut merged: Vec<Window> = Vec::new();
    let mut by_file = HashMap::<&str, Vec<usize>>::new();
    for window in windows {
        let known = by_file.entry(&keys[window.source]).or_default();
        let same = known.iter().copied().find(|&at| {
            let other = &merged[at];
            let combined =
                other.lines.last.max(window.lines.last) - other.lines.first.min(window.lines.first);
            window.lines.first <= other.lines.last
                && other.lines.first <= window.lines.last
                && combined
                    <= 120
                        .max(other.lines.last - other.lines.first)
                        .max(window.lines.last - window.lines.first)
        });
        if let Some(at) = same {
            let other = &mut merged[at];
            other.lines.first = other.lines.first.min(window.lines.first);
            other.lines.last = other.lines.last.max(window.lines.last);
            other.substantive |= window.substantive;
        } else {
            known.push(merged.len());
            merged.push(window);
        }
    }
    // Drop lines the caller already displayed, such as the windows of a previous search page.
    let spans = seen_spans(&labels, seen, explicit > 0);
    let mut skipped = 0;
    let mut shown_before = vec![false; explicit];
    if !spans.is_empty() {
        let mut unseen = Vec::with_capacity(merged.len());
        for window in merged {
            let file: Vec<Lines> = spans
                .iter()
                .filter(|(key, _)| *key == keys[window.source])
                .map(|(_, lines)| *lines)
                .collect();
            let parts = unseen_parts(window, &file);
            if parts.is_empty() {
                skipped += 1;
                for (i, flag) in shown_before.iter_mut().enumerate() {
                    *flag |= covers(sources, &keys, &window, i);
                }
            }
            unseen.extend(parts);
        }
        merged = unseen;
    }
    let mut text = String::new();
    let mut stop = None;
    // Keep room for the continuation and the shorter first-page coverage summary.
    let limit = budget
        - if explicit > 0 && budget >= 512 {
            300
        } else {
            100
        };
    // Keep dense default pages from spending their budget on one minified or generated
    // line. An explicit larger budget continues full text without clipping.
    let excerpts = (explicit > 0 && budget <= 6 * 1024).then_some(&terms);
    let mut prepared: Vec<_> = merged
        .into_iter()
        .map(|window| {
            let block = render_window(sources, &keys, &window, explicit > 0, excerpts);
            (window, block)
        })
        .collect();
    if explicit > 0 {
        prepared = first_page_order(
            prepared,
            sources,
            &keys,
            explicit,
            limit,
            excerpts,
            scoped_match,
        );
    }
    ensure!(
        offset < prepared.len() || (offset == prepared.len() && start == 0),
        PackCursorError
    );
    let mut covered = vec![false; explicit];
    let mut substantive = vec![false; explicit];
    for (index, (window, block)) in prepared.into_iter().enumerate().skip(offset) {
        let byte = if index == offset { start } else { 0 };
        let block = block.get(byte..).ok_or(PackCursorError)?;
        if text.len() + block.len() > limit {
            let room = limit - text.len();
            let prefix = crate::chunk::prefix(block, room);
            let line_end = prefix.rfind('\n').map_or(0, |at| at + 1);
            let end = if text.is_empty() {
                if line_end > 0 { line_end } else { prefix.len() }
            } else if explicit > 0 && room >= 160 && prefix[..line_end].lines().count() >= 3 {
                // Add a partial window only after all whole windows that fit were considered.
                line_end
            } else {
                0
            };
            text.push_str(&prefix[..end]);
            stop = Some((index, byte + end));
            break;
        }
        text.push_str(block);
        if window.score > 0.0 && byte == 0 {
            for i in 0..explicit {
                if covers(sources, &keys, &window, i) {
                    covered[i] = true;
                    substantive[i] |= window.substantive;
                }
            }
        }
    }
    if explicit > 0 && budget >= 512 {
        let mut summary = coverage_summary(&covered, &substantive, &shown_before, skipped);
        if stop.is_none() {
            summary.push_str(&follow_up(sources, &labels, &covered, &shown_before));
        }
        // The summary never pushes the page past its budget or the continuation line.
        let room = budget.saturating_sub(text.len() + if stop.is_some() { 96 } else { 0 });
        if summary.len() > room {
            let cut = crate::chunk::prefix(&summary, room);
            summary = cut[..cut.rfind('\n').map_or(0, |at| at + 1)].to_owned();
        }
        text.push_str(&summary);
    }
    Ok(EvidencePage {
        text,
        next: stop.map(|(index, byte)| format!("{index}.{byte}:{signature}")),
    })
}

/// Identify one immutable file for window merging and already-seen spans.
fn file_key(labels: &Labels, reference: &str, canonical: bool) -> String {
    let shown = if canonical {
        labels.canonical(reference)
    } else {
        reference.to_owned()
    };
    FileRef::parse(&shown).map_or_else(
        |_| reference.to_owned(),
        |r| format!("{}@{}:{}", r.repo, r.rev, r.path),
    )
}

/// Parse copied refs with line ranges into the pack's file keys.
fn seen_spans(labels: &Labels, seen: &[String], canonical: bool) -> Vec<(String, Lines)> {
    seen.iter()
        .filter_map(|value| {
            let copied = crate::reference::normalize_copy(value);
            let shown = if canonical {
                labels.canonical(&copied)
            } else {
                labels.display(&labels.pin(&copied))
            };
            let lines = FileRef::parse(&shown).ok()?.lines?;
            Some((file_key(labels, &shown, false), lines))
        })
        .collect()
}

/// Remove already-seen lines from a window, keeping remainders that still hold its best
/// line or at least two lines of context.
fn unseen_parts(window: Window, seen: &[Lines]) -> Vec<Window> {
    let mut parts = vec![window.lines];
    for span in seen {
        parts = parts
            .into_iter()
            .flat_map(|part| {
                if span.last < part.first || span.first > part.last {
                    return vec![part];
                }
                let mut rest = Vec::new();
                if span.first > part.first {
                    rest.push(Lines {
                        first: part.first,
                        last: span.first - 1,
                    });
                }
                if span.last < part.last {
                    rest.push(Lines {
                        first: span.last + 1,
                        last: part.last,
                    });
                }
                rest
            })
            .collect();
    }
    parts
        .into_iter()
        .filter(|part| {
            part.last > part.first || (part.first <= window.center && window.center <= part.last)
        })
        .map(|lines| Window {
            lines,
            center: window.center.clamp(lines.first, lines.last),
            ..window
        })
        .collect()
}

/// Report requested refs as substantive, lexical-only, already shown or missing.
fn coverage_summary(
    covered: &[bool],
    substantive: &[bool],
    shown_before: &[bool],
    skipped: usize,
) -> String {
    let list = |test: &dyn Fn(usize) -> bool| {
        (0..covered.len())
            .filter(|&i| test(i))
            .map(|i| (i + 1).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let count = covered.iter().filter(|present| **present).count();
    let mut text = format!(
        "Coverage {count}/{} requested refs on this page",
        covered.len()
    );
    for (label, refs) in [
        (
            "lexical match only for refs",
            list(&|i| covered[i] && !substantive[i]),
        ),
        (
            "already shown: refs",
            list(&|i| !covered[i] && shown_before[i]),
        ),
        (
            "missing query evidence for refs",
            list(&|i| !covered[i] && !shown_before[i]),
        ),
    ] {
        if !refs.is_empty() {
            let _ = write!(text, "; {label} {refs}");
        }
    }
    text.push_str(".\n");
    if skipped > 0 {
        let _ = writeln!(text, "Skipped {skipped} windows already shown.");
    }
    text
}

/// Suggest the smallest exact read for a short requested ref that showed no query evidence.
fn follow_up(
    sources: &[EvidenceSource],
    labels: &Labels,
    covered: &[bool],
    shown_before: &[bool],
) -> String {
    let missing = (0..covered.len()).find_map(|i| {
        let range = sources[i].range?;
        (!covered[i] && !shown_before[i] && range.last - range.first < 80).then_some(i)
    });
    let Some(i) = missing else {
        return String::new();
    };
    let reference = labels.canonical(&sources[i].reference);
    if reference.len() > 240 {
        return String::new();
    }
    let args = serde_json::json!({"reference": reference, "full": true});
    format!("Next memory_show {args}\n")
}

/// Score candidate windows inside one source's scope. Declarations, guards and constants
/// outrank comments and imports that merely repeat a query term.
fn source_windows(
    conn: &Connection,
    labels: &Labels,
    sources: &[EvidenceSource],
    index: usize,
    terms: &BTreeSet<String>,
) -> Result<SourceWindows> {
    let source = &sources[index];
    let rows: Vec<_> = source.body.lines().collect();
    let pinned = labels.pin(&source.reference);
    let code = FileRef::parse(&source.reference).is_ok_and(|file| code_path(file.path));
    // A one-line comment seed stands for the code it describes.
    let tiny_comment = code
        && source.range.is_some_and(|range| {
            range.last - range.first < 3
                && range.first <= rows.len()
                && (range.first..=range.last.min(rows.len())).all(|line| {
                    let text = rows[line - 1];
                    text.trim().is_empty() || comment_line(text)
                })
        });
    let scope = if tiny_comment {
        let range = source.range;
        enclosing_scope(conn, &pinned, range, 160)?
            .filter(|scope| Some(*scope) != range)
            .or_else(|| {
                range.map(|r| Lines {
                    first: r.first,
                    last: r.last.saturating_add(12),
                })
            })
    } else {
        evidence_scope(conn, &pinned, source.range)?
    };
    let lo = scope.map_or(1, |r| r.first).max(1);
    let hi = scope.map_or(rows.len(), |r| r.last).min(rows.len());
    if lo > hi {
        return Ok(SourceWindows {
            windows: Vec::new(),
            scope: None,
        });
    }
    let guards = guard_ranges(conn, &pinned)?;
    let whole = scope.is_some() && hi - lo < 25;
    let mut candidates = Vec::new();
    for line in lo..=hi {
        let raw = rows[line - 1];
        let text = raw.to_lowercase();
        let overlap = terms
            .iter()
            .filter(|term| text.contains(term.as_str()))
            .count();
        if overlap == 0 {
            continue;
        }
        let class = LineClass::of(raw, code);
        let incidental = class.comment || class.import;
        let important = !incidental
            && [
                "return", "guard", "error", "limit", "reject", "match", "throw",
            ]
            .iter()
            .any(|token| text.contains(token));
        let complete = guards
            .iter()
            .copied()
            .filter(|g| g.first <= line && line <= g.last && g.last - g.first <= 48)
            .min_by_key(|g| g.last - g.first);
        let default = Lines {
            first: line.saturating_sub(3).max(lo),
            last: line.saturating_add(3).min(hi),
        };
        let lines = if let Some(guard) = complete {
            Lines {
                first: guard.first.min(default.first),
                last: guard.last.max(default.last),
            }
        } else if whole {
            Lines {
                first: lo,
                last: hi,
            }
        } else {
            default
        };
        let mut score = overlap as f64
            + if important { 0.25 } else { 0.0 }
            + if complete.is_some() { 0.3 } else { 0.0 };
        // Commentary stays useful context, so it only loses ties to code. Declarations and
        // constants carry the decisive names and values.
        if incidental {
            score *= 0.9;
        }
        if class.constant {
            score += 0.35;
        } else if class.declaration {
            score += 0.15;
        }
        candidates.push(Window {
            source: index,
            lines,
            center: line,
            score,
            substantive: !incidental
                && (overlap >= 2
                    || important
                    || class.declaration
                    || class.constant
                    || complete.is_some()),
        });
    }
    if candidates.is_empty() {
        candidates.push(Window {
            source: index,
            lines: Lines {
                first: lo,
                last: if whole { hi } else { (lo + 6).min(hi) },
            },
            center: lo,
            score: 0.0,
            substantive: false,
        });
    }
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.lines.cmp(&b.lines)));
    let mut kept: Vec<Window> = Vec::new();
    for choice in candidates {
        if let Some(window) = kept.iter_mut().find(|win| {
            win.lines.first <= choice.lines.last && choice.lines.first <= win.lines.last
        }) {
            let combined = Lines {
                first: window.lines.first.min(choice.lines.first),
                last: window.lines.last.max(choice.lines.last),
            };
            if combined.last - combined.first < 120 {
                window.lines = combined;
                window.substantive |= choice.substantive;
            }
        } else if kept.len() < 4 {
            kept.push(choice);
        }
    }
    Ok(SourceWindows {
        windows: kept,
        scope: Some(Lines {
            first: lo,
            last: hi,
        }),
    })
}

/// Rank up to `per_source` decisive windows for each source, scored with that source's
/// query, using the same selector as evidence packs.
pub fn excerpt_candidates(
    conn: &Connection,
    sources: &[EvidenceSource],
    queries: &[&str],
    per_source: usize,
) -> Result<Vec<Vec<Excerpt>>> {
    let labels = Labels::from_snapshot(conn)?;
    (0..sources.len())
        .map(|index| {
            let terms = words(queries.get(index).copied().unwrap_or_default());
            let found = source_windows(conn, &labels, sources, index, &terms)?;
            let Some(scope) = found.scope else {
                return Ok(Vec::new());
            };
            Ok(found
                .windows
                .into_iter()
                .take(per_source)
                .map(|window| Excerpt {
                    source: index,
                    lines: window.lines,
                    center: window.center,
                    score: window.score,
                    substantive: window.substantive,
                    scope,
                })
                .collect())
        })
        .collect()
}

/// Render an excerpt as numbered lines within `limit` bytes. An oversized window narrows to
/// the most context around its best line that fits, preferring the code that follows it,
/// before a single overlong line is clipped. A matching table row stays whole even when it
/// alone exceeds `limit`. Returns the lines actually shown.
pub fn render_excerpt(
    source: &EvidenceSource,
    excerpt: &Excerpt,
    query: &str,
    limit: usize,
) -> (Lines, String) {
    let terms = words(query);
    let whole = numbered_lines(&source.body, excerpt.lines, &terms, 150);
    if whole.len() <= limit {
        return (excerpt.lines, whole);
    }
    let rows: Vec<&str> = source.body.lines().collect();
    let cost = |line: usize| {
        rows.get(line.wrapping_sub(1)).map_or(0, |text| {
            clip_terms(text.trim_start(), &terms, 150, TABLE_ROW_BYTES).len() + 11
        })
    };
    let center = excerpt.center;
    let mut lines = Lines {
        first: center,
        last: center,
    };
    let mut used = cost(center);
    loop {
        let mut grew = false;
        if lines.last < excerpt.lines.last && used + cost(lines.last + 1) <= limit {
            lines.last += 1;
            used += cost(lines.last);
            grew = true;
        }
        if lines.first > excerpt.lines.first && used + cost(lines.first - 1) <= limit {
            lines.first -= 1;
            used += cost(lines.first);
            grew = true;
        }
        if !grew {
            break;
        }
    }
    let blank = |line: usize| {
        rows.get(line.wrapping_sub(1))
            .is_none_or(|text| text.trim().is_empty())
    };
    while lines.first < lines.last && blank(lines.first) {
        lines.first += 1;
    }
    while lines.last > lines.first && blank(lines.last) {
        lines.last -= 1;
    }
    let mut text = numbered_lines(&source.body, lines, &terms, 150);
    // Common indentation can differ from the estimate. Shrink the farther side to fit.
    while text.len() > limit && lines.first < lines.last {
        if lines.last.saturating_sub(center) >= center.saturating_sub(lines.first) {
            lines.last -= 1;
        } else {
            lines.first += 1;
        }
        text = numbered_lines(&source.body, lines, &terms, 150);
    }
    if text.len() <= limit {
        return (lines, text);
    }
    let single = Lines {
        first: center,
        last: center,
    };
    let width = limit.saturating_sub(16).clamp(40, 150);
    (single, numbered_lines(&source.body, single, &terms, width))
}

/// Numbered source lines without their common indentation, with long lines clipped near a
/// query term.
fn numbered_lines(body: &str, lines: Lines, terms: &BTreeSet<String>, width: usize) -> String {
    let rows: Vec<_> = body
        .lines()
        .enumerate()
        .skip(lines.first.saturating_sub(1))
        .take((lines.last + 1).saturating_sub(lines.first))
        .collect();
    let indent = rows
        .iter()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(_, line)| line.bytes().take_while(|&ch| ch == b' ').count())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, line) in rows {
        let line = line.get(indent..).unwrap_or(line);
        let _ = writeln!(
            out,
            "   {:>5}  {}",
            i + 1,
            clip_terms(line, terms, width, TABLE_ROW_BYTES)
        );
    }
    out
}

/// Most bytes of a matching Markdown table row shown whole.
const TABLE_ROW_BYTES: usize = 800;

/// Shorten a long line to about `width` bytes around its first query term, cutting at word
/// boundaries and marking the cut ends with `…`. A matching Markdown table row is kept whole
/// up to `TABLE_ROW_BYTES`, because a cut row loses the columns that carry the answer.
pub fn clip_line(line: &str, query: &str, width: usize) -> String {
    clip_terms(line, &words(query), width, TABLE_ROW_BYTES)
}

/// [`clip_line`] held to `width` even for a matching table row, for a page that has no room
/// to keep the row whole.
pub fn cut_line(line: &str, query: &str, width: usize) -> String {
    clip_terms(line, &words(query), width, 0)
}

fn clip_terms(line: &str, terms: &BTreeSet<String>, width: usize, row_bytes: usize) -> String {
    if line.len() <= width + 8 {
        return line.to_owned();
    }
    let lower = line.to_ascii_lowercase();
    let found = terms
        .iter()
        .filter_map(|term| lower.find(term.as_str()).map(|at| (at, at + term.len())))
        .min();
    let row = line.trim_start().starts_with('|') && line.matches('|').count() >= 3;
    let width = match (row, found) {
        (true, Some(_)) => width.max(row_bytes),
        _ => width,
    };
    if line.len() <= width + 8 {
        return line.to_owned();
    }
    let (at, matched) = found.unwrap_or_default();
    // Keep a little context before the match, and use the whole width near the line's end.
    let mut start = line.floor_char_boundary(at.saturating_sub(36).min(line.len() - width));
    if start > 0
        && !line[..start].ends_with(char::is_whitespace)
        && let Some(space) = line[start..at.max(start)].find(char::is_whitespace)
    {
        start = line.ceil_char_boundary(start + space + 1);
    }
    let mut end = line.floor_char_boundary((start + width).min(line.len()));
    if end < line.len()
        && !line[end..].starts_with(char::is_whitespace)
        && let Some(space) = line[start..end].rfind(char::is_whitespace)
        && start + space >= matched.max(start + width / 2)
    {
        end = start + space;
    }
    let mut out = String::new();
    if start > 0 {
        out.push_str("… ");
    }
    out.push_str(line[start..end].trim_end());
    if end < line.len() {
        out.push_str(" …");
    }
    out
}

/// Reserve slots for explicit refs, prioritizing substantive evidence when a scoped
/// reference has a query match. Leave oversized remainders for continuation.
fn first_page_order(
    mut available: Vec<(Window, String)>,
    sources: &[EvidenceSource],
    keys: &[String],
    explicit: usize,
    limit: usize,
    excerpts: Option<&std::collections::BTreeSet<String>>,
    scoped_match: bool,
) -> Vec<(Window, String)> {
    let count = explicit.min(5);
    let slice = limit / count;
    let mut first: Vec<(Window, String)> = Vec::new();
    let mut rest = Vec::new();
    let mut order: Vec<_> = (0..explicit).collect();
    if scoped_match {
        let scores: Vec<_> = order
            .iter()
            .map(|&index| {
                available
                    .iter()
                    .find(|(window, _)| covers(sources, keys, window, index))
                    .map_or((false, 0.0), |(window, _)| {
                        (window.substantive, window.score)
                    })
            })
            .collect();
        order.sort_by(|&a, &b| {
            scores[b]
                .0
                .cmp(&scores[a].0)
                .then_with(|| scores[b].1.total_cmp(&scores[a].1))
        });
    }
    for facet in order.into_iter().take(count) {
        if first
            .iter()
            .any(|(window, _)| covers(sources, keys, window, facet))
        {
            continue;
        }
        let Some(index) = available
            .iter()
            .position(|(window, _)| covers(sources, keys, window, facet))
        else {
            continue;
        };
        let (window, block) = available.remove(index);
        if block.len() <= slice || (count == 1 && block.len() <= limit) {
            first.push((window, block));
            continue;
        }
        let mut focus = window;
        focus.lines = Lines {
            first: window.center,
            last: window.center,
        };
        let mut excerpt = render_window(sources, keys, &focus, true, excerpts);
        if excerpt.len() > slice {
            available.insert(index, (window, block));
            continue;
        }
        let centered = Window {
            lines: Lines {
                first: window.center.saturating_sub(2).max(window.lines.first),
                last: window.center.saturating_add(2).min(window.lines.last),
            },
            ..focus
        };
        let context = render_window(sources, keys, &centered, true, excerpts);
        if context.len() <= slice {
            focus = centered;
            excerpt = context;
        }
        first.push((focus, excerpt));
        if window.lines.first < focus.lines.first {
            let before = Window {
                lines: Lines {
                    last: focus.lines.first - 1,
                    ..window.lines
                },
                ..window
            };
            rest.push((
                before,
                render_window(sources, keys, &before, true, excerpts),
            ));
        }
        if window.lines.last > focus.lines.last {
            let after = Window {
                lines: Lines {
                    first: focus.lines.last + 1,
                    ..window.lines
                },
                ..window
            };
            rest.push((after, render_window(sources, keys, &after, true, excerpts)));
        }
    }
    let mut used: usize = first.iter().map(|(_, block)| block.len()).sum();
    let mut deferred = Vec::new();
    for value in available.into_iter().chain(rest) {
        if used + value.1.len() <= limit {
            used += value.1.len();
            first.push(value);
        } else {
            deferred.push(value);
        }
    }
    first.extend(deferred);
    first
}

fn covers(sources: &[EvidenceSource], keys: &[String], window: &Window, facet: usize) -> bool {
    window.source == facet
        || (keys[facet] == keys[window.source]
            && sources[facet].range.is_some_and(|range| {
                window.lines.first <= range.last && range.first <= window.lines.last
            }))
}

fn render_window(
    sources: &[EvidenceSource],
    keys: &[String],
    window: &Window,
    exact_heading: bool,
    excerpts: Option<&std::collections::BTreeSet<String>>,
) -> String {
    let key = &keys[window.source];
    let mut block = if !exact_heading {
        format!("⟨{key}⟩ {}-{}\n", window.lines.first, window.lines.last)
    } else if FileRef::parse(key).is_ok() {
        format!("⟨{key}:{}-{}⟩\n", window.lines.first, window.lines.last)
    } else {
        format!("⟨{key}⟩\n")
    };
    let rows = sources[window.source]
        .body
        .lines()
        .enumerate()
        .skip(window.lines.first - 1)
        .take(window.lines.last - window.lines.first + 1);
    let common_indent = if excerpts.is_some() {
        rows.clone()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(_, line)| line.as_bytes().iter().take_while(|&&ch| ch == b' ').count())
            .min()
            .unwrap_or(0)
    } else {
        0
    };
    let mut clipped = false;
    for (i, line) in rows {
        let line = line.get(common_indent..).unwrap_or(line);
        if excerpts.is_some() {
            let _ = write!(block, "{}  ", i + 1);
        } else {
            let _ = write!(block, "{:>5}  ", i + 1);
        }
        if let Some(terms) = excerpts {
            let shown = clip_terms(line, terms, 236, TABLE_ROW_BYTES);
            clipped |= shown != line;
            block.push_str(&shown);
        } else {
            block.push_str(line);
        }
        block.push('\n');
    }
    if clipped && FileRef::parse(key).is_ok() {
        let _ = writeln!(
            block,
            "Cut lines; read them whole: memory_show ⟨{key}:{}-{}⟩ full=true",
            window.lines.first, window.lines.last
        );
    }
    block.push('\n');
    block
}

/// Expand a narrow excerpt to a short enclosing executable declaration.
pub fn evidence_scope(
    conn: &Connection,
    reference: &str,
    selected: Option<Lines>,
) -> Result<Option<Lines>> {
    enclosing_scope(conn, reference, selected, 25)
}

/// Expand a selection to the smallest enclosing function, method, guard or match arm that
/// spans fewer than `max` lines.
fn enclosing_scope(
    conn: &Connection,
    reference: &str,
    selected: Option<Lines>,
    max: usize,
) -> Result<Option<Lines>> {
    let (Some(lines), Ok(_)) = (selected, FileRef::parse(reference)) else {
        return Ok(selected);
    };
    if lines.last - lines.first >= max {
        return Ok(selected);
    }
    let Some(node) = locate(conn, reference)? else {
        return Ok(selected);
    };
    let scope = conn
        .prepare_cached(
            "SELECT s.first_line,s.last_line FROM nodes origin
         JOIN nodes n ON n.repo=origin.repo AND n.rev=origin.rev AND n.path=origin.path
         JOIN spans s ON n.id=s.node_id
         WHERE origin.id=?1
           AND ((n.kind='symbol' AND (n.title LIKE '%(function)' OR n.title LIKE '%(method)'))
                OR (n.kind='source span' AND n.symbol_key IN ('guard','match-arm')))
           AND s.first_line<=?2 AND s.last_line>=?3 AND s.last_line-s.first_line<?4
         ORDER BY s.last_line-s.first_line,n.ref LIMIT 1",
        )?
        .query_row(
            params![node, lines.first as i64, lines.last as i64, max as i64],
            |row| {
                Ok(Lines {
                    first: row.get::<_, i64>(0)? as usize,
                    last: row.get::<_, i64>(1)? as usize,
                })
            },
        )
        .optional()?;
    Ok(scope.or(selected))
}

/// Find whole indexed syntax guards in a file, even when the input ref is a symbol.
fn guard_ranges(conn: &Connection, reference: &str) -> Result<Vec<Lines>> {
    let Some(node) = locate(conn, reference)? else {
        return Ok(Vec::new());
    };
    let position: Option<(String, String, String)> = conn
        .prepare_cached("SELECT repo,rev,path FROM nodes WHERE id=? AND path IS NOT NULL")?
        .query_row([node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((repo, rev, path)) = position else {
        return Ok(Vec::new());
    };
    let mut stmt=conn.prepare_cached(
        "SELECT s.first_line,s.last_line FROM nodes n JOIN spans s ON s.node_id=n.id
         WHERE n.repo=? AND n.rev=? AND n.path=? AND n.kind='source span' AND n.symbol_key IN ('guard','match-arm')")?;
    Ok(stmt
        .query_map(params![repo, rev, path], |row| {
            Ok(Lines {
                first: row.get::<_, i64>(0)? as usize,
                last: row.get::<_, i64>(1)? as usize,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn first_pack_page_covers_explicit_refs_before_a_large_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("evidence.sqlite"))?;
        let source = |name, body: String| EvidenceSource {
            reference: format!("demo@abcdef123456:{name}.rs"),
            body: body.into(),
            range: None,
        };
        let sources = [
            source("first", format!("quota rejected\n{}\n", "x".repeat(9000))),
            source("second", "voter quota limit\n".into()),
            source("branch", "quota fallback is explicit\n".into()),
            source("optional", format!("quota limit {}\n", "x".repeat(20000))),
            source("fitting", "quota short constant\n".into()),
        ];
        let page = evidence_pack_prioritized(&conn, &sources, "quota", 8192, 3, None)?;
        assert!(page.text.contains("quota rejected"));
        assert!(page.text.contains("voter quota limit"));
        assert!(page.text.contains("quota fallback"));
        assert!(page.text.contains("quota short constant"));
        assert!(page.text.contains("Coverage 3/3"));
        assert!(page.text.contains("⟨demo@abcdef123456:first.rs:1-1⟩"));
        assert!(page.next.is_some());
        Ok(())
    }

    /// Skip windows the caller already saw and report the ref as already shown.
    #[test]
    fn seen_spans_skip_displayed_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("evidence.sqlite"))?;
        let source = EvidenceSource {
            reference: "demo@abcdef123456:src/limit.rs".into(),
            body: "fn admit(load: u32) -> bool {\n    if load > LIMIT {\n        return false;\n    }\n    true\n}\n".into(),
            range: None,
        };
        let seen = ["demo@abcdef123456:src/limit.rs:1-6".to_owned()];
        let options = PackOptions {
            budget: 2048,
            explicit: 1,
            cursor: None,
            seen: &seen,
        };
        let page = evidence_pack_with(&conn, std::slice::from_ref(&source), "load limit", options)?;
        assert!(!page.text.contains("if load > LIMIT"));
        assert!(page.text.contains("already shown: refs 1"));
        assert!(page.text.contains("Skipped 1 windows already shown."));
        let fresh = evidence_pack_prioritized(&conn, &[source], "load limit", 2048, 1, None)?;
        assert!(fresh.text.contains("if load > LIMIT"));
        assert!(
            fresh
                .text
                .contains("Coverage 1/1 requested refs on this page.")
        );
        Ok(())
    }

    /// Scoped packs preserve explicit coverage and bind continuation to the preference.
    #[test]
    fn scoped_pack_prioritizes_windows_and_binds_cursor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("scoped.sqlite"))?;
        let body = "const ZEPHYR_QUOTA: u64 = 7;";
        let sources = [
            EvidenceSource {
                reference: "client@abcdef123456:src/quota.rs".into(),
                body: body.into(),
                range: None,
            },
            EvidenceSource {
                reference: "server@abcdef123456:src/quota.rs".into(),
                body: body.into(),
                range: None,
            },
        ];
        let query = "zephyr quota";
        let scope = Scope::compile(Some("server"), None)?;
        let explicit = PackOptions {
            budget: 2048,
            explicit: 2,
            ..PackOptions::default()
        };
        let page = evidence_pack_scoped(&conn, &sources, query, explicit, Some(&scope))?;
        assert!(page.text.starts_with("⟨server@"), "{}", page.text);
        assert!(page.text.contains("⟨client@"), "{}", page.text);
        assert!(page.text.contains("Coverage 2/2"), "{}", page.text);
        let budget = PackOptions {
            budget: 178,
            ..explicit
        };
        let first = evidence_pack_scoped(&conn, &sources, query, budget, Some(&scope))?;
        let cursor = first.next.as_deref().context("missing continuation")?;
        let next = PackOptions {
            cursor: Some(cursor),
            ..budget
        };
        let replay = evidence_pack_scoped(&conn, &sources, query, next, Some(&scope))?;
        assert_ne!(first.text, replay.text);
        let changed = Scope::compile(Some("client"), None)?;
        for scope in [None, Some(&changed)] {
            let error = evidence_pack_scoped(&conn, &sources, query, next, scope).err();
            assert!(error.is_some_and(|err| err.is::<PackCursorError>()));
        }
        Ok(())
    }

    /// A boosted comment stays behind a substantive declaration even in a one-window page.
    #[test]
    fn scoped_pack_puts_substantive_evidence_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("quality.sqlite"))?;
        let sources = [
            EvidenceSource {
                reference: "server@abcdef123456:src/quota.rs".into(),
                body: "// zephyr quota".into(),
                range: None,
            },
            EvidenceSource {
                reference: "client@abcdef123456:src/quota.rs".into(),
                body: "fn zephyr_quota() {}".into(),
                range: None,
            },
        ];
        let query = "zephyr quota";
        let scope = Scope::compile(Some("server"), None)?;
        let options = PackOptions {
            budget: 178,
            explicit: 2,
            ..PackOptions::default()
        };
        let first = evidence_pack_scoped(&conn, &sources, query, options, Some(&scope))?;
        assert!(
            first.text.contains("fn zephyr_quota() {}"),
            "{}",
            first.text
        );
        assert!(!first.text.contains("// zephyr quota"), "{}", first.text);
        let cursor = first
            .next
            .as_deref()
            .context("missing commentary continuation")?;
        let next = PackOptions {
            cursor: Some(cursor),
            ..options
        };
        let continuation = evidence_pack_scoped(&conn, &sources, query, next, Some(&scope))?;
        assert!(
            continuation.text.contains("// zephyr quota"),
            "{}",
            continuation.text
        );
        let roomy = PackOptions {
            budget: 2048,
            ..options
        };
        let page = evidence_pack_scoped(&conn, &sources, query, roomy, Some(&scope))?;
        assert!(page.text.starts_with("⟨client@"), "{}", page.text);
        assert!(page.text.contains("// zephyr quota"), "{}", page.text);
        Ok(())
    }

    /// A ref whose only match is a comment is a lexical match, not substantive evidence.
    #[test]
    fn comment_only_match_is_lexical() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("evidence.sqlite"))?;
        let sources = [
            EvidenceSource {
                reference: "demo@abcdef123456:src/note.rs".into(),
                body: "// retention window is configured elsewhere\nfn unrelated() {}\n".into(),
                range: None,
            },
            EvidenceSource {
                reference: "demo@abcdef123456:src/window.rs".into(),
                body: "const RETENTION_WINDOW: u64 = 7;\n".into(),
                range: None,
            },
        ];
        let page = evidence_pack_prioritized(&conn, &sources, "retention window", 2048, 2, None)?;
        assert!(page.text.contains("Coverage 2/2"));
        assert!(page.text.contains("lexical match only for refs 1"));
        let excerpts = excerpt_candidates(&conn, &sources, &["retention window"; 2], 1)?;
        assert!(!excerpts[0][0].substantive);
        assert!(excerpts[1][0].substantive);
        Ok(())
    }

    /// An oversized window narrows around its best line and stays within the limit.
    #[test]
    fn excerpt_narrows_to_fit() {
        let body: String = (1..=60)
            .map(|i| {
                if i == 30 {
                    "    if quota.exhausted() { return Err(Quota); }\n".to_owned()
                } else {
                    format!("    let filler_{i} = compute_value({i});\n")
                }
            })
            .collect();
        let source = EvidenceSource {
            reference: "demo@abcdef123456:src/quota.rs".into(),
            body: body.into(),
            range: None,
        };
        let excerpt = Excerpt {
            source: 0,
            lines: Lines { first: 1, last: 60 },
            center: 30,
            score: 2.0,
            substantive: true,
            scope: Lines { first: 1, last: 60 },
        };
        let (lines, text) = render_excerpt(&source, &excerpt, "quota exhausted", 400);
        assert!(text.len() <= 400);
        assert!(lines.first <= 30 && 30 <= lines.last && lines.last > lines.first);
        assert!(text.contains("   30  if quota.exhausted()"));
    }

    /// Resolve scope from the same commit as the supplied base-alias body.
    #[test]
    fn guard_scope_uses_primary_snapshot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let conn = crate::store::writable(&directory.path().join("evidence.sqlite"))?;
        let worktree = "a".repeat(40);
        let primary = "b".repeat(40);
        for (rev, first, last) in [(&worktree, 4_i64, 4_i64), (&primary, 2, 5)] {
            conn.execute(
                "INSERT INTO nodes(ref,kind,repo,rev,path,title)
                 VALUES(?,'file','demo',?,'src/check.rs','check')",
                params![format!("demo@{rev}:src/check.rs"), rev],
            )?;
            conn.execute(
                "INSERT INTO nodes(ref,kind,repo,rev,path,symbol_key,title)
                 VALUES(?,'source span','demo',?,'src/check.rs','guard','guard')",
                params![format!("demo@{rev}:src/check.rs:{first}-{last}#1"), rev],
            )?;
            conn.execute(
                "INSERT INTO spans(node_id,kind,first_line,last_line)
                 VALUES(last_insert_rowid(),'source span',?,?)",
                params![first, last],
            )?;
        }
        let tx = conn.unchecked_transaction()?;
        crate::store::set_meta(
            &tx,
            "last_build",
            &serde_json::json!({
                "revisions":{"demo":[primary,worktree]}
            })
            .to_string(),
        )?;
        tx.commit()?;
        let source = EvidenceSource {
            reference: "demo@origin/main:src/check.rs:4-4".into(),
            body: "fn check() {\n  if allowed {\n    audit();\n    return false;\n  }\n}".into(),
            range: Some(Lines { first: 4, last: 4 }),
        };
        let page = evidence_pack(&conn, &[source], "false", 1024, None)?;
        assert!(page.text.contains("if allowed"));
        assert!(page.text.contains("return false;"));
        Ok(())
    }

    /// A matching table row stays whole and other long lines are cut between words.
    #[test]
    fn long_lines_keep_the_matching_value() {
        let row = format!("| quota | {} | 4000 bytes |", "explanation ".repeat(30));
        assert_eq!(clip_line(&row, "quota", 150), row);
        let prose = format!(
            "{}the retention limit is 4000 bytes {}",
            "alpha ".repeat(60),
            "omega ".repeat(60)
        );
        let cut = clip_line(&prose, "retention", 100);
        assert!(cut.len() <= 108, "{cut}");
        assert!(cut.starts_with("… ") && cut.ends_with(" …"), "{cut}");
        assert!(cut.contains("retention limit is 4000 bytes"), "{cut}");
        for word in cut.split_whitespace() {
            assert!(
                [
                    "…",
                    "alpha",
                    "omega",
                    "the",
                    "retention",
                    "limit",
                    "is",
                    "4000",
                    "bytes"
                ]
                .contains(&word),
                "cut inside a word: {cut}"
            );
        }
        let huge = format!("| quota | {} |", "cell ".repeat(400));
        assert!(clip_line(&huge, "quota", 150).len() <= TABLE_ROW_BYTES + 8);
    }

    /// A pack names the exact range to read when it had to cut a line.
    #[test]
    fn pack_points_at_cut_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("evidence.sqlite"))?;
        let source = EvidenceSource {
            reference: "demo@abcdef123456:src/long.rs".into(),
            body: format!("const QUOTA: &str = \"{}\";\n", "word ".repeat(100)).into(),
            range: None,
        };
        let page = evidence_pack_prioritized(&conn, &[source], "quota", 2048, 1, None)?;
        assert!(
            page.text
                .contains("memory_show ⟨demo@abcdef123456:src/long.rs:1-1⟩ full=true"),
            "{}",
            page.text
        );
        Ok(())
    }
}
