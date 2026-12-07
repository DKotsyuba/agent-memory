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
            if value.contains('⟨') {
                value
                    .split('⟨')
                    .skip(1)
                    .filter_map(|piece| piece.split_once('⟩').map(|(r, _)| r))
                    .collect::<Vec<_>>()
            } else {
                value.split(',').map(str::trim).collect::<Vec<_>>()
            }
        })
        .filter(|r| !r.is_empty() && seen.insert(*r))
        .take(20)
        .map(str::to_owned)
        .collect()
}

#[derive(Debug)]
struct Window {
    source: usize,
    lines: Lines,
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
    let terms = words(query);
    let mut signature = Sha256::new();
    signature.update(b"agent-memory/pack/v4\0");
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
            FileRef::parse(&source.reference).map_or_else(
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
    // Include the separator, numeric positions, digest and cursor instruction.
    let limit = budget - 100;
    ensure!(
        offset < merged.len() || (offset == merged.len() && start == 0),
        PackCursorError
    );
    for (index, window) in merged.into_iter().enumerate().skip(offset) {
        let source = &sources[window.source];
        let key = &keys[window.source];
        let mut block = format!("⟨{key}⟩ {}-{}\n", window.lines.first, window.lines.last);
        for (i, line) in source
            .body
            .lines()
            .enumerate()
            .skip(window.lines.first - 1)
            .take(window.lines.last - window.lines.first + 1)
        {
            let _ = writeln!(block, "{:>5}  {line}", i + 1);
        }
        block.push('\n');
        let byte = if index == offset { start } else { 0 };
        let block = block.get(byte..).ok_or(PackCursorError)?;
        if text.len() + block.len() > limit {
            if text.is_empty() {
                // A window can exceed even the maximum MCP page. Keep exact source
                // line boundaries where possible and split a single long line by UTF-8 bytes.
                let prefix = crate::chunk::prefix(block, limit);
                let end = prefix.rfind('\n').map_or(prefix.len(), |at| at + 1);
                text.push_str(&prefix[..end]);
                stop = Some((index, byte + end));
            } else {
                stop = Some((index, byte));
            }
            break;
        }
        text.push_str(block);
    }
    Ok(EvidencePage {
        text,
        next: stop.map(|(index, byte)| format!("{index}.{byte}:{signature}")),
    })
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
