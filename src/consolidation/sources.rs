//! Adapts individual Run and Pool records into the correspondence schema.
//!
//! The caller supplies one independently resolved, trusted binding per record.
//! Bind it to a pinned Run execution or revision-fenced Pool history page, with
//! access checked for the observation and the current reader. A matching row ID
//! is a consistency check. It cannot authenticate the row or its enclosing page.
//!
//! Common binding fields are `workspace`, `principal`, `store`, `container`
//! (exact execution or pool ID), `session`, `event_id` (the wire coordinate),
//! `sender`, `recipients`, and `wire`. Endpoints use the correspondence
//! endpoint schema with Memory-issued generations, grants and optional
//! `revoked`, `actor` and `address` fields. The sender and every endpoint in
//! the authorized audience must belong to this workspace and grant this
//! principal access. Resolve the entire audience, including any direct target,
//! even if the service's history API returns an event to a wider audience.
//! `mixed` and `consolidation` mark exclusions. Optional `mirror_of` uses the
//! original correspondence coordinates (including any ID prefix below) and
//! requires independent evidence linking the same message and authorized route.
//!
//! | `wire.kind` | Additional trusted fields | Wire row and event identity |
//! |---|---|---|
//! | `bridge_send` | `tool`, the exact registered Bridge send name as spelled by this Run adapter | Raw Run `MessageView`, decimal `seq` (normalized as `call:` + seq) |
//! | `notify_orchestrator` | `attempt`, `request_id`, correlated with the authenticated worker callback and delivery | Authorized `worker_notifications` projection, `delivery_id` (normalized as `notice:` + ID) |
//! | `finish` | `attempt`, `agent_id` as projected, verified artifact `sha256`, worker verdict `status`, finish time `at` in UTC milliseconds | Complete inline Run `AnswerView` for the pinned execution, attempt ID (normalized as `finish:` + attempt) |
//! | `pool_history` | `author` (Pool author object), `recipient` and `audience` (matching the journal routing fields, null if absent) | Pool history `Event`, exact decimal ID or legacy integer cursor |
//! | `run_normalized`, `pool_normalized` | `route`, `at` (UTC Unix milliseconds), `event_kind` | Exact normalized history row, ID prefixed with `normalized:` |
//!
//! For normalized history, the operator pins the SHA-256 of the entire compact
//! JSON row with recursively sorted keys in the enrolled projection stream.
//! The row has exactly `session`, `title`, `id`, `at`, `actor`, `kind`,
//! and `text`. The binding's session, event ID, sender actor, time, and event
//! kind must match. The trusted route is `run:<store>:<execution>` or
//! `pool:<store>:<pool>`, with colon-free store and container IDs. Resolve
//! distinct recipient addresses for the entire authorized audience. The
//! adapter discards the title, excludes owners and mirrors, and retains only
//! non-owner evidence. The archive redacts the message text before storage.
//!
//! The Run kind `bridge_delivery` records a verified Bridge delivery from a
//! Run execution (the container) into a primary native session (the row
//! session). It keeps origin `run` and requires actor `agent` and exactly one
//! recipient, the canonical Dobi address of that session:
//! `dobi/codex/codex-agent-codex/<session>` or
//! `dobi/claude-code/claude-agent-claude/<session>`. The session must be enrolled
//! as a primary native stream in the current policy, both when the archive
//! admits the row ([`project_enrolled`]) and when it is read. `project`
//! knows no enrollment and therefore rejects every delivery.
//!
//! Bind Bridge recipients to their exact canonical addresses. Resolve finish
//! metadata from the observed immutable finish receipt and the matching verified
//! sealed answer. The public Run status and the existence of an answer alone
//! cannot establish a worker finish. Author and route fields in a Pool row
//! serve only as checks against the binding, and its notification list is
//! independent of the authorized read audience. Missing times, partial
//! records, and unsupported wire variants yield coverage gaps.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Event, Scope, correspondence};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    workspace: String,
    principal: String,
    store: String,
    container: String,
    session: String,
    event_id: String,
    sender: Endpoint,
    recipients: Vec<Endpoint>,
    wire: Wire,
    #[serde(default)]
    mixed: bool,
    #[serde(default)]
    consolidation: bool,
    mirror_of: Option<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    workspace: String,
    binding: String,
    grants: Vec<String>,
    #[serde(default)]
    revoked: bool,
    actor: Option<String>,
    address: Option<String>,
}

impl Endpoint {
    fn permits(&self, scope: &Scope) -> bool {
        self.workspace == scope.workspace
            && !self.revoked
            && !self.binding.is_empty()
            && self.grants.contains(&scope.principal)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wire {
    BridgeSend {
        tool: String,
    },
    NotifyOrchestrator {
        attempt: String,
        request_id: String,
    },
    Finish {
        attempt: String,
        agent_id: String,
        sha256: String,
        status: String,
        at: i64,
    },
    PoolHistory {
        author: PoolAuthor,
        recipient: Option<String>,
        audience: Option<Vec<String>>,
    },
    RunNormalized(HistoryBinding),
    PoolNormalized(HistoryBinding),
}

/// Trusted metadata specific to an operator-pinned normalized row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryBinding {
    route: String,
    at: i64,
    event_kind: String,
}

pub(super) const NORMALIZED_PREFIX: &str = "normalized:";

/// Normalized Run kind for a verified Bridge delivery into a primary session.
pub(super) const BRIDGE_DELIVERY: &str = "bridge_delivery";

/// Canonical Dobi Bridge address prefixes of the supported primary harnesses.
const DELIVERY_ADDRESSES: [&str; 2] = [
    "dobi/codex/codex-agent-codex/",
    "dobi/claude-code/claude-agent-claude/",
];

/// Admit a normalized event's audience. A `bridge_delivery` must be a Run
/// agent event addressed only to its own session's canonical Dobi address,
/// and `enrolled_primary` must report that session as a currently enrolled
/// primary native stream. Other kinds are unaffected.
pub(super) fn delivery_admitted<'a>(
    event: &Event,
    addresses: impl IntoIterator<Item = Option<&'a str>>,
    enrolled_primary: impl FnOnce(&str) -> bool,
) -> bool {
    if event.kind != BRIDGE_DELIVERY {
        return true;
    }
    let mut addresses = addresses.into_iter();
    let (Some(Some(address)), None) = (addresses.next(), addresses.next()) else {
        return false;
    };
    let session = event.session.as_str();
    event.origin == "run"
        && event.actor == "agent"
        && history_identifier(session)
        // Canonical addresses escape these characters, so exact equality
        // below would not hold for them.
        && !session.contains(['/', '%'])
        && !session.chars().any(char::is_whitespace)
        && DELIVERY_ADDRESSES
            .iter()
            .any(|prefix| address.strip_prefix(prefix) == Some(session))
        && enrolled_primary(session)
}

impl HistoryBinding {
    /// Validate the journal namespace and event metadata at ingest and read time.
    pub(super) fn matches(&self, store: &str, container: &str, event: &Event) -> bool {
        let valid_kind = match event.origin.as_str() {
            "run" => matches!(
                event.kind.as_str(),
                "task"
                    | "user"
                    | "assistant"
                    | "orchestrator"
                    | "bridge_send"
                    | "notice"
                    | "risk"
                    | "question"
                    | "blocker"
                    | "finish"
                    | "pool_message"
                    | "bridge_delivery"
            ),
            "pool" => matches!(
                event.kind.as_str(),
                "input"
                    | "output"
                    | "message"
                    | "direct_message"
                    | "owner_message"
                    | "membership"
                    | "decision"
                    | "status"
            ),
            _ => false,
        };
        valid_kind
            && self.event_kind == event.kind
            && self.at == event.at
            && self.at > 0
            && chrono::DateTime::from_timestamp_millis(self.at).is_some()
            && matches!(event.actor.as_str(), "agent" | "unknown")
            && history_identifier(store)
            && history_identifier(container)
            && self
                .route
                .split(':')
                .eq([event.origin.as_str(), store, container])
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRow<'a> {
    session: &'a str,
    #[serde(rename = "title")]
    _title: &'a str,
    id: &'a str,
    at: i64,
    actor: &'a str,
    kind: &'a str,
    text: &'a str,
}

#[derive(Deserialize)]
struct RunCall<'a> {
    seq: i64,
    at: f64,
    role: &'a str,
    name: &'a str,
    content: &'a str,
    content_complete: bool,
    omitted_bytes: Option<usize>,
    partial_before: Option<bool>,
    partial_after: Option<bool>,
    first_seq: Option<i64>,
    last_seq: Option<i64>,
}

#[derive(Deserialize)]
struct Notification<'a> {
    agent_id: &'a str,
    attempt_id: &'a str,
    request_id: &'a str,
    delivery_id: &'a str,
    kind: &'a str,
    message: &'a str,
    created_at: f64,
}

#[derive(Deserialize)]
struct Answer<'a> {
    agent_id: &'a str,
    run_id: Option<&'a str>,
    status: &'a str,
    kind: &'a str,
    available: bool,
    inline_complete: bool,
    proof_version: u32,
    size_bytes: usize,
    sha256: &'a str,
    content: &'a str,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "member_id", rename_all = "snake_case")]
enum PoolAuthor {
    Leader,
    Member(String),
    Service,
}

#[derive(Deserialize)]
struct PoolRow<'a> {
    event_id: u64,
    event_id_exact: Option<&'a str>,
    revision: u64,
    recorded_at_ms: i64,
    kind: &'a str,
    author: PoolAuthor,
    body: &'a str,
    recipient: Option<&'a str>,
    audience: Option<Vec<&'a str>>,
    message_event_id: Option<&'a str>,
    part_index: Option<u64>,
    part_count: Option<u64>,
}

/// Project a trusted, externally bound wire record into the archive path.
/// The service must match the policy pin first and redact before persistence.
/// Without enrollment knowledge this rejects every `bridge_delivery` row; the
/// archive ingest path uses [`project_enrolled`] instead.
#[cfg(test)]
pub(crate) fn project(scope: &Scope, binding: &Value, row: &Value) -> Option<Event> {
    project_enrolled(scope, binding, row, |_| false)
}

/// Project a verified wire record, and admits a `bridge_delivery` row only when
/// `enrolled_primary` reports its target session as a primary native stream
/// enrolled in the same current policy that holds the row's pin.
pub(crate) fn project_enrolled(
    scope: &Scope,
    binding: &Value,
    row: &Value,
    enrolled_primary: impl FnOnce(&str) -> bool,
) -> Option<Event> {
    let binding = Binding::deserialize(binding).ok()?;
    if binding.workspace != scope.workspace
        || binding.principal != scope.principal
        || binding.container.is_empty()
        || binding.event_id.is_empty()
        || binding.mixed
        || binding.consolidation
        || binding.recipients.is_empty()
        || !std::iter::once(&binding.sender)
            .chain(&binding.recipients)
            .all(|endpoint| endpoint.permits(scope))
        || unavailable(row)
    {
        return None;
    }
    let (source, channel, event_id, at, input) = match &binding.wire {
        Wire::BridgeSend { tool } => bridge(&binding, row, tool)?,
        Wire::NotifyOrchestrator {
            attempt,
            request_id,
        } => notification(&binding, row, attempt, request_id)?,
        Wire::Finish {
            attempt,
            agent_id,
            sha256,
            status,
            at,
        } => {
            let input = finish(&binding, row, attempt, agent_id, sha256, status)?;
            ("run", "finish", format!("finish:{attempt}"), *at, input)
        }
        Wire::PoolHistory {
            author,
            recipient,
            audience,
        } => pool(
            &binding,
            row,
            author,
            recipient.as_deref(),
            audience.as_deref(),
        )?,
        Wire::RunNormalized(history) => {
            return normalized(&binding, row, "run", history, enrolled_primary);
        }
        Wire::PoolNormalized(history) => {
            return normalized(&binding, row, "pool", history, enrolled_primary);
        }
    };
    correspondence::parse(
        scope,
        &json!({
            "schema": correspondence::SCHEMA, "trusted": true,
            "source": source, "channel": channel, "origin": source,
            "workspace": binding.workspace, "session": binding.session,
            "store": binding.store, "container": binding.container,
            "event_id": event_id, "at": at, "sender": binding.sender,
            "recipients": binding.recipients, "mirror_of": binding.mirror_of,
            "input": input
        }),
    )
}

fn normalized(
    binding: &Binding,
    row: &Value,
    source: &str,
    history: &HistoryBinding,
    enrolled_primary: impl FnOnce(&str) -> bool,
) -> Option<Event> {
    let row = HistoryRow::deserialize(row).ok()?;
    let text = row.text.trim();
    if binding.mirror_of.is_some()
        || binding.sender.actor.as_deref() != Some(row.actor)
        || !history_identifier(&binding.workspace)
        || !history_identifier(&binding.principal)
        || !history_identifier(&binding.sender.binding)
        || binding
            .recipients
            .iter()
            .any(|e| !history_identifier(&e.binding))
        || !normalized_audience(binding.recipients.iter().map(|e| e.address.as_deref()))
        || !history_identifier(row.session)
        || row.session != binding.session
        || !history_identifier(row.id)
        || row.id != binding.event_id
        || text.is_empty()
        || row.text.len() > correspondence::MAX_TEXT_BYTES
    {
        return None;
    }
    let event = Event {
        id: projection_id(
            &binding.workspace,
            source,
            &binding.store,
            &binding.container,
            &format!("{NORMALIZED_PREFIX}{}", row.id),
        ),
        session: row.session.to_owned(),
        origin: source.to_owned(),
        actor: row.actor.to_owned(),
        kind: row.kind.to_owned(),
        at: row.at,
        text: text.to_owned(),
    };
    let addresses = binding.recipients.iter().map(|e| e.address.as_deref());
    (history.matches(&binding.store, &binding.container, &event)
        && delivery_admitted(&event, addresses, enrolled_primary))
    .then_some(event)
}

/// Check that every endpoint in the trusted audience has a distinct route.
pub(super) fn normalized_audience<'a>(addresses: impl Iterator<Item = Option<&'a str>>) -> bool {
    let mut seen = HashSet::new();
    for address in addresses {
        if !address.is_some_and(|value| history_identifier(value) && seen.insert(value)) {
            return false;
        }
    }
    !seen.is_empty()
}

fn history_identifier(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

/// Derive an archive ID from the same coordinates used by correspondence.
pub(super) fn projection_id(
    workspace: &str,
    source: &str,
    store: &str,
    container: &str,
    event_id: &str,
) -> String {
    let mut hash = Sha256::new();
    for field in [
        correspondence::SCHEMA,
        workspace,
        source,
        store,
        container,
        event_id,
    ] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let bytes = hash.finalize();
    let hex: String = bytes[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("corr:{hex}")
}

fn unavailable(value: &Value) -> bool {
    ["redacted", "truncated"].iter().any(|field| {
        value
            .get(field)
            .is_some_and(|flag| flag.as_bool() != Some(false))
    })
}

fn milliseconds(seconds: f64) -> Option<i64> {
    let ms = (seconds * 1_000.0).round();
    (ms > 0.0 && ms < i64::MAX as f64).then_some(ms as i64)
}

type Projection = (&'static str, &'static str, String, i64, Value);

fn bridge(binding: &Binding, row: &Value, tool: &str) -> Option<Projection> {
    let call = RunCall::deserialize(row).ok()?;
    if call.role != "tool_call"
        || tool.is_empty()
        || call.name != tool
        || call.seq <= 0
        || call.seq.to_string() != binding.event_id
        || !call.content_complete
        || call.omitted_bytes.unwrap_or_default() != 0
        || call.partial_before.is_some()
        || call.partial_after.is_some()
        || call.first_seq.is_some()
        || call.last_seq.is_some()
        || call.content.len() > 64 * 1024
        || binding.sender.actor.as_deref() == Some("owner")
    {
        return None;
    }
    // Deserialize the original JSON so duplicate fields and aliases are rejected.
    let args: BridgeArgs = serde_json::from_str(call.content).ok()?;
    if args.redacted || args.truncated {
        return None;
    }
    Some((
        "run",
        "bridge_send",
        format!("call:{}", call.seq),
        milliseconds(call.at)?,
        json!({"address": args.recipient.canonical(), "message": args.body}),
    ))
}

#[derive(Deserialize)]
struct BridgeArgs {
    #[serde(alias = "address")]
    recipient: BridgeRecipient,
    #[serde(alias = "message")]
    body: String,
    #[serde(default)]
    redacted: bool,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BridgeRecipient {
    Canonical(String),
    Structured(StructuredRecipient),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredRecipient {
    host_id: String,
    harness: String,
    native_store_namespace: String,
    native_session_id: String,
}

impl BridgeRecipient {
    fn canonical(&self) -> String {
        match self {
            Self::Canonical(value) => value.clone(),
            Self::Structured(value) => [
                &value.host_id,
                &value.harness,
                &value.native_store_namespace,
                &value.native_session_id,
            ]
            .map(|part| part.replace('%', "%25").replace('/', "%2F"))
            .join("/"),
        }
    }
}

fn notification(
    binding: &Binding,
    row: &Value,
    attempt: &str,
    request_id: &str,
) -> Option<Projection> {
    let notice = Notification::deserialize(row).ok()?;
    if attempt.is_empty()
        || request_id.is_empty()
        || notice.agent_id != binding.container
        || notice.attempt_id != attempt
        || notice.request_id != request_id
        || notice.delivery_id != binding.event_id
    {
        return None;
    }
    Some((
        "run",
        "notify_orchestrator",
        format!("notice:{}", notice.delivery_id),
        milliseconds(notice.created_at)?,
        json!({"kind": notice.kind, "message": notice.message}),
    ))
}

fn finish(
    binding: &Binding,
    row: &Value,
    attempt: &str,
    agent_id: &str,
    digest: &str,
    status: &str,
) -> Option<Value> {
    let answer = Answer::deserialize(row).ok()?;
    if attempt.is_empty()
        || binding.event_id != attempt
        || agent_id.is_empty()
        || answer.agent_id != agent_id
        || answer.run_id.is_some_and(|id| id != binding.container)
        || !matches!(
            answer.status,
            "succeeded" | "failed" | "cancelled" | "timed_out"
        )
        || answer.kind != "agent_answer"
        || !answer.available
        || !answer.inline_complete
        || answer.proof_version != 2
        || answer.size_bytes != answer.content.len()
        || answer.size_bytes > correspondence::MAX_TEXT_BYTES
        || answer.sha256 != digest
        || format!("{:x}", Sha256::digest(answer.content.as_bytes())) != digest
    {
        return None;
    }
    Some(json!({"status": status, "summary": answer.content}))
}

fn pool(
    binding: &Binding,
    row: &Value,
    author: &PoolAuthor,
    recipient: Option<&str>,
    audience: Option<&[String]>,
) -> Option<Projection> {
    let row = PoolRow::deserialize(row).ok()?;
    let id = row.event_id.to_string();
    let audience_matches = match (row.audience.as_deref(), audience) {
        (None, None) => true,
        (Some(actual), Some(expected)) => actual
            .iter()
            .copied()
            .eq(expected.iter().map(String::as_str)),
        _ => false,
    };
    if row.event_id == 0
        || row.revision == 0
        || row.event_id_exact.is_some_and(|exact| exact != id)
        || binding.event_id != id
        || &row.author != author
        || row.recipient != recipient
        || !audience_matches
        || row.message_event_id.is_some()
        || row.part_index.is_some()
        || row.part_count.is_some()
        || recipient.is_some_and(|target| {
            target.is_empty()
                || !binding
                    .recipients
                    .iter()
                    .any(|endpoint| endpoint.address.as_deref() == Some(target))
        })
        || audience.into_iter().flatten().any(|target| {
            target.is_empty()
                || !binding
                    .recipients
                    .iter()
                    .any(|endpoint| endpoint.address.as_ref() == Some(target))
        })
        || matches!(binding.sender.actor.as_deref(), Some("owner")) && *author != PoolAuthor::Leader
    {
        return None;
    }
    let (channel, input) = match row.kind {
        "direct_message" if recipient.is_none() => return None,
        "owner_message" if binding.recipients.len() != 1 || recipient.is_some() => return None,
        "message"
        | "direct_message"
        | "owner_message"
        | "proposal_opened"
        | "proposal_superseded"
        | "vote_check"
        | "pool_completed" => ("pool_post", json!({"text": row.body})),
        "vote_recorded" | "proposal_accepted" => vote(row.body)?,
        kind => (
            "pool_state",
            json!({"transition": pool_transition(kind)?, "subject": recipient}),
        ),
    };
    Some(("pool", channel, id, row.recorded_at_ms, input))
}

fn pool_transition(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "pool_created" => "created",
        "member_added" | "assignment_changed" => "assigned",
        "member_joined" | "seat_joined" => "joined",
        "member_removed" => "left",
        "delivery_failed" | "seats_add_refused" | "seats_add_expired" | "seats_join_expired" => {
            "failed"
        }
        "pool_closed" => "closed",
        _ => return None,
    })
}

fn vote(body: &str) -> Option<(&'static str, Value)> {
    // Pool's journal records votes as "Proposal <id>: <Choice>.\n<evidence>".
    // Preserve withdrawals as posts because the normalized vote schema has no
    // withdrawal choice.
    let (line, evidence) = body.split_once('\n')?;
    let (proposal, verdict) = line.strip_prefix("Proposal ")?.split_once(": ")?;
    let choice = match verdict {
        "Ready." => "yes",
        "Block." => "no",
        "Revoke." => return Some(("pool_post", json!({"text": body}))),
        _ => return None,
    };
    let text = (!evidence.trim().is_empty()).then_some(evidence);
    Some((
        "pool_vote",
        json!({"proposal": proposal, "choice": choice, "text": text}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};

    const ROUTE: &str = "host/codex/store/parent";
    const TOOL: &str = "agent_bridge/bridge_send";

    fn scope() -> Scope {
        Scope {
            workspace: "workspace".into(),
            principal: "reader".into(),
        }
    }

    fn binding(event_id: &str, wire: Value) -> Value {
        json!({
            "workspace": "workspace", "principal": "reader", "store": "store",
            "container": "execution", "session": "worker", "event_id": event_id, "wire": wire,
            "sender": {"workspace": "workspace", "binding": "g1", "grants": ["reader"], "actor": "agent"},
            "recipients": [
                {"workspace": "workspace", "binding": "g2", "grants": ["reader"], "address": ROUTE}
            ]
        })
    }

    fn bridge_fixture() -> (Value, Value) {
        (
            binding("17", json!({"kind": "bridge_send", "tool": TOOL})),
            json!({
                "seq": 17, "role": "tool_call", "name": TOOL, "at": 1765000000.125,
                "content_complete": true, "raw_ref": "opaque-call-id",
                "content": json!({"address": ROUTE, "message": "Test failed", "request_id": "retry"}).to_string(),
                "actor": "owner", "workspace": "untrusted-hint"
            }),
        )
    }

    fn history_fixture(source: &str, kind: &str) -> (Value, Value) {
        let at = 1_765_000_000_125_i64;
        (
            binding(
                "17",
                json!({
                    "kind": format!("{source}_normalized"), "route": format!("{source}:store:execution"),
                    "at": at, "event_kind": kind
                }),
            ),
            json!({
                "session": "worker", "title": "Discarded title", "id": "17", "at": at,
                "actor": "agent", "kind": kind, "text": "Test failed"
            }),
        )
    }

    #[test]
    fn normalized_history_keeps_non_owner_evidence_in_source_namespaces() -> Result<()> {
        let (run_binding, run_row) = history_fixture("run", "finish");
        let run = project(&scope(), &run_binding, &run_row).context("Run history")?;
        let (mut pool_binding, mut pool_row) = history_fixture("pool", "decision");
        pool_binding["sender"]["actor"] = json!("unknown");
        pool_row["actor"] = json!("unknown");
        let pool = project(&scope(), &pool_binding, &pool_row).context("Pool history")?;
        assert_eq!((run.origin.as_str(), run.kind.as_str()), ("run", "finish"));
        assert_eq!(
            (pool.origin.as_str(), pool.kind.as_str()),
            ("pool", "decision")
        );
        assert_eq!(
            (run.actor.as_str(), pool.actor.as_str()),
            ("agent", "unknown")
        );
        assert_eq!(pool.text, "Test failed");
        assert_ne!(run.id, pool.id);

        let (bridge_binding, bridge_row) = bridge_fixture();
        let bridge = project(&scope(), &bridge_binding, &bridge_row).context("Bridge call")?;
        assert_ne!(run.id, bridge.id);
        Ok(())
    }

    #[test]
    fn normalized_history_rejects_unbound_fields_and_audience() {
        let (binding, row) = history_fixture("run", "user");
        for (field, value) in [
            ("session", json!("foreign")),
            ("id", json!(17)),
            ("id", json!("18")),
            ("at", json!(1_765_000_000_126_i64)),
            ("actor", json!("unknown")),
            ("kind", json!("assistant")),
            ("text", json!(" ")),
            (
                "text",
                json!("x".repeat(correspondence::MAX_TEXT_BYTES + 1)),
            ),
            ("title", Value::Null),
            ("origin", json!("primary")),
            ("trusted", json!(true)),
        ] {
            let mut denied = row.clone();
            denied[field] = value;
            assert!(project(&scope(), &binding, &denied).is_none(), "{field}");
        }

        let denied_bindings: [fn(&mut Value); 10] = [
            |b| b["wire"]["route"] = json!("pool:store:execution"),
            |b| b["wire"]["route"] = json!("run:foreign:execution"),
            |b| b["wire"]["route"] = json!("run:store:foreign"),
            |b| b["principal"] = json!("other-reader"),
            |b| b["recipients"][0]["workspace"] = json!("foreign"),
            |b| b["recipients"][0]["address"] = Value::Null,
            |b| b["recipients"][0]["grants"] = json!(["other-reader"]),
            |b| b["mixed"] = json!(true),
            |b| b["consolidation"] = json!(true),
            |b| b["mirror_of"] = json!({"source": "run", "store": "store", "event_id": "17"}),
        ];
        for mutate in denied_bindings {
            let mut denied = binding.clone();
            mutate(&mut denied);
            assert!(project(&scope(), &denied, &row).is_none());
        }

        let mut duplicate = binding.clone();
        let recipient = &binding["recipients"][0];
        duplicate["recipients"] = json!([recipient, recipient]);
        assert!(project(&scope(), &duplicate, &row).is_none());
        let (mut owner, mut decision) = history_fixture("pool", "owner_message");
        owner["sender"]["actor"] = json!("owner");
        decision["actor"] = json!("owner");
        assert!(project(&scope(), &owner, &decision).is_none());

        let (wrong_kind, decision) = history_fixture("run", "decision");
        assert!(project(&scope(), &wrong_kind, &decision).is_none());
    }

    fn delivery_fixture(address: &str) -> (Value, Value) {
        let (mut binding, mut row) = history_fixture("run", BRIDGE_DELIVERY);
        binding["session"] = json!("primary");
        binding["recipients"][0]["address"] = json!(address);
        row["session"] = json!("primary");
        (binding, row)
    }

    #[test]
    fn bridge_delivery_requires_enrolled_primary_target_and_exact_address() -> Result<()> {
        let enrolled = |session: &str| session == "primary";
        for address in [
            "dobi/codex/codex-agent-codex/primary",
            "dobi/claude-code/claude-agent-claude/primary",
        ] {
            let (binding, row) = delivery_fixture(address);
            let event = project_enrolled(&scope(), &binding, &row, enrolled)
                .context("enrolled delivery")?;
            assert_eq!(
                (event.origin.as_str(), event.actor.as_str()),
                ("run", "agent")
            );
            assert_eq!(
                (event.session.as_str(), event.kind.as_str()),
                ("primary", BRIDGE_DELIVERY)
            );
            // Without enrollment knowledge every delivery fails closed.
            assert!(project(&scope(), &binding, &row).is_none());
            assert!(project_enrolled(&scope(), &binding, &row, |_| false).is_none());
        }

        let (binding, row) = delivery_fixture("dobi/codex/codex-agent-codex/primary");
        for address in [
            "dobi/codex/codex-agent-codex/other",
            "dobi/codex/codex-agent-codex/primary/",
            "host/codex/codex-agent-codex/primary",
            "dobi/claude/claude-agent-codex/primary",
            "dobi/codex/codex-agent-codex/",
        ] {
            let mut denied = binding.clone();
            denied["recipients"][0]["address"] = json!(address);
            assert!(
                project_enrolled(&scope(), &denied, &row, enrolled).is_none(),
                "{address}"
            );
        }
        let mut two = binding.clone();
        let second = json!({
            "workspace": "workspace", "binding": "g3", "grants": ["reader"],
            "address": "dobi/claude-code/claude-agent-claude/primary"
        });
        two["recipients"]
            .as_array_mut()
            .context("recipients")?
            .push(second);
        assert!(project_enrolled(&scope(), &two, &row, enrolled).is_none());

        let (mut unknown, mut unknown_row) = (binding.clone(), row.clone());
        unknown["sender"]["actor"] = json!("unknown");
        unknown_row["actor"] = json!("unknown");
        assert!(project_enrolled(&scope(), &unknown, &unknown_row, enrolled).is_none());
        let (mut owner, mut owner_row) = (binding.clone(), row.clone());
        owner["sender"]["actor"] = json!("owner");
        owner_row["actor"] = json!("owner");
        assert!(project_enrolled(&scope(), &owner, &owner_row, |_| true).is_none());

        let mut foreign = binding.clone();
        foreign["recipients"][0]["workspace"] = json!("foreign");
        assert!(project_enrolled(&scope(), &foreign, &row, enrolled).is_none());

        for session in ["prim%2Fary", "prim ary"] {
            let (mut denied, mut denied_row) =
                delivery_fixture(&format!("dobi/codex/codex-agent-codex/{session}"));
            denied["session"] = json!(session);
            denied_row["session"] = json!(session);
            assert!(project_enrolled(&scope(), &denied, &denied_row, |_| true).is_none());
        }

        let (mut pool, mut pool_row) = history_fixture("pool", BRIDGE_DELIVERY);
        pool["recipients"][0]["address"] = json!("dobi/codex/codex-agent-codex/worker");
        pool_row["session"] = json!("worker");
        assert!(project_enrolled(&scope(), &pool, &pool_row, |_| true).is_none());
        Ok(())
    }

    #[test]
    fn bridge_call_and_relay_use_granted_route_and_original_identity() -> Result<()> {
        let (mut binding, mut row) = bridge_fixture();
        let event = project(&scope(), &binding, &row).context("bridge event")?;
        assert_eq!(
            (event.kind.as_str(), event.text.as_str()),
            ("bridge.send", "Test failed")
        );
        assert_eq!(event.at, 1_765_000_000_125);
        assert_eq!(event.actor, "agent");

        binding["mirror_of"] = json!({
            "source": "run", "store": "store", "container": "execution", "event_id": "call:17"
        });
        binding["session"] = json!("parent");
        binding["event_id"] = json!("22");
        row["seq"] = json!(22);
        let relay = project(&scope(), &binding, &row).context("relay event")?;
        assert_eq!(relay.id, event.id);
        assert_eq!(relay.session, "parent");
        assert_eq!(relay.actor, "agent");
        Ok(())
    }

    #[test]
    fn rejects_scope_route_and_tool_substitution() {
        let (binding, row) = bridge_fixture();
        let denied_bindings: [fn(&mut Value); 8] = [
            |b| b["workspace"] = json!("foreign"),
            |b| b["principal"] = json!("ungranted"),
            |b| b["sender"]["revoked"] = json!(true),
            |b| b["recipients"][0]["workspace"] = json!("foreign"),
            |b| b["recipients"][0]["grants"] = json!(["someone-else"]),
            |b| b["recipients"][0]["address"] = json!("host/codex/store/other"),
            |b| b["mixed"] = json!(true),
            |b| b["consolidation"] = json!(true),
        ];
        for mutate in denied_bindings {
            let mut denied = binding.clone();
            mutate(&mut denied);
            assert!(project(&scope(), &denied, &row).is_none());
        }
        let denied_rows: [fn(&mut Value); 6] = [
            |r| r["name"] = json!("impostor/bridge_send"),
            |r| r["role"] = json!("tool_result"),
            |r| r["seq"] = json!(18),
            |r| r["content_complete"] = json!(false),
            |r| r["first_seq"] = json!(17),
            |r| {
                r["content"] = json!(format!(
                    r#"{{"address":"{ROUTE}","address":"{ROUTE}","message":"duplicate"}}"#
                ))
            },
        ];
        for mutate in denied_rows {
            let mut denied = row.clone();
            mutate(&mut denied);
            assert!(project(&scope(), &binding, &denied).is_none());
        }
    }

    #[test]
    fn notification_requires_exact_attempt_request_and_delivery() -> Result<()> {
        let binding = binding(
            "ntf_one",
            json!({"kind": "notify_orchestrator", "attempt": "a1", "request_id": "req"}),
        );
        let row = json!({
            "agent_id": "execution", "attempt_id": "a1", "delivery_id": "ntf_one",
            "request_id": "req", "kind": "risk", "message": "Disk low", "created_at": 1765000000.0
        });
        let event = project(&scope(), &binding, &row).context("notification event")?;
        assert_eq!(event.text, "[risk] Disk low");
        for field in ["agent_id", "attempt_id", "delivery_id", "request_id"] {
            let mut denied = row.clone();
            denied[field] = json!("foreign");
            assert!(project(&scope(), &binding, &denied).is_none());
        }
        Ok(())
    }

    #[test]
    fn finish_requires_observed_binding_and_exact_sealed_answer() -> Result<()> {
        let text = "Work verified";
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let binding = binding(
            "a1",
            json!({
                "kind": "finish", "attempt": "a1", "agent_id": "root",
                "sha256": digest, "status": "done", "at": 1_765_000_000_020_i64
            }),
        );
        let row = json!({
            "agent_id": "root", "status": "succeeded", "available": true,
            "kind": "agent_answer", "inline_complete": true, "proof_version": 2,
            "size_bytes": text.len(), "sha256": digest, "content": text
        });
        let event = project(&scope(), &binding, &row).context("finish event")?;
        assert_eq!(event.text, "[done] Work verified");
        for (field, value) in [
            ("content", json!("Work tampered")),
            ("inline_complete", json!(false)),
            ("run_id", json!("another-execution")),
            ("proof_version", json!(1)),
            ("role", json!("tool_call")),
        ] {
            let mut denied = row.clone();
            denied[field] = value;
            if field == "role" {
                denied["kind"] = Value::Null;
            }
            assert!(project(&scope(), &binding, &denied).is_none());
        }
        let mut unverified = binding;
        unverified["wire"]["sha256"] = Value::Null;
        assert!(project(&scope(), &unverified, &row).is_none());
        Ok(())
    }

    #[test]
    fn pool_routes_author_and_revision_fenced_event_identity() -> Result<()> {
        let author = json!({"kind": "member", "member_id": "sender"});
        let mut binding = binding(
            "9007199254740993",
            json!({
                "kind": "pool_history", "author": author, "recipient": "target", "audience": null
            }),
        );
        binding["container"] = json!("pool");
        binding["recipients"][0]["address"] = json!("target");
        let row = json!({
            "event_id": 9_007_199_254_740_993_u64, "event_id_exact": "9007199254740993",
            "revision": 8, "kind": "direct_message", "author": author,
            "recorded_at_ms": 1_765_000_000_022_i64, "body": "Plan A", "recipient": "target"
        });
        let event = project(&scope(), &binding, &row).context("direct Pool event")?;
        assert_eq!(
            (event.kind.as_str(), event.text.as_str()),
            ("pool.post", "Plan A")
        );
        for (field, value) in [
            ("author", json!({"kind": "leader"})),
            ("recipient", json!("another-seat")),
            ("audience", json!(["another-seat"])),
            ("event_id_exact", json!("9007199254740992")),
            ("recorded_at_ms", Value::Null),
            ("part_index", json!(1)),
        ] {
            let mut denied = row.clone();
            denied[field] = value;
            assert!(project(&scope(), &binding, &denied).is_none());
        }
        binding["recipients"][0]["workspace"] = json!("foreign");
        assert!(project(&scope(), &binding, &row).is_none());
        Ok(())
    }

    #[test]
    fn pool_recovers_textless_state_and_journal_vote() -> Result<()> {
        let author = json!({"kind": "member", "member_id": "seat"});
        let binding = binding("9", json!({"kind": "pool_history", "author": author}));
        let mut row = json!({
            "event_id": 9, "revision": 2, "kind": "member_joined", "author": author,
            "recorded_at_ms": 1_765_000_000_022_i64, "body": "", "recipient": null
        });
        let state = project(&scope(), &binding, &row).context("Pool state event")?;
        assert_eq!(state.text, "pool joined");

        row["kind"] = json!("vote_recorded");
        row["body"] = json!("Proposal p7: Block.\nTest fails");
        let vote = project(&scope(), &binding, &row).context("Pool vote event")?;
        assert_eq!(vote.text, "vote no on p7\n\nTest fails");
        Ok(())
    }
}
