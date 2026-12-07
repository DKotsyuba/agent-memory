//! Shared-budget evidence windows with deterministic continuation.

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
};

use super::{chains::locate, view::words};
use crate::reference::{FileRef, Labels, Lines};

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
    evidence_pack_prioritized(conn, sources, query, budget, 0, cursor)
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
    let explicit = explicit.min(sources.len());
    let terms = words(query);
    let mut signature = Sha256::new();
    signature.update(b"agent-memory/pack/v5\0");
    signature.update(budget.to_le_bytes());
    signature.update(explicit.to_le_bytes());
    signature.update(query.as_bytes());
    for source in sources {
        signature.update([0]);
        signature.update(source.reference.as_bytes());
        signature.update(Sha256::digest(source.body.as_bytes()));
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
    for (i, source) in sources.iter().enumerate() {
        let rows: Vec<_> = source.body.lines().collect();
        let pinned = labels.pin(&source.reference);
        let scope = evidence_scope(conn, &pinned, source.range)?;
        let lo = scope.map_or(1, |r| r.first).max(1);
        let hi = scope.map_or(rows.len(), |r| r.last).min(rows.len());
        if lo > hi {
            continue;
        }
        let guards = guard_ranges(conn, &pinned)?;
        let whole = scope.is_some() && hi - lo < 25;
        let mut candidates = Vec::new();
        for line in lo..=hi {
            let text = rows[line - 1].to_lowercase();
            let overlap = terms
                .iter()
                .filter(|term| text.contains(term.as_str()))
                .count();
            if overlap == 0 {
                continue;
            }
            let important = [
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
            let score = overlap as f64
                + if important { 0.25 } else { 0.0 }
                + if complete.is_some() { 0.3 } else { 0.0 };
            candidates.push(Window {
                source: i,
                lines,
                center: line,
                score,
            });
        }
        if candidates.is_empty() {
            candidates.push(Window {
                source: i,
                lines: Lines {
                    first: lo,
                    last: if whole { hi } else { (lo + 6).min(hi) },
                },
                center: lo,
                score: 0.0,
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
                }
            } else if kept.len() < 4 {
                kept.push(choice);
            }
        }
        windows.extend(kept);
    }
    windows.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.source.cmp(&b.source))
            .then(a.lines.cmp(&b.lines))
    });
    // Combine overlapping fragments from separate refs on the same immutable file.
    // Keep distinct long guards whole and let the existing shared budget decide what fits.
    let keys: Vec<_> = sources
        .iter()
        .map(|source| {
            let canonical = if explicit > 0 {
                labels.canonical(&source.reference)
            } else {
                source.reference.clone()
            };
            FileRef::parse(&canonical).map_or_else(
                |_| source.reference.clone(),
                |r| format!("{}@{}:{}", r.repo, r.rev, r.path),
            )
        })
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
        } else {
            known.push(merged.len());
            merged.push(window);
        }
    }
    let mut text = String::new();
    let mut stop = None;
    // Keep room for the continuation and the shorter first-page coverage line.
    let limit = budget
        - if explicit > 0 && budget >= 512 {
            220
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
        prepared = first_page_order(prepared, sources, &keys, explicit, limit, excerpts);
    }
    ensure!(
        offset < prepared.len() || (offset == prepared.len() && start == 0),
        PackCursorError
    );
    let mut covered = vec![false; explicit];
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
            for (i, present) in covered.iter_mut().enumerate() {
                *present |= covers(sources, &keys, &window, i);
            }
        }
    }
    if explicit > 0 && budget >= 512 {
        let count = covered.iter().filter(|present| **present).count();
        let missing: Vec<_> = covered
            .iter()
            .enumerate()
            .filter(|(_, present)| !**present)
            .map(|(i, _)| (i + 1).to_string())
            .collect();
        let _ = write!(
            text,
            "Coverage {count}/{explicit} requested refs on this page"
        );
        if !missing.is_empty() {
            let _ = write!(
                text,
                "; missing query evidence for refs {}",
                missing.join(",")
            );
        }
        text.push_str(".\n");
    }
    Ok(EvidencePage {
        text,
        next: stop.map(|(index, byte)| format!("{index}.{byte}:{signature}")),
    })
}

/// Keep complete short windows and leave any oversized remainders for continuation.
fn first_page_order(
    mut available: Vec<(Window, String)>,
    sources: &[EvidenceSource],
    keys: &[String],
    explicit: usize,
    limit: usize,
    excerpts: Option<&std::collections::BTreeSet<String>>,
) -> Vec<(Window, String)> {
    let count = explicit.min(5);
    let slice = limit / count;
    let mut first: Vec<(Window, String)> = Vec::new();
    let mut rest = Vec::new();
    for facet in 0..count {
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
    for (i, line) in rows {
        let line = line.get(common_indent..).unwrap_or(line);
        if excerpts.is_some() {
            let _ = write!(block, "{}  ", i + 1);
        } else {
            let _ = write!(block, "{:>5}  ", i + 1);
        }
        if let Some(terms) = excerpts.filter(|_| line.len() > 244) {
            let lower = line.to_ascii_lowercase();
            let at = terms
                .iter()
                .filter_map(|term| lower.find(term.as_str()))
                .min()
                .unwrap_or(0);
            let mut start = at.saturating_sub(36);
            while !line.is_char_boundary(start) {
                start += 1;
            }
            let relevant = crate::chunk::prefix(&line[start..], 236);
            if start > 0 {
                block.push_str("… ");
            }
            block.push_str(relevant);
            if start + relevant.len() < line.len() {
                block.push_str(" …");
            }
        } else {
            block.push_str(line);
        }
        block.push('\n');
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
    let (Some(lines), Ok(_)) = (selected, FileRef::parse(reference)) else {
        return Ok(selected);
    };
    if lines.last - lines.first >= 25 {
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
           AND s.first_line<=?2 AND s.last_line>=?3 AND s.last_line-s.first_line<25
         ORDER BY s.last_line-s.first_line,n.ref LIMIT 1",
        )?
        .query_row(
            params![node, lines.first as i64, lines.last as i64],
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

    /// Resolve scope from the same commit as the supplied origin/main body.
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
}
