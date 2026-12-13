//! Owner Hub projection over a redacted, preauthorized archive snapshot.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Event, archive_scan::Direction};

const MAX_SESSION_BYTES: usize = 512;
const MAX_EVENT_ID_BYTES: usize = 512;
const MAX_QUERY_BYTES: usize = 1024;
const MAX_LIMIT: usize = 50;
const DEFAULT_LIMIT: usize = 20;
// Reserve room for JSON keys, the continuation and the transport envelope.
const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024 - 4096;
const MAX_ROW_PAGE_BYTES: usize = 64 * 1024;
// Leave room for the transcript page and the consolidation transport envelope.
const MAX_SESSION_LIST_BYTES: usize = 3 * 1024 * 1024;

#[derive(Serialize)]
struct Session<'a> {
    id: &'a str,
    origin: &'a str,
    at: i64,
}

/// Return one session's transcript and every session matching the search.
///
/// The scanner must visit only authorized rows from one fixed read snapshot,
/// in the specified timestamp and ID order. A session selection restricts its
/// scan to that exact session. Query terms match case-insensitively against
/// event text, event ID and session ID. All terms must match one event for its
/// session to qualify. Ascending pages show all rows in a qualifying session.
/// Descending pages apply the same query to transcript rows before pagination.
/// Session summaries describe their latest activity, newest first. The summary
/// origin is that of the session's latest native (`primary` or `native_child`)
/// event, so a newer projected row, such as a Run `bridge_delivery` into a
/// primary session, does not relabel the session. An omitted
/// session selects the first summary. An explicit session uses an exact ID and
/// yields empty rows if unavailable under the search.
///
/// Transcript rows default to ascending chronological order. With `order: "desc"`,
/// rows are newest first and `before` can resume strictly after that event in
/// the selected transcript. Pass the same explicit session and query to resume
/// a page. A cursor must be visible in that transcript and replaces the input
/// offset. The returned next offset is relative to the sorted, filtered rows
/// in this snapshot, or null at the end. Use the final row ID to continue
/// cursor pagination across snapshots.
///
/// Pages preserve full messages. An oversized session list
/// returns an error so a successful response includes every matching session.
pub(super) fn browse(
    args: &Value,
    mut scan: impl FnMut(Option<&str>, Direction, &mut dyn FnMut(Event) -> Result<bool>) -> Result<()>,
) -> Result<Value> {
    let args = Arguments::parse(args, false)?;
    let query = args.query.map_or_else(String::new, str::to_lowercase);
    let terms: Vec<_> = query.split_whitespace().collect();

    // Find matching sessions before keeping their summaries. A selective search
    // must not accumulate headers for every session it rejects.
    let mut matching = HashSet::new();
    if !terms.is_empty() {
        let mut bytes = 2;
        scan(None, Direction::Descending, &mut |event| {
            if !matching.contains(&event.session) && matches_query(&event, &terms) {
                charge_session_id(&mut bytes, &event.session)?;
                matching.insert(event.session);
            }
            Ok(true)
        })?;
    }

    let mut groups = HashMap::<String, (i64, String, bool)>::new();
    let mut bytes = 2;
    if terms.is_empty() || !matching.is_empty() {
        scan(None, Direction::Descending, &mut |event| {
            if !terms.is_empty() && !matching.contains(&event.session) {
                return Ok(true);
            }
            let native = is_native(&event);
            match groups.get_mut(&event.session) {
                None => {
                    charge_session_id(&mut bytes, &event.session)?;
                    groups.insert(event.session, (event.at, event.origin, native));
                }
                Some((_, origin, known_native)) if native && !*known_native => {
                    *origin = event.origin;
                    *known_native = true;
                }
                Some(_) => {}
            }
            Ok(true)
        })?;
    }
    let mut sessions: Vec<_> = groups
        .iter()
        .map(|(id, (at, origin, _))| Session {
            id,
            origin,
            at: *at,
        })
        .collect();
    sessions.sort_unstable_by(|a, b| (b.at, b.id).cmp(&(a.at, a.id)));
    let available = MAX_PAYLOAD_BYTES - session_list_bytes(&sessions)?;

    let selected = match args.session {
        Some(id) => groups.contains_key(id).then_some(id),
        None => sessions.first().map(|session| session.id),
    };
    let mut page = TranscriptPage::new(args.limit, available);
    let mut seen = 0;
    let mut cursor_found = args.before.is_none();
    let mut next = None;
    if let Some(selected) = selected {
        let direction = if args.descending {
            Direction::Descending
        } else {
            Direction::Ascending
        };
        scan(Some(selected), direction, &mut |event| {
            if args.descending && !matches_query(&event, &terms) {
                return Ok(true);
            }
            if !cursor_found {
                seen += 1;
                cursor_found = args.before == Some(event.id.as_str());
                return Ok(true);
            }
            if args.before.is_none() && seen < args.offset {
                seen += 1;
                return Ok(true);
            }
            if !page.push(&event)? {
                next = Some(seen);
                return Ok(false);
            }
            seen += 1;
            Ok(true)
        })?;
    }
    ensure!(
        cursor_found,
        "invalid browse cursor for selected transcript"
    );
    Ok(json!({ "rows": page.rows, "next": next, "sessions": sessions }))
}

/// Limit retained session IDs by a lower bound on their eventual serialized headers.
fn charge_session_id(bytes: &mut usize, id: &str) -> Result<()> {
    *bytes += serde_json::to_vec(id)?.len();
    ensure!(
        *bytes <= MAX_SESSION_LIST_BYTES,
        "browse session list exceeds byte limit"
    );
    Ok(())
}

/// Calculate the exact wire budget shared by lexical and semantic browse.
fn session_list_bytes(sessions: &[Session<'_>]) -> Result<usize> {
    let bytes = serde_json::to_vec(sessions)?.len();
    ensure!(
        bytes <= MAX_SESSION_LIST_BYTES,
        "browse session list exceeds byte limit"
    );
    Ok(bytes)
}

/// Validate the complete semantic browse request before encoding its query.
pub(crate) fn semantic_query(args: &Value) -> Result<&str> {
    Arguments::parse(args, true)?
        .query
        .context("missing semantic browse query")
}

/// Browse the ranked hit rows, keeping the session headings and transcript
/// pagination of ordinary browse. The ranks are ordered best-first.
pub(super) fn ranked(events: &[Event], args: &Value, hits: &[String]) -> Result<Value> {
    let args = Arguments::parse(args, true)?;
    let ranks: HashMap<_, _> = hits
        .iter()
        .enumerate()
        .map(|(rank, id)| (id.as_str(), rank))
        .collect();
    render(events, &args, true, |event| {
        ranks.get(event.id.as_str()).copied()
    })
}

/// Requested session, query and transcript page, validated before rendering.
struct Arguments<'a> {
    session: Option<&'a str>,
    query: Option<&'a str>,
    descending: bool,
    before: Option<&'a str>,
    offset: usize,
    limit: usize,
}

impl<'a> Arguments<'a> {
    /// Parse the shared browse arguments and enforce the semantic mode contract.
    fn parse(args: &'a Value, semantic: bool) -> Result<Self> {
        let args = args
            .as_object()
            .context("browse arguments must be an object")?;
        ensure!(
            args.keys().all(|key| matches!(
                key.as_str(),
                "session" | "query" | "offset" | "limit" | "order" | "before"
            ) || (semantic && key == "mode")),
            "unknown browse argument"
        );
        let session = args.get("session").map(session_id).transpose()?;
        let query = args.get("query").map(search_query).transpose()?;
        if semantic {
            ensure!(
                args.get("mode").and_then(Value::as_str) == Some("semantic"),
                "invalid semantic browse mode"
            );
            ensure!(
                query.is_some_and(|query| !query.trim().is_empty()),
                "semantic browse requires a nonempty query"
            );
        }
        let descending = match args.get("order") {
            None => false,
            Some(value) => match value.as_str() {
                Some("asc") => false,
                Some("desc") => true,
                _ => anyhow::bail!("invalid browse order"),
            },
        };
        let before = args.get("before").map(cursor_id).transpose()?;
        if before.is_some() {
            ensure!(descending, "browse before requires descending order");
            ensure!(
                !args.contains_key("offset"),
                "browse before and offset are mutually exclusive"
            );
        }
        let offset = args.get("offset").map_or(Ok(0), index)?;
        let limit = args.get("limit").map_or(Ok(DEFAULT_LIMIT), index)?;
        ensure!((1..=MAX_LIMIT).contains(&limit), "invalid browse limit");
        Ok(Self {
            session,
            query,
            descending,
            before,
            offset,
            limit,
        })
    }
}

/// Summarize qualifying sessions by their best rank and page the selected transcript.
fn render(
    events: &[Event],
    args: &Arguments<'_>,
    hits_only: bool,
    rank: impl Fn(&Event) -> Option<usize>,
) -> Result<Value> {
    // Per session: latest event, latest native event, and its best match rank.
    let mut groups = BTreeMap::<&str, (&Event, Option<&Event>, Option<usize>)>::new();
    for event in events {
        let (latest, native, best) = groups.entry(&event.session).or_insert((event, None, None));
        if chronological(event, latest).is_gt() {
            *latest = event;
        }
        if is_native(event) && native.is_none_or(|known| chronological(event, known).is_gt()) {
            *native = Some(event);
        }
        if let Some(rank) = rank(event) {
            *best = Some(best.map_or(rank, |known| known.min(rank)));
        }
    }
    let mut matching: Vec<_> = groups
        .into_values()
        .filter_map(|(latest, native, best)| best.map(|rank| (latest, native, rank)))
        .collect();
    matching
        .sort_unstable_by(|(a, _, ar), (b, _, br)| ar.cmp(br).then_with(|| chronological(b, a)));

    let selected = match args.session {
        Some(id) => matching.iter().find(|(event, _, _)| event.session == id),
        None => matching.first(),
    }
    .map(|(event, _, _)| event.session.as_str());
    let sessions: Vec<_> = matching
        .iter()
        .map(|(latest, native, _)| Session {
            id: &latest.session,
            origin: &native.unwrap_or(latest).origin,
            at: latest.at,
        })
        .collect();
    let session_bytes = session_list_bytes(&sessions)?;

    let mut transcript = Vec::new();
    if let Some(selected) = selected {
        transcript.extend(
            events
                .iter()
                .filter(|event| event.session == selected && (!hits_only || rank(event).is_some())),
        );
        if args.descending {
            transcript.sort_unstable_by(|a, b| chronological(b, a));
        } else {
            transcript.sort_unstable_by(|a, b| chronological(a, b));
        }
    }
    let offset = match args.before {
        Some(id) => {
            transcript
                .iter()
                .position(|event| event.id == id)
                .context("invalid browse cursor for selected transcript")?
                + 1
        }
        None => args.offset,
    };
    let (rows, next) = transcript_page(
        &transcript,
        offset,
        args.limit,
        MAX_PAYLOAD_BYTES - session_bytes,
    )?;
    Ok(json!({ "rows": rows, "next": next, "sessions": sessions }))
}

/// Validate the shape of an archive event ID before resolving its exact match.
fn cursor_id(value: &Value) -> Result<&str> {
    let id = value.as_str().context("invalid browse cursor")?;
    ensure!(
        !id.trim().is_empty()
            && id.len() <= MAX_EVENT_ID_BYTES
            && !id.chars().any(char::is_control),
        "invalid browse cursor"
    );
    Ok(id)
}

fn session_id(value: &Value) -> Result<&str> {
    let id = value.as_str().context("invalid browse session")?;
    ensure!(
        !id.trim().is_empty() && id.len() <= MAX_SESSION_BYTES && !id.chars().any(char::is_control),
        "invalid browse session"
    );
    Ok(id)
}

fn search_query(value: &Value) -> Result<&str> {
    let query = value.as_str().context("invalid browse query")?;
    ensure!(
        query.len() <= MAX_QUERY_BYTES && !query.chars().any(char::is_control),
        "invalid browse query"
    );
    Ok(query)
}

fn index(value: &Value) -> Result<usize> {
    let value = value.as_u64().context("invalid browse offset or limit")?;
    usize::try_from(value).context("invalid browse offset or limit")
}

/// Native capture origins name the session itself; projections only add to it.
fn is_native(event: &Event) -> bool {
    matches!(event.origin.as_str(), "primary" | "native_child")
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

fn chronological(a: &Event, b: &Event) -> Ordering {
    (
        a.at, &a.session, &a.id, &a.origin, &a.actor, &a.kind, &a.text,
    )
        .cmp(&(
            b.at, &b.session, &b.id, &b.origin, &b.actor, &b.kind, &b.text,
        ))
}

/// Page between complete messages, retaining the existing byte and row limits.
struct TranscriptPage {
    rows: Vec<Value>,
    bytes: usize,
    limit: usize,
    available: usize,
}

impl TranscriptPage {
    /// Start a page with space for its JSON delimiters and the full session list.
    fn new(limit: usize, available: usize) -> Self {
        Self {
            rows: Vec::new(),
            bytes: 2,
            limit,
            available,
        }
    }

    /// Retain a complete result row, or leave it as the first row of the next page.
    fn push(&mut self, event: &Event) -> Result<bool> {
        if self.rows.len() == self.limit {
            return Ok(false);
        }
        let row = json!({
            "id": event.id,
            "session": event.session,
            "actor": event.actor,
            "origin": event.origin,
            "at": event.at,
            "text": event.text,
            "kind": event.kind,
        });
        let cost = serde_json::to_vec(&row)?.len() + usize::from(!self.rows.is_empty());
        if self.rows.is_empty() {
            ensure!(
                self.bytes + cost <= self.available,
                "browse row exceeds frame limit"
            );
        } else if self.bytes + cost > MAX_ROW_PAGE_BYTES {
            return Ok(false);
        }
        self.rows.push(row);
        self.bytes += cost;
        Ok(true)
    }
}

/// Render a page of semantic hits from the ranked snapshot.
fn transcript_page(
    transcript: &[&Event],
    offset: usize,
    limit: usize,
    available: usize,
) -> Result<(Vec<Value>, Option<usize>)> {
    let mut page = TranscriptPage::new(limit, available);
    for event in transcript.iter().skip(offset) {
        if !page.push(event)? {
            break;
        }
    }
    let next = offset + page.rows.len();
    Ok((page.rows, (next < transcript.len()).then_some(next)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the production paging logic over a preauthorized fixture and compare its legacy output.
    fn browse(events: &[Event], args: &Value) -> Result<Value> {
        let page = super::browse(args, |session, direction, visit| {
            let mut rows: Vec<_> = events
                .iter()
                .filter(|event| session.is_none_or(|session| session == event.session))
                .collect();
            rows.sort_unstable_by(|a, b| match direction {
                Direction::Ascending => chronological(a, b),
                Direction::Descending => chronological(b, a),
            });
            for event in rows {
                if !visit(event.clone())? {
                    break;
                }
            }
            Ok(())
        })?;
        let args = Arguments::parse(args, false)?;
        let query = args.query.map_or_else(String::new, str::to_lowercase);
        let terms: Vec<_> = query.split_whitespace().collect();
        assert_eq!(
            page,
            render(events, &args, args.descending, |event| {
                matches_query(event, &terms).then_some(0)
            })?
        );
        Ok(page)
    }

    fn event(id: &str, session: &str, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: session.into(),
            origin: "primary".into(),
            actor: "owner".into(),
            at,
            text: text.into(),
            kind: "message".into(),
        }
    }

    #[test]
    fn search_lists_matching_sessions_and_selects_by_latest_activity() -> Result<()> {
        let events = [
            event("latest", "unmatched", 50, "other"),
            event("b", "new", 40, "Follow-up"),
            event("first", "old", 20, "CAFÉ decision"),
            event("a", "new", 10, "Café decision"),
        ];
        let result = browse(&events, &json!({"query": "cAFé DECISION"}))?;
        assert_eq!(
            result["sessions"],
            json!([
                {"id": "new", "origin": "primary", "at": 40},
                {"id": "old", "origin": "primary", "at": 20}
            ])
        );
        assert_eq!(
            result["rows"],
            json!([
                {"id": "a", "session": "new", "actor": "owner", "origin": "primary",
                 "at": 10, "text": "Café decision", "kind": "message"},
                {"id": "b", "session": "new", "actor": "owner", "origin": "primary",
                 "at": 40, "text": "Follow-up", "kind": "message"}
            ])
        );
        assert_eq!(result["next"], Value::Null);
        Ok(())
    }

    #[test]
    fn newer_run_delivery_keeps_primary_session_heading() -> Result<()> {
        let mut delivery = event("delivery", "primary-session", 30, "Worker result");
        delivery.origin = "run".into();
        delivery.actor = "agent".into();
        delivery.kind = "bridge_delivery".into();
        let mut worker = event("worker", "worker-session", 20, "Worker log");
        worker.origin = "run".into();
        let events = [
            event("turn", "primary-session", 10, "Owner request"),
            delivery,
            worker,
        ];
        let result = browse(&events, &json!({}))?;
        assert_eq!(
            result["sessions"],
            json!([
                {"id": "primary-session", "origin": "primary", "at": 30},
                {"id": "worker-session", "origin": "run", "at": 20}
            ])
        );
        let rows = result["rows"].as_array().context("rows")?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["origin"], "run");
        assert_eq!(rows[1]["kind"], "bridge_delivery");

        // A matching delivery alone still selects the session under its native heading.
        let found = browse(&events, &json!({"query": "worker result"}))?;
        assert_eq!(
            found["sessions"],
            json!([{"id": "primary-session", "origin": "primary", "at": 30}])
        );
        Ok(())
    }

    #[test]
    fn explicit_session_never_falls_back() -> Result<()> {
        let events = [
            event("first", "old", 1, "other"),
            event("second", "new", 2, "match"),
        ];
        for id in ["missing", "old", "NEW"] {
            let result = browse(&events, &json!({"session": id, "query": "match"}))?;
            assert_eq!(result["rows"], json!([]));
            assert_eq!(result["next"], Value::Null);
            assert_eq!(result["sessions"][0]["id"], "new");
        }
        let result = browse(&events, &json!({"session": "old"}))?;
        assert_eq!(result["rows"][0]["id"], "first");
        assert_eq!(result["sessions"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    #[test]
    fn chronological_paging_is_stable_across_timestamp_ties() -> Result<()> {
        let a = event("a", "session", 1, "first");
        let b = event("b", "session", 1, "second");
        let c = event("c", "session", 2, "third");
        let events = [b.clone(), c.clone(), a.clone()];
        let first = browse(&events, &json!({"limit": 1}))?;
        assert_eq!(first, browse(&[c, a, b], &json!({"limit": 1}))?);
        assert_eq!(
            first,
            browse(&events, &json!({"order": "asc", "limit": 1}))?
        );
        assert_eq!(first["rows"][0]["id"], "a");
        assert_eq!(first["next"], 1);

        let tail = browse(&events, &json!({"offset": first["next"], "limit": 2}))?;
        assert_eq!(tail["rows"][0]["id"], "b");
        assert_eq!(tail["rows"][1]["id"], "c");
        assert_eq!(tail["next"], Value::Null);

        let past_end = browse(&events, &json!({"offset": 99}))?;
        assert_eq!(past_end["rows"], json!([]));
        assert_eq!(past_end["next"], Value::Null);
        Ok(())
    }

    #[test]
    fn descending_cursor_survives_newer_appends_and_timestamp_ties() -> Result<()> {
        let mut events = vec![
            event("a", "main", 1, "match"),
            event("c", "main", 1, "other"),
            event("b", "main", 1, "other"),
        ];
        let first = browse(
            &events,
            &json!({"order": "desc", "session": "main", "limit": 1}),
        )?;
        assert_eq!(first["rows"][0]["id"], "c");
        assert_eq!(first["next"], 1);
        let by_offset = browse(
            &events,
            &json!({"order": "desc", "offset": first["next"], "limit": 1}),
        )?;
        assert_eq!(by_offset["rows"][0]["id"], "b");
        assert_eq!(by_offset["next"], 2);

        events.push(event("d", "main", 1, "other"));
        events.push(event("newer", "main", 2, "other"));
        events.push(event("new-session", "second", 3, "match"));
        events.reverse();

        let second = browse(
            &events,
            &json!({
                "order": "desc", "session": "main",
                "before": first["rows"][0]["id"], "limit": 1
            }),
        )?;
        assert_eq!(second["sessions"][0]["id"], "second");
        assert_eq!(second["rows"][0]["id"], "b");
        assert_eq!(second["next"], 4);

        let last = browse(
            &events,
            &json!({
                "order": "desc", "session": "main",
                "before": second["rows"][0]["id"]
            }),
        )?;
        assert_eq!(last["rows"][0]["id"], "a");
        assert_eq!(last["next"], Value::Null);

        let empty = browse(
            &events,
            &json!({"order": "desc", "session": "main", "before": "a"}),
        )?;
        assert_eq!(empty["rows"], json!([]));
        assert_eq!(empty["next"], Value::Null);
        Ok(())
    }

    #[test]
    fn descending_search_paginates_only_matching_rows_across_history() -> Result<()> {
        let mut events = vec![
            event("old-hit", "main", 1, "РЕШЕНИЕ ПРИНЯТО"),
            event("recent-hit", "main", 2, "Решение принято"),
            event("other-hit", "second", 3, "решение принято"),
            event("unmatched", "third", 100, "решение ещё обсуждается"),
        ];
        events.extend((0..DEFAULT_LIMIT as i64 + 1).map(|i| {
            event(
                &format!("filler-{i}"),
                "main",
                i + 4,
                "обсуждение продолжается",
            )
        }));
        let query = "рЕшЕнИе пРиНяТо";
        let first = browse(
            &events,
            &json!({"order": "desc", "query": query, "limit": 1}),
        )?;
        assert_eq!(
            first["sessions"],
            json!([
                {"id": "main", "origin": "primary", "at": DEFAULT_LIMIT + 4},
                {"id": "second", "origin": "primary", "at": 3}
            ])
        );
        assert_eq!(first["rows"].as_array().map(Vec::len), Some(1));
        assert_eq!(first["rows"][0]["id"], "recent-hit");
        assert_eq!(first["next"], 1);

        let last = browse(
            &events,
            &json!({
                "order": "desc", "session": "main", "query": query,
                "before": first["rows"][0]["id"]
            }),
        )?;
        assert_eq!(last["rows"].as_array().map(Vec::len), Some(1));
        assert_eq!(last["rows"][0]["id"], "old-hit");
        assert_eq!(last["next"], Value::Null);
        assert!(
            browse(
                &events,
                &json!({"order": "desc", "session": "main", "query": query, "before": "filler-0"}),
            )
            .is_err()
        );

        let empty = browse(
            &events,
            &json!({"order": "desc", "query": "совпадений нет"}),
        )?;
        assert_eq!(empty, json!({"rows": [], "sessions": [], "next": null}));
        Ok(())
    }

    #[test]
    fn cursor_must_be_visible_in_the_selected_transcript() {
        let events = [
            event("a", "main", 1, "other"),
            event("b", "second", 2, "match"),
        ];
        for args in [
            json!({"order": "desc", "session": "main", "before": "b"}),
            json!({"order": "desc", "session": "main", "query": "match", "before": "a"}),
            json!({"order": "desc", "before": "a"}),
            json!({"order": "desc", "session": "main", "before": "absent"}),
        ] {
            assert!(browse(&events, &args).is_err(), "{args}");
        }
    }

    #[test]
    fn invalid_arguments_fail_closed() {
        let events = [event("id", "main", 1, "message")];
        for args in [
            Value::Null,
            json!([]),
            json!({"workspace": "other"}),
            json!({"session": null}),
            json!({"session": ""}),
            json!({"session": "  "}),
            json!({"session": "x".repeat(MAX_SESSION_BYTES + 1)}),
            json!({"query": 1}),
            json!({"query": null}),
            json!({"query": "\u{0000}"}),
            json!({"query": "x".repeat(MAX_QUERY_BYTES + 1)}),
            json!({"offset": null}),
            json!({"offset": -1}),
            json!({"offset": 1.0}),
            json!({"limit": 0}),
            json!({"limit": MAX_LIMIT + 1}),
            json!({"order": null}),
            json!({"order": "DESC"}),
            json!({"before": "id"}),
            json!({"order": "asc", "before": "id"}),
            json!({"order": "desc", "before": "id", "offset": 0}),
            json!({"order": "desc", "before": null}),
            json!({"order": "desc", "before": ""}),
            json!({"order": "desc", "before": "  "}),
            json!({"order": "desc", "before": "\u{0000}"}),
            json!({"order": "desc", "before": "x".repeat(MAX_EVENT_ID_BYTES + 1)}),
        ] {
            assert!(browse(&events, &args).is_err(), "{args}");
        }
    }

    #[test]
    fn encoded_byte_limit_preserves_continuation_and_utf8() -> Result<()> {
        let text = "\u{0001}".repeat(8192);
        let events = [
            event("a", "main", 1, &text),
            event("b", "main", 2, &text),
            event("c", "main", 3, &"🦀".repeat(8192)),
        ];
        let first = browse(&events, &json!({}))?;
        assert_eq!(first["rows"][0]["text"].as_str(), Some(text.as_str()));
        assert!(serde_json::to_vec(&first["rows"])?.len() <= MAX_ROW_PAGE_BYTES);
        assert_eq!(first["next"], 1);

        let rest = browse(&events, &json!({"offset": first["next"]}))?;
        assert_eq!(rest["rows"][0]["id"], "b");
        assert_eq!(rest["next"], 2);
        let last = browse(&events, &json!({"offset": rest["next"]}))?;
        assert_eq!(last["rows"][0]["text"], events[2].text);
        assert_eq!(last["next"], Value::Null);
        Ok(())
    }

    #[test]
    fn descending_pages_return_complete_large_messages() -> Result<()> {
        let message = "Я".repeat(75_000) + "\n**10. Final**";
        let events = [
            event("a", "main", 1, "older"),
            event("b", "main", 2, &message),
            event("c", "main", 3, "newer"),
        ];
        let first = browse(&events, &json!({"order":"desc"}))?;
        assert_eq!(first["rows"].as_array().context("missing rows")?.len(), 1);
        let second = browse(
            &events,
            &json!({"order":"desc","session":"main","before":"c"}),
        )?;
        assert_eq!(second["rows"][0]["text"], message);
        assert_eq!(second["next"], 2);
        let last = browse(
            &events,
            &json!({"order":"desc","session":"main","before":"b"}),
        )?;
        assert_eq!(last["rows"][0]["id"], "a");
        assert_eq!(last["next"], Value::Null);
        let hit = browse(&events, &json!({"order":"desc","query":"Final"}))?;
        assert_eq!(hit["rows"][0]["text"], message);
        assert!(transcript_page(&[&events[1]], 0, 1, 100).is_err());
        Ok(())
    }

    #[test]
    fn oversized_session_list_fails_without_omitting_sessions() {
        let events: Vec<_> = (0..7000)
            .map(|at| event("id", &format!("{at:04}{}", "x".repeat(508)), at, ""))
            .collect();
        assert!(browse(&events, &json!({})).is_err());
    }
}
