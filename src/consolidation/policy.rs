//! Root-managed authorization for the persistent archive.
//!
//! Each service has one absolute policy path in its trusted server config. Root
//! installs the JSON atomically in root-owned directories with no group or other
//! write permissions. List every worker UID. The dedicated archive UID needs
//! read access to the file. Version 1:
//!
//! ```json
//! {
//!   "version": 1,
//!   "workspace": "example-project",
//!   "principal": "archive-reader",
//!   "archive_uid": 4100,
//!   "worker_uids": [4200],
//!   "grants": [
//!     {
//!       "uid": 4200,
//!       "token_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
//!       "op": "read",
//!       "session": "worker-session"
//!     },
//!     {
//!       "uid": 4200,
//!       "token_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
//!       "op": "checkpoint",
//!       "streams": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]
//!     },
//!     {
//!       "uid": 4200,
//!       "token_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
//!       "op": "ingest",
//!       "streams": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]
//!     }
//!   ],
//!   "streams": [
//!     {
//!       "kind": "native",
//!       "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
//!       "session": "worker-session",
//!       "origin": "native_child"
//!     }
//!   ]
//! }
//! ```
//!
//! Grant one operation per UID and capability pair. Use either `session` or
//! `owner_wide: true` for each of `read` and `read_v1` independently. Only
//! owner-wide `read_v1` allows v1 enumeration. Owner-wide operations such as `browse`,
//! `semantic`, `forget`, `review`, `pending`, `clear_vectors`, `prepare`, and
//! `complete` each require a matching grant with `owner_wide: true`.
//! `assert_owner`, `withdraw_owner`, and `timeline` also require a dedicated
//! grant for each operation with `owner_wide: true` and no session or streams.
//! The policy denies `assert_owner` and `withdraw_owner` to every listed worker UID.
//! Assisted promotion is off unless the resident scheduler holds three more
//! dedicated owner-wide grants: `promote` reserves unverified note drafts of a
//! completed cycle, `acknowledge` records notes receipts or drops reservations
//! that never reached notes, and `reconcile` lists unacknowledged reservations.
//! Like `prepare` and `complete`, they may name a UID that is also a worker UID,
//! because the scheduler can share one. The service therefore admits these five
//! operations only from the verified resident unit's cgroup peer with the exact
//! UID and token grant. `owner_apply`, `owner_undo`, and `owner_recover`
//! each require a dedicated owner-wide grant and deny every listed worker UID.
//! Grant `checkpoint`, `ingest`, and `projection` by explicit stream ID.
//! Enroll only independently verified, non-maintenance native streams as
//! `primary` or `native_child`. Scoped reads must request the exact session.
//! A rolled-over native stream carries `generation: {base_stream, boundary}`
//! on both checkpoint and ingest. Both values are lowercase SHA-256 digests.
//! The request stream is the SHA-256 of the bytes of
//! `agent-memory:consolidation:native-generation:v1\0` followed by the two ASCII
//! digests. Both operations retain the base stream's session and origin.
//!
//! Projection streams use `kind: "projection"`, `id`, `source` (`run` or `pool`),
//! `store`, `container`, and `events`. Each event pin has a `row_sha256` and the
//! complete trusted binding described in `sources.rs`, including its wire
//! event ID. The digest is lowercase SHA-256 of the row serialized compactly as
//! a serde_json Value with object keys sorted recursively. Obtain both members
//! of the pin from the authorized source. Request rows provide only the payload
//! to match. The normalized request always carries the policy's binding.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Scope, sources};

/// Bound the v1 policy snapshot independently of the archive request frame.
/// The service reopens the policy for each request so revocations take effect.
pub(super) const MAX_POLICY_BYTES: usize = 8 * 1024 * 1024;

/// Versioned authority for one archive partition and service identity.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u32,
    workspace: String,
    principal: String,
    archive_uid: u32,
    worker_uids: Vec<u32>,
    grants: Vec<Grant>,
    streams: Vec<Stream>,
}

/// One operation for an authenticated peer and capability digest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    uid: u32,
    token_sha256: String,
    op: Operation,
    session: Option<String>,
    #[serde(default)]
    owner_wide: bool,
    #[serde(default)]
    streams: Vec<String>,
}

/// Dispatch operations admitted by this policy version.
#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Read,
    ReadV1,
    Browse,
    Stats,
    ArchiveMaintain,
    Semantic,
    Forget,
    Review,
    Pending,
    ClearVectors,
    Prepare,
    Complete,
    AssertOwner,
    WithdrawOwner,
    Timeline,
    Promote,
    Acknowledge,
    Reconcile,
    OwnerApply,
    OwnerUndo,
    OwnerRecover,
    Checkpoint,
    Ingest,
    Projection,
}

/// Trusted provenance for an archive checkpoint namespace.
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
        source: ProjectionSource,
        store: String,
        container: String,
        events: Vec<ProjectionPin>,
    },
}

/// The native origins admitted for non-maintenance capture.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum NativeOrigin {
    Primary,
    NativeChild,
}

impl NativeOrigin {
    /// Return the origin string used by native events on the wire.
    fn as_str(&self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::NativeChild => "native_child",
        }
    }
}

/// The authority that supplied an independently pinned projection row.
#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ProjectionSource {
    Run,
    Pool,
}

impl ProjectionSource {
    /// Return the adapter source for independently pinned wire kinds.
    fn for_wire(kind: &str) -> Option<Self> {
        match kind {
            "bridge_send" | "notify_orchestrator" | "finish" | "run_normalized" => Some(Self::Run),
            "pool_history" | "pool_normalized" => Some(Self::Pool),
            _ => None,
        }
    }
}

/// A row digest and the source adapter's independently verified metadata.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionPin {
    row_sha256: String,
    #[serde(deserialize_with = "strict_json")]
    binding: Value,
}

/// A derived native checkpoint namespace within an enrolled base stream.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation<'a> {
    base_stream: &'a str,
    boundary: &'a str,
}

/// Authorize one request and return the normalized request alone.
#[allow(
    dead_code,
    reason = "Retains the request-only authorization entry point for tests"
)]
pub(crate) fn authorize(
    path: &Path,
    scope: &Scope,
    uid: u32,
    token_digest: &str,
    request: &Value,
) -> Result<Value> {
    authorize_with_policy(path, scope, uid, token_digest, request).map(|(request, _)| request)
}

/// Reopen trusted policy for the service's effective UID and return the normalized
/// request and the exact bytes used to authorize it. Any load or policy failure
/// denies access. The caller supplies the authenticated peer and token digest.
pub(super) fn authorize_with_policy(
    path: &Path,
    scope: &Scope,
    uid: u32,
    token_digest: &str,
    request: &Value,
) -> Result<(Value, Vec<u8>)> {
    #[cfg(target_os = "linux")]
    {
        let bytes = read_trusted(path).context("archive policy unavailable")?;
        authorize_snapshot(
            bytes,
            scope,
            rustix::process::geteuid().as_raw(),
            uid,
            token_digest,
            request,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, scope, uid, token_digest, request);
        bail!("persistent archive policy requires Linux");
    }
}

/// Authorize against one loaded policy snapshot and keep its original bytes.
fn authorize_snapshot(
    bytes: Vec<u8>,
    scope: &Scope,
    service_uid: u32,
    uid: u32,
    token_digest: &str,
    request: &Value,
) -> Result<(Value, Vec<u8>)> {
    let policy = parse(&bytes)?;
    let (_, request) = validate(&policy, scope, service_uid, uid, token_digest, request)?;
    Ok((request, bytes))
}

/// Open each component relative to a verified directory descriptor. Inspect
/// the opened file and cap reads even if root updates it concurrently.
#[cfg(target_os = "linux")]
pub(super) fn read_trusted(path: &Path) -> Result<Vec<u8>> {
    use std::{
        fs::File,
        io::Read,
        path::{Component, PathBuf},
    };

    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};

    const DIRECTORY: OFlags = OFlags::PATH
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    let mut parts = path.components().peekable();
    ensure!(
        matches!(parts.next(), Some(Component::RootDir)),
        "archive policy path must be absolute"
    );
    let mut directory = open("/", DIRECTORY, Mode::empty())?;
    let mut walked = PathBuf::from("/");
    loop {
        let stat = fstat(&directory)?;
        ensure!(
            stat.st_uid == 0 && stat.st_mode & 0o022 == 0,
            "unsafe archive policy directory"
        );
        let Some(Component::Normal(name)) = parts.next() else {
            bail!("invalid archive policy path");
        };
        walked.push(name);
        if parts.peek().is_none() {
            ensure!(
                walked.as_os_str() == path.as_os_str(),
                "invalid archive policy path"
            );
            let before = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
            ensure!(
                FileType::from_raw_mode(before.st_mode) == FileType::RegularFile
                    && before.st_uid == 0
                    && before.st_mode & 0o022 == 0
                    && before.st_nlink == 1,
                "unsafe archive policy file"
            );
            let flags = OFlags::RDONLY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK
                | OFlags::NOCTTY;
            let file = openat(&directory, name, flags, Mode::empty())?;
            let after = fstat(&file)?;
            ensure!(
                after.st_dev == before.st_dev
                    && after.st_ino == before.st_ino
                    && FileType::from_raw_mode(after.st_mode) == FileType::RegularFile
                    && after.st_uid == 0
                    && after.st_mode & 0o022 == 0
                    && after.st_nlink == 1,
                "unsafe archive policy file"
            );
            let mut bytes = Vec::new();
            File::from(file)
                .take(MAX_POLICY_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= MAX_POLICY_BYTES, "archive policy too large");
            return Ok(bytes);
        }
        directory = openat(&directory, name, DIRECTORY, Mode::empty())?;
    }
}

/// Parse a bounded policy without including configuration values in errors.
fn parse(bytes: &[u8]) -> Result<Policy> {
    ensure!(bytes.len() <= MAX_POLICY_BYTES, "archive policy too large");
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid archive policy JSON"))
}

/// Return the unique matching grant and normalized request after full validation.
fn validate<'a>(
    policy: &'a Policy,
    scope: &Scope,
    service_uid: u32,
    uid: u32,
    token_digest: &str,
    request: &Value,
) -> Result<(&'a Grant, Value)> {
    ensure!(
        policy.version == 1
            && identifier(&policy.workspace)
            && identifier(&policy.principal)
            && policy.workspace == scope.workspace
            && policy.principal == scope.principal
            && policy.archive_uid != 0
            && policy.archive_uid == service_uid
            && policy.archive_uid != uid
            && !policy.worker_uids.contains(&policy.archive_uid),
        "invalid archive service identity"
    );
    ensure!(
        digest(token_digest)
            && request.is_object()
            && matches_if_present(request, "workspace", &scope.workspace)
            && matches_if_present(request, "principal", &scope.principal)
            && outside_maintenance(request),
        "invalid archive request identity"
    );
    let op = Operation::deserialize(&request["op"]).context("unknown archive operation")?;
    ensure!(
        !matches!(
            op,
            Operation::AssertOwner
                | Operation::Stats
                | Operation::WithdrawOwner
                | Operation::Review
                | Operation::OwnerApply
                | Operation::OwnerUndo
                | Operation::OwnerRecover
        ) || !policy.worker_uids.contains(&uid),
        "worker cannot assert or withdraw archive authority"
    );
    let streams = stream_index(policy, scope)?;
    let mut keys = HashSet::new();
    let mut matched = None;
    for grant in &policy.grants {
        ensure!(
            grant.uid != policy.archive_uid
                && digest(&grant.token_sha256)
                && keys.insert((grant.uid, grant.token_sha256.as_str(), grant.op)),
            "invalid or ambiguous archive grant"
        );
        validate_grant(grant, &streams)?;
        if grant.uid == uid && grant.token_sha256 == token_digest && grant.op == op {
            matched = Some(grant);
        }
    }
    let grant = matched.context("archive permission denied")?;

    match op {
        Operation::Read => authorize_read(grant, request)?,
        Operation::ReadV1 => {
            let args = &request["args"];
            ensure!(
                args["workspace"] == scope.workspace,
                "wrong archive workspace"
            );
            match request["tool"].as_str() {
                Some("memory_v1_capabilities") => ensure!(args["scope"] == "archive"),
                Some("memory_v1_sessions") => ensure!(grant.owner_wide),
                Some("memory_v1_transcript" | "memory_v1_restore" | "memory_v1_recall") => {
                    let session = args["session"]
                        .as_str()
                        .context("missing archive session")?;
                    ensure!(
                        identifier(session)
                            && grant
                                .session
                                .as_deref()
                                .is_none_or(|bound| bound == session),
                        "archive read session denied"
                    );
                }
                _ => bail!("invalid archive read operation"),
            }
        }
        Operation::Checkpoint | Operation::Ingest | Operation::Projection => {
            let stream = authorize_stream(grant, &streams, request)?;
            if op == Operation::Projection {
                return Ok((
                    grant,
                    normalize_projection(scope, stream, request, &policy.streams)?,
                ));
            }
        }
        Operation::Forget => {
            ensure!(
                request["session"].as_str().is_some_and(identifier),
                "missing archive session"
            );
        }
        _ => {}
    }
    Ok((grant, request.clone()))
}

/// Permission to enumerate sessions and private input to the scanner's cursor MAC.
/// The binding excludes enrollment pins so row revocation takes effect on every page.
pub(super) struct ReadAccess {
    pub(super) owner_wide: bool,
    pub(super) binding: Vec<u8>,
}

/// Bind a strictly parsed v1 read to the current grant and authenticated identities.
pub(super) fn read_access(
    bytes: &[u8],
    scope: &Scope,
    service_uid: u32,
    uid: u32,
    token_digest: &str,
    request: &Value,
) -> Result<ReadAccess> {
    ensure!(request["op"] == "read_v1");
    let policy = parse(bytes)?;
    let (grant, _) = validate(&policy, scope, service_uid, uid, token_digest, request)?;
    Ok(ReadAccess {
        owner_wide: grant.owner_wide,
        binding: serde_json::to_vec(&(token_digest, grant.owner_wide, &grant.session))?,
    })
}

/// Check that each grant uses precisely the access mode its handler supports.
fn validate_grant(grant: &Grant, streams: &HashMap<&str, &Stream>) -> Result<()> {
    match grant.op {
        Operation::Read | Operation::ReadV1 => ensure!(
            grant.streams.is_empty()
                && match &grant.session {
                    Some(session) => !grant.owner_wide && identifier(session),
                    None => grant.owner_wide,
                },
            "read grant must pin a session or authorize owner-wide reads"
        ),
        Operation::Checkpoint | Operation::Ingest | Operation::Projection => {
            let mut ids = HashSet::new();
            ensure!(
                grant.session.is_none()
                    && !grant.owner_wide
                    && !grant.streams.is_empty()
                    && grant.streams.iter().all(|id| {
                        ids.insert(id)
                            && matches!(
                                (grant.op, streams.get(id.as_str())),
                                (Operation::Checkpoint, Some(_))
                                    | (Operation::Ingest, Some(Stream::Native { .. }))
                                    | (Operation::Projection, Some(Stream::Projection { .. }))
                            )
                    }),
                "invalid archive stream grant"
            );
        }
        Operation::Browse
        | Operation::Stats
        | Operation::ArchiveMaintain
        | Operation::Semantic
        | Operation::Forget
        | Operation::Review
        | Operation::Pending
        | Operation::ClearVectors
        | Operation::Prepare
        | Operation::Complete
        | Operation::AssertOwner
        | Operation::WithdrawOwner
        | Operation::Timeline
        | Operation::Promote
        | Operation::Acknowledge
        | Operation::Reconcile
        | Operation::OwnerApply
        | Operation::OwnerUndo
        | Operation::OwnerRecover => ensure!(
            grant.owner_wide && grant.session.is_none() && grant.streams.is_empty(),
            "operation requires owner-wide authority"
        ),
    }
    Ok(())
}

/// Index stream coordinates and reject collisions and ill-formed bindings.
fn stream_index<'a>(policy: &'a Policy, scope: &Scope) -> Result<HashMap<&'a str, &'a Stream>> {
    let mut streams = HashMap::new();
    let mut event_coordinates = HashSet::new();
    for stream in &policy.streams {
        let id = match stream {
            Stream::Native { id, session, .. } => {
                ensure!(identifier(session), "invalid native session");
                id
            }
            Stream::Projection {
                id,
                source,
                store,
                container,
                events,
            } => {
                ensure!(
                    identifier(store) && identifier(container) && !events.is_empty(),
                    "invalid projection source coordinates"
                );
                let mut hashes = HashSet::new();
                for pin in events {
                    let event_id = pin.binding["event_id"].as_str().filter(|v| identifier(v));
                    let kind = pin.binding["wire"]["kind"].as_str();
                    ensure!(
                        event_id.is_some()
                            && kind.and_then(ProjectionSource::for_wire) == Some(*source)
                            && event_coordinates
                                .insert((*source, store, container, kind, event_id))
                            && digest(&pin.row_sha256)
                            && hashes.insert(&pin.row_sha256)
                            && pin.binding["workspace"] == scope.workspace
                            && pin.binding["principal"] == scope.principal
                            && pin.binding["session"].as_str().is_some_and(identifier)
                            && pin.binding["store"] == *store
                            && pin.binding["container"] == *container
                            && outside_maintenance(&pin.binding),
                        "invalid or ambiguous projection pin"
                    );
                }
                id
            }
        };
        ensure!(
            digest(id) && streams.insert(id.as_str(), stream).is_none(),
            "invalid or ambiguous archive stream"
        );
    }
    Ok(streams)
}

/// Session filtering must use the exact argument consumed by the read handler.
fn authorize_read(grant: &Grant, request: &Value) -> Result<()> {
    ensure!(
        matches!(
            request["tool"].as_str(),
            Some(
                "memory_sessions"
                    | "memory_transcript"
                    | "memory_recall"
                    | "memory_restore"
                    | "memory_decisions"
            )
        ) && request["args"].is_object(),
        "invalid archive read request"
    );
    let session = request["args"].get("session");
    ensure!(
        session.is_none_or(|value| value.as_str().is_some_and(identifier))
            && grant
                .session
                .as_deref()
                .is_none_or(|expected| { session.and_then(Value::as_str) == Some(expected) }),
        "archive read session denied"
    );
    Ok(())
}

/// Resolve a pinned stream or an explicitly derived native generation.
fn authorize_stream<'a>(
    grant: &Grant,
    streams: &HashMap<&str, &'a Stream>,
    request: &Value,
) -> Result<&'a Stream> {
    let requested = request["stream"]
        .as_str()
        .filter(|v| digest(v))
        .context("missing archive stream")?;
    let base = if let Some(proof) = request.get("generation") {
        let proof = Generation::deserialize(proof).context("invalid stream generation")?;
        ensure!(
            digest(proof.base_stream)
                && digest(proof.boundary)
                && requested == derived_stream(proof.base_stream, proof.boundary)
                && !streams.contains_key(requested),
            "invalid derived archive stream"
        );
        proof.base_stream
    } else {
        requested
    };
    ensure!(
        grant.streams.iter().any(|id| id == base),
        "archive stream denied"
    );
    let stream = streams
        .get(base)
        .copied()
        .context("missing archive stream binding")?;
    if let Stream::Native {
        session, origin, ..
    } = stream
    {
        ensure!(
            matches_if_present(request, "session", session)
                && matches_if_present(request, "origin", origin.as_str()),
            "native request binding mismatch"
        );
        if grant.op == Operation::Ingest {
            for event in request["events"]
                .as_array()
                .context("missing archive events")?
            {
                ensure!(
                    event["session"] == *session
                        && event["origin"] == origin.as_str()
                        && outside_maintenance(event),
                    "native event binding mismatch"
                );
            }
        }
    } else {
        ensure!(
            request.get("generation").is_none(),
            "projection streams cannot roll over"
        );
    }
    Ok(stream)
}

/// Derive a separate checkpoint namespace inside an authorized native stream.
/// The witness identifies a generation. It grants no additional session access.
fn derived_stream(base: &str, boundary: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"agent-memory:consolidation:native-generation:v1\0");
    digest.update(base.as_bytes());
    digest.update(boundary.as_bytes());
    format!("{:x}", digest.finalize())
}

/// Keep Bridge copies confined to explicitly enrolled primary sessions.
fn primary(streams: &[Stream], id: &str) -> bool {
    streams.iter().any(|entry| matches!(entry, Stream::Native {session,origin:NativeOrigin::Primary,..} if session==id))
}

/// Recheck a delivery against the authenticated request snapshot, never caller metadata.
pub(super) fn primary_target(scope: &Scope, bytes: &[u8], id: &str) -> bool {
    parse(bytes).is_ok_and(|p| {
        p.version == 1
            && p.workspace == scope.workspace
            && p.principal == scope.principal
            && primary(&p.streams, id)
    })
}

/// Verify each row's trusted pin and replace caller-supplied binding metadata.
fn normalize_projection(
    scope: &Scope,
    stream: &Stream,
    request: &Value,
    enrolled: &[Stream],
) -> Result<Value> {
    let Stream::Projection { events, .. } = stream else {
        bail!("projection requires a trusted source");
    };
    let pins: HashMap<_, _> = events
        .iter()
        .map(|pin| (pin.row_sha256.as_str(), &pin.binding))
        .collect();
    let mut used = HashSet::new();
    let mut normalized = request.clone();
    for event in normalized["events"]
        .as_array_mut()
        .context("missing projection events")?
    {
        let row = event
            .get("row")
            .filter(|row| row.is_object())
            .context("missing projection row")?;
        ensure!(
            outside_maintenance(event) && outside_maintenance(row),
            "maintenance projection denied"
        );
        let hash = row_digest(row)?;
        let binding = pins
            .get(hash.as_str())
            .copied()
            .context("projection row has no trusted pin")?;
        ensure!(
            used.insert(hash)
                && sources::project_enrolled(scope, binding, row, |id| primary(enrolled, id))
                    .is_some(),
            "invalid pinned projection row"
        );
        event["binding"] = binding.clone();
    }
    Ok(normalized)
}

/// Hash the compact row with stable object key order, including nested objects.
pub(super) fn row_digest(row: &Value) -> Result<String> {
    let mut canonical = row.clone();
    canonical.sort_all_objects();
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&canonical)?)
    ))
}

/// Validate a bounded, nonempty identity token.
fn identifier(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}

/// Match the lowercase representation generated by the service.
fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A request may omit identity claims, but supplied ones must match exactly.
fn matches_if_present(value: &Value, key: &str, expected: &str) -> bool {
    value
        .get(key)
        .is_none_or(|actual| actual.as_str() == Some(expected))
}

/// Require an explicit false marker when a request carries an exclusion field.
fn outside_maintenance(value: &Value) -> bool {
    value["origin"] != "maintenance"
        && ["maintenance", "consolidation"].into_iter().all(|key| {
            value
                .get(key)
                .is_none_or(|flag| flag.as_bool() == Some(false))
        })
}

/// Parse binding and socket JSON with duplicate detection at every object level.
pub(super) fn strict_json<'de, D>(deserializer: D) -> std::result::Result<Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    struct StrictVisitor;

    impl<'de> Visitor<'de> for StrictVisitor {
        type Value = StrictValue;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("JSON without duplicate keys")
        }
        fn visit_bool<E: Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
            Ok(StrictValue(Value::Bool(value)))
        }
        fn visit_i64<E: Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
            Ok(StrictValue(value.into()))
        }
        fn visit_u64<E: Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
            Ok(StrictValue(value.into()))
        }
        fn visit_f64<E: Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
            serde_json::Number::from_f64(value)
                .map(|number| StrictValue(Value::Number(number)))
                .ok_or_else(|| E::custom("invalid JSON number"))
        }
        fn visit_str<E: Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
            Ok(StrictValue(value.into()))
        }
        fn visit_unit<E: Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(StrictValue(Value::Null))
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while let Some(StrictValue(item)) = seq.next_element()? {
                items.push(item);
            }
            Ok(StrictValue(Value::Array(items)))
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut items = serde_json::Map::new();
            while let Some((key, StrictValue(value))) = map.next_entry()? {
                if items.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate JSON key"));
                }
            }
            Ok(StrictValue(Value::Object(items)))
        }
    }

    struct StrictValue(Value);

    impl<'de> Deserialize<'de> for StrictValue {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            d.deserialize_any(StrictVisitor)
        }
    }

    StrictValue::deserialize(deserializer).map(|value| value.0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ARCHIVE_UID: u32 = 4100;
    const WORKER_UID: u32 = 4200;
    const OWNER_UID: u32 = 4300;
    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NATIVE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PROJECTION: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const SESSION: &str = "worker-session";

    /// Create a pure policy fixture with scoped read and native capture grants.
    fn fixture() -> Value {
        json!({
            "version": 1, "workspace": "project", "principal": "reader",
            "archive_uid": ARCHIVE_UID, "worker_uids": [WORKER_UID],
            "grants": [
                {"uid": WORKER_UID, "token_sha256": TOKEN, "op": "read", "session": SESSION},
                {"uid": WORKER_UID, "token_sha256": TOKEN, "op": "checkpoint", "streams": [NATIVE]},
                {"uid": WORKER_UID, "token_sha256": TOKEN, "op": "ingest", "streams": [NATIVE]}
            ],
            "streams": [{"kind": "native", "id": NATIVE, "session": SESSION, "origin": "native_child"}]
        })
    }

    /// Check a synthetic request without trusting any filesystem or process identity.
    fn check(policy: &Value, request: &Value) -> Result<Value> {
        check_as(policy, WORKER_UID, request)
    }

    /// Validate a synthetic request from the specified peer UID.
    fn check_as(policy: &Value, uid: u32, request: &Value) -> Result<Value> {
        authorize_snapshot(
            serde_json::to_vec(policy)?,
            &scope(),
            ARCHIVE_UID,
            uid,
            TOKEN,
            request,
        )
        .map(|(request, _)| request)
    }

    /// Return the partition against which the synthetic policy is validated.
    fn scope() -> Scope {
        Scope {
            workspace: "project".into(),
            principal: "reader".into(),
        }
    }

    /// Return the original input bytes, including insignificant JSON whitespace.
    #[test]
    fn authorization_returns_verified_policy_snapshot() -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(&fixture())?;
        bytes.extend_from_slice(b"\n\n");
        let request = json!({"op":"read","tool":"memory_recall","args":{"session":SESSION}});
        let (authorized, snapshot) = authorize_snapshot(
            bytes.clone(),
            &scope(),
            ARCHIVE_UID,
            WORKER_UID,
            TOKEN,
            &request,
        )?;
        assert_eq!(authorized, request);
        assert_eq!(snapshot, bytes);
        Ok(())
    }

    #[test]
    fn authorization_accepts_a_policy_at_the_snapshot_limit() -> Result<()> {
        let mut bytes = serde_json::to_vec(&fixture())?;
        bytes.resize(MAX_POLICY_BYTES, b' ');
        let request = json!({"op":"read","tool":"memory_recall","args":{"session":SESSION}});
        let (authorized, mut snapshot) =
            authorize_snapshot(bytes, &scope(), ARCHIVE_UID, WORKER_UID, TOKEN, &request)?;
        assert_eq!(authorized, request);
        assert_eq!(snapshot.len(), MAX_POLICY_BYTES);

        snapshot.push(b' ');
        let result =
            authorize_snapshot(snapshot, &scope(), ARCHIVE_UID, WORKER_UID, TOKEN, &request);
        assert_eq!(
            result
                .err()
                .ok_or_else(|| anyhow::anyhow!("oversized policy accepted"))?
                .to_string(),
            "archive policy too large"
        );
        Ok(())
    }

    /// Discovery reveals no session and a narrow grant cannot enumerate. Changing
    /// enrollment leaves cursor authority intact but changing grant scope does not.
    #[test]
    fn structured_reads_require_their_own_current_session_grant() -> Result<()> {
        let mut policy = fixture();
        let get = json!({"op":"read_v1","tool":"memory_v1_restore",
            "args":{"workspace":"project","session":SESSION}});
        let list = json!({"op":"read_v1","tool":"memory_v1_sessions",
            "args":{"workspace":"project"}});
        let discover = json!({"op":"read_v1","tool":"memory_v1_capabilities",
            "args":{"workspace":"project","scope":"archive"}});
        let access = |policy: &Value, request: &Value| {
            read_access(
                &serde_json::to_vec(policy)?,
                &scope(),
                ARCHIVE_UID,
                WORKER_UID,
                TOKEN,
                request,
            )
        };
        assert!(access(&policy, &discover).is_err());
        policy["grants"][0]["op"] = json!("read_v1");
        let narrow = access(&policy, &get)?;
        assert!(!narrow.owner_wide);
        assert_eq!(access(&policy, &discover)?.binding, narrow.binding);
        assert!(access(&policy, &list).is_err());
        assert!(
            check(
                &policy,
                &json!({"op":"read","tool":"memory_restore",
            "args":{"session":SESSION}})
            )
            .is_err()
        );
        assert!(check_as(&policy, OWNER_UID, &get).is_err());
        for field in ["workspace", "session"] {
            let mut other = get.clone();
            other["args"][field] = json!("other");
            assert!(access(&policy, &other).is_err());
        }
        policy["streams"] = json!([]);
        policy["grants"] = json!([policy["grants"][0]]);
        assert_eq!(access(&policy, &get)?.binding, narrow.binding);
        policy["grants"][0]["owner_wide"] = json!(true);
        assert!(access(&policy, &get).is_err());
        policy["grants"][0] = json!({"uid":WORKER_UID,"token_sha256":TOKEN,
            "op":"read_v1","owner_wide":true});
        assert!(access(&policy, &list)?.owner_wide);
        assert_ne!(access(&policy, &get)?.binding, narrow.binding);
        policy["grants"] = json!([]);
        assert!(access(&policy, &get).is_err());
        Ok(())
    }

    /// A valid binding leaves the read shape intact and denies identity substitutions.
    #[test]
    fn read_binds_operation_scope_session_peer_and_capability() -> Result<()> {
        let raw_policy = fixture();
        let request = json!({"op":"read","tool":"memory_recall","args":{"session":SESSION}});
        assert_eq!(check(&raw_policy, &request)?, request);
        let policy = parse(&serde_json::to_vec(&raw_policy)?)?;
        assert!(
            validate(
                &policy,
                &scope(),
                ARCHIVE_UID,
                WORKER_UID,
                PROJECTION,
                &request
            )
            .is_err()
        );
        assert!(
            validate(
                &policy,
                &scope(),
                ARCHIVE_UID,
                WORKER_UID + 1,
                TOKEN,
                &request
            )
            .is_err()
        );
        assert!(
            validate(
                &policy,
                &scope(),
                ARCHIVE_UID + 1,
                WORKER_UID,
                TOKEN,
                &request
            )
            .is_err()
        );
        assert!(validate(&policy, &scope(), ARCHIVE_UID, ARCHIVE_UID, TOKEN, &request).is_err());
        for (field, value) in [
            ("op", json!("browse")),
            ("workspace", json!("other")),
            ("principal", json!("other")),
            ("args", json!({})),
            ("args", json!({"session": null})),
            ("args", json!({"session": "other"})),
        ] {
            let mut denied = request.clone();
            denied[field] = value;
            assert!(check(&raw_policy, &denied).is_err(), "{field}");
        }
        let mut denied = raw_policy;
        denied["worker_uids"] = json!([ARCHIVE_UID]);
        assert!(check(&denied, &request).is_err());
        Ok(())
    }

    /// Require explicit owner-wide authority where the service operates across sessions.
    #[test]
    fn owner_wide_authority_is_explicit_and_operation_specific() -> Result<()> {
        let mut policy = fixture();
        policy["grants"][0] = json!({
            "uid": WORKER_UID, "token_sha256": TOKEN, "op": "read", "owner_wide": true
        });
        let read = json!({"op": "read", "tool": "memory_sessions", "args": {}});
        assert_eq!(check(&policy, &read)?, read);
        for op in [
            "browse",
            "semantic",
            "forget",
            "pending",
            "clear_vectors",
            "prepare",
            "complete",
        ] {
            let request = json!({"op":op,"session":SESSION});
            assert!(check(&policy, &request).is_err(), "{op}");
            policy["grants"][0]["op"] = json!(op);
            assert_eq!(check(&policy, &request)?, request);
            policy["grants"][0]["owner_wide"] = json!(false);
            assert!(check(&policy, &request).is_err(), "{op}");
            policy["grants"][0] = json!({
                "uid": WORKER_UID, "token_sha256": TOKEN, "op": "read", "owner_wide": true
            });
        }
        Ok(())
    }

    /// Owner assertions, withdrawals and timelines are individually authorized.
    #[test]
    fn owner_authority_operations_require_dedicated_grants() -> Result<()> {
        const DEDICATED: [&str; 3] = ["assert_owner", "withdraw_owner", "timeline"];
        let owner_grant =
            |op| json!({"uid":OWNER_UID,"token_sha256":TOKEN,"op":op,"owner_wide":true});
        let mut scoped = fixture();
        let checkpoint = json!({"op":"checkpoint","stream":NATIVE});
        for granted in [
            "read",
            "browse",
            "semantic",
            "forget",
            "review",
            "pending",
            "clear_vectors",
            "prepare",
            "complete",
            "assert_owner",
            "withdraw_owner",
            "timeline",
        ] {
            scoped["grants"][0] = owner_grant(granted);
            // Confirm the other grants are valid so denials exercise operation matching.
            assert_eq!(check(&scoped, &checkpoint)?, checkpoint);
            for requested in DEDICATED {
                let request = json!({"op":requested});
                if requested == granted {
                    assert_eq!(check_as(&scoped, OWNER_UID, &request)?, request);
                } else {
                    assert!(
                        check_as(&scoped, OWNER_UID, &request).is_err(),
                        "{granted} -> {requested}"
                    );
                }
            }
        }
        for op in DEDICATED {
            for (field, value) in [
                ("owner_wide", json!(false)),
                ("session", json!(SESSION)),
                ("streams", json!([NATIVE])),
            ] {
                scoped["grants"][0] = owner_grant(op);
                scoped["grants"][0][field] = value;
                assert!(
                    check_as(&scoped, OWNER_UID, &json!({"op":op})).is_err(),
                    "{op}: {field}"
                );
            }
        }
        Ok(())
    }

    /// Worker classification denies owner writes even with exact grants.
    #[test]
    fn worker_uid_cannot_assert_or_withdraw_owner_authority() -> Result<()> {
        let mut policy = fixture();
        let grants = policy["grants"].as_array_mut().context("fixture grants")?;
        let operations = [
            "stats",
            "assert_owner",
            "withdraw_owner",
            "review",
            "timeline",
            "owner_apply",
            "owner_undo",
            "owner_recover",
        ];
        for op in operations {
            grants.push(json!({
                "uid": OWNER_UID, "token_sha256": TOKEN, "op": op, "owner_wide": true
            }));
        }
        for op in operations {
            let request = json!({"op": op});
            assert_eq!(check_as(&policy, OWNER_UID, &request)?, request);
        }
        policy["worker_uids"] = json!([WORKER_UID, OWNER_UID]);
        for op in operations.into_iter().filter(|op| *op != "timeline") {
            assert!(
                check_as(&policy, OWNER_UID, &json!({"op": op})).is_err(),
                "{op}"
            );
        }
        let timeline = json!({"op": "timeline"});
        assert_eq!(check_as(&policy, OWNER_UID, &timeline)?, timeline);
        Ok(())
    }

    /// Each assisted-promotion phase needs its own owner-wide grant for the exact UID
    /// and token. A scheduler UID listed among the workers keeps that grant, while it
    /// still cannot assert or withdraw owner authority.
    #[test]
    fn promotion_phases_require_dedicated_exact_grants() -> Result<()> {
        const PHASES: [&str; 3] = ["promote", "acknowledge", "reconcile"];
        for op in PHASES {
            let mut policy = fixture();
            policy["grants"][0] =
                json!({"uid": OWNER_UID, "token_sha256": TOKEN, "op": op, "owner_wide": true});
            let request = json!({"op": op, "principal": "reader"});
            assert_eq!(check_as(&policy, OWNER_UID, &request)?, request);
            assert!(check(&policy, &request).is_err(), "{op}: other UID");
            let mut foreign = request.clone();
            foreign["principal"] = json!("other");
            assert!(
                check_as(&policy, OWNER_UID, &foreign).is_err(),
                "{op}: principal"
            );
            let policy_snapshot = parse(&serde_json::to_vec(&policy)?)?;
            let other_token = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
            assert!(
                validate(
                    &policy_snapshot,
                    &scope(),
                    ARCHIVE_UID,
                    OWNER_UID,
                    other_token,
                    &request
                )
                .is_err(),
                "{op}: token"
            );
            for other in PHASES.into_iter().filter(|other| *other != op) {
                let denied = json!({"op": other});
                assert!(
                    check_as(&policy, OWNER_UID, &denied).is_err(),
                    "{op} -> {other}"
                );
            }
            let mut shared = policy.clone();
            shared["worker_uids"] = json!([WORKER_UID, OWNER_UID]);
            assert_eq!(check_as(&shared, OWNER_UID, &request)?, request, "{op}");
            shared["grants"][0]["op"] = json!("assert_owner");
            let assert = json!({"op": "assert_owner"});
            assert!(check_as(&shared, OWNER_UID, &assert).is_err(), "{op}");
            for (field, value) in [
                ("owner_wide", json!(false)),
                ("session", json!(SESSION)),
                ("streams", json!([NATIVE])),
            ] {
                let mut scoped = policy.clone();
                scoped["grants"][0][field] = value;
                assert!(
                    check_as(&scoped, OWNER_UID, &request).is_err(),
                    "{op}: {field}"
                );
            }
        }
        Ok(())
    }

    /// A derived checkpoint stays within its pinned base session and origin.
    #[test]
    fn native_ingest_and_checkpoint_share_the_trusted_stream_binding() -> Result<()> {
        let policy = fixture();
        let checkpoint = json!({"op":"checkpoint","stream":NATIVE});
        assert_eq!(check(&policy, &checkpoint)?, checkpoint);
        let stream = derived_stream(NATIVE, TOKEN);
        assert_eq!(
            stream,
            "99c246b5e788c651ad2015a9667206a81b4ddbefc53658c2c637df38ecb82e78"
        );
        let proof = json!({"base_stream":NATIVE,"boundary":TOKEN});
        let checkpoint = json!({"op":"checkpoint","stream":stream,"generation":proof});
        assert_eq!(check(&policy, &checkpoint)?, checkpoint);
        let ingest = json!({
            "op":"ingest","stream":stream,"generation":proof,
            "events":[{"session":SESSION,"origin":"native_child"}]
        });
        assert_eq!(check(&policy, &ingest)?, ingest);
        for (field, value) in [
            ("session", json!("other")),
            ("origin", json!("primary")),
            ("origin", json!("maintenance")),
            ("maintenance", json!(true)),
            ("consolidation", json!(true)),
        ] {
            let mut denied = ingest.clone();
            denied["events"][0][field] = value;
            assert!(check(&policy, &denied).is_err(), "{field}");
        }
        let mut denied = checkpoint.clone();
        denied["generation"]["base_stream"] = json!(PROJECTION);
        assert!(check(&policy, &denied).is_err());
        denied = checkpoint;
        denied["generation"]["boundary"] = json!(PROJECTION);
        assert!(check(&policy, &denied).is_err());
        Ok(())
    }

    /// A signed delivery pin does not replace primary-session enrollment.
    #[test]
    fn projection_delivery_requires_current_primary() -> Result<()> {
        let row = json!({"session":SESSION,"id":"17","title":"agent","at":123,"kind":"bridge_delivery","actor":"agent","text":"ready"});
        let binding = json!({
            "workspace":"project","principal":"reader","store":"run-store",
            "container":"execution","session":SESSION,"event_id":"17",
            "wire":{"kind":"run_normalized","event_kind":"bridge_delivery","at":123,"route":"run:run-store:execution"},
            "sender":{"workspace":"project","binding":"sender","grants":["reader"],"actor":"agent"},
            "recipients":[{"workspace":"project","binding":"recipient","grants":["reader"],"address":format!("dobi/codex/codex-agent-codex/{SESSION}")}]
        });
        let mut policy = fixture();
        policy["grants"][0] =
            json!({"uid":WORKER_UID,"token_sha256":TOKEN,"op":"projection","streams":[PROJECTION]});
        policy["streams"].as_array_mut().context("streams")?.push(json!({
            "kind":"projection","id":PROJECTION,"source":"run","store":"run-store",
            "container":"execution","events":[{"row_sha256":row_digest(&row)?,"binding":binding}]
        }));
        let req = json!({"op":"projection","stream":PROJECTION,"events":[{"row":row}]});
        assert!(check(&policy, &req).is_err());
        policy["streams"][0]["origin"] = json!("primary");
        assert_eq!(check(&policy, &req)?["events"][0]["binding"], binding);
        policy["streams"][0]["session"] = json!("other");
        assert!(check(&policy, &req).is_err());
        Ok(())
    }

    /// Verify that a projection uses the independently pinned row and replaces its binding.
    #[test]
    fn projection_rejects_unpinned_or_ambiguous_evidence() -> Result<()> {
        const TOOL: &str = "agent_bridge/bridge_send";
        const ROUTE: &str = "host/codex/store/parent";
        let binding = json!({
            "workspace":"project","principal":"reader","store":"run-store",
            "container":"execution","session":SESSION,"event_id":"17",
            "wire":{"kind":"bridge_send","tool":TOOL},
            "sender":{"workspace":"project","binding":"sender","grants":["reader"],"actor":"agent"},
            "recipients":[{"workspace":"project","binding":"recipient","grants":["reader"],"address":ROUTE}]
        });
        let row = json!({
            "seq":17,"role":"tool_call","name":TOOL,"at":1765000000.125,
            "content_complete":true,
            "content":json!({"address":ROUTE,"message":"Test failed"}).to_string()
        });
        let pin = json!({"row_sha256": row_digest(&row)?, "binding": binding});
        let mut policy = fixture();
        policy["grants"]
            .as_array_mut()
            .context("fixture grants")?
            .push(json!({
                "uid": WORKER_UID, "token_sha256": TOKEN, "op": "projection", "streams": [PROJECTION]
            }));
        policy["streams"]
            .as_array_mut()
            .context("fixture streams")?
            .push(json!({
                "kind":"projection","id":PROJECTION,"source":"run","store":"run-store",
                "container":"execution","events":[pin]
            }));
        let request = json!({
            "op":"projection","stream":PROJECTION,
            "events":[{"row":row,"binding":{"session":"forged"}}]
        });
        assert_eq!(check(&policy, &request)?["events"][0]["binding"], binding);

        let mut denied = request.clone();
        denied["events"][0]["row"]["content"] = json!("forged");
        assert!(check(&policy, &denied).is_err());
        let mut wrong_id = policy.clone();
        wrong_id["streams"][1]["events"][0]["binding"]["event_id"] = json!("19");
        assert!(check(&wrong_id, &request).is_err());
        let mut wrong_source = policy.clone();
        wrong_source["streams"][1]["source"] = json!("pool");
        assert!(check(&wrong_source, &request).is_err());
        policy["streams"][1]["events"]
            .as_array_mut()
            .context("fixture pins")?
            .push(pin);
        assert!(check(&policy, &request).is_err());
        Ok(())
    }

    #[test]
    fn normalized_projection_requires_exact_row_pin_and_matching_source() -> Result<()> {
        let at = 1_765_000_000_125_i64;
        for (source, other_source, kind) in [("run", "pool", "user"), ("pool", "run", "decision")] {
            let row = json!({
                "session": SESSION, "title": "Synthetic journal", "id": "17", "at": at,
                "actor": "unknown", "kind": kind, "text": "Test failed"
            });
            let binding = json!({
                "workspace": "project", "principal": "reader", "store": "store",
                "container": "container", "session": SESSION, "event_id": "17",
                "wire": {
                    "kind": format!("{source}_normalized"), "route": format!("{source}:store:container"),
                    "at": at, "event_kind": kind
                },
                "sender": {"workspace": "project", "binding": "sender", "grants": ["reader"], "actor": "unknown"},
                "recipients": [
                    {"workspace": "project", "binding": "recipient", "grants": ["reader"], "address": "recipient-route"}
                ]
            });
            let mut policy = fixture();
            policy["grants"] = json!([{
                "uid": WORKER_UID, "token_sha256": TOKEN, "op": "projection", "streams": [PROJECTION]
            }]);
            policy["streams"] = json!([{
                "kind": "projection", "id": PROJECTION, "source": source, "store": "store",
                "container": "container", "events": [{"row_sha256": row_digest(&row)?, "binding": binding}]
            }]);
            let request = json!({
                "op": "projection", "stream": PROJECTION,
                "events": [{"row": row, "binding": {"sender": {"actor": "owner"}, "trusted": true}}]
            });
            assert_eq!(check(&policy, &request)?["events"][0]["binding"], binding);
            for field in ["title", "text"] {
                let mut tampered = request.clone();
                tampered["events"][0]["row"][field] = json!("Edited after pinning");
                assert!(check(&policy, &tampered).is_err(), "{field}");
            }
            policy["streams"][0]["source"] = json!(other_source);
            assert!(check(&policy, &request).is_err(), "{source}");
        }
        Ok(())
    }

    /// Missing, duplicate, and unsupported policy authority fails closed.
    #[test]
    fn invalid_policy_cannot_grant_access() -> Result<()> {
        let raw = fixture();
        let encoded = serde_json::to_string(&raw)?;
        assert!(parse(encoded.replacen('{', r#"{"version":1,"#, 1).as_bytes()).is_err());
        assert!(parse(encoded.replacen('{', r#"{"unknown":0,"#, 1).as_bytes()).is_err());
        let mut duplicate_binding =
            serde_json::Deserializer::from_str(r#"{"wire":{"kind":1,"kind":2}}"#);
        assert!(strict_json(&mut duplicate_binding).is_err());

        let request = json!({"op":"checkpoint","stream":NATIVE});
        let mut denied = raw.clone();
        denied["version"] = json!(2);
        assert!(check(&denied, &request).is_err());
        denied = raw.clone();
        denied["grants"]
            .as_array_mut()
            .context("fixture grants")?
            .push(raw["grants"][1].clone());
        assert!(check(&denied, &request).is_err());
        denied = raw.clone();
        denied["streams"]
            .as_array_mut()
            .context("fixture streams")?
            .push(raw["streams"][0].clone());
        assert!(check(&denied, &request).is_err());
        denied = raw.clone();
        denied["streams"][0]["origin"] = json!("maintenance");
        assert!(check(&denied, &request).is_err());
        denied = raw;
        denied["streams"] = json!([]);
        assert!(check(&denied, &request).is_err());
        Ok(())
    }
}
