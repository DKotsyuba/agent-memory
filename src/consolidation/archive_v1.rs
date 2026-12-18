//! Read one page under the archive service's current grant and row proofs.
//! The client can resume an ingestion range but cannot carry access forward.

mod cursor;
mod scan;
#[cfg(test)]
mod tests;

use anyhow::ensure;
use rusqlite::{Connection, ErrorCode};
use serde_json::{Value, json};

use super::{Event, Scope, archive_tiers};
use cursor::Position;

const PAGE_BYTES: usize = 98_304;
const MAX_CURSOR: usize = 256;
const INVALID: &str = "invalid_arguments";
const STALE: &str = "stale_cursor";
const UNAVAILABLE: &str = "result_unavailable";

/// An unfinished row or session probe lost its anchor between pages.
#[derive(Debug)]
struct MissingPosition;

impl std::fmt::Display for MissingPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("missing archive cursor position")
    }
}

/// Describe supported paths without consulting enrollments or counting rows.
/// A stream's skipped observations lack an authorized session, range and kind.
/// Only a proven omission within all three could justify reporting partial.
pub(super) fn sources() -> Value {
    Value::Array(["native", "run", "pool", "bridge"].map(|source| {
        let tools = if source == "native" { "not_captured" } else { "unknown" };
        json!({"source": source, "messages": "unknown", "tool_calls": tools, "tool_results": tools})
    }).into())
}

/// Keep storage and proof errors out of the wire response.
fn failure(error: anyhow::Error) -> &'static str {
    if error.is::<MissingPosition>() {
        return STALE;
    }
    match error
        .downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
    {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "busy",
        _ => UNAVAILABLE,
    }
}

/// Require a published v2 archive with the ingestion key and both bounded
/// access paths. Discovery never migrates an archive or creates an index.
pub(super) fn check(db: &Connection) -> Result<(), &'static str> {
    ceiling(db).map(|_| ())
}

/// Read the archive's published high water only on a supported schema.
fn ceiling(db: &Connection) -> Result<i64, &'static str> {
    let version: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| failure(e.into()))?;
    if version != archive_tiers::SCHEMA_VERSION {
        return Err("unsupported_feature");
    }
    scan::watermark(db).map_err(failure)
}

/// Validated selectors retain their exact spelling. Only omitted limits
/// have a default, and null is never a substitute for omission.
struct Request<'a> {
    session: Option<&'a str>,
    query: Option<&'a str>,
    limit: usize,
    cursor: Option<&'a str>,
}

impl<'a> Request<'a> {
    /// Distinguish invalid arguments from an opaque but unusable cursor.
    fn parse(scope: &Scope, method: &str, args: &'a Value) -> Result<Self, &'static str> {
        let (session, query) = match method {
            "memory_v1_sessions" => (false, false),
            "memory_v1_restore" | "memory_v1_transcript" => (true, false),
            "memory_v1_recall" => (true, true),
            _ => return Err(INVALID),
        };
        let fields = args.as_object().ok_or(INVALID)?;
        if args["workspace"].as_str() != Some(&scope.workspace)
            || fields.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "workspace" | "session" | "query" | "limit" | "cursor"
                )
            })
            || fields.contains_key("session") != session
            || fields.contains_key("query") != query
        {
            return Err(INVALID);
        }
        let selector = |key: &str| {
            fields
                .get(key)
                .map(|v| {
                    v.as_str()
                        .filter(|s| !s.trim().is_empty() && s.len() <= 512)
                        .ok_or(INVALID)
                })
                .transpose()
        };
        let session = selector("session")?;
        if session.is_some_and(|s| s.chars().any(char::is_control)) {
            return Err(INVALID);
        }
        let limit = match fields.get("limit") {
            Some(v) => v.as_u64().filter(|n| (1..=50).contains(n)).ok_or(INVALID)? as usize,
            None => 20,
        };
        let cursor = fields
            .get("cursor")
            .map(|v| {
                v.as_str()
                    .filter(|c| c.is_ascii() && (1..=MAX_CURSOR).contains(&c.len()))
                    .ok_or(INVALID)
            })
            .transpose()?;
        Ok(Self {
            session,
            query: selector("query")?,
            limit,
            cursor,
        })
    }
}

/// Read within the service's pinned transaction. The grant binding identifies
/// only the authenticated capability and effective grant. The callback must
/// recheck the current proof of every candidate, even for session listing.
pub(super) fn read(
    db: &Connection,
    scope: &Scope,
    uid: u32,
    method: &str,
    args: &Value,
    grant_binding: &[u8],
    visible: impl FnMut(&Event) -> anyhow::Result<bool>,
) -> Result<Value, &'static str> {
    let request = Request::parse(scope, method, args)?;
    let snapshot = db
        .is_autocommit()
        .then(|| db.unchecked_transaction())
        .transpose()
        .map_err(|e| failure(e.into()))?;
    let db = snapshot.as_deref().unwrap_or(db);
    let high = ceiling(db)?;
    let binding = serde_json::to_vec(&(
        1,
        scope,
        uid,
        method,
        request.session,
        request.query,
        request.limit,
        grant_binding,
    ))
    .map_err(|_| UNAVAILABLE)?;
    let now = crate::agents::now_ms();
    let mut position = match request.cursor {
        None => Position::start(now, high),
        Some(token) => cursor::open(token, &binding, now, high)?,
    };

    let mut data = json!({
        "items": [], "next_cursor": null,
        "coverage": {"sources": sources(), "known_gaps": null,
            "order": "ingest_or_reconstructed", "range": "authorized_scan"}
    });
    let bytes = PAGE_BYTES - MAX_CURSOR - serde_json::to_vec(&data).map_err(|_| UNAVAILABLE)?.len();
    let (items, more) =
        scan::page(db, scope, &request, &mut position, bytes, visible).map_err(failure)?;
    data["items"] = Value::Array(items);
    if more {
        data["next_cursor"] = Value::String(cursor::seal(&position, &binding)?);
    }
    Ok(data)
}

/// Preserve known projection kinds. An unfamiliar kind must not turn a
/// successfully decoded observation into a gap or an unsupported tool call.
fn classify(event: &Event) -> anyhow::Result<(&'static str, &str)> {
    let kind = event.kind.as_str();
    let (source, known) = match event.origin.as_str() {
        "primary" | "native_child" => ("native", kind == "message"),
        "run" if matches!(kind, "bridge.send" | "bridge_send" | "bridge_delivery") => {
            ("bridge", true)
        }
        "run" => (
            "run",
            matches!(
                kind,
                "run.notify"
                    | "run.finish"
                    | "task"
                    | "user"
                    | "assistant"
                    | "orchestrator"
                    | "notice"
                    | "risk"
                    | "question"
                    | "blocker"
                    | "finish"
                    | "pool_message"
            ),
        ),
        "pool" => (
            "pool",
            matches!(
                kind,
                "pool.post"
                    | "pool.state"
                    | "pool.vote"
                    | "input"
                    | "output"
                    | "message"
                    | "direct_message"
                    | "owner_message"
                    | "membership"
                    | "decision"
                    | "status"
            ),
        ),
        _ => anyhow::bail!("unrecognized archive origin"),
    };
    Ok((source, if known { kind } else { "unknown" }))
}

/// Materialize only a bounded UTF-8 part of a matched event. The byte
/// offset always addresses the unescaped text in the original event.
fn part(event: &Event, offset: usize, bytes: usize) -> anyhow::Result<(Value, usize)> {
    let (source, kind) = classify(event)?;
    let author = match event.actor.as_str() {
        "agent" | "owner" => Some(&event.actor),
        _ => None,
    };
    ensure!(event.text.is_char_boundary(offset), "invalid event offset");
    let end = event
        .text
        .floor_char_boundary((offset + bytes).min(event.text.len()));
    Ok((
        json!({
            "event_id": event.id, "session": event.session, "source": source, "kind": kind,
            "event_time_ms": event.at, "author": author, "text": &event.text[offset..end],
            "offset_bytes": offset, "more": end < event.text.len()
        }),
        end,
    ))
}
