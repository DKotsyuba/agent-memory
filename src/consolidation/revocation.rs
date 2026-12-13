//! Read-time source authorization for an already scoped archive snapshot.
//!
//! The caller must select rows by scope and load the current policy from the
//! trusted policy location. Removing a stream hides its stored observations
//! without deleting them. Removing a producer grant ends that producer's
//! access. Stream enrollment independently controls visibility.
//!
//! Native rows store the stream prefix but no generation witness. This reader
//! recognizes the base and the first 64 replacement prefixes from the native
//! client. Later generations and client-supplied witnesses outside that
//! sequence require persisted provenance and remain hidden.
//!
//! Projection rows require an archive-owned proof of their original canonical
//! row digest. Removing or replacing a pin or revoking an audience endpoint
//! hides the affected rows. Older rows without proofs remain hidden.
//! Normalized Run and Pool rows also require the original journal route,
//! timestamp, kind, and non-owner actor in the current binding. A Run
//! `bridge_delivery` row stays visible only while its target session is a
//! primary native stream enrolled in the same policy and its single audience
//! endpoint is that session's canonical Dobi address.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};
use serde::{Deserialize, de::IgnoredAny};
use sha2::{Digest, Sha256};

use super::{Event, Scope, policy::MAX_POLICY_BYTES, sources};

const MAX_GENERATION: u64 = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u32,
    workspace: String,
    principal: String,
    archive_uid: u32,
    worker_uids: Vec<u32>,
    // Request authorization validates the individual grants.
    #[serde(rename = "grants")]
    _grants: Vec<IgnoredAny>,
    streams: Vec<Stream>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Stream {
    Native {
        id: String,
        session: String,
        origin: NativeOrigin,
    },
    Projection {
        id: String,
        source: Source,
        store: String,
        container: String,
        events: Vec<Pin>,
    },
}

impl Stream {
    fn id(&self) -> &str {
        match self {
            Self::Native { id, .. } | Self::Projection { id, .. } => id,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum NativeOrigin {
    Primary,
    NativeChild,
}

impl NativeOrigin {
    fn from_archive(origin: &str) -> Option<Self> {
        match origin {
            "primary" => Some(Self::Primary),
            "native_child" => Some(Self::NativeChild),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Source {
    Run,
    Pool,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Pool => "pool",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    row_sha256: String,
    binding: Binding,
}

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
    mirror_of: Option<Mirror>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    workspace: String,
    binding: String,
    grants: Vec<String>,
    #[serde(default)]
    revoked: bool,
    actor: Option<Actor>,
    address: Option<String>,
}

impl Endpoint {
    fn permits(&self, scope: &Scope) -> bool {
        self.workspace == scope.workspace
            && !self.revoked
            && identifier(&self.binding)
            && self.grants.contains(&scope.principal)
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Actor {
    Agent,
    Owner,
    Unknown,
}

impl Actor {
    fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Owner => "owner",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mirror {
    source: MirrorSource,
    store: String,
    container: Option<String>,
    event_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MirrorSource {
    Run,
    Pool,
    Bridge,
}

impl MirrorSource {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Pool => "pool",
            Self::Bridge => "bridge",
        }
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
    RunNormalized(sources::HistoryBinding),
    PoolNormalized(sources::HistoryBinding),
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    content = "member_id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum PoolAuthor {
    Leader,
    Member(String),
    Service,
}

impl Wire {
    fn source(&self) -> Source {
        match self {
            Self::BridgeSend { .. }
            | Self::NotifyOrchestrator { .. }
            | Self::Finish { .. }
            | Self::RunNormalized(_) => Source::Run,
            Self::PoolHistory { .. } | Self::PoolNormalized(_) => Source::Pool,
        }
    }

    fn coordinate_prefix(&self) -> &'static str {
        match self {
            Self::BridgeSend { .. } => "call:",
            Self::NotifyOrchestrator { .. } => "notice:",
            Self::Finish { .. } => "finish:",
            Self::PoolHistory { .. } => "",
            Self::RunNormalized(_) | Self::PoolNormalized(_) => sources::NORMALIZED_PREFIX,
        }
    }

    fn matches_event(&self, binding: &Binding, event: &Event, primary: &HashSet<&str>) -> bool {
        let actor = binding.sender.actor.unwrap_or(Actor::Unknown);
        match self {
            Self::BridgeSend { tool } => {
                identifier(tool)
                    && binding
                        .event_id
                        .parse::<i64>()
                        .is_ok_and(|seq| seq > 0 && seq.to_string() == binding.event_id)
                    && actor != Actor::Owner
                    && event.actor == actor.as_str()
                    && event.kind == "bridge.send"
                    && matches!(binding.recipients.as_slice(), [endpoint]
                        if endpoint.address.as_deref().is_some_and(identifier))
            }
            Self::NotifyOrchestrator {
                attempt,
                request_id,
            } => {
                identifier(attempt)
                    && identifier(request_id)
                    && actor != Actor::Owner
                    && event.actor == "agent"
                    && event.kind == "run.notify"
            }
            Self::Finish {
                attempt,
                agent_id,
                sha256,
                status,
                at,
            } => {
                binding.event_id == *attempt
                    && identifier(agent_id)
                    && digest(sha256)
                    && matches!(status.as_str(), "done" | "partial" | "blocked" | "failed")
                    && *at == event.at
                    && actor != Actor::Owner
                    && event.actor == "agent"
                    && event.kind == "run.finish"
            }
            Self::PoolHistory {
                author,
                recipient,
                audience,
            } => {
                let bound_address = |address: &String| {
                    identifier(address)
                        && binding
                            .recipients
                            .iter()
                            .any(|endpoint| endpoint.address.as_ref() == Some(address))
                };
                let valid_author = match author {
                    PoolAuthor::Leader => true,
                    PoolAuthor::Member(id) => identifier(id) && actor != Actor::Owner,
                    PoolAuthor::Service => actor != Actor::Owner,
                };
                binding
                    .event_id
                    .parse::<u64>()
                    .is_ok_and(|id| id > 0 && id.to_string() == binding.event_id)
                    && valid_author
                    && recipient.as_ref().is_none_or(bound_address)
                    && audience.iter().flatten().all(bound_address)
                    && event.actor == actor.as_str()
                    && matches!(
                        event.kind.as_str(),
                        "pool.post" | "pool.state" | "pool.vote"
                    )
            }
            Self::RunNormalized(history) | Self::PoolNormalized(history) => {
                binding.mirror_of.is_none()
                    && binding
                        .sender
                        .actor
                        .is_some_and(|actor| actor.as_str() == event.actor)
                    && sources::normalized_audience(
                        binding
                            .recipients
                            .iter()
                            .map(|endpoint| endpoint.address.as_deref()),
                    )
                    && history.matches(&binding.store, &binding.container, event)
                    && sources::delivery_admitted(
                        event,
                        binding.recipients.iter().map(|e| e.address.as_deref()),
                        |session| primary.contains(session),
                    )
            }
        }
    }
}

impl Binding {
    /// Reconstruct the correspondence ID from the same coordinates used by
    /// sources::project and correspondence::event_id, including relay aliases.
    fn archive_id(&self) -> String {
        let event_id = format!("{}{}", self.wire.coordinate_prefix(), self.event_id);
        let (source, store, container, id) = match &self.mirror_of {
            Some(mirror) => (
                mirror.source.as_str(),
                mirror.store.as_str(),
                mirror.container.as_deref().unwrap_or_default(),
                mirror.event_id.as_str(),
            ),
            None => (
                self.wire.source().as_str(),
                self.store.as_str(),
                self.container.as_str(),
                event_id.as_str(),
            ),
        };
        sources::projection_id(&self.workspace, source, store, container, id)
    }

    /// `primary` holds the sessions of currently enrolled primary native streams.
    fn permits(&self, scope: &Scope, event: &Event, primary: &HashSet<&str>) -> bool {
        self.workspace == scope.workspace
            && self.principal == scope.principal
            && self.session == event.session
            && self.wire.source().as_str() == event.origin
            && event.at > 0
            && !self.mixed
            && !self.consolidation
            && !self.recipients.is_empty()
            && self.sender.permits(scope)
            && self
                .recipients
                .iter()
                .all(|endpoint| endpoint.permits(scope))
            && self.wire.matches_event(self, event, primary)
    }
}

/// Keep currently enrolled native events from the caller's scoped snapshot.
pub(crate) fn filter(policy_bytes: &[u8], scope: &Scope, events: Vec<Event>) -> Result<Vec<Event>> {
    filter_pinned(policy_bytes, scope, events, &HashMap::new())
}

/// Also keep projected events whose archive-owned proof matches a unique current
/// pin in the bounded policy snapshot used for authorization. The archive must
/// persist the canonical row digest atomically with the event. Request data
/// must never supply these proofs.
pub(crate) fn filter_pinned(
    policy_bytes: &[u8],
    scope: &Scope,
    mut events: Vec<Event>,
    proofs: &HashMap<String, String>,
) -> Result<Vec<Event>> {
    with_visibility(policy_bytes, scope, |visibility| {
        let derived = resolve_generations(&visibility.streams, &events);
        events.retain(|event| {
            visibility.permits(
                scope,
                event,
                proofs.get(&event.id).map(String::as_str),
                &derived,
            )
        });
        Ok(events)
    })
}

/// Compile the policy once and reuse its visibility checks throughout one archive read.
pub(super) fn with_visibility<T>(
    policy_bytes: &[u8],
    scope: &Scope,
    read: impl FnOnce(Visibility<'_>) -> Result<T>,
) -> Result<T> {
    ensure!(
        policy_bytes.len() <= MAX_POLICY_BYTES,
        "archive policy too large"
    );
    let policy: Policy = serde_json::from_slice(policy_bytes)
        .map_err(|_| anyhow::anyhow!("invalid archive read policy JSON"))?;
    ensure!(
        policy.version == 1
            && identifier(&policy.workspace)
            && identifier(&policy.principal)
            && policy.workspace == scope.workspace
            && policy.principal == scope.principal
            && policy.archive_uid != 0
            && !policy.worker_uids.contains(&policy.archive_uid),
        "invalid archive read policy identity"
    );

    let mut streams = HashMap::new();
    let mut native_sessions: HashMap<_, Vec<_>> = HashMap::new();
    let mut pins = HashMap::new();
    let mut wire_coordinates = HashSet::new();
    let mut primary = HashSet::new();
    for stream in &policy.streams {
        let id = stream.id();
        ensure!(
            digest(id) && streams.insert(id, stream).is_none(),
            "invalid archive read stream"
        );
        match stream {
            Stream::Native {
                session, origin, ..
            } => {
                ensure!(identifier(session), "invalid archive native session");
                native_sessions
                    .entry((session.as_str(), *origin))
                    .or_default()
                    .push((id, stream));
                if *origin == NativeOrigin::Primary {
                    primary.insert(session.as_str());
                }
            }
            Stream::Projection {
                source,
                store,
                container,
                events,
                ..
            } => {
                ensure!(
                    identifier(store) && identifier(container) && !events.is_empty(),
                    "invalid archive projection stream"
                );
                let mut row_digests = HashSet::new();
                for pin in events {
                    let binding = &pin.binding;
                    ensure!(
                        digest(&pin.row_sha256)
                            && binding.wire.source() == *source
                            && binding.store == *store
                            && binding.container == *container
                            && identifier(&binding.event_id)
                            && identifier(&binding.session)
                            && binding.mirror_of.as_ref().is_none_or(|mirror| {
                                identifier(&mirror.store)
                                    && identifier(&mirror.event_id)
                                    && mirror.container.as_deref().is_none_or(identifier)
                            }),
                        "invalid archive projection pin"
                    );
                    ensure!(
                        row_digests.insert(pin.row_sha256.as_str())
                            && wire_coordinates.insert((
                                *source,
                                store,
                                container,
                                binding.wire.coordinate_prefix(),
                                &binding.event_id,
                            )),
                        "conflicting archive projection pin"
                    );
                    pins.entry(binding.archive_id())
                        .and_modify(|candidate| *candidate = None)
                        .or_insert(Some(pin));
                }
            }
        }
    }

    read(Visibility {
        streams,
        native_sessions,
        pins,
        primary,
        generated: HashMap::new(),
        rejected: HashMap::new(),
    })
}

/// Native enrollment bases grouped by the session and origin that can derive from them.
type NativeSessions<'a> = HashMap<(&'a str, NativeOrigin), Vec<(&'a str, &'a Stream)>>;

/// Scoped source bindings compiled from the policy used to authorize the request.
pub(super) struct Visibility<'a> {
    streams: HashMap<&'a str, &'a Stream>,
    native_sessions: NativeSessions<'a>,
    pins: HashMap<String, Option<&'a Pin>>,
    primary: HashSet<&'a str>,
    generated: HashMap<String, Option<&'a Stream>>,
    // The latest unknown prefix per enrolled route avoids rehashing long retired streams.
    // Unknown session IDs cannot grow this cache.
    rejected: HashMap<NativeOrigin, HashMap<String, String>>,
}

impl<'a> Visibility<'a> {
    /// Lookup an archive proof only when a projected event could match a current pin.
    pub(super) fn needs_proof(&self, event: &Event) -> bool {
        NativeOrigin::from_archive(&event.origin).is_none()
            && self.pins.get(&event.id).is_some_and(Option::is_some)
    }

    /// Check one scanned row, retaining only policy-backed native generation matches.
    pub(super) fn allows(&mut self, scope: &Scope, event: &Event, proof: Option<&str>) -> bool {
        if let Some(origin) = NativeOrigin::from_archive(&event.origin)
            && let Some(prefix) = native_prefix(event)
            && !self.streams.contains_key(prefix)
            && !self.generated.contains_key(prefix)
            && let Some(bases) = self.native_sessions.get(&(event.session.as_str(), origin))
            && self
                .rejected
                .get(&origin)
                .and_then(|sessions| sessions.get(&event.session))
                .is_none_or(|previous| previous != prefix)
        {
            let mut candidates = bases.iter().filter(|(base, _)| {
                (1..=MAX_GENERATION).any(|ordinal| generation_id(base, ordinal) == prefix)
            });
            if let Some((_, stream)) = candidates.next()
                && candidates.next().is_none()
            {
                self.generated.insert(prefix.to_owned(), Some(*stream));
            } else {
                self.rejected
                    .entry(origin)
                    .or_default()
                    .insert(event.session.clone(), prefix.to_owned());
            }
        }
        self.permits(scope, event, proof, &self.generated)
    }

    /// Enforce current native enrollment or a unique projection pin and its original proof.
    fn permits(
        &self,
        scope: &Scope,
        event: &Event,
        proof: Option<&str>,
        generated: &HashMap<String, Option<&'a Stream>>,
    ) -> bool {
        if let Some(origin) = NativeOrigin::from_archive(&event.origin) {
            let Some(prefix) = native_prefix(event) else {
                return false;
            };
            let stream = self
                .streams
                .get(prefix)
                .copied()
                .or_else(|| generated.get(prefix).copied().flatten());
            return matches!(stream, Some(Stream::Native { session, origin: enrolled, .. })
                if *enrolled == origin && *session == event.session);
        }
        self.pins
            .get(&event.id)
            .and_then(|pin| *pin)
            .is_some_and(|pin| {
                proof == Some(pin.row_sha256.as_str())
                    && pin.binding.permits(scope, event, &self.primary)
            })
    }
}

/// Generate prefixes only when the batch has unresolved native candidates for
/// the same session and origin. An explicit enrollment always reserves its ID.
fn resolve_generations<'a>(
    streams: &HashMap<&str, &'a Stream>,
    events: &[Event],
) -> HashMap<String, Option<&'a Stream>> {
    let mut prefixes = HashSet::new();
    let mut bindings = HashSet::new();
    for event in events {
        if let Some(origin) = NativeOrigin::from_archive(&event.origin)
            && let Some(prefix) = native_prefix(event)
            && !streams.contains_key(prefix)
        {
            bindings.insert((event.session.as_str(), origin));
            prefixes.insert(prefix);
        }
    }
    let mut matches = HashMap::new();
    for (&base, &stream) in streams {
        let Stream::Native {
            session, origin, ..
        } = stream
        else {
            continue;
        };
        if !bindings.contains(&(session.as_str(), *origin)) {
            continue;
        }
        for ordinal in 1..=MAX_GENERATION {
            let candidate = generation_id(base, ordinal);
            if prefixes.contains(candidate.as_str()) {
                matches
                    .entry(candidate)
                    .and_modify(|candidate| *candidate = None)
                    .or_insert(Some(stream));
            }
        }
    }
    matches
}

/// Read the same namespace delimiter used by client::ingest_request.
fn native_prefix(event: &Event) -> Option<&str> {
    let (prefix, suffix) = event.id.split_once(':')?;
    (digest(prefix) && identifier(&event.id) && identifier(suffix)).then_some(prefix)
}

/// Mirror client::Stream::new's domain and ASCII witness encoding.
fn generation_id(base: &str, ordinal: u64) -> String {
    let witness = format!("{:x}", Sha256::digest(ordinal.to_be_bytes()));
    let hash = Sha256::new()
        .chain_update(b"agent-memory:consolidation:native-generation:v1\0")
        .chain_update(base.as_bytes())
        .chain_update(witness.as_bytes());
    format!("{:x}", hash.finalize())
}

fn identifier(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}

fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use serde_json::{Value, json};

    use super::*;
    use crate::consolidation::policy::row_digest;

    const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const REPLACEMENT: &str = "a74f4361282db8ff118cfe07a58e8852225cd295d717a8228c2f3b0f0ac66f00";
    const PROJECTION: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const OTHER_DIGEST: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    fn scope() -> Scope {
        Scope {
            workspace: "workspace".into(),
            principal: "reader".into(),
        }
    }

    fn policy(streams: Value) -> Value {
        json!({
            "version": 1, "workspace": "workspace", "principal": "reader",
            "archive_uid": 4100, "worker_uids": [], "grants": [], "streams": streams
        })
    }

    fn native(stream: &str, session: &str, origin: &str) -> Event {
        Event {
            id: format!("{stream}:17"),
            session: session.into(),
            origin: origin.into(),
            actor: "agent".into(),
            kind: "message".into(),
            at: 1,
            text: "Synthetic evidence".into(),
        }
    }

    #[test]
    fn native_visibility_requires_current_stream_session_and_origin() -> Result<()> {
        let current = policy(json!([
            {"kind": "native", "id": BASE, "session": "worker", "origin": "native_child"},
            {"kind": "native", "id": OTHER_DIGEST, "session": "worker", "origin": "primary"}
        ]));
        let base = native(BASE, "worker", "native_child");
        let replacement = native(REPLACEMENT, "worker", "native_child");
        let other = native(OTHER_DIGEST, "worker", "primary");
        let mut malformed = base.clone();
        malformed.id = format!("{BASE}:");
        let rows = vec![
            replacement.clone(),
            native(BASE, "foreign", "native_child"),
            native(BASE, "worker", "primary"),
            native(BASE, "worker", "unknown"),
            native(PROJECTION, "worker", "native_child"),
            native(
                &generation_id(BASE, MAX_GENERATION + 1),
                "worker",
                "native_child",
            ),
            malformed,
            other.clone(),
            base.clone(),
        ];
        assert_eq!(
            filter(&serde_json::to_vec(&current)?, &scope(), rows.clone())?,
            [replacement, other.clone(), base]
        );
        let mut revoked = current;
        revoked["streams"]
            .as_array_mut()
            .context("streams")?
            .remove(0);
        assert_eq!(
            filter(&serde_json::to_vec(&revoked)?, &scope(), rows)?,
            [other]
        );
        Ok(())
    }

    #[test]
    fn invalid_policy_fails_closed_even_for_an_empty_archive() -> Result<()> {
        assert!(filter(b"{", &scope(), vec![]).is_err());
        let current = policy(json!([
            {"kind": "native", "id": BASE, "session": "worker", "origin": "primary"}
        ]));
        for (field, invalid) in [
            ("version", json!(2)),
            ("workspace", json!("foreign")),
            ("principal", json!("foreign")),
            ("worker_uids", json!([4100])),
            (
                "streams",
                json!([current["streams"][0], current["streams"][0]]),
            ),
            (
                "streams",
                json!([{"kind": "native", "id": BASE, "session": "worker", "origin": "unknown"}]),
            ),
        ] {
            let mut denied = current.clone();
            denied[field] = invalid;
            assert!(
                filter(&serde_json::to_vec(&denied)?, &scope(), vec![]).is_err(),
                "{field}"
            );
        }
        Ok(())
    }

    fn pinned_bridge() -> Result<(Value, Event, HashMap<String, String>)> {
        let binding = json!({
            "workspace": "workspace", "principal": "reader", "store": "run-store",
            "container": "execution", "session": "worker", "event_id": "17",
            "sender": {"workspace": "workspace", "binding": "sender", "grants": ["reader"], "actor": "agent"},
            "recipients": [
                {"workspace": "workspace", "binding": "recipient", "grants": ["reader"], "address": "host/codex/store/session"}
            ],
            "wire": {"kind": "bridge_send", "tool": "agent_bridge/bridge_send"}
        });
        let mut row = json!({
            "role": "tool_call", "name": "agent_bridge/bridge_send", "seq": 17,
            "at": 1765000000, "content_complete": true, "content": json!({
                "address": "host/codex/store/session", "message": "Synthetic Bridge message"
            }).to_string()
        });
        row.sort_all_objects();
        let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&row)?));
        let event =
            sources::project(&scope(), &binding, &row).context("valid synthetic projection")?;
        let proofs = HashMap::from([(event.id.clone(), hash.clone())]);
        let current = policy(json!([{
            "kind": "projection", "source": "run", "id": PROJECTION, "store": "run-store",
            "container": "execution", "events": [{"row_sha256": hash, "binding": binding}]
        }]));
        Ok((current, event, proofs))
    }

    #[test]
    fn a_large_policy_keeps_current_pins_and_applies_revocation() -> Result<()> {
        let (mut current, event, proofs) = pinned_bridge()?;
        let mut bytes = serde_json::to_vec(&current)?;
        bytes.resize(MAX_POLICY_BYTES, b' ');
        assert_eq!(
            filter_pinned(&bytes, &scope(), vec![event.clone()], &proofs)?,
            std::slice::from_ref(&event)
        );
        bytes.push(b' ');
        assert_eq!(
            filter_pinned(&bytes, &scope(), vec![event.clone()], &proofs)
                .err()
                .ok_or_else(|| anyhow::anyhow!("oversized policy accepted"))?
                .to_string(),
            "archive policy too large"
        );

        current["streams"][0]["events"][0]["binding"]["recipients"][0]["revoked"] = json!(true);
        bytes.clear();
        serde_json::to_writer(&mut bytes, &current)?;
        bytes.resize(MAX_POLICY_BYTES, b' ');
        assert!(filter_pinned(&bytes, &scope(), vec![event], &proofs)?.is_empty());
        Ok(())
    }

    #[test]
    fn projection_visibility_requires_current_pin_and_archive_proof() -> Result<()> {
        let (current, event, proofs) = pinned_bridge()?;
        let bytes = serde_json::to_vec(&current)?;
        assert!(filter(&bytes, &scope(), vec![event.clone()])?.is_empty());
        let mut foreign_session = event.clone();
        foreign_session.session = "foreign".into();
        let mut wrong_origin = event.clone();
        wrong_origin.origin = "pool".into();
        let mut wrong_id = event.clone();
        wrong_id.id = "corr:unbound".into();
        let mut proofs = proofs;
        proofs.insert(wrong_id.id.clone(), proofs[&event.id].clone());
        assert_eq!(
            filter_pinned(
                &bytes,
                &scope(),
                vec![foreign_session, wrong_origin, wrong_id, event.clone()],
                &proofs,
            )?,
            std::slice::from_ref(&event)
        );

        assert!(
            filter_pinned(
                &serde_json::to_vec(&policy(json!([])))?,
                &scope(),
                vec![event.clone()],
                &proofs
            )?
            .is_empty()
        );
        let mut replaced = current.clone();
        replaced["streams"][0]["events"][0]["row_sha256"] = json!(OTHER_DIGEST);
        let mut revoked = current.clone();
        revoked["streams"][0]["events"][0]["binding"]["recipients"][0]["revoked"] = json!(true);
        let mut foreign = current.clone();
        foreign["streams"][0]["events"][0]["binding"]["principal"] = json!("foreign");
        for denied in [replaced, revoked, foreign] {
            assert!(
                filter_pinned(
                    &serde_json::to_vec(&denied)?,
                    &scope(),
                    vec![event.clone()],
                    &proofs
                )?
                .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn normalized_history_requires_current_route_grants_and_archive_proof() -> Result<()> {
        let at = 1_765_000_000_125_i64;
        for (source, kind) in [("run", "assistant"), ("pool", "decision")] {
            let binding = json!({
                "workspace": "workspace", "principal": "reader", "store": "store",
                "container": "container", "session": "worker", "event_id": "17",
                "sender": {"workspace": "workspace", "binding": "sender", "grants": ["reader"], "actor": "agent"},
                "recipients": [
                    {"workspace": "workspace", "binding": "recipient", "grants": ["reader"], "address": "recipient-route"}
                ],
                "wire": {
                    "kind": format!("{source}_normalized"), "route": format!("{source}:store:container"),
                    "at": at, "event_kind": kind
                }
            });
            let row = json!({
                "session": "worker", "title": "Synthetic journal", "id": "17", "at": at,
                "actor": "agent", "kind": kind, "text": "Test failed"
            });
            let hash = row_digest(&row)?;
            let event = sources::project(&scope(), &binding, &row).context("history projection")?;
            let proofs = HashMap::from([(event.id.clone(), hash.clone())]);
            let current = policy(json!([{
                "kind": "projection", "source": source, "id": PROJECTION, "store": "store",
                "container": "container", "events": [{"row_sha256": hash, "binding": binding}]
            }]));
            let bytes = serde_json::to_vec(&current)?;
            assert!(filter(&bytes, &scope(), vec![event.clone()])?.is_empty());
            assert_eq!(
                filter_pinned(&bytes, &scope(), vec![event.clone()], &proofs)?,
                std::slice::from_ref(&event)
            );
            assert!(
                filter_pinned(
                    &serde_json::to_vec(&policy(json!([])))?,
                    &scope(),
                    vec![event.clone()],
                    &proofs
                )?
                .is_empty()
            );
            let mut replaced = current.clone();
            replaced["streams"][0]["events"][0]["row_sha256"] = json!(OTHER_DIGEST);
            assert!(
                filter_pinned(
                    &serde_json::to_vec(&replaced)?,
                    &scope(),
                    vec![event.clone()],
                    &proofs
                )?
                .is_empty()
            );

            let mutations: [fn(&mut Value); 8] = [
                |b| b["wire"]["route"] = json!("run:store:foreign"),
                |b| b["wire"]["at"] = json!(1_765_000_000_126_i64),
                |b| b["wire"]["event_kind"] = json!("user"),
                |b| b["sender"]["actor"] = json!("owner"),
                |b| b["sender"]["grants"] = json!([]),
                |b| b["recipients"][0]["revoked"] = json!(true),
                |b| b["recipients"][0]["address"] = Value::Null,
                |b| b["recipients"][0]["workspace"] = json!("foreign"),
            ];
            for mutate in mutations {
                let mut revoked = current.clone();
                mutate(&mut revoked["streams"][0]["events"][0]["binding"]);
                assert!(
                    filter_pinned(
                        &serde_json::to_vec(&revoked)?,
                        &scope(),
                        vec![event.clone()],
                        &proofs
                    )?
                    .is_empty()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn bridge_delivery_requires_current_primary_enrollment_at_read() -> Result<()> {
        let at = 1_765_000_000_125_i64;
        let address = "dobi/claude-code/claude-agent-claude/primary";
        let binding = json!({
            "workspace": "workspace", "principal": "reader", "store": "store",
            "container": "execution", "session": "primary", "event_id": "17",
            "sender": {"workspace": "workspace", "binding": "sender", "grants": ["reader"], "actor": "agent"},
            "recipients": [
                {"workspace": "workspace", "binding": "recipient", "grants": ["reader"], "address": address}
            ],
            "wire": {
                "kind": "run_normalized", "route": "run:store:execution",
                "at": at, "event_kind": "bridge_delivery"
            }
        });
        let row = json!({
            "session": "primary", "title": "Synthetic delivery", "id": "17", "at": at,
            "actor": "agent", "kind": "bridge_delivery", "text": "Synthetic result"
        });
        let hash = row_digest(&row)?;
        let event = sources::project_enrolled(&scope(), &binding, &row, |s| s == "primary")
            .context("delivery projection")?;
        let proofs = HashMap::from([(event.id.clone(), hash.clone())]);
        let projection = json!({
            "kind": "projection", "source": "run", "id": PROJECTION, "store": "store",
            "container": "execution", "events": [{"row_sha256": hash, "binding": binding}]
        });
        let with = |native: Value| -> Result<Vec<u8>> {
            Ok(serde_json::to_vec(&policy(json!([native, projection])))?)
        };
        let enrolled = with(json!(
            {"kind": "native", "id": BASE, "session": "primary", "origin": "primary"}
        ))?;
        assert_eq!(
            filter_pinned(&enrolled, &scope(), vec![event.clone()], &proofs)?,
            std::slice::from_ref(&event)
        );
        for native in [
            json!({"kind": "native", "id": BASE, "session": "primary", "origin": "native_child"}),
            json!({"kind": "native", "id": BASE, "session": "other", "origin": "primary"}),
        ] {
            assert!(
                filter_pinned(&with(native)?, &scope(), vec![event.clone()], &proofs)?.is_empty()
            );
        }
        let mutations: [fn(&mut Value); 3] = [
            |b| b["recipients"][0]["address"] = json!("dobi/codex/codex-agent-codex/other"),
            |b| b["sender"]["actor"] = json!("unknown"),
            |b| {
                let extra = b["recipients"][0].clone();
                if let Some(list) = b["recipients"].as_array_mut() {
                    list.push(extra);
                }
            },
        ];
        for mutate in mutations {
            let mut current: Value = serde_json::from_slice(&enrolled)?;
            mutate(&mut current["streams"][1]["events"][0]["binding"]);
            assert!(
                filter_pinned(
                    &serde_json::to_vec(&current)?,
                    &scope(),
                    vec![event.clone()],
                    &proofs
                )?
                .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn mirrors_use_original_coordinates_and_conflicting_aliases_are_hidden() -> Result<()> {
        let (mut current, event, proofs) = pinned_bridge()?;
        let mut alias = current["streams"][0]["events"][0].clone();
        alias["row_sha256"] = json!(OTHER_DIGEST);
        alias["binding"]["event_id"] = json!("22");
        alias["binding"]["mirror_of"] = json!({
            "source": "run", "store": "run-store", "container": "execution", "event_id": "call:17"
        });
        let pins = current["streams"][0]["events"]
            .as_array_mut()
            .context("pins")?;
        pins.push(alias);
        assert!(
            filter_pinned(
                &serde_json::to_vec(&current)?,
                &scope(),
                vec![event.clone()],
                &proofs
            )?
            .is_empty()
        );

        current["streams"][0]["events"]
            .as_array_mut()
            .context("pins")?
            .remove(0);
        let alias_proof = HashMap::from([(event.id.clone(), OTHER_DIGEST.into())]);
        assert_eq!(
            filter_pinned(
                &serde_json::to_vec(&current)?,
                &scope(),
                vec![event.clone()],
                &alias_proof
            )?,
            [event]
        );
        Ok(())
    }
}
