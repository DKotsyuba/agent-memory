//! Private conversation archives and offline replay of synthetic fixtures.
//! No fixture metadata is accepted by the resident or confers live authority.

pub(crate) mod application;
mod archive;
mod archive_codec;
mod archive_plan;
mod archive_scan;
mod archive_stats;
mod archive_tiers;
mod archive_v1;
mod authority;
mod briefing;
mod browse;
mod budget;
mod client;
mod cold;
mod cold_cipher;
mod cold_replica;
mod collector;
mod correspondence;
mod cycle;
pub(crate) mod daily;
pub(crate) mod hook_dispatch;
mod hooks;
mod local_encoder;
mod local_index;
mod native;
pub(crate) mod owner;
mod policy;
pub(crate) mod promotion;
mod proposals;
mod recall;
mod restore;
mod review;
mod revocation;
mod semantic;
pub(crate) mod service;
mod sources;
mod storage;
mod timeline;
pub(crate) mod transport;

use std::io::{Read, Write};

use agent_memory_core::redact::{Redactor, safe_identifier};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Archive partition. Production callers must derive both fields from verified bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    pub workspace: String,
    pub principal: String,
}

/// One visible, redacted observation with its source time in Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    pub id: String,
    pub session: String,
    pub origin: String,
    pub actor: String,
    pub kind: String,
    pub at: i64,
    pub text: String,
}

/// Self-contained replay input. Origin and identity fields simulate trusted metadata.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    scope: Scope,
    rows: Vec<Value>,
    tool: String,
    query: Option<String>,
    session: Option<String>,
    as_of: Option<i64>,
    offset: Option<usize>,
    limit: Option<usize>,
    proposals: Option<Value>,
}

/// Keep secret-shaped values and control characters out of identifier fields.
fn valid(redactor: &Redactor, value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value.chars().any(char::is_control)
        && safe_identifier(redactor, value)
}

/// Check the fixture binding before inspecting any native payload.
fn observe(scope: &Scope, row: &Value) -> Option<Event> {
    if row.get("schema").is_some() {
        return correspondence::parse(scope, row);
    }
    if row.get("workspace")?.as_str()? != scope.workspace
        || row.get("principal")?.as_str()? != scope.principal
        || !row.get("bound")?.as_bool()?
        || row
            .get("maintenance")
            .is_some_and(|flag| flag.as_bool() != Some(false))
    {
        return None;
    }
    let origin = row.get("origin")?.as_str()?;
    if !matches!(origin, "primary" | "native_child" | "run") {
        return None;
    }
    let mut event = native::parse(
        row.get("host")?.as_str()?,
        row.get("payload")?,
        row.get("session")?.as_str()?,
        origin,
        row.get("id")?.as_str()?,
        row.get("at")?.as_i64()?,
    )?;
    if origin == "primary"
        && event.actor == "unknown"
        && let Some(kind @ ("message" | "decision")) =
            row.get("fixture_owner_kind").and_then(Value::as_str)
    {
        event.actor = "owner".into();
        event.kind = kind.into();
    }
    Some(event)
}

/// Load an isolated snapshot and discard raw input before serving any requests.
fn load(input: impl Read) -> Result<(Fixture, Vec<Event>, usize, Redactor)> {
    const MAX: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    input.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "fixture too large");
    let mut fixture: Fixture =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid replay fixture"))?;
    let redactor = Redactor::with_key(None)?;
    let scope = &fixture.scope;
    ensure!(
        valid(&redactor, &scope.workspace) && valid(&redactor, &scope.principal),
        "invalid fixture scope"
    );
    ensure!(fixture.rows.len() <= 10_000, "too many observations");
    let mut db = Connection::open_in_memory()?;
    archive::init(&db)?;
    let mut events = Vec::new();
    let mut mirrors = Vec::new();
    for row in &fixture.rows {
        if let Some(mut event) = observe(scope, row)
            && event.at >= 0
            && [
                &event.session,
                &event.id,
                &event.kind,
                &event.origin,
                &event.actor,
            ]
            .iter()
            .all(|v| valid(&redactor, v))
        {
            event.text = redactor.text(&event.text);
            if row.get("mirror_of").is_some_and(|v| !v.is_null()) {
                mirrors.push(event);
            } else {
                events.push(event);
            }
        }
    }
    let rows = std::mem::take(&mut fixture.rows).len();
    let end = i64::try_from(rows)?;
    let originals: std::collections::HashMap<_, _> = events
        .iter()
        .map(|event| (&event.id, &event.text))
        .collect();
    let matched = mirrors
        .iter()
        .filter(|event| originals.get(&event.id) == Some(&&event.text))
        .count();
    archive::ingest(&mut db, scope, "fixture", 0, end, &events)?;
    ensure!(
        archive::checkpoint(&db, scope, "fixture")? == end,
        "incomplete replay"
    );
    let saved = archive::read(&db, scope)?;
    Ok((fixture, saved, rows - events.len() - matched, redactor))
}

/// Run one bounded preview without opening a service store or contacting a model.
pub(crate) fn replay(input: impl Read, out: &mut impl Write) -> Result<()> {
    let (fixture, saved, skipped, redactor) = load(input)?;
    let result = if fixture.tool == "preview" {
        proposals::validate(
            &saved,
            fixture.proposals.as_ref().context("missing proposals")?,
        )?
    } else {
        recall::render(
            &saved,
            &fixture.tool,
            fixture.query.as_deref().unwrap_or_default(),
            fixture.session.as_deref(),
            fixture.as_of.unwrap_or(i64::MAX),
            fixture.offset.unwrap_or(0),
            fixture.limit.unwrap_or(10),
        )?
    };
    writeln!(
        out,
        "Replay · {} unique events · {} skipped observations",
        saved.len(),
        skipped
    )?;
    writeln!(out, "{}", redactor.text(&result).trim_end())?;
    Ok(())
}

/// Bind the MCP process to one immutable synthetic snapshot chosen at startup.
pub(crate) fn serve(path: &std::path::Path, structured: bool) -> Result<()> {
    let file = std::fs::File::open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "expected a regular fixture file"
    );
    let (_, events, skipped, redactor) = load(file)?;
    let handler = move |name: &str, args: Value| {
        let body = recall::render(
            &events,
            name,
            args["query"].as_str().unwrap_or_default(),
            args["session"].as_str(),
            args["as_of"].as_i64().unwrap_or(i64::MAX),
            usize::try_from(args["offset"].as_u64().unwrap_or(0))?,
            usize::try_from(args["limit"].as_u64().unwrap_or(10))?,
        )?;
        Ok(format!(
            "Replay · {skipped} skipped observations\n{}",
            redactor.text(&body)
        ))
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(agent_memory_mcp::replay::serve(handler, structured))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A relay must not duplicate or promote its source or bypass recipient checks.
    #[test]
    fn replay_scopes_and_deduplicates_before_retrieval() -> Result<()> {
        let endpoint = json!({"workspace":"a","grants":["p"],"binding":"g","address":"parent"});
        let original = json!({
            "schema":correspondence::SCHEMA,"trusted":true,"workspace":"a",
            "source":"run","channel":"bridge_send","session":"child","origin":"run",
            "store":"store","container":"execution","at":100,"event_id":"call",
            "sender":endpoint,"recipients":[endpoint],
            "input":{"address":"parent","message":"Failed test sk-1234567890","ignored":"RAW_PAYLOAD"}
        });
        let mut relay = original.clone();
        relay["mirror_of"] =
            json!({"source":"run","store":"store","container":"execution","event_id":"call"});
        relay["session"] = json!("parent");
        relay["at"] = json!(200);
        let mut denied = original.clone();
        denied["recipients"][0]["workspace"] = json!("b");
        denied["input"]["message"] = json!("FOREIGN");
        let fixture = json!({"scope":{"workspace":"a","principal":"p"},"rows":[relay,denied,original],
            "tool":"memory_transcript","session":"child"});
        let mut out = Vec::new();
        replay(fixture.to_string().as_bytes(), &mut out)?;
        let text = String::from_utf8(out)?;
        assert!(text.contains("1 unique events · 1 skipped observations"));
        assert!(text.contains("Failed test"));
        assert!(
            !["FOREIGN", "RAW_PAYLOAD", "sk-1234567890"]
                .iter()
                .any(|v| text.contains(v))
        );
        Ok(())
    }

    /// Reject scope switches, injected context and unbound activity before storage.
    #[test]
    fn native_turns_require_bound_workspace() -> Result<()> {
        let mut valid = json!({"workspace":"a","principal":"p","bound":true,
            "host":"codex","session":"root","origin":"primary","id":"turn-1","at":100,
            "payload":{"type":"response_item","payload":{"type":"message","role":"user",
                "content":[{"type":"input_text","text":"Keep local history"}]}}});
        let mut rows = vec![valid.clone()];
        for (field, value) in [
            ("workspace", json!("b")),
            ("principal", json!("q")),
            ("bound", json!(false)),
            ("maintenance", json!(true)),
        ] {
            let mut denied = valid.clone();
            denied[field] = value;
            rows.push(denied);
        }
        valid["payload"]["payload"]["content"][0]["text"] = json!("<bridge>FAKE</bridge>");
        rows.push(valid);
        let input =
            json!({"scope":{"workspace":"a","principal":"p"},"rows":rows,"tool":"memory_sessions"});
        let (_, events, skipped, _) = load(input.to_string().as_bytes())?;
        assert_eq!(skipped, 5);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor, "unknown");
        Ok(())
    }
}
