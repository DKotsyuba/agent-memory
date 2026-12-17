//! General-space API v1. The resident authenticates the peer and authorizes each
//! call before opening the selected notes store, including retries.

mod input;
#[cfg(test)]
mod tests;

use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    Author, Limits, NoteError, State, batch,
    write::{self, Context},
};
use crate::redact::Redactor;
use input::{Batch, Request};

const CAPABILITIES: &str = "memory_v1_capabilities";
const GET: &str = "memory_v1_note_get";
const ADD: &str = "memory_v1_note_add_batch";
const UPDATE: &str = "memory_v1_note_update_batch";
const FINGERPRINT_VERSION: i64 = 1;
const MAX_NOTE_BYTES: usize = 240 * 1024;

/// The complete structured result. Only mutations carry a replay flag.
#[derive(Debug, Serialize)]
pub struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Box<Data>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replayed: Option<bool>,
    #[serde(skip)]
    changed: bool,
}

impl Response {
    /// Whether the resident should return a successful tool result.
    pub fn ok(&self) -> bool {
        self.ok
    }

    /// True only when a newly committed batch changed the notes projection.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Build a success for a read or a staged mutation awaiting commit.
    fn success(data: Data, replayed: Option<bool>, changed: bool) -> Self {
        Self {
            ok: true,
            data: Some(Box::new(data)),
            error: None,
            replayed,
            changed,
        }
    }

    /// Refusals carry neither a partial result nor a projection hint.
    fn failure(error: Failure) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(error),
            replayed: None,
            changed: false,
        }
    }
}

/// Workspace-specific request bounds in effect for the selected notes store.
#[derive(Debug, Serialize)]
struct Bounds {
    max_items: usize,
    max_bytes: usize,
    max_note_bytes: usize,
    title_max_chars: usize,
    body_max_bytes: usize,
    document_body_max_bytes: usize,
    field_max_bytes: usize,
}

/// Success payloads share the same envelope on the socket and MCP boundaries.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Data {
    Capabilities {
        api_version: u8,
        store_id: String,
        general_space_id: String,
        methods: [&'static str; 4],
        can_manage_spaces: bool,
        limits: Bounds,
    },
    Note {
        space_id: String,
        note_id: String,
        revision: i64,
        current_state: State,
        category: String,
        title: String,
        body: String,
        fields: Map<String, Value>,
    },
    Batch {
        items: Vec<ItemResult>,
    },
}

/// A committed result contains no note content, author hints or time-sensitive state.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemResult {
    key: String,
    space_id: String,
    note_id: String,
    revision: i64,
    deduplicated: bool,
}

/// Only disclose the known correlation key and conflicts inside the selected space.
#[derive(Debug, Default, Serialize)]
struct Details {
    #[serde(skip_serializing_if = "Option::is_none")]
    item_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note_id: Option<String>,
}

/// Stable rejection with no raw input, storage diagnostics or legacy error text.
#[derive(Debug, Serialize)]
struct Failure {
    code: &'static str,
    retryable: bool,
    details: Details,
}

impl Failure {
    /// Only contention and transient service errors recommend a bounded retry.
    fn new(code: &'static str) -> Self {
        Self {
            code,
            retryable: matches!(code, "busy" | "unavailable"),
            details: Details::default(),
        }
    }

    /// Shape and note validation errors use the same public code.
    fn invalid() -> Self {
        Self::new("invalid_arguments")
    }

    /// Attach only a previously validated item key.
    fn item(mut self, key: &str) -> Self {
        self.details.item_key = Some(key.to_owned());
        self
    }
}

impl From<rusqlite::Error> for Failure {
    /// Classify lock contention even when the transaction never began.
    fn from(error: rusqlite::Error) -> Self {
        Self::from(anyhow::Error::from(error))
    }
}

impl From<anyhow::Error> for Failure {
    /// Translate the shared writer's structured errors without inspecting messages.
    fn from(error: anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<NoteError>() {
            return Self::new(match error.code {
                "note_quota" => "quota_exceeded",
                "note_too_large" => "note_too_large",
                "notes_disabled" | "note_forbidden" => "forbidden",
                "note_not_found" => "not_found",
                "note_conflict" if error.field.as_deref() == Some("external_id") => {
                    "external_id_conflict"
                }
                "note_conflict" => "duplicate",
                _ => "invalid_arguments",
            });
        }
        if let Some(write::Duplicate(id)) = error.downcast_ref() {
            let mut failure = Self::new("duplicate");
            failure.details.note_id = Some(format!("note-{id}"));
            return failure;
        }
        match error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
        {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::new("busy"),
            _ => Self::new("unavailable"),
        }
    }
}

/// Check the method and public JSON shape before lazy store creation. The transport
/// must reject duplicate JSON keys before constructing a Value. Dynamic constraints
/// (workspace credentials, current category, revision and quotas) run in execute.
pub fn validate_arguments(method: &str, arguments: &Value) -> Result<(), Response> {
    let redactor = Redactor::with_key(None).map_err(|error| Response::failure(error.into()))?;
    input::parse(method, arguments.clone(), &redactor)
        .map(|_| ())
        .map_err(Response::failure)
}

/// Run an authorized request with the authenticated peer UID in author. The caller
/// must check access, profile and routing on every request and reject duplicate JSON
/// keys before decoding. Return success only after the notes transaction commits.
pub fn execute(
    conn: &mut Connection,
    ctx: &Context<'_>,
    author: &Author,
    method: &str,
    arguments: Value,
) -> Response {
    run(conn, ctx, author, method, arguments).unwrap_or_else(Response::failure)
}

/// Read the canonical name chosen by the first successful v1 call, if any.
fn bound_workspace(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM main.note_meta WHERE key='spaces_workspace'",
        [],
        |r| r.get(0),
    )
    .optional()
}

/// Verify identity and binding in one read snapshot without creating or migrating
/// a store. Accept a pristine file or unbound legacy store. Reuse an existing
/// transaction so a writer checks the same binding it will mutate under.
pub fn verify_workspace_binding(conn: &Connection, workspace: &str) -> Result<()> {
    let snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = snapshot.as_deref().unwrap_or(conn);
    if super::db::schema_version(conn)? == 0 {
        return Ok(());
    }
    if bound_workspace(conn)?.is_some_and(|name| name != workspace) {
        return Err(NoteError::forbidden("notes store belongs to a different workspace").into());
    }
    Ok(())
}

/// Bind only an empty store or one whose entire legacy history belongs to this
/// workspace. An unsuccessful first request rolls back the binding as well.
fn bind_workspace(tx: &Transaction<'_>, workspace: &str) -> Result<(), Failure> {
    if let Some(name) = bound_workspace(tx)? {
        return if name == workspace {
            Ok(())
        } else {
            Err(Failure::new("store_mismatch"))
        };
    }
    let foreign: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM notes WHERE workspace<>?)",
        [workspace],
        |r| r.get(0),
    )?;
    if foreign {
        return Err(Failure::new("store_mismatch"));
    }
    tx.execute(
        "INSERT INTO note_meta(key,value) VALUES('spaces_workspace',?)",
        [workspace],
    )?;
    Ok(())
}

/// Bind and check the workspace and generation within the same snapshot as
/// the requested read or the serialized batch and receipt lookup.
fn run(
    conn: &mut Connection,
    ctx: &Context<'_>,
    author: &Author,
    method: &str,
    arguments: Value,
) -> Result<Response, Failure> {
    if !ctx.limits.enabled || ctx.batch.is_some() {
        return Err(Failure::new("forbidden"));
    }
    let request = input::parse(method, arguments, ctx.redactor)?;
    let workspace = match &request {
        Request::Capabilities(workspace) => workspace,
        Request::Get(args) => &args.workspace,
        Request::Batch(args) => &args.workspace,
    };
    if workspace != ctx.workspace {
        return Err(Failure::new("forbidden"));
    }
    let tx = if matches!(request, Request::Batch(_) | Request::Capabilities(_)) {
        write::begin(conn)?
    } else {
        conn.transaction()?
    };
    let (store, general): (String, String) = tx.query_row(
        "SELECT s.value,g.value FROM note_meta s, note_meta g
         WHERE s.key='store_id' AND g.key='general_space_id'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let requested_store = match &request {
        Request::Capabilities(_) => None,
        Request::Get(args) => Some(&args.store_id),
        Request::Batch(args) => Some(&args.store_id),
    };
    if requested_store.is_some_and(|id| id != &store) {
        return Err(Failure::new("store_mismatch"));
    }
    bind_workspace(&tx, workspace)?;
    let result = match request {
        Request::Capabilities(_) => {
            Response::success(capabilities(ctx.limits, store, general), None, false)
        }
        Request::Get(args) => {
            if args.space_id != general {
                return Err(Failure::new("not_found"));
            }
            let id = input::note_id(&args.note_id)?;
            Response::success(
                point_data(&tx, &general, id, args.revision, false)?,
                None,
                false,
            )
        }
        Request::Batch(args) => apply(&tx, ctx, author, method, args, &general)?,
    };
    tx.commit()?;
    Ok(result)
}

/// Rotate a restored, offline store before the operator reopens it for writes.
/// Existing keys stay reserved. This is deliberately absent from public dispatch.
pub fn rotate_store_id(conn: &mut Connection) -> Result<String> {
    let tx = write::begin(conn)?;
    let id = tx.query_row(
        "UPDATE note_meta SET value='db_' || lower(hex(randomblob(16))) WHERE key='store_id' RETURNING value",
        [], |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(id)
}

/// Advertise only implemented methods and the limits used by the shared writer.
fn capabilities(limits: &Limits, store_id: String, general_space_id: String) -> Data {
    Data::Capabilities {
        api_version: 1,
        store_id,
        general_space_id,
        methods: [CAPABILITIES, GET, ADD, UPDATE],
        can_manage_spaces: false,
        limits: Bounds {
            max_items: batch::MAX_ITEMS,
            max_bytes: batch::MAX_BYTES,
            max_note_bytes: MAX_NOTE_BYTES,
            title_max_chars: limits.title_max_chars,
            body_max_bytes: limits.body_max_bytes,
            document_body_max_bytes: limits.document_body_max_bytes,
            field_max_bytes: limits.field_max_bytes,
        },
    }
}

/// Read the mutable head separately from the content saved at a revision.
fn current(tx: &Connection, id: i64) -> Result<(String, i64, State), Failure> {
    let (category, revision, state): (String, i64, String) = tx
        .query_row(
            "SELECT category,revision,state FROM notes WHERE id=? AND space_slot=1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| Failure::new("not_found"))?;
    Ok((
        category,
        revision,
        State::parse(&state).ok_or_else(|| Failure::new("not_found"))?,
    ))
}

/// Required content of note_revisions.fields. Missing history must never be
/// reconstructed from a mutable note, the journal or a receipt.
#[derive(Deserialize)]
struct RevisionFields {
    category: String,
    fields: Map<String, Value>,
}

/// Current and exact reads both return immutable revision data with today's
/// lifecycle state. A staged write must fit even after the state changes.
fn point_data(
    tx: &Connection,
    space_id: &str,
    id: i64,
    requested: Option<i64>,
    reserve_state: bool,
) -> Result<Data, Failure> {
    let (_, latest, current_state) = current(tx, id)?;
    let revision = requested.unwrap_or(latest);
    let unavailable = || Failure::new("revision_unavailable");
    let (title, body, stored): (String, String, String) = tx
        .query_row(
            "SELECT title,body,fields FROM note_revisions WHERE note_id=? AND revision=?",
            params![id, revision],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(unavailable)?;
    let RevisionFields {
        category,
        mut fields,
    } = serde_json::from_str(&stored).map_err(|_| unavailable())?;
    if category == "task"
        && let Some(parent) = fields.get("parent").and_then(Value::as_i64)
    {
        fields.insert("parent".into(), Value::String(format!("note-{parent}")));
    }
    let data = Data::Note {
        space_id: space_id.to_owned(),
        note_id: format!("note-{id}"),
        revision,
        current_state,
        category,
        title,
        body,
        fields,
    };
    let reserve = if reserve_state {
        State::Superseded
            .as_str()
            .len()
            .saturating_sub(current_state.as_str().len())
    } else {
        0
    };
    if serde_json::to_vec(&data)
        .map_err(|_| Failure::new("unavailable"))?
        .len()
        + reserve
        > MAX_NOTE_BYTES
    {
        return Err(Failure::new("note_too_large"));
    }
    Ok(data)
}

/// Persistent operation identity is global to the notes store, even across UIDs.
struct Saved {
    actor: String,
    version: i64,
    method: String,
    fingerprint: Vec<u8>,
    receipt: String,
}

/// Look up the key before current note, quota or duplicate checks. A new receipt
/// costs one mutation when there are no journaled changes. Every failure rolls
/// back the caller-owned transaction, including journal and receipt.
fn apply(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    method: &str,
    mut args: Batch,
    general: &str,
) -> Result<Response, Failure> {
    let actor = format!("v1:{}", author.uid);
    let saved = tx
        .query_row(
            "SELECT actor,fingerprint_version,method,fingerprint,receipt FROM note_write_receipts
         WHERE request_key=? AND fingerprint_version IS NOT NULL",
            [&args.idempotency_key],
            |r| {
                Ok(Saved {
                    actor: r.get(0)?,
                    version: r.get(1)?,
                    method: r.get(2)?,
                    fingerprint: r.get(3)?,
                    receipt: r.get(4)?,
                })
            },
        )
        .optional()?;
    if let Some(saved) = saved {
        if saved.actor != actor {
            return Err(Failure::new("result_unavailable"));
        }
        if saved.method != method || saved.fingerprint != args.fingerprint(saved.version, method)? {
            return Err(Failure::new("idempotency_mismatch"));
        }
        let items: Vec<ItemResult> =
            serde_json::from_str(&saved.receipt).map_err(|_| Failure::new("result_unavailable"))?;
        if items.len() != args.items.len()
            || items.iter().zip(&args.items).any(|(result, item)| {
                result.key != item.key()
                    || result.space_id != args.space_id
                    || result.revision < 1
                    || input::note_id(&result.note_id).is_err()
            })
        {
            return Err(Failure::new("result_unavailable"));
        }
        return Ok(Response::success(Data::Batch { items }, Some(true), false));
    }
    if args.space_id != general {
        return Err(Failure::new("invalid_selection"));
    }
    let fingerprint = args.fingerprint(FINGERPRINT_VERSION, method)?;
    let batch = write::begin_batch(tx, author, "write", ctx.now)?;
    let ctx = Context {
        batch: Some(&batch),
        ..*ctx
    };
    let mut items = Vec::with_capacity(args.items.len());
    let mut changed = false;
    for item in args.items {
        let key = item.key().to_owned();
        let outcome = item.apply(tx, &ctx, author).map_err(|e| e.item(&key))?;
        point_data(tx, general, outcome.id, Some(outcome.revision), true)
            .map_err(|e| e.item(&key))?;
        changed |= !outcome.batch.is_empty();
        items.push(ItemResult {
            key,
            space_id: args.space_id.clone(),
            note_id: format!("note-{}", outcome.id),
            revision: outcome.revision,
            deduplicated: outcome.action == "duplicate",
        });
    }
    let (mutation_actor, mutation_at) = if !changed && !author.exempt && !ctx.limits.migration_mode
    {
        write::check_quota(tx, &ctx, author, false, &mut Vec::new())?;
        (Some(author.key()), Some(ctx.now))
    } else {
        (None, None)
    };
    batch::finish_journal(tx, ctx.limits, author, &batch, changed)?;
    let receipt = serde_json::to_string(&items).map_err(|_| Failure::new("unavailable"))?;
    tx.execute(
        "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt,fingerprint_version,method,
                                         mutation_actor,mutation_at)
         VALUES(?,?,?,?,?,?,?,?)",
        params![actor, args.idempotency_key, fingerprint.as_slice(), receipt, FINGERPRINT_VERSION, method,
                mutation_actor, mutation_at],
    )?;
    Ok(Response::success(
        Data::Batch { items },
        Some(false),
        changed,
    ))
}
