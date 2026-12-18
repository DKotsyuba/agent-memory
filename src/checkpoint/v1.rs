//! Explicit, task-scoped checkpoint API. Every operation uses the kernel peer
//! and the same complete served-workspace snapshot as the legacy dispatcher.

mod storage;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "source-run", target_os = "linux"))]
pub(crate) use tests::initialize_notes;

use agent_memory_core::{
    notes,
    redact::{self, Redactor},
};
use agent_memory_mcp::{CheckpointDraft, MAX_DOCUMENT_FRAME, Page, spaces_v1 as api};
use rusqlite::{Connection, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Actor, Caller, Evidence, SELF_EXECUTION, Scope, evidence, run_id, store, validate_draft,
    validate_task,
};
use crate::config::Workspace;

const CAPABILITIES: &str = "memory_v1_capabilities";
const GET: &str = "memory_v1_checkpoint_get";
const SAVE: &str = "memory_v1_checkpoint_save";
const FINGERPRINT_VERSION: i64 = 1;
const MAX_DRAFT_BYTES: usize = 16_384;

/// Fail closed without exposing SQLite diagnostics, authored fields or execution IDs.
#[derive(Debug)]
enum Failure {
    Invalid,
    Forbidden,
    Missing,
    Store,
    Revision(i64),
    Key,
    Unavailable,
    Busy,
    Unsupported,
}

impl Failure {
    /// Only contention is retryable. Revision details are restricted to an
    /// already authorized task.
    fn envelope(self) -> Value {
        let code = match self {
            Self::Invalid => "invalid_arguments",
            Self::Forbidden => "forbidden",
            Self::Missing => "not_found",
            Self::Store => "store_mismatch",
            Self::Revision(_) => "revision_conflict",
            Self::Key => "idempotency_mismatch",
            Self::Unavailable => "result_unavailable",
            Self::Busy => "busy",
            Self::Unsupported => "unsupported_feature",
        };
        let mut value = api::failure(code, matches!(self, Self::Busy));
        if let Self::Revision(revision) = self {
            value["error"]["details"] = json!({"current_revision":revision});
        }
        value
    }

    /// Missing private storage reveals no provisioning state to an ordinary peer.
    fn absent(as_owner: bool) -> Self {
        if as_owner {
            Self::Unavailable
        } else {
            Self::Forbidden
        }
    }
}

impl From<anyhow::Error> for Failure {
    /// Preserve SQLite contention through the shared store-opening helpers.
    fn from(error: anyhow::Error) -> Self {
        match error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
        {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::Busy,
            _ => Self::Unavailable,
        }
    }
}

impl From<rusqlite::Error> for Failure {
    /// Use the same error policy for queries and commit failures.
    fn from(error: rusqlite::Error) -> Self {
        Self::from(anyhow::Error::from(error))
    }
}

/// Discovery is the only method that may initialize checkpoint storage.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Discovery {
    workspace: String,
    scope: String,
    store_id: String,
}

/// Selectors shared by reads and writes. Absence of execution requests owner authority.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selector {
    workspace: String,
    store_id: String,
    checkpoint_store_id: String,
    task: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<String>,
}

/// Hold only the sanitized draft and the fingerprint of the original request.
/// Neither a raw request nor any checkpoint text goes into a receipt.
struct Save {
    key: String,
    expected: i64,
    draft: String,
    assignee: String,
    fingerprint: [u8; 32],
}

/// Match the UUIDv4 grammar used by the notes operation namespace.
fn uuid_v4(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Each public generation has a store-specific prefix and 32 lowercase hex digits.
fn generation_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

/// Validate checkpoint IDs supplied by clients and read from private storage.
fn checkpoint_id(value: &str) -> bool {
    generation_id(value, "cp_")
}

/// Reject positional struct decoding and object-shaped enum variants. Serde
/// fills the v1 empty lists and false review flags before canonical hashing.
fn decode_draft(value: Value) -> Result<CheckpointDraft, Failure> {
    if !value.is_object()
        || value
            .get("runs")
            .and_then(Value::as_array)
            .is_some_and(|rows| rows.iter().any(|r| !r.is_object()))
        || value
            .get("links")
            .and_then(Value::as_array)
            .is_some_and(|rows| {
                rows.iter()
                    .any(|r| !r.get("kind").is_some_and(Value::is_string))
            })
    {
        return Err(Failure::Invalid);
    }
    serde_json::from_value(value).map_err(|_| Failure::Invalid)
}

/// Normalize the operation key and defaults, preserving original text, array
/// order and execution selector in the hash before redaction or trimming.
fn parse_task(
    method: &str,
    mut value: Value,
    redactor: &Redactor,
) -> Result<(Selector, Option<Save>), Failure> {
    let obj = value.as_object_mut().ok_or(Failure::Invalid)?;
    let raw = if method == SAVE {
        let key = obj.remove("idempotency_key").ok_or(Failure::Invalid)?;
        let key = key
            .as_str()
            .filter(|s| uuid_v4(s))
            .ok_or(Failure::Invalid)?
            .to_ascii_lowercase();
        if !redact::safe_identifier(redactor, &key) {
            return Err(Failure::Invalid);
        }
        let expected = obj
            .remove("expect_revision")
            .and_then(|v| v.as_i64())
            .filter(|r| (0..i64::MAX).contains(r))
            .ok_or(Failure::Invalid)?;
        let draft = decode_draft(obj.remove("draft").ok_or(Failure::Invalid)?)?;
        Some((key, expected, draft))
    } else {
        None
    };
    let selector: Selector = serde_json::from_value(value).map_err(|_| Failure::Invalid)?;
    validate_task(&selector.task, redactor).map_err(|_| Failure::Invalid)?;
    if !checkpoint_id(&selector.checkpoint_store_id)
        || selector.execution.as_deref().is_some_and(|id| {
            (id != SELF_EXECUTION && !run_id(id)) || !redact::safe_identifier(redactor, id)
        })
    {
        return Err(Failure::Invalid);
    }
    let Some((key, expected, mut draft)) = raw else {
        return Ok((selector, None));
    };
    let mut canonical = json!(selector);
    canonical["api_version"] = json!(1);
    canonical["method"] = json!(SAVE);
    canonical["expect_revision"] = json!(expected);
    canonical["draft"] = json!(draft);
    canonical.sort_all_objects();
    let fingerprint = Sha256::digest(canonical.to_string().as_bytes()).into();
    validate_draft(&mut draft, redactor).map_err(|_| Failure::Invalid)?;
    let assignee = draft.assignee.clone();
    let draft = serde_json::to_string(&draft).map_err(|_| Failure::Invalid)?;
    if draft.len() > MAX_DRAFT_BYTES {
        return Err(Failure::Invalid);
    }
    Ok((
        selector,
        Some(Save {
            key,
            expected,
            draft,
            assignee,
            fingerprint,
        }),
    ))
}

/// Read only a bound, current notes store. Retain the read transaction on
/// this dedicated connection through reconciliation, then close it on drop.
/// A checkpoint save never creates, migrates or writes the notes database.
fn pinned_notes(workspace: &Workspace) -> Result<(Connection, String), Failure> {
    let conn = evidence::open_notes(workspace)?;
    conn.execute_batch("BEGIN")?;
    notes::spaces_v1::verify_workspace_binding(&conn, &workspace.name).map_err(|error| {
        if error.is::<notes::NoteError>() {
            Failure::Store
        } else {
            Failure::from(error)
        }
    })?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != notes::SCHEMA_VERSION {
        return Err(Failure::Unavailable);
    }
    let id = conn.query_row(
        "SELECT s.value FROM note_meta s JOIN note_meta w
         WHERE s.key='store_id' AND w.key='spaces_workspace' AND w.value=?",
        [&workspace.name],
        |r| r.get(0),
    )?;
    Ok((conn, id))
}

/// Return the checkpoint-only catalog. Only a verified owner may provision it,
/// and only after checking that the notes generation is still current.
fn discover(workspace: &Workspace, caller: &Caller, value: Value) -> Result<Value, Failure> {
    let request: Discovery = serde_json::from_value(value).map_err(|_| Failure::Invalid)?;
    if request.scope != "checkpoints" || request.workspace != workspace.name {
        return Err(Failure::Invalid);
    }
    if caller.is_owner && pinned_notes(workspace)?.1 != request.store_id {
        return Err(Failure::Store);
    }
    let mut conn =
        store::open(workspace, caller.is_owner)?.ok_or_else(|| Failure::absent(caller.is_owner))?;
    let tx = if caller.is_owner {
        store::begin(&mut conn)?
    } else {
        conn.transaction()?
    };
    let (_notes, id) = pinned_notes(workspace)?;
    if id != request.store_id {
        return Err(Failure::Store);
    }
    let generation = storage::generation(&tx, Scope::of(workspace)?, caller.is_owner)?
        .ok_or_else(|| Failure::absent(caller.is_owner))?;
    tx.commit()?;
    Ok(
        json!({"ok":true,"data":{"api_version":1,"scope":"checkpoints","store_id":id,
        "checkpoint_store_id":generation,"methods":[GET,SAVE],"can_manage_checkpoints":caller.is_owner}}),
    )
}

/// Read the current grant and assignment inside the checkpoint transaction,
/// after any writer wait. An execution claim never confers owner authority.
fn task(
    workspace: &Workspace,
    workspaces: &[&Workspace],
    redactor: &Redactor,
    caller: &Caller,
    selector: Selector,
    save: Option<Save>,
) -> Result<Value, Failure> {
    if selector.execution.is_none() && !caller.is_owner {
        return Err(Failure::Forbidden);
    }
    let as_owner = caller.is_owner && selector.execution.is_none();
    let access = if save.is_some() {
        store::Access::ExistingWriter
    } else {
        store::Access::Read
    };
    let mut conn = store::open_with(workspace, access)?.ok_or_else(|| Failure::absent(as_owner))?;
    let tx = if save.is_some() {
        store::begin(&mut conn)?
    } else {
        conn.transaction()?
    };
    let generation = storage::generation(&tx, Scope::of(workspace)?, false)?
        .ok_or_else(|| Failure::absent(as_owner))?;
    let (notes, store_id) = pinned_notes(workspace)?;
    let evidence = Evidence::with_notes(workspace, workspaces, redactor, Some(notes));
    let actor = Actor::authorize(caller.is_owner, selector.execution.as_deref(), || {
        caller.execution(&evidence)
    })
    .map_err(|_| Failure::Forbidden)?;
    let head = storage::head(&tx, &selector.task)?;
    if matches!(actor, Actor::Worker(_))
        && !head.as_ref().is_some_and(|h| actor.may_read(&h.assignee))
    {
        return Err(Failure::Forbidden);
    }
    if generation != selector.checkpoint_store_id
        || store_id != selector.store_id
        || head.as_ref().is_some_and(|h| h.store_id != store_id)
    {
        return Err(Failure::Store);
    }
    let result = if let Some(intent) = save {
        if actor == Actor::Owner && !evidence.run_visible(&intent.assignee) {
            return Err(Failure::Forbidden);
        }
        storage::save(&tx, &selector, &intent, caller.uid, &actor, head.as_ref())?
    } else {
        let head = head.ok_or(Failure::Missing)?;
        let mut saved: CheckpointDraft =
            serde_json::from_str(&head.draft).map_err(|_| Failure::Unavailable)?;
        if saved.assignee != head.assignee {
            return Err(Failure::Unavailable);
        }
        validate_draft(&mut saved, redactor).map_err(|_| Failure::Unavailable)?;
        let mut current = evidence.reconcile(&saved);
        evidence.restrict_history(&mut current);
        json!({"ok":true,"data":{"task":selector.task,"revision":head.revision,"saved":saved,"current":current}})
    };
    tx.commit()?;
    Ok(result)
}

/// Validate routing, notes generation syntax and shape before opening any store. The
/// resident separately checks notes policy and rejects duplicate JSON keys.
fn run(
    workspace: &Workspace,
    workspaces: &[&Workspace],
    redactor: &Redactor,
    caller: &Caller,
    method: &str,
    arguments: Value,
) -> Result<Value, Failure> {
    let args = arguments.as_object().ok_or(Failure::Invalid)?;
    if args.values().any(Value::is_null)
        || args.get("workspace").and_then(Value::as_str) != Some(workspace.name.as_str())
        || args
            .get("store_id")
            .and_then(Value::as_str)
            .is_none_or(|id| !generation_id(id, "db_"))
    {
        return Err(Failure::Invalid);
    }
    if !workspaces.iter().any(|w| std::ptr::eq(workspace, *w)) {
        return Err(Failure::Forbidden);
    }
    match method {
        CAPABILITIES => discover(workspace, caller, arguments),
        GET | SAVE => {
            let (selector, save) = parse_task(method, arguments, redactor)?;
            task(workspace, workspaces, redactor, caller, selector, save)
        }
        _ => Err(Failure::Unsupported),
    }
}

/// Dispatch on the resident's bounded blocking lane, using the exact selected
/// workspace and complete registration view. All errors are public envelopes.
pub(crate) fn execute(
    workspace: &Workspace,
    workspaces: &[&Workspace],
    redactor: &Redactor,
    caller: &Caller,
    method: &str,
    arguments: Value,
) -> Page {
    let response = run(workspace, workspaces, redactor, caller, method, arguments)
        .unwrap_or_else(Failure::envelope);
    if serde_json::to_vec(&response).is_ok_and(|bytes| bytes.len() < MAX_DOCUMENT_FRAME - 1024) {
        api::page(response)
    } else {
        api::page(Failure::Unavailable.envelope())
    }
}
