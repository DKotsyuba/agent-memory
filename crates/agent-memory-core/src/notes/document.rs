//! Long-form Markdown documents: the `document` category's headings, section slugs, `mem:`
//! links, section edits, search chunks, `memory_show` text and the Hub read API.
//!
//! A document is a note whose body is Markdown of up to `document_body_max_bytes`. Its
//! sections are ATX headings (`#` to `######`) outside fenced code. Every section has a slug:
//! the heading text lowercased, Unicode letters and digits kept, whitespace turned into `-`,
//! `-` and `_` kept and all other characters dropped; an empty slug reads `section`, and a
//! repeated slug gets `-1`, `-2`, … in document order.
//!
//! Links are standard Markdown links. A target `mem:<ref>` names memory: `note-N`,
//! `note-N#slug`, `repo@rev:path[:A-B]`, `repo@sha`, `ag-…` or `pool-…`. Each is checked on
//! save and stored as a `mentions` link (code anchors are checked for staleness like note
//! links); `http(s)://` targets are stored as `source` links with their link text.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    NoteError, TargetType,
    write::{self, Context, LinkRow, Snapshot},
};
use crate::{chunk::prefix, redact::safe_identifier, reference::Lines};

/// Category name.
pub const CATEGORY: &str = "document";
/// Accepted `doc_kind` values.
pub const KINDS: &[&str] = &["plan", "research", "analysis", "review", "spec"];
/// Accepted `status` values.
pub const STATUSES: &[&str] = &["draft", "current", "superseded"];
/// Longest `summary` in characters.
pub const SUMMARY_MAX_CHARS: usize = 300;
/// Link kind of a checked `mem:` link in the body.
pub const MENTIONS: &str = "mentions";
/// Link kind of a web link in the body.
pub const SOURCE: &str = "source";
/// Most `mem:` and web links one document body may hold.
pub const MAX_BODY_LINKS: usize = 256;
/// Search chunk budget of one section part, as for repository documents.
const PART_BYTES: usize = 3600;
const PART_LINES: usize = 55;

/// Whether a link kind is derived from a document body rather than given by the author.
pub fn derived(kind: &str) -> bool {
    kind == MENTIONS || kind == SOURCE
}

/// The section slug of a heading text (see the module documentation).
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for ch in title.trim().chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if ch.is_whitespace() || ch == '-' {
            out.push('-');
        } else if ch == '_' {
            out.push('_');
        }
    }
    if out.is_empty() {
        "section".into()
    } else {
        out
    }
}

/// One ATX heading and the byte span of its section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Heading {
    /// 1 through 6.
    pub level: u8,
    /// Heading text without the markers.
    pub title: String,
    /// Unique section slug.
    pub slug: String,
    /// One-based line of the heading.
    pub line: usize,
    /// Byte offset of the heading line.
    #[serde(skip)]
    pub start: usize,
    /// Byte offset after the heading line.
    #[serde(skip)]
    pub content: usize,
    /// Byte offset of the next heading of any level (end of the section's own text).
    #[serde(skip)]
    pub own_end: usize,
    /// Byte offset of the next heading of the same or a higher level (end of the section).
    #[serde(skip)]
    pub end: usize,
    /// Index of the enclosing heading.
    #[serde(skip)]
    pub parent: Option<usize>,
}

/// Up to three leading spaces stripped; `None` for an indented code line.
fn syntax(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    (line.len() - trimmed.len() <= 3 && !trimmed.starts_with('\t')).then_some(trimmed)
}

/// Track fenced code: returns whether the line opens, closes or lies inside a fence.
fn fenced(line: &str, fence: &mut Option<(u8, usize)>) -> bool {
    if let Some(text) = syntax(line)
        && let Some(ch @ (b'`' | b'~')) = text.as_bytes().first().copied()
    {
        let count = text.bytes().take_while(|byte| *byte == ch).count();
        if count >= 3 {
            match *fence {
                Some((open, width))
                    if open == ch && count >= width && text[count..].trim().is_empty() =>
                {
                    *fence = None;
                }
                None => *fence = Some((ch, count)),
                _ => {}
            }
            return true;
        }
    }
    fence.is_some()
}

/// The level and text of an ATX heading line.
fn heading_line(line: &str) -> Option<(u8, &str)> {
    let text = syntax(line.trim_end_matches('\r'))?;
    let level = text.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &text[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut title = rest.trim();
    // An optional closing sequence of `#` after a space is not part of the text.
    let closed = title.trim_end_matches('#');
    if closed.len() < title.len() && (closed.is_empty() || closed.ends_with([' ', '\t'])) {
        title = closed.trim_end();
    }
    (!title.is_empty()).then_some((level as u8, title))
}

/// Every heading of a body outside fenced code, with unique slugs and section spans.
pub fn headings(body: &str) -> Vec<Heading> {
    let mut out: Vec<Heading> = Vec::new();
    let mut fence = None;
    let mut seen = BTreeSet::new();
    let mut next_suffix = BTreeMap::new();
    let mut offset = 0;
    for (index, line) in body.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        if fenced(line.trim_end_matches('\n'), &mut fence) {
            continue;
        }
        let Some((level, title)) = heading_line(line.trim_end_matches('\n')) else {
            continue;
        };
        let base = slug(title);
        let unique = if seen.insert(base.clone()) {
            base
        } else {
            // Previously attempted suffixes cannot become free. Other bases
            // can still claim a later suffix before this base reaches it.
            let next = next_suffix.entry(base.clone()).or_insert(1_usize);
            loop {
                let candidate = format!("{base}-{next}");
                *next += 1;
                if seen.insert(candidate.clone()) {
                    break candidate;
                }
            }
        };
        out.push(Heading {
            level,
            title: title.to_owned(),
            slug: unique,
            line: index + 1,
            start,
            content: offset,
            own_end: body.len(),
            end: body.len(),
            parent: None,
        });
    }
    let mut open: Vec<usize> = Vec::with_capacity(6);
    for i in 0..out.len() {
        let start = out[i].start;
        let level = out[i].level;
        if i > 0 {
            out[i - 1].own_end = start;
        }
        while let Some(&previous) = open.last() {
            if out[previous].level < level {
                break;
            }
            out[previous].end = start;
            open.pop();
        }
        out[i].parent = open.last().copied();
        open.push(i);
    }
    out
}

/// Titles from the outermost heading down to `index`.
pub fn path(headings: &[Heading], index: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut at = Some(index);
    while let Some(i) = at {
        out.push(headings[i].title.as_str());
        at = headings[i].parent;
    }
    out.reverse();
    out
}

/// A slug list for error text: at most eight, then a count.
fn slugs(headings: &[Heading]) -> String {
    if headings.is_empty() {
        return "the document has no headings".into();
    }
    let mut list: Vec<_> = headings.iter().take(8).map(|h| h.slug.as_str()).collect();
    let more = headings.len().saturating_sub(8);
    let mut text = format!("sections: {}", list.join(", "));
    if more > 0 {
        list.clear();
        let _ = write!(text, " and {more} more");
    }
    text
}

/// One Markdown link of a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdLink {
    /// Link text.
    pub text: String,
    /// Link destination.
    pub target: String,
    /// One-based line.
    pub line: usize,
}

/// Inline links `[text](target)` and autolinks `<scheme:…>` outside code. Images are skipped.
pub fn links(body: &str) -> Vec<MdLink> {
    let mut out = Vec::new();
    let mut fence = None;
    for (index, line) in body.lines().enumerate() {
        if fenced(line, &mut fence) {
            continue;
        }
        scan(line, index + 1, &mut out);
    }
    out
}

/// The end of a run of `ch` starting at `at`.
fn run(bytes: &[u8], at: usize, ch: u8) -> usize {
    bytes[at..]
        .iter()
        .position(|byte| *byte != ch)
        .map_or(bytes.len(), |n| at + n)
}

fn scan(line: &str, number: usize, out: &mut Vec<MdLink>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                // A code span ends at the next run of the same length.
                let end = run(bytes, i, b'`');
                let width = end - i;
                let mut at = end;
                let mut close = None;
                while let Some(n) = bytes[at..].iter().position(|byte| *byte == b'`') {
                    let start = at + n;
                    let stop = run(bytes, start, b'`');
                    if stop - start == width {
                        close = Some(stop);
                        break;
                    }
                    at = stop;
                }
                i = close.unwrap_or(end);
            }
            b'<' => {
                let Some(n) = bytes[i + 1..].iter().position(|byte| *byte == b'>') else {
                    i += 1;
                    continue;
                };
                let inner = &line[i + 1..i + 1 + n];
                let scheme = inner.starts_with("mem:") || web(inner);
                if scheme && !inner.contains(char::is_whitespace) {
                    out.push(MdLink {
                        text: inner.to_owned(),
                        target: inner.to_owned(),
                        line: number,
                    });
                }
                i += n + 2;
            }
            b'[' => {
                let image = i > 0 && bytes[i - 1] == b'!';
                match inline(line, i) {
                    Some((text, target, end)) => {
                        if !image {
                            out.push(MdLink {
                                text,
                                target,
                                line: number,
                            });
                        }
                        i = end;
                    }
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
}

/// Parse `[text](target "title")` at `open`; returns text, target and the end offset.
fn inline(line: &str, open: usize) -> Option<(String, String, usize)> {
    let bytes = line.as_bytes();
    let mut depth = 0usize;
    let mut j = open;
    let close = loop {
        match bytes.get(j)? {
            b'\\' => j += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break j;
                }
            }
            _ => {}
        }
        j += 1;
    };
    if bytes.get(close + 1) != Some(&b'(') {
        return None;
    }
    let mut k = close + 2;
    while bytes.get(k) == Some(&b' ') {
        k += 1;
    }
    let (target, mut k) = if bytes.get(k) == Some(&b'<') {
        let n = bytes[k + 1..].iter().position(|byte| *byte == b'>')?;
        (&line[k + 1..k + 1 + n], k + n + 2)
    } else {
        let start = k;
        let mut parens = 0usize;
        while let Some(byte) = bytes.get(k) {
            match byte {
                b' ' | b'\t' => break,
                b'(' => parens += 1,
                b')' if parens == 0 => break,
                b')' => parens -= 1,
                b'\\' => k += 1,
                _ => {}
            }
            k += 1;
        }
        (line.get(start..k.min(line.len()))?, k)
    };
    // Skip an optional title up to the closing parenthesis.
    while let Some(byte) = bytes.get(k) {
        if *byte == b')' {
            return Some((
                line[open + 1..close].trim().to_owned(),
                target.trim().to_owned(),
                k + 1,
            ));
        }
        k += 1;
    }
    None
}

/// Whether a link target is a web URL.
fn web(target: &str) -> bool {
    let lower = target.get(..8).unwrap_or(target).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Re-issue a link failure naming the offending link exactly.
fn offending(error: anyhow::Error, link: &MdLink, target: &str) -> anyhow::Error {
    match error.downcast::<NoteError>() {
        Ok(note) => NoteError::new(
            note.code,
            Some("body"),
            format!(
                "link [{}]({target}) on line {}: {}",
                prefix(&link.text, 60),
                link.line,
                note.reason
            ),
        )
        .into(),
        Err(error) => error,
    }
}

/// Resolve one normalized `mem:` target. Only the space-scoped branch can emit note links.
fn mention(
    ctx: &Context<'_>,
    tx: &Connection,
    own: Option<(i64, &[Heading])>,
    written: &str,
    slot: i64,
) -> Result<LinkRow> {
    const FORMS: &str = "use mem:note-N, mem:note-N#section, mem:repo@rev:path[:A-B], mem:repo@sha, mem:ag-… or mem:pool-…";
    if written.is_empty() || written.len() > 1024 || !safe_identifier(ctx.redactor, written) {
        return Err(NoteError::invalid("body", format!("not a memory ref; {FORMS}")).into());
    }
    if written.starts_with("note-") {
        let (base, anchor) = match written.split_once('#') {
            Some((base, anchor)) => (base, Some(anchor)),
            None => (written, None),
        };
        let id = super::parse_ref(base)
            .ok_or_else(|| NoteError::invalid("body", format!("expected note-N; {FORMS}")))?;
        let found: Option<(String, String)> = tx
            .query_row(
                "SELECT category,body FROM notes WHERE id=? AND space_slot=? AND workspace=?",
                params![id, slot, ctx.workspace],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let own_headings = own.filter(|(own, _)| *own == id).map(|(_, h)| h);
        let (category, headings) = match (own_headings, found) {
            (Some(headings), _) => (CATEGORY.to_owned(), headings.to_vec()),
            (None, Some((category, body))) => {
                let headings = if category == CATEGORY {
                    headings(&body)
                } else {
                    Vec::new()
                };
                (category, headings)
            }
            (None, None) => {
                return Err(NoteError::unresolved(format!("note-{id} does not exist")).into());
            }
        };
        if let Some(anchor) = anchor {
            if category != CATEGORY {
                return Err(NoteError::invalid(
                    "body",
                    format!("note-{id} is a {category}; only documents have sections"),
                )
                .into());
            }
            if !headings.iter().any(|h| h.slug == anchor) {
                return Err(NoteError::unresolved(format!(
                    "note-{id} has no section #{anchor}; {}",
                    slugs(&headings)
                ))
                .into());
            }
        }
        return Ok(LinkRow {
            label: Some(written.to_owned()),
            ..LinkRow::new(MENTIONS, TargetType::Note, format!("note-{id}"))
        });
    }
    let mut row = write::resolve_target(ctx, tx, written)?;
    if matches!(
        row.target_type,
        TargetType::Note | TargetType::Symbol | TargetType::PathGlob
    ) {
        return Err(NoteError::invalid("body", format!("not a mem: target; {FORMS}")).into());
    }
    row.kind = MENTIONS.into();
    row.label = Some(written.to_owned());
    Ok(row)
}

/// Derive links from a redacted document in general.
pub(crate) fn derive_links(
    ctx: &Context<'_>,
    tx: &Connection,
    own: Option<i64>,
    body: &str,
    previous: &[LinkRow],
) -> Result<Vec<LinkRow>> {
    derive_links_in(ctx, tx, own, body, previous, 1)
}

/// Resolve links in a redacted document for the authorized space. Markdown
/// contains the literal target, so even a plain note mention must stay in
/// this space. Recheck note headings on every save and retain unchanged
/// non-note anchors from the previous revision.
pub(crate) fn derive_links_in(
    ctx: &Context<'_>,
    tx: &Connection,
    own: Option<i64>,
    body: &str,
    previous: &[LinkRow],
    slot: i64,
) -> Result<Vec<LinkRow>> {
    let own_headings = headings(body);
    let own = own.map(|id| (id, own_headings.as_slice()));
    let mut out: Vec<LinkRow> = Vec::new();
    for link in links(body) {
        let target = link.target.trim();
        if let Some(written) = target.strip_prefix("mem:") {
            // Copied references can contain whitespace inside the brackets.
            let normalized = crate::reference::normalize_copy(written);
            let written = normalized.trim();
            if out
                .iter()
                .any(|row| row.kind == MENTIONS && row.label.as_deref() == Some(written))
            {
                continue;
            }
            let kept = previous.iter().find(|row| {
                row.kind == MENTIONS
                    && row.target_type != TargetType::Note
                    && row.label.as_deref() == Some(written)
            });
            let row = match kept {
                Some(row) => row.clone(),
                None => {
                    mention(ctx, tx, own, written, slot).map_err(|e| offending(e, &link, target))?
                }
            };
            out.push(row);
        } else if web(target) {
            if out
                .iter()
                .any(|row| row.kind == SOURCE && row.target == target)
            {
                continue;
            }
            if target.len() > 1024 || !safe_identifier(ctx.redactor, target) {
                return Err(offending(
                    NoteError::invalid(
                        "body",
                        "a web link is at most 1024 bytes without credentials",
                    )
                    .into(),
                    &link,
                    target,
                ));
            }
            let text = if link.text.is_empty() || link.text == target {
                None
            } else {
                Some(prefix(&link.text, 200).to_owned())
            };
            out.push(LinkRow {
                label: text,
                ..LinkRow::new(SOURCE, TargetType::Url, target.to_owned())
            });
        }
    }
    if out.len() > MAX_BODY_LINKS {
        return Err(NoteError::too_large(
            "body",
            format!("at most {MAX_BODY_LINKS} mem: and web links per document"),
        )
        .into());
    }
    Ok(out)
}

/// Replace the text under a section's heading (subsections included) or append a paragraph
/// at the section's end.
pub(crate) fn edit_section(
    body: &str,
    slug: &str,
    replace: Option<&str>,
    append: Option<&str>,
) -> Result<String, NoteError> {
    let slug = slug.trim().trim_start_matches('#');
    let all = headings(body);
    let Some(section) = all.iter().find(|h| h.slug == slug) else {
        return Err(NoteError::invalid(
            "section",
            format!("no section #{slug}; {}", slugs(&all)),
        ));
    };
    let tail = &body[section.end..];
    let mut out = match (replace, append) {
        (Some(text), None) => {
            let mut out = body[..section.content].trim_end().to_owned();
            let text = text.trim();
            if !text.is_empty() {
                out.push_str("\n\n");
                out.push_str(text);
            }
            out
        }
        (None, Some(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Err(NoteError::invalid(
                    "append",
                    "must not be empty; pass the paragraph to add",
                ));
            }
            format!("{}\n\n{text}", body[..section.end].trim_end())
        }
        _ => {
            return Err(NoteError::invalid(
                "section",
                "use with body (replace the section's text) or append",
            ));
        }
    };
    out.push('\n');
    if !tail.is_empty() {
        out.push('\n');
        out.push_str(tail);
    }
    Ok(out)
}

/// One search chunk of a document section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// `note-N#slug`, or `note-N#slug/2` for a later part of a long section.
    pub reference: String,
    /// Heading path below the document title.
    pub heading: String,
    /// Heading line and the section's own text.
    pub body: String,
    /// One-based lines within the document body.
    pub lines: Lines,
}

/// The preamble (text before the first heading) and the section chunks of a body. A section
/// without text of its own (only subsections) has no chunk.
pub fn parts(id: i64, body: &str) -> (String, Vec<Part>) {
    let all = headings(body);
    let preamble = all
        .first()
        .map_or(body, |first| &body[..first.start])
        .trim()
        .to_owned();
    let mut out = Vec::new();
    for (index, heading) in all.iter().enumerate() {
        let own = &body[heading.content..heading.own_end];
        if own.trim().is_empty() {
            continue;
        }
        let line = body[heading.start..heading.content].trim_end();
        let path = path(&all, index).join(" › ");
        let mut current = format!("{line}\n");
        let mut first = heading.line;
        let mut last = heading.line;
        let mut pieces = Vec::new();
        for (offset, text) in own.lines().enumerate() {
            let number = heading.line + 1 + offset;
            let text = prefix(text, PART_BYTES - 1);
            if current.len() + text.len() + 1 > PART_BYTES || number - first >= PART_LINES {
                pieces.push((std::mem::take(&mut current), Lines { first, last }));
                first = number;
            }
            current.push_str(text);
            current.push('\n');
            last = number;
        }
        pieces.push((current, Lines { first, last }));
        for (n, (text, lines)) in pieces.into_iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            let reference = if n == 0 {
                format!("note-{id}#{}", heading.slug)
            } else {
                format!("note-{id}#{}/{}", heading.slug, n + 1)
            };
            out.push(Part {
                reference,
                heading: path.clone(),
                body: text,
                lines,
            });
        }
    }
    (preamble, out)
}

/// Split `note-N#slug[/part]` into the id and the slug.
pub fn parse_section_ref(text: &str) -> Option<(i64, String)> {
    let (base, anchor) = text.trim().split_once('#')?;
    let id = super::parse_ref(base).filter(|_| base.starts_with("note-"))?;
    let slug = anchor.split_once('/').map_or(anchor, |(slug, _)| slug);
    (!slug.is_empty()).then(|| (id, slug.to_owned()))
}

/// One note linking to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Backlink {
    /// `note-N` of the linking note.
    pub id: String,
    /// Its category.
    pub category: String,
    /// Its title.
    pub title: String,
    /// Link kind (`mentions` for a document's `mem:` link).
    pub kind: String,
    /// The section slug the link names, when it names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

/// Return up to `limit` live backlinks, newest first, with both ends in general.
pub fn backlinks(conn: &Connection, id: i64, limit: usize) -> Result<Vec<Backlink>> {
    let rows: Vec<(i64, String, String, String, Option<String>)> = conn
        .prepare_cached(
            "SELECT n.id,n.category,n.title,k.kind,k.label FROM note_links k
             JOIN notes n ON n.id=k.note_id AND n.space_slot=1
             JOIN notes target ON target.id=?2 AND target.space_slot=1
             WHERE k.target_type='note' AND k.target=?1 AND k.note_id<>?2
               AND n.state IN ('active','unverified')
             ORDER BY n.id DESC, k.id",
        )?
        .query_map(params![format!("note-{id}"), id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<Backlink> = Vec::new();
    for (from, category, title, kind, label) in rows {
        let section = label
            .as_deref()
            .and_then(|label| label.split_once('#'))
            .map(|(_, slug)| slug.to_owned());
        let id = format!("note-{from}");
        if let Some(known) = out.iter_mut().find(|b| b.id == id) {
            if known.section.is_none() {
                known.section = section;
            }
            continue;
        }
        if out.len() == limit {
            break;
        }
        out.push(Backlink {
            id,
            category,
            title,
            kind,
            section,
        });
    }
    Ok(out)
}

/// The `Linked from` line of `memory_show`, empty without backlinks.
pub fn backlinks_line(conn: &Connection, id: i64) -> Result<String> {
    let list = backlinks(conn, id, 8)?;
    if list.is_empty() {
        return Ok(String::new());
    }
    let items: Vec<String> = list
        .iter()
        .map(|b| {
            let section = b
                .section
                .as_deref()
                .map(|slug| format!(" #{slug}"))
                .unwrap_or_default();
            format!(
                "{} {} \"{}\"{section}",
                b.id,
                b.category,
                prefix(&b.title, 80)
            )
        })
        .collect();
    Ok(format!("Linked from: {}\n", items.join(" · ")))
}

fn field<'a>(snap: &'a Snapshot, name: &str) -> &'a str {
    snap.fields.get(name).and_then(Value::as_str).unwrap_or("")
}

/// The outline as indented `#slug Title` lines.
fn outline_text(all: &[Heading], out: &mut String) {
    let top = all.iter().map(|h| h.level).min().unwrap_or(1);
    for heading in all {
        let indent = "  ".repeat(usize::from(heading.level - top) + 1);
        let _ = writeln!(out, "{indent}#{} {}", heading.slug, heading.title);
    }
}

/// `memory_show note-N` of a document: facts, summary, backlinks, outline, then the body.
/// Pagination of the reply cuts it, so the first page holds the outline and first section.
pub(crate) fn show_head(conn: &Connection, snap: &Snapshot, out: &mut String) -> Result<()> {
    let _ = writeln!(
        out,
        "note-{} · document · {} · {} · {} · rev {} · {}",
        snap.id,
        field(snap, "doc_kind"),
        field(snap, "status"),
        snap.state,
        snap.revision,
        snap.workspace
    );
    let _ = writeln!(out, "title: {}", snap.title);
    super::dependencies::write_warnings(out, conn, snap.into())?;
    super::dependencies::write_links(out, conn, snap.into())?;
    let _ = writeln!(
        out,
        "by {} · created {} · updated {}",
        snap.author.display(),
        super::date(snap.created_at),
        super::date(snap.updated_at)
    );
    // One line, so that the header ends at the first empty line whatever the author wrote.
    let summary = super::brief::flat(field(snap, "summary"));
    let _ = writeln!(out, "summary: {summary}");
    if let Some(external_id) = &snap.external_id {
        let _ = writeln!(out, "external_id: {external_id}");
    }
    if !snap.labels.is_empty() {
        let _ = writeln!(out, "labels: {}", snap.labels.join(", "));
    }
    if let Some(reason) = &snap.stale_reason {
        let _ = writeln!(
            out,
            "STALE {reason}; fix the broken mem: link in the body (memory_note_update section/body)"
        );
    }
    out.push_str(&backlinks_line(conn, snap.id)?);
    let all = headings(&snap.body);
    if !all.is_empty() {
        let _ = writeln!(
            out,
            "Outline (memory_show note-{}#<slug> reads one section):",
            snap.id
        );
        outline_text(&all, out);
    }
    let _ = writeln!(out, "\n{}\n", snap.body.trim_end());
    let mentions: Vec<&LinkRow> = snap.links.iter().filter(|l| l.kind == MENTIONS).collect();
    let sources = snap.links.iter().filter(|l| l.kind == SOURCE).count();
    if !mentions.is_empty() || sources > 0 {
        let broken: Vec<String> = mentions
            .iter()
            .filter(|l| l.status != "fresh")
            .map(|l| {
                format!(
                    "mem:{} ({})",
                    l.label.as_deref().unwrap_or(&l.target),
                    l.status
                )
            })
            .collect();
        let _ = write!(
            out,
            "Links in the body: {} mem:, {sources} web",
            mentions.len()
        );
        if !broken.is_empty() {
            let _ = write!(out, "; not fresh: {}", broken.join(", "));
        }
        out.push('\n');
    }
    Ok(())
}

/// `memory_show note-N#slug`: one section (with its subsections) and the nearby headings.
pub fn show_section(conn: &Connection, id: i64, slug: &str) -> Result<String> {
    let snap = write::snapshot(conn, id)?.ok_or_else(|| NoteError::not_found(id))?;
    if snap.category != CATEGORY {
        return Err(NoteError::invalid(
            "reference",
            format!(
                "note-{id} is a {}; only documents have sections",
                snap.category
            ),
        )
        .into());
    }
    let all = headings(&snap.body);
    let Some(index) = all.iter().position(|h| h.slug == slug) else {
        return Err(NoteError::invalid(
            "reference",
            format!("note-{id} has no section #{slug}; {}", slugs(&all)),
        )
        .into());
    };
    let heading = &all[index];
    let mut out = String::new();
    let _ = writeln!(
        out,
        "note-{id}#{slug} · document \"{}\" · {} · rev {}",
        snap.title, snap.state, snap.revision
    );
    super::dependencies::write_warnings(&mut out, conn, (&snap).into())?;
    let _ = writeln!(out, "path: {}", path(&all, index).join(" › "));
    let mut nearby = Vec::new();
    if let Some(parent) = heading.parent {
        nearby.push(format!("up #{} {}", all[parent].slug, all[parent].title));
    }
    let sibling = |h: &Heading| h.level == heading.level && h.parent == heading.parent;
    if let Some(previous) = all[..index].iter().rev().find(|h| sibling(h)) {
        nearby.push(format!("previous #{} {}", previous.slug, previous.title));
    }
    if let Some(next) = all[index + 1..].iter().find(|h| sibling(h)) {
        nearby.push(format!("next #{} {}", next.slug, next.title));
    }
    if !nearby.is_empty() {
        let _ = writeln!(out, "nearby: {}", nearby.join(" · "));
    }
    let _ = writeln!(
        out,
        "\n{}",
        snap.body[heading.start..heading.end].trim_end()
    );
    Ok(out)
}

/// Filters of the socket method `document_list`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DocumentQuery {
    /// `doc_kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `status` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// One label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Note state: `active` (default), `unverified`, `superseded`, `forgotten`, `live` or `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Page size, 1 through 100 (default 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One listed document.
#[derive(Debug, Clone, Serialize)]
pub struct DocumentItem {
    /// `note-N`.
    pub id: String,
    /// Title.
    pub title: String,
    /// `doc_kind`.
    pub kind: String,
    /// `status` field.
    pub status: String,
    /// Summary.
    pub summary: String,
    /// Labels.
    pub labels: Vec<String>,
    /// Note state.
    pub state: String,
    /// Revision.
    pub revision: i64,
    /// Last change (unix ms).
    pub updated_at: i64,
    /// Author display.
    pub author: String,
    /// Body size in bytes.
    pub bytes: usize,
    /// Current unresolved dependency warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<super::dependencies::Warning>,
    /// Stale reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

/// One page of `document_list`.
#[derive(Debug, Clone, Serialize)]
pub struct DocumentPage {
    /// Documents on this page, most recently changed first.
    pub items: Vec<DocumentItem>,
    /// Matching documents in total.
    pub total: usize,
    /// Cursor of the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

fn choice(value: Option<&str>, field: &str, values: &[&str]) -> Result<Option<String>> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(value) if values.contains(&value) => Ok(Some(value.to_owned())),
        Some(_) => {
            Err(NoteError::invalid(field, format!("use one of {}", values.join(", "))).into())
        }
    }
}

/// List general documents for the Hub.
pub fn list(
    conn: &Connection,
    query: &DocumentQuery,
    cursor: Option<&str>,
) -> Result<DocumentPage> {
    let kind = choice(query.kind.as_deref(), "kind", KINDS)?;
    let status = choice(query.status.as_deref(), "status", STATUSES)?;
    let state = query.state.as_deref().map(str::trim).unwrap_or("active");
    let states: &[&str] = match state {
        "active" => &["active"],
        "unverified" => &["unverified"],
        "superseded" => &["superseded"],
        "forgotten" => &["forgotten"],
        "live" | "needs_recheck" => &["active", "unverified"],
        "all" => &["active", "unverified", "superseded", "forgotten"],
        _ => {
            return Err(NoteError::invalid(
                "state",
                "use active, unverified, superseded, forgotten, live, needs_recheck or all",
            )
            .into());
        }
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(NoteError::invalid("limit", "choose 1 through 100").into());
    }
    let offset: usize = match cursor {
        Some(cursor) => cursor
            .strip_prefix('o')
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| NoteError::invalid("cursor", "use the cursor of the previous page"))?,
        None => 0,
    };
    let label = query
        .label
        .as_deref()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    let mut filter = String::from("FROM notes n JOIN note_document d ON d.note_id=n.id
         WHERE n.space_slot=1 AND n.category='document' AND (SELECT count(*) FROM json_each(?1) s WHERE s.value=n.state)>0
           AND (?2 IS NULL OR d.doc_kind=?2) AND (?3 IS NULL OR d.status=?3)
           AND (?4 IS NULL OR EXISTS(SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label=?4))");
    if state == "needs_recheck" {
        filter.push_str(" AND ");
        filter.push_str(&super::dependencies::affected_clause());
    }
    let states = serde_json::to_string(states)?;
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) {filter}"),
        params![states, kind, status, label],
        |r| r.get(0),
    )?;
    let ids: Vec<i64> = conn
        .prepare(&format!(
            "SELECT n.id {filter} ORDER BY n.updated_at DESC, n.id DESC LIMIT ?5 OFFSET ?6"
        ))?
        .query_map(
            params![states, kind, status, label, limit, offset as i64],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(snap) = write::snapshot(conn, id)? {
            items.push(DocumentItem {
                dependency_warnings: super::dependencies::warnings(conn, id, Some(snap.revision))?,
                id: format!("note-{id}"),
                kind: field(&snap, "doc_kind").to_owned(),
                status: field(&snap, "status").to_owned(),
                summary: field(&snap, "summary").to_owned(),
                bytes: snap.body.len(),
                author: snap.author.display(),
                title: snap.title,
                labels: snap.labels,
                state: snap.state,
                revision: snap.revision,
                updated_at: snap.updated_at,
                stale: snap.stale_reason,
            });
        }
    }
    let total = usize::try_from(total)?;
    let end = offset + items.len();
    Ok(DocumentPage {
        items,
        total,
        cursor: (end < total).then(|| format!("o{end}")),
    })
}

/// One revision entry of a document.
#[derive(Debug, Clone, Serialize)]
pub struct RevisionEntry {
    /// Revision number.
    pub revision: i64,
    /// Time (unix ms).
    pub at: i64,
    /// Actor kind.
    pub actor: String,
    /// Title at that revision.
    pub title: String,
}

/// A whole document for the Hub.
#[derive(Debug, Clone, Serialize)]
pub struct Document {
    /// `note-N`.
    pub id: String,
    /// Title.
    pub title: String,
    /// `doc_kind`.
    pub kind: String,
    /// `status` field.
    pub status: String,
    /// Summary.
    pub summary: String,
    /// Labels.
    pub labels: Vec<String>,
    /// Note state.
    pub state: String,
    /// Current revision.
    pub revision: i64,
    /// Creation time (unix ms).
    pub created_at: i64,
    /// Last change (unix ms).
    pub updated_at: i64,
    /// Author display.
    pub author: String,
    /// Author model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Tracker id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Current unresolved dependency warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<super::dependencies::Warning>,
    /// Stale reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
    /// The Markdown body.
    pub markdown: String,
    /// Headings in order.
    pub outline: Vec<Heading>,
    /// Live notes linking to this document.
    pub backlinks: Vec<Backlink>,
    /// Stored links: `mentions` (with `label` = the written `mem:` target and anchor
    /// `status`), `source` (web URL with `label` = link text) and explicit `about`/`see`.
    pub links: Vec<LinkRow>,
    /// Explicit research relationships of this revision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub research_dependencies: Vec<super::dependencies::Link>,
    /// Revisions, newest first.
    pub revisions: Vec<RevisionEntry>,
    /// The replacing note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Notes this one replaced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
}

fn document_snapshot(conn: &Connection, id: i64) -> Result<Snapshot> {
    let snap = write::snapshot(conn, id)?.ok_or_else(|| NoteError::not_found(id))?;
    if snap.category != CATEGORY {
        return Err(NoteError::invalid(
            "id",
            format!("note-{id} is a {}, not a document", snap.category),
        )
        .into());
    }
    Ok(snap)
}

/// Read a general document with its outline, general backlinks and revisions.
pub fn get(conn: &Connection, id: i64) -> Result<Document> {
    let snap = document_snapshot(conn, id)?;
    let revisions = conn
        .prepare_cached(
            "SELECT revision,at,actor,title FROM note_revisions WHERE note_id=? ORDER BY revision DESC",
        )?
        .query_map([id], |r| {
            Ok(RevisionEntry {
                revision: r.get(0)?,
                at: r.get(1)?,
                actor: r.get(2)?,
                title: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let supersedes = conn
        .prepare_cached("SELECT id FROM notes WHERE space_slot=1 AND superseded_by=? ORDER BY id")?
        .query_map([id], |r| r.get::<_, i64>(0))?
        .map(|row| row.map(|id| format!("note-{id}")))
        .collect::<rusqlite::Result<_>>()?;
    Ok(Document {
        dependency_warnings: super::dependencies::warnings(conn, id, Some(snap.revision))?,
        research_dependencies: super::dependencies::links(conn, (&snap).into())?,
        id: format!("note-{id}"),
        kind: field(&snap, "doc_kind").to_owned(),
        status: field(&snap, "status").to_owned(),
        summary: field(&snap, "summary").to_owned(),
        author: snap.author.display(),
        model: snap.author.model.clone(),
        outline: headings(&snap.body),
        backlinks: backlinks(conn, id, 200)?,
        revisions,
        superseded_by: snap.superseded_by.map(|n| format!("note-{n}")),
        supersedes,
        title: snap.title,
        labels: snap.labels,
        state: snap.state,
        revision: snap.revision,
        created_at: snap.created_at,
        updated_at: snap.updated_at,
        external_id: snap.external_id,
        stale: snap.stale_reason,
        markdown: snap.body,
        links: snap.links,
    })
}

/// One stored revision of a document.
#[derive(Debug, Clone, Serialize)]
pub struct DocumentRevision {
    /// Unresolved dependency warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<super::dependencies::Warning>,

    /// `note-N`.
    pub id: String,
    /// Revision number.
    pub revision: i64,
    /// Time (unix ms).
    pub at: i64,
    /// Actor kind.
    pub actor: String,
    /// Title at that revision.
    pub title: String,
    /// Markdown body at that revision.
    pub markdown: String,
    /// Category fields at that revision.
    pub fields: Value,
    /// Labels at that revision.
    pub labels: Value,
}

/// Read one stored revision of a document.
pub fn revision(conn: &Connection, id: i64, revision: i64) -> Result<DocumentRevision> {
    document_snapshot(conn, id)?;
    let row: Option<(i64, String, String, String, String)> = conn
        .query_row(
            "SELECT at,actor,title,body,fields FROM note_revisions WHERE note_id=? AND revision=?",
            params![id, revision],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((at, actor, title, markdown, fields)) = row else {
        return Err(NoteError::invalid(
            "revision",
            format!("note-{id} has no revision {revision}"),
        )
        .into());
    };
    let stored: Value = serde_json::from_str(&fields).unwrap_or(Value::Null);
    Ok(DocumentRevision {
        dependency_warnings: super::dependencies::warnings(conn, id, Some(revision))?,
        id: format!("note-{id}"),
        revision,
        at,
        actor,
        title,
        markdown,
        fields: stored.get("fields").cloned().unwrap_or(Value::Null),
        labels: stored.get("labels").cloned().unwrap_or(Value::Null),
    })
}

/// Copied note references must use the writing space on both add and patch.
/// A refused operation leaves its key free for the corrected local link.
#[test]
fn copied_mentions_stay_in_the_writing_space() -> Result<()> {
    use crate::notes::{self, Author, Limits, spaces_v1};
    use anyhow::Context as _;
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let mut db = notes::open_writable(&dir.path().join("notes.sqlite"))?;
    let ctx = Context {
        redactor: &crate::redact::Redactor::with_key(None)?,
        limits: &Limits::default(),
        index: None,
        now: notes::now_ms(),
        workspace: "demo",
        batch: None,
    };
    let call = |db: &mut Connection, method: &str, args: Value| {
        json!(spaces_v1::execute_with_access(
            db,
            &ctx,
            &Author::cli(123),
            true,
            method,
            args
        ))
    };
    let caps = call(
        &mut db,
        "memory_v1_capabilities",
        json!({"workspace":"demo"}),
    );
    let store = &caps["data"]["store_id"];
    let space = call(
        &mut db,
        "memory_v1_space_create",
        json!({
            "workspace":"demo", "store_id":store, "client_key":"drafts",
            "kind":"work", "name":"Drafts", "idempotency_key":"00000000-0000-4000-8000-000000000001"
        }),
    );
    let work = &space["data"]["space_id"];
    let batch = |slot: &Value, key: u32, item: Value| {
        json!({
            "workspace":"demo", "store_id":store, "space_id":slot,
            "idempotency_key":format!("00000000-0000-4000-8000-{key:012}"), "items":[item]
        })
    };
    let add = "memory_v1_note_add_batch";
    let patch = "memory_v1_note_update_batch";
    for (id, slot) in [(1, &caps["data"]["general_space_id"]), (2, work)] {
        let task =
            json!({"key":"task","note":{"category":"task","title":"Task","body":"Evidence"}});
        let result = call(&mut db, add, batch(slot, id + 1, task));
        assert_eq!(result["data"]["items"][0]["note_id"], format!("note-{id}"));
    }

    let document = |body: &str| {
        batch(
            work,
            4,
            json!({"key":"d","note":{
                "category":"document","title":"Plan","body":body,
                "fields":{"doc_kind":"plan","summary":"Task links"}
            }}),
        )
    };
    let update = |body: &str| {
        batch(
            work,
            5,
            json!({
                "key":"d","note_id":"note-3","expect_revision":1,"body":body
            }),
        )
    };
    for (method, invalid, valid, revision) in [
        (
            add,
            document("[copy](<mem:⟨ note-1⟩>)"),
            document("[copy](<mem:⟨ note-2⟩>)"),
            1,
        ),
        (
            patch,
            update("[copy](<mem:⟨ note-1⟩>)"),
            update("See [copy](<mem:⟨ note-2 ⟩>)"),
            2,
        ),
    ] {
        let refused = call(&mut db, method, invalid.clone());
        assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
        let dirty: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM note_links WHERE target='note-1')
                 OR EXISTS(SELECT 1 FROM note_write_receipts WHERE request_key=?)",
            [invalid["idempotency_key"]
                .as_str()
                .context("missing request key")?],
            |row| row.get(0),
        )?;
        assert!(!dirty);
        let accepted = call(&mut db, method, valid);
        assert_eq!(
            accepted["data"]["items"][0]["revision"], revision,
            "{accepted}"
        );
        let link: (String, String) = db.query_row(
            "SELECT target,label FROM note_links WHERE note_id=3 AND kind='mentions'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(link, ("note-2".into(), "note-2".into()));
    }
    Ok(())
}
