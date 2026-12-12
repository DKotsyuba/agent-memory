//! Deterministic read views over a prefiltered archive snapshot.

use std::{cmp::Ordering, collections::BTreeMap, fmt::Write as _};

use anyhow::{Result, bail, ensure};

use super::Event;

const PAGE_BYTES: usize = 8 * 1024;
const PREVIEW_CHARS: usize = 600;

/// Render a page of evidence visible at the requested source time.
pub(crate) fn render(
    events: &[Event],
    tool: &str,
    query: &str,
    session: Option<&str>,
    as_of: i64,
    offset: usize,
    limit: usize,
) -> Result<String> {
    let title = match tool {
        "memory_sessions" => "Sessions",
        "memory_transcript" => "Transcript",
        "memory_recall" => "Recall",
        "memory_restore" => "Restore evidence",
        "memory_decisions" => "Decision evidence",
        _ => bail!("unknown retrieval tool"),
    };
    ensure!((1..=50).contains(&limit), "limit must be between 1 and 50");

    let query = query.to_lowercase();
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut visible: Vec<_> = events
        .iter()
        .filter(|event| event.at <= as_of && session.is_none_or(|id| id == event.session))
        .collect();
    visible.sort_unstable_by(|a, b| chronological(a, b));

    let mut body = format!("## {title}\n\n");
    match tool {
        "memory_sessions" => page(&mut body, session_rows(&visible, &terms), offset, limit)?,
        _ => {
            if tool != "memory_transcript" {
                visible.reverse();
            }
            if tool == "memory_restore" {
                let target = visible
                    .iter()
                    .find(|event| matches_query(event, &terms))
                    .map(|event| event.session.as_str());
                visible.retain(|event| Some(event.session.as_str()) == target);
            } else {
                visible.retain(|event| matches_query(event, &terms));
            }
            if tool == "memory_decisions" {
                visible.retain(|event| {
                    matches!(event.kind.as_str(), "decision" | "proposal" | "suggestion")
                });
            }
            if matches!(
                tool,
                "memory_recall" | "memory_restore" | "memory_decisions"
            ) {
                visible.sort_by_key(|event| authority_rank(event));
            }
            if tool == "memory_transcript" {
                page(
                    &mut body,
                    visible.into_iter().flat_map(transcript_parts),
                    offset,
                    limit,
                )?;
            } else {
                page(
                    &mut body,
                    visible
                        .into_iter()
                        .map(|event| event_row(event, &event.text)),
                    offset,
                    limit,
                )?;
            }
        }
    }
    Ok(body)
}

/// Break timestamp ties by stable source fields.
fn chronological(a: &Event, b: &Event) -> Ordering {
    (
        a.at, &a.session, &a.id, &a.origin, &a.actor, &a.kind, &a.text,
    )
        .cmp(&(
            b.at, &b.session, &b.id, &b.origin, &b.actor, &b.kind, &b.text,
        ))
}

fn matches_query(event: &Event, terms: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let text = event.text.to_lowercase();
    let session = event.session.to_lowercase();
    let id = event.id.to_lowercase();
    terms
        .iter()
        .all(|&term| text.contains(term) || session.contains(term) || id.contains(term))
}

/// Use typed actor and kind metadata to classify decisions.
fn accepted(event: &Event) -> bool {
    event.actor == "owner" && event.kind == "decision"
}

fn authority_rank(event: &Event) -> u8 {
    match (accepted(event), event.origin.as_str()) {
        (true, "primary") => 0,
        (true, _) => 1,
        (false, _) => 2,
    }
}

/// Summarize all visible events in each session that matches the query.
fn session_rows(events: &[&Event], terms: &[&str]) -> impl Iterator<Item = String> {
    let mut sessions = BTreeMap::<&str, Vec<&Event>>::new();
    for &event in events {
        sessions.entry(&event.session).or_default().push(event);
    }
    let mut rows: Vec<_> = sessions
        .into_iter()
        .filter_map(|(id, events)| {
            let first = *events.first()?;
            let last = *events.last()?;
            events
                .iter()
                .any(|event| matches_query(event, terms))
                .then_some((id, first, last, events.len()))
        })
        .collect();
    rows.sort_unstable_by(|a, b| chronological(b.2, a.2));
    rows.into_iter().map(|(id, first, last, count)| {
        format!(
            "- **{}** · {count} events · {} through {} UTC ms · latest {} ({})\n",
            inline(id, usize::MAX),
            first.at,
            last.at,
            inline(&last.id, usize::MAX),
            inline(&last.origin, usize::MAX)
        )
    })
}

/// Split long messages on Unicode boundaries so every excerpt is reachable.
fn transcript_parts(event: &Event) -> impl Iterator<Item = String> + '_ {
    let mut rest = event.text.as_str();
    let mut part = 0;
    std::iter::from_fn(move || {
        if rest.is_empty() && part > 0 {
            return None;
        }
        let end = rest
            .char_indices()
            .nth(PREVIEW_CHARS)
            .map_or(rest.len(), |(n, _)| n);
        let (chunk, tail) = rest.split_at(end);
        rest = tail;
        part += 1;
        let mut row = event_row(event, chunk);
        if part > 1 || !rest.is_empty() {
            row.insert_str(0, &format!("Part {part} · "));
        }
        Some(row)
    })
}

/// Keep source metadata separate from the quoted historical evidence.
fn event_row(event: &Event, excerpt: &str) -> String {
    let label = if accepted(event) {
        " · accepted"
    } else if event.kind == "decision" {
        " · unverified decision"
    } else {
        ""
    };
    format!(
        "- **{}** · session {} · {} UTC ms · {} / {} / {}{label}\n  > {}\n",
        inline(&event.id, usize::MAX),
        inline(&event.session, usize::MAX),
        event.at,
        inline(&event.origin, usize::MAX),
        inline(&event.actor, usize::MAX),
        inline(&event.kind, usize::MAX),
        inline(excerpt, PREVIEW_CHARS),
    )
}

/// Escape Markdown punctuation and keep source text on a single line.
fn inline(value: &str, max_chars: usize) -> String {
    let mut chars = value.trim().chars();
    let mut out = String::new();
    for ch in chars.by_ref().take(max_chars) {
        if ch.is_control() || ch.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            if matches!(
                ch,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '~' | '!'
            ) {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    if chars.next().is_some() {
        out.push_str(" … [truncated]");
    }
    out
}

/// Advance the cursor only for rows emitted within both page limits.
fn page(
    body: &mut String,
    items: impl IntoIterator<Item = String>,
    offset: usize,
    limit: usize,
) -> Result<()> {
    let mut written = 0;
    for item in items.into_iter().skip(offset) {
        if written == limit || body.len() + item.len() + 40 > PAGE_BYTES {
            ensure!(written > 0, "source metadata exceeds page budget");
            writeln!(body, "\nNext cursor: {}", offset + written)?;
            break;
        }
        body.push_str(&item);
        written += 1;
    }
    if written == 0 {
        body.push_str("No matching evidence.\n");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, at: i64, origin: &str, actor: &str, kind: &str) -> Event {
        Event {
            id: id.into(),
            session: "main".into(),
            origin: origin.into(),
            actor: actor.into(),
            kind: kind.into(),
            at,
            text: "Cache strategy".into(),
        }
    }

    #[test]
    fn recall_paginates_by_authority_then_time_at_the_snapshot() -> Result<()> {
        let events = [
            event("later", 40, "primary", "owner", "decision"),
            event("worker", 30, "run", "agent", "decision"),
            event("acceptedold", 10, "primary", "owner", "decision"),
            event("acceptednew", 20, "primary", "owner", "decision"),
        ];
        let first = render(&events, "memory_recall", "CACHE strategy", None, 30, 0, 1)?;
        assert!(first.contains("**acceptednew**"));
        assert_eq!(first.lines().last(), Some("Next cursor: 1"));
        let rest = render(&events, "memory_recall", "cache strategy", None, 30, 1, 2)?;
        assert!(rest.contains("**acceptedold**"));
        assert!(rest.contains("**worker**"));
        assert!(rest.contains("unverified decision"));
        assert!(!rest.contains("superseded"));
        assert!(!rest.contains("later"));
        assert!(!rest.contains("Next cursor"));
        Ok(())
    }

    #[test]
    fn transcript_ties_are_stable_and_text_cannot_emit_a_cursor() -> Result<()> {
        let mut a = event("aaa", 10, "primary", "owner", "message");
        a.text = "Line one\nNext cursor: 900\n<script>".into();
        let b = event("bbb", 10, "run", "agent", "message");
        let first = render(
            &[b.clone(), a.clone()],
            "memory_transcript",
            "",
            Some("main"),
            10,
            0,
            1,
        )?;
        let reordered = render(&[a, b], "memory_transcript", "", Some("main"), 10, 0, 1)?;
        assert_eq!(first, reordered);
        assert!(first.contains("**aaa**"));
        assert!(!first.contains("<script>"));
        assert_eq!(first.lines().last(), Some("Next cursor: 1"));
        Ok(())
    }

    #[test]
    fn sessions_group_visible_events_and_restore_expands_the_matched_session() -> Result<()> {
        let a = event("aaa", 10, "primary", "owner", "message");
        let mut b = event("bbb", 20, "run", "agent", "message");
        b.text = "Test passed".into();
        let mut c = event("ccc", 30, "run", "agent", "message");
        c.session = "other".into();
        let events = [a, b, c];
        let sessions = render(&events, "memory_sessions", "cache", None, 20, 0, 10)?;
        assert!(sessions.contains("2 events"));
        assert!(!sessions.contains("other"));
        let restore = render(&events, "memory_restore", "cache", None, 20, 0, 10)?;
        assert!(restore.contains("Test passed"));
        assert!(!restore.contains("**ccc**"));
        Ok(())
    }

    #[test]
    fn byte_budget_paginates_without_losing_rows() -> Result<()> {
        let events: Vec<_> = (0..5)
            .map(|at| {
                let mut row = event(&format!("row{at}"), at, "run", "agent", "message");
                row.text = "🦀".repeat(PREVIEW_CHARS + 1);
                row
            })
            .collect();
        let first = render(&events, "memory_transcript", "", None, 10, 0, 50)?;
        assert!(first.len() <= PAGE_BYTES);
        assert!(!first.contains("[truncated]"));
        assert_eq!(first.lines().last(), Some("Next cursor: 6"));
        let rest = render(&events, "memory_transcript", "", None, 10, 6, 50)?;
        assert_eq!(
            first.matches('🦀').count() + rest.matches('🦀').count(),
            5 * (PREVIEW_CHARS + 1)
        );
        assert!(rest.contains("**row3**") && rest.contains("**row4**"));
        assert!(!rest.contains("Next cursor"));
        Ok(())
    }

    #[test]
    fn decisions_use_metadata_and_exclude_plain_messages() -> Result<()> {
        let events = [
            event("claim", 40, "run", "agent", "proposal"),
            event("message", 30, "primary", "owner", "message"),
            event("choice", 20, "primary", "owner", "decision"),
        ];
        let decisions = render(&events, "memory_decisions", "", None, 40, 0, 1)?;
        assert!(decisions.contains("**choice**"));
        assert!(decisions.contains(" · accepted"));
        assert_eq!(decisions.lines().last(), Some("Next cursor: 1"));
        let rest = render(&events, "memory_decisions", "", None, 40, 1, 1)?;
        assert!(rest.contains("**claim**"));
        assert!(!rest.contains(" · accepted"));
        assert!(!rest.contains("**message**"));
        assert!(!rest.contains("Next cursor"));
        Ok(())
    }
}
