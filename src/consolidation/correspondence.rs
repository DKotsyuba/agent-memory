//! Admission of agent correspondence (Run, Bridge and Pool) into the archive.
//!
//! The caller reads its source through an authorized projection, redacts it
//! and hands this module one *normalized fixture* per observation. This
//! module never reads live data. It admits an observation only when trusted
//! metadata binds every endpoint to the caller's workspace and grants access
//! to the caller's principal. It keeps only the message fields of a known
//! schema and never copies raw tool input.
//!
//! # Normalized fixture schema (`agent-memory.correspondence.v1`)
//!
//! ```json
//! {
//!   "schema": "agent-memory.correspondence.v1",
//!   "trusted": true,
//!   "source": "run | bridge | pool",
//!   "channel": "bridge_send | notify_orchestrator | finish | pool_post | pool_state | pool_vote",
//!   "origin": "primary | native_child | run | pool",
//!   "workspace": "immutable workspace ID resolved at send time",
//!   "session": "conversation session the event belongs to",
//!   "store": "Run store, Bridge instance or Pool store",
//!   "container": "execution or pool ID (required for pool sources)",
//!   "event_id": "durable event, call or request ID within store and container",
//!   "at": 1765000000000,
//!   "sender": { "workspace": "...", "binding": "generation", "revoked": false,
//!               "grants": ["principal"], "actor": "owner | agent | unknown",
//!               "address": "optional route address" },
//!   "recipients": [ { "workspace": "...", "binding": "...", "grants": ["..."],
//!                     "address": "..." } ],
//!   "mixed": false,
//!   "consolidation": false,
//!   "mirror_of": { "source": "...", "store": "...", "container": "...", "event_id": "..." },
//!   "input": { }
//! }
//! ```
//!
//! `trusted` is set only by the trusted boundary that resolved the metadata.
//! `at` is UTC Unix milliseconds. `binding` is the Memory-issued binding
//! generation of the endpoint; `grants` lists principals currently allowed to
//! read that endpoint. `mixed` marks an observation whose provenance spans
//! workspaces or was lost; `consolidation` marks Memory's own traffic.
//! `mirror_of` names the original observation of a relayed copy, so the
//! copy receives the same event ID. Unknown top-level or endpoint fields are
//! rejected. `input` holds the typed per-channel fields:
//!
//! | channel | source | input |
//! |---|---|---|
//! | `bridge_send` | `run`, `bridge` | `{address, message}` or legacy `{recipient, body}` |
//! | `notify_orchestrator` | `run` | `{message, kind?: notice\|risk\|question\|blocker}` |
//! | `finish` | `run` | `{summary, status: done\|partial\|blocked\|failed}` |
//! | `pool_post` | `pool` | `{text}` |
//! | `pool_state` | `pool` | `{transition, subject?}` (textless) |
//! | `pool_vote` | `pool` | `{proposal, choice: yes\|no\|abstain, text?}` |
//!
//! Text marked `truncated` or `redacted` in `input`, text that is missing,
//! empty or larger than [`MAX_TEXT_BYTES`] yields no event, which the caller
//! records as a coverage gap. A `bridge_send` event records an attempted send;
//! no event states delivery.

use super::{Event, Scope};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Fixture schema version accepted by [`parse`].
pub(crate) const SCHEMA: &str = "agent-memory.correspondence.v1";

/// Largest admitted message text in bytes; larger text is a coverage gap.
pub(crate) const MAX_TEXT_BYTES: usize = 32 * 1024;

/// Largest admitted identifier (address, proposal, subject) in bytes.
const MAX_ID_BYTES: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    schema: String,
    trusted: bool,
    source: String,
    channel: String,
    origin: String,
    workspace: String,
    session: String,
    store: String,
    #[serde(default)]
    container: Option<String>,
    event_id: String,
    at: i64,
    sender: Endpoint,
    recipients: Vec<Endpoint>,
    #[serde(default)]
    mixed: bool,
    #[serde(default)]
    consolidation: bool,
    #[serde(default)]
    mirror_of: Option<MirrorRef>,
    input: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    workspace: String,
    binding: String,
    #[serde(default)]
    revoked: bool,
    grants: Vec<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    address: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MirrorRef {
    source: String,
    store: String,
    #[serde(default)]
    container: Option<String>,
    event_id: String,
}

/// Converts one trusted normalized fixture into an archive event.
///
/// Returns `None` when the fixture is untrusted, malformed, out of scope,
/// mixed, revoked, unauthorized for `scope.principal`, Memory's own traffic,
/// or carries no usable message; the caller records `None` as a gap without
/// keeping any part of the row.
pub(crate) fn parse(scope: &Scope, row: &Value) -> Option<Event> {
    let fx = Fixture::deserialize(row).ok()?;
    if fx.schema != SCHEMA || !fx.trusted || fx.mixed || fx.consolidation {
        return None;
    }
    if !admitted(scope, &fx) {
        return None;
    }
    let (kind, text) = extract(&fx)?;
    let actor = actor(&fx)?;
    let id = match &fx.mirror_of {
        Some(m) => {
            known_source(&m.source)?;
            event_id(
                &scope.workspace,
                &m.source,
                &m.store,
                m.container.as_deref(),
                &m.event_id,
            )?
        }
        None => event_id(
            &scope.workspace,
            &fx.source,
            &fx.store,
            fx.container.as_deref(),
            &fx.event_id,
        )?,
    };
    Some(Event {
        id,
        session: fx.session,
        origin: fx.origin,
        actor: actor.to_owned(),
        kind: kind.to_owned(),
        at: fx.at,
        text,
    })
}

/// Checks scope, bindings and grants before any content is looked at.
fn admitted(scope: &Scope, fx: &Fixture) -> bool {
    if scope.workspace.is_empty() || scope.principal.is_empty() {
        return false;
    }
    if fx.workspace != scope.workspace
        || fx.session.is_empty()
        || fx.store.is_empty()
        || fx.event_id.is_empty()
        || fx.at <= 0
        || fx.recipients.is_empty()
    {
        return false;
    }
    if !origin_fits(&fx.source, &fx.channel, &fx.origin) {
        return false;
    }
    if fx.source == "pool" && fx.container.as_deref().is_none_or(str::is_empty) {
        return false;
    }
    // Every endpoint must be bound to this workspace and readable by the
    // principal: one foreign or unauthorized endpoint denies the whole row.
    std::iter::once(&fx.sender)
        .chain(&fx.recipients)
        .all(|e| endpoint_ok(scope, e))
}

fn endpoint_ok(scope: &Scope, e: &Endpoint) -> bool {
    e.workspace == scope.workspace
        && !e.binding.is_empty()
        && !e.revoked
        && e.grants.contains(&scope.principal)
}

/// Accepts only source, channel and origin combinations the sources produce.
fn origin_fits(source: &str, channel: &str, origin: &str) -> bool {
    match (source, channel) {
        ("run", "bridge_send" | "notify_orchestrator" | "finish") => origin == "run",
        ("bridge", "bridge_send") => matches!(origin, "primary" | "native_child" | "run"),
        ("pool", "pool_post" | "pool_state" | "pool_vote") => origin == "pool",
        _ => false,
    }
}

fn known_source(source: &str) -> Option<()> {
    matches!(source, "run" | "bridge" | "pool").then_some(())
}

/// Resolves the actor from trusted sender metadata.
///
/// Run reports always come from an agent; any other claim denies the row.
fn actor(fx: &Fixture) -> Option<&'static str> {
    let claimed = match fx.sender.actor.as_deref() {
        None | Some("unknown") => "unknown",
        Some("agent") => "agent",
        Some("owner") => "owner",
        Some(_) => return None,
    };
    match fx.channel.as_str() {
        "notify_orchestrator" | "finish" => {
            matches!(claimed, "agent" | "unknown").then_some("agent")
        }
        _ => Some(claimed),
    }
}

/// Extracts the event kind and the sanitized text for the channel.
fn extract(fx: &Fixture) -> Option<(&'static str, String)> {
    let input = fx.input.as_object()?;
    if flag(input, "truncated") || flag(input, "redacted") {
        return None;
    }
    match fx.channel.as_str() {
        "bridge_send" => {
            let (address, message) = bridge_fields(input)?;
            // Validate the route before retaining any text: the typed address
            // must name the single bound recipient.
            let [recipient] = fx.recipients.as_slice() else {
                return None;
            };
            if recipient.address.as_deref() != Some(address) {
                return None;
            }
            Some(("bridge.send", message))
        }
        "notify_orchestrator" => {
            let level = match input.get("kind") {
                None | Some(Value::Null) => "notice",
                Some(v) => match v.as_str()? {
                    k @ ("notice" | "risk" | "question" | "blocker") => k,
                    _ => return None,
                },
            };
            let message = text(input, "message")?;
            Some(("run.notify", format!("[{level}] {message}")))
        }
        "finish" => {
            let status = match input.get("status")?.as_str()? {
                s @ ("done" | "partial" | "blocked" | "failed") => s,
                _ => return None,
            };
            let summary = text(input, "summary")?;
            Some(("run.finish", format!("[{status}] {summary}")))
        }
        "pool_post" => Some(("pool.post", text(input, "text")?)),
        "pool_state" => {
            let transition = match input.get("transition")?.as_str()? {
                t @ ("created" | "assigned" | "joined" | "left" | "leader_changed"
                | "acknowledged" | "failed" | "closed") => t,
                _ => return None,
            };
            let line = match optional_id(input, "subject")? {
                Some(subject) => format!("pool {transition}: {subject}"),
                None => format!("pool {transition}"),
            };
            Some(("pool.state", line))
        }
        "pool_vote" => {
            let proposal = ident(input.get("proposal")?.as_str()?)?;
            let choice = match input.get("choice")?.as_str()? {
                c @ ("yes" | "no" | "abstain") => c,
                _ => return None,
            };
            let mut line = format!("vote {choice} on {proposal}");
            match input.get("text") {
                None | Some(Value::Null) => {}
                Some(_) => {
                    let reason = text(input, "text")?;
                    line.push_str("\n\n");
                    line.push_str(&reason);
                }
            }
            Some(("pool.vote", line))
        }
        _ => None,
    }
}

/// Reads `{address, message}` or legacy `{recipient, body}`; both is ambiguous.
fn bridge_fields(input: &serde_json::Map<String, Value>) -> Option<(&str, String)> {
    let modern = input.contains_key("address") || input.contains_key("message");
    let legacy = input.contains_key("recipient") || input.contains_key("body");
    let (route, body) = match (modern, legacy) {
        (true, false) => ("address", "message"),
        (false, true) => ("recipient", "body"),
        _ => return None,
    };
    let address = ident(input.get(route)?.as_str()?)?;
    Some((address, text(input, body)?))
}

fn flag(input: &serde_json::Map<String, Value>, key: &str) -> bool {
    input.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Returns trimmed, nonempty text within [`MAX_TEXT_BYTES`].
fn text(input: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let value = input.get(key)?.as_str()?.trim();
    (!value.is_empty() && value.len() <= MAX_TEXT_BYTES).then(|| value.to_owned())
}

fn optional_id<'a>(
    input: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Option<Option<&'a str>> {
    match input.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => Some(Some(ident(v.as_str()?)?)),
    }
}

/// Accepts a short identifier of `[A-Za-z0-9._:@/-]`.
fn ident(value: &str) -> Option<&str> {
    let ok = !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:@/-".contains(&b));
    ok.then_some(value)
}

/// Derives a stable event ID from the original observation's coordinates.
///
/// Fields are length-prefixed so that no two coordinate tuples collide by
/// concatenation; a relayed copy naming its original gets the same ID.
fn event_id(
    workspace: &str,
    source: &str,
    store: &str,
    container: Option<&str>,
    event: &str,
) -> Option<String> {
    if store.is_empty() || event.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for part in [
        SCHEMA,
        workspace,
        source,
        store,
        container.unwrap_or(""),
        event,
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("corr:{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope() -> Scope {
        Scope {
            workspace: "ws-a".into(),
            principal: "alice".into(),
        }
    }

    fn endpoint(address: &str) -> Value {
        json!({"workspace": "ws-a", "binding": "g1", "grants": ["alice"], "address": address})
    }

    fn row(source: &str, channel: &str, origin: &str, input: Value) -> Value {
        json!({
            "schema": SCHEMA,
            "trusted": true,
            "source": source,
            "channel": channel,
            "origin": origin,
            "workspace": "ws-a",
            "session": "s1",
            "store": "store-1",
            "container": "c1",
            "event_id": "e1",
            "at": 1_765_000_000_000_i64,
            "sender": {"workspace": "ws-a", "binding": "g1", "grants": ["alice"], "actor": "agent"},
            "recipients": [endpoint("orchestrator")],
            "input": input,
        })
    }

    fn send() -> Value {
        row(
            "run",
            "bridge_send",
            "run",
            json!({"address": "orchestrator", "message": "test foo fails", "extra": {"raw": 1}}),
        )
    }

    #[test]
    fn tool_only_bridge_send_keeps_only_message() -> anyhow::Result<()> {
        let ev =
            parse(&scope(), &send()).ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_eq!(ev.kind, "bridge.send");
        assert_eq!(ev.text, "test foo fails");
        assert_eq!(ev.origin, "run");
        assert_eq!(ev.actor, "agent");
        assert_eq!(ev.session, "s1");
        assert!(ev.id.starts_with("corr:"));
        assert!(!ev.text.contains("raw") && !ev.text.contains("deliver"));
        Ok(())
    }

    #[test]
    fn legacy_bridge_fields_and_ambiguity() -> anyhow::Result<()> {
        let mut r = send();
        r["input"] = json!({"recipient": "orchestrator", "body": "legacy"});
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .text,
            "legacy"
        );
        r["input"] = json!({"address": "orchestrator", "body": "mixed"});
        assert!(parse(&scope(), &r).is_none());
        Ok(())
    }

    #[test]
    fn bridge_route_must_match_single_bound_recipient() {
        let mut r = send();
        r["input"]["address"] = json!("someone-else");
        assert!(parse(&scope(), &r).is_none());
        let mut r = send();
        r["recipients"] = json!([endpoint("orchestrator"), endpoint("orchestrator")]);
        assert!(parse(&scope(), &r).is_none());
    }

    #[test]
    fn untrusted_unknown_schema_or_fields_are_rejected() {
        let mut r = send();
        r["trusted"] = json!(false);
        assert!(parse(&scope(), &r).is_none());
        let mut r = send();
        r["schema"] = json!("v0");
        assert!(parse(&scope(), &r).is_none());
        let mut r = send();
        r["project_label"] = json!("ws-a");
        assert!(parse(&scope(), &r).is_none());
    }

    #[test]
    fn foreign_mixed_revoked_or_unauthorized_rows_are_denied() {
        let cases: [fn(&mut Value); 9] = [
            |r| r["workspace"] = json!("ws-b"),
            |r| r["sender"]["workspace"] = json!("ws-b"),
            |r| r["recipients"][0]["workspace"] = json!("ws-b"),
            |r| r["recipients"][0]["binding"] = json!(""),
            |r| r["recipients"][0]["revoked"] = json!(true),
            |r| r["sender"]["grants"] = json!(["bob"]),
            |r| r["mixed"] = json!(true),
            |r| r["consolidation"] = json!(true),
            |r| r["recipients"] = json!([]),
        ];
        for mutate in cases {
            let mut r = send();
            mutate(&mut r);
            assert!(parse(&scope(), &r).is_none(), "{r}");
        }
        let other = Scope {
            workspace: "ws-a".into(),
            principal: "bob".into(),
        };
        assert!(parse(&other, &send()).is_none());
    }

    #[test]
    fn gaps_for_truncated_redacted_empty_or_oversized_text() {
        for input in [
            json!({"address": "orchestrator", "message": "x", "truncated": true}),
            json!({"address": "orchestrator", "message": "x", "redacted": true}),
            json!({"address": "orchestrator", "message": "   "}),
            json!({"address": "orchestrator"}),
            json!({"address": "orchestrator", "message": "x".repeat(MAX_TEXT_BYTES + 1)}),
            json!("not an object"),
        ] {
            let mut r = send();
            r["input"] = input;
            assert!(parse(&scope(), &r).is_none());
        }
    }

    #[test]
    fn run_notify_and_finish_are_agent_reports() -> anyhow::Result<()> {
        let r = row(
            "run",
            "notify_orchestrator",
            "run",
            json!({"kind": "risk", "message": "disk low"}),
        );
        let ev = parse(&scope(), &r).ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_eq!(
            (ev.kind.as_str(), ev.text.as_str()),
            ("run.notify", "[risk] disk low")
        );
        assert_eq!(ev.actor, "agent");

        let r = row(
            "run",
            "finish",
            "run",
            json!({"status": "failed", "summary": "test foo fails"}),
        );
        let ev = parse(&scope(), &r).ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_eq!(ev.text, "[failed] test foo fails");

        let mut r = row(
            "run",
            "finish",
            "run",
            json!({"status": "delivered", "summary": "x"}),
        );
        assert!(parse(&scope(), &r).is_none());
        r["input"]["status"] = json!("done");
        r["sender"]["actor"] = json!("owner");
        assert!(parse(&scope(), &r).is_none());
        Ok(())
    }

    #[test]
    fn pool_post_state_and_textless_vote() -> anyhow::Result<()> {
        let ev = parse(
            &scope(),
            &row("pool", "pool_post", "pool", json!({"text": "plan A"})),
        )
        .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_eq!(
            (ev.kind.as_str(), ev.text.as_str()),
            ("pool.post", "plan A")
        );

        let r = row(
            "pool",
            "pool_state",
            "pool",
            json!({"transition": "joined", "subject": "seat-2"}),
        );
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .text,
            "pool joined: seat-2"
        );
        let r = row(
            "pool",
            "pool_state",
            "pool",
            json!({"transition": "closed"}),
        );
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .text,
            "pool closed"
        );
        let r = row(
            "pool",
            "pool_state",
            "pool",
            json!({"transition": "hacked"}),
        );
        assert!(parse(&scope(), &r).is_none());

        let r = row(
            "pool",
            "pool_vote",
            "pool",
            json!({"proposal": "p-7", "choice": "yes"}),
        );
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .text,
            "vote yes on p-7"
        );
        let r = row(
            "pool",
            "pool_vote",
            "pool",
            json!({"proposal": "p-7", "choice": "no", "text": "too risky"}),
        );
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .text,
            "vote no on p-7\n\ntoo risky"
        );
        let r = row(
            "pool",
            "pool_vote",
            "pool",
            json!({"proposal": "p 7\n", "choice": "yes"}),
        );
        assert!(parse(&scope(), &r).is_none());
        Ok(())
    }

    #[test]
    fn pool_requires_container_and_matching_origin() -> anyhow::Result<()> {
        let mut r = row("pool", "pool_post", "pool", json!({"text": "x"}));
        r.as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
            .remove("container");
        assert!(parse(&scope(), &r).is_none());
        let r = row("pool", "pool_post", "run", json!({"text": "x"}));
        assert!(parse(&scope(), &r).is_none());
        let r = row("run", "pool_post", "run", json!({"text": "x"}));
        assert!(parse(&scope(), &r).is_none());
        let r = row(
            "bridge",
            "finish",
            "primary",
            json!({"status": "done", "summary": "x"}),
        );
        assert!(parse(&scope(), &r).is_none());
        Ok(())
    }

    #[test]
    fn ids_are_stable_and_mirrors_share_the_original_id() -> anyhow::Result<()> {
        let a = parse(&scope(), &send()).ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        let b = parse(&scope(), &send()).ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_eq!(a.id, b.id);

        let mut relay = row(
            "bridge",
            "bridge_send",
            "native_child",
            json!({"address": "orchestrator", "message": "test foo fails"}),
        );
        relay["store"] = json!("bridge-1");
        relay["event_id"] = json!("pub/42");
        assert_ne!(
            parse(&scope(), &relay)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .id,
            a.id
        );
        relay["mirror_of"] =
            json!({"source": "run", "store": "store-1", "container": "c1", "event_id": "e1"});
        assert_eq!(
            parse(&scope(), &relay)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .id,
            a.id
        );
        relay["mirror_of"]["source"] = json!("native");
        assert!(parse(&scope(), &relay).is_none());

        let mut other = send();
        other["event_id"] = json!("e2");
        assert_ne!(
            parse(&scope(), &other)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .id,
            a.id
        );
        Ok(())
    }

    #[test]
    fn length_prefixing_prevents_concatenation_collisions() -> anyhow::Result<()> {
        let a = event_id("w", "run", "ab", Some("c"), "e")
            .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        let b = event_id("w", "run", "a", Some("bc"), "e")
            .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?;
        assert_ne!(a, b);
        Ok(())
    }

    #[test]
    fn unknown_actor_claims_are_rejected_and_owner_kept_for_pool() -> anyhow::Result<()> {
        let mut r = row("pool", "pool_post", "pool", json!({"text": "go"}));
        r["sender"]["actor"] = json!("owner");
        assert_eq!(
            parse(&scope(), &r)
                .ok_or_else(|| anyhow::anyhow!("missing fixture value"))?
                .actor,
            "owner"
        );
        r["sender"]["actor"] = json!("admin");
        assert!(parse(&scope(), &r).is_none());
        Ok(())
    }
}
