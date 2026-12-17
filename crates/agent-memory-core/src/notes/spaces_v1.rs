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
    Author, Limits, NoteError, batch,
    write::{self, Context},
};
use crate::redact::Redactor;
use input::{Batch, Get, Request};

const CAPABILITIES: &str = "memory_v1_capabilities";
const GET: &str = "memory_v1_note_get";
const ADD: &str = "memory_v1_note_add_batch";
const UPDATE: &str = "memory_v1_note_update_batch";
const FINGERPRINT_VERSION: i64 = 1;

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

/// Select one consistent read snapshot or serialize receipt lookup with all writes.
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
    let tx = if matches!(request, Request::Batch(_)) {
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
    let result = match request {
        Request::Capabilities(_) => {
            Response::success(capabilities(ctx.limits, store, general), None, false)
        }
        Request::Get(args) => {
            if args.space_id != general {
                return Err(Failure::new("not_found"));
            }
            Response::success(get(&tx, args)?, None, false)
        }
        Request::Batch(args) => {
            if args.store_id != store {
                return Err(Failure::new("store_mismatch"));
            }
            apply(&tx, ctx, author, method, args, &general)?
        }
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
            title_max_chars: limits.title_max_chars,
            body_max_bytes: limits.body_max_bytes,
            document_body_max_bytes: limits.document_body_max_bytes,
            field_max_bytes: limits.field_max_bytes,
        },
    }
}

/// Prove membership before revealing the current version or inspecting history.
fn current(tx: &Connection, id: i64) -> Result<(String, i64), Failure> {
    tx.query_row(
        "SELECT category,revision FROM notes WHERE id=? AND space_slot=1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| Failure::new("not_found"))
}

/// Read the requested revision, never substituting a later category or fields.
fn get(tx: &Connection, args: Get) -> Result<Data, Failure> {
    let id = input::note_id(&args.note_id)?;
    let (category, latest) = current(tx, id)?;
    let revision = args.revision.unwrap_or(latest);
    let (category, title, body, mut fields) = if args.revision.is_none() {
        let (title, body) = tx.query_row("SELECT title,body FROM notes WHERE id=?", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let fields = write::read_fields(tx, &category, id)?;
        (category, title, body, fields)
    } else {
        let unavailable = || Failure::new("revision_unavailable");
        let (title, body, stored): (String, String, String) = tx
            .query_row(
                "SELECT title,body,fields FROM note_revisions WHERE note_id=? AND revision=?",
                params![id, revision],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(unavailable)?;
        let stored: Value = serde_json::from_str(&stored).map_err(|_| unavailable())?;
        let category = stored
            .get("category")
            .and_then(Value::as_str)
            .ok_or_else(unavailable)?;
        let fields = stored
            .get("fields")
            .and_then(Value::as_object)
            .ok_or_else(unavailable)?;
        (category.to_owned(), title, body, fields.clone())
    };
    if category == "task"
        && let Some(parent) = fields.get("parent").and_then(Value::as_i64)
    {
        fields.insert("parent".into(), Value::String(format!("note-{parent}")));
    }
    Ok(Data::Note {
        space_id: args.space_id,
        note_id: args.note_id,
        revision,
        category,
        title,
        body,
        fields,
    })
}

/// Persistent operation identity is global to the notes store, even across UIDs.
struct Saved {
    actor: String,
    version: i64,
    method: String,
    fingerprint: Vec<u8>,
    receipt: String,
}

/// Look up the key before any current note, quota or duplicate checks. Every failure
/// rolls back the entire caller-owned transaction, including journal and receipt.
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
        changed |= !outcome.batch.is_empty();
        items.push(ItemResult {
            key,
            space_id: args.space_id.clone(),
            note_id: format!("note-{}", outcome.id),
            revision: outcome.revision,
            deduplicated: outcome.action == "duplicate",
        });
    }
    batch::finish_journal(tx, ctx.limits, author, &batch, changed)?;
    let receipt = serde_json::to_string(&items).map_err(|_| Failure::new("unavailable"))?;
    tx.execute(
        "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt,fingerprint_version,method)
         VALUES(?,?,?,?,?,?)",
        params![actor, args.idempotency_key, fingerprint.as_slice(), receipt, FINGERPRINT_VERSION, method],
    )?;
    Ok(Response::success(
        Data::Batch { items },
        Some(false),
        changed,
    ))
}
