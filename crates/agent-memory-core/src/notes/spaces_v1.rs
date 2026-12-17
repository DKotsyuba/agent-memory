//! Space-scoped API v1. The resident authenticates the peer and authorizes each
//! call before opening the selected notes store, including retries.

mod catalog;
mod cursor;
mod input;
mod provenance;
mod publication;
pub(super) mod sections;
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
const CREATE: &str = "memory_v1_space_create";
const LIST: &str = "memory_v1_space_list";
const CLOSE: &str = "memory_v1_space_close";
const NOTE_LIST: &str = "memory_v1_note_list";
const SEARCH: &str = "memory_v1_search";
const BRIEF: &str = "memory_v1_brief";
const PUBLISH: &str = "memory_v1_note_publish";
const WITHDRAW: &str = "memory_v1_note_withdraw";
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
    max_open_spaces: i64,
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
        methods: [&'static str; 12],
        can_manage_spaces: bool,
        open_spaces_remaining: i64,
        limits: Bounds,
    },
    Note {
        space_id: String,
        note_id: String,
        revision: i64,
        current_state: &'static str,
        published_from: Vec<Value>,
        category: String,
        title: String,
        body: String,
        fields: Map<String, Value>,
    },
    Batch {
        items: Vec<ItemResult>,
    },
    Space(catalog::Space),
    Publication(publication::Receipt),
    Sections(Value),
    Catalog {
        items: Vec<catalog::Space>,
        next_cursor: Option<String>,
        truncated: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<i64>,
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
    execute_with_access(conn, ctx, author, false, method, arguments)
}

/// Dispatch after resident authorization. Only the resident's verified management
/// grant permits lifecycle changes, including retrieval of a previous receipt.
pub fn execute_with_access(
    conn: &mut Connection,
    ctx: &Context<'_>,
    author: &Author,
    can_manage_spaces: bool,
    method: &str,
    arguments: Value,
) -> Response {
    run(conn, ctx, author, can_manage_spaces, method, arguments).unwrap_or_else(Response::failure)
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
    can_manage_spaces: bool,
    method: &str,
    arguments: Value,
) -> Result<Response, Failure> {
    if !ctx.limits.enabled || ctx.batch.is_some() {
        return Err(Failure::new("forbidden"));
    }
    let request = input::parse(method, arguments, ctx.redactor)?;
    let (workspace, requested_store): (&str, Option<&str>) = match &request {
        Request::Capabilities(workspace) => (workspace, None),
        Request::Get(args) => (&args.workspace, Some(&args.store_id)),
        Request::Batch(args) => (&args.workspace, Some(&args.store_id)),
        Request::List(args) => (&args.workspace, Some(&args.store_id)),
        Request::Publication(args) => {
            let (workspace, store) = args.authorize(can_manage_spaces)?;
            (workspace, Some(store))
        }
        Request::Sections(args) => (
            args["workspace"].as_str().ok_or_else(Failure::invalid)?,
            Some(args["store_id"].as_str().ok_or_else(Failure::invalid)?),
        ),
        Request::Control(args) => {
            if !can_manage_spaces {
                return Err(Failure::new("forbidden"));
            }
            let (workspace, store, _) = args.identity();
            (workspace, Some(store))
        }
    };
    if workspace != ctx.workspace {
        return Err(Failure::new("forbidden"));
    }
    let tx = if matches!(
        request,
        Request::Batch(_)
            | Request::Control(_)
            | Request::Capabilities(_)
            | Request::Publication(_)
    ) {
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
    if requested_store.is_some_and(|id| id != store) {
        return Err(Failure::new("store_mismatch"));
    }
    bind_workspace(&tx, workspace)?;
    let result = match request {
        Request::Capabilities(_) => Response::success(
            capabilities(
                ctx.limits,
                store,
                general,
                can_manage_spaces,
                catalog::remaining(&tx)?,
            ),
            None,
            false,
        ),
        Request::Get(args) => {
            let selected = catalog::point_slots(&tx, &args)?;
            let id = input::note_id(&args.note_id)?;
            Response::success(
                point_data(
                    &tx,
                    &args.space_id,
                    selected[0],
                    id,
                    args.revision,
                    Some(&selected),
                )?,
                None,
                false,
            )
        }
        Request::Batch(args) => apply(&tx, ctx, author, method, args)?,
        Request::Publication(args) => args.apply(&tx, ctx, author, method)?,
        Request::Control(args) => catalog::manage(&tx, ctx, author, method, args)?,
        Request::List(args) => {
            Response::success(catalog::list(&tx, author.uid, ctx.now, args)?, None, false)
        }
        Request::Sections(args) => Response::success(
            Data::Sections(sections::read(&tx, ctx, author.uid, method, &args)?),
            None,
            false,
        ),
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
fn capabilities(
    limits: &Limits,
    store_id: String,
    general_space_id: String,
    can_manage_spaces: bool,
    open_spaces_remaining: i64,
) -> Data {
    Data::Capabilities {
        api_version: 1,
        store_id,
        general_space_id,
        methods: [
            CAPABILITIES,
            GET,
            ADD,
            UPDATE,
            CREATE,
            LIST,
            CLOSE,
            NOTE_LIST,
            SEARCH,
            BRIEF,
            PUBLISH,
            WITHDRAW,
        ],
        can_manage_spaces,
        open_spaces_remaining,
        limits: Bounds {
            max_open_spaces: catalog::MAX_OPEN,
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
fn current(tx: &Connection, id: i64, slot: i64) -> Result<(String, i64, &'static str), Failure> {
    let (category, revision, state, withdrawn): (String, i64, String, bool) = tx
        .query_row(
            "SELECT category,revision,state,withdrawn FROM notes WHERE id=? AND space_slot=?",
            [id, slot],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| Failure::new("not_found"))?;
    Ok((
        category,
        revision,
        if withdrawn {
            "withdrawn"
        } else {
            State::parse(&state)
                .ok_or_else(|| Failure::new("not_found"))?
                .as_str()
        },
    ))
}

/// Require a live head and exact retained history before updates, publication
/// or withdrawal. A mutable row alone cannot substitute for an erased revision.
fn live_pin(
    tx: &Connection,
    slot: i64,
    reference: &str,
    expected: i64,
) -> Result<(i64, String), Failure> {
    let id = input::note_id(reference)?;
    let (category, revision, state) = current(tx, id, slot)?;
    if !matches!(state, "active" | "unverified") {
        return Err(Failure::new("not_found"));
    }
    if revision != expected {
        let mut failure = Failure::new("revision_conflict");
        failure.details.current_revision = Some(revision);
        return Err(failure);
    }
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_revisions WHERE note_id=? AND revision=?)",
        [id, revision],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(Failure::new("revision_unavailable"));
    }
    Ok((id, category))
}

/// Required content of note_revisions.fields. Missing history must never be
/// reconstructed from a mutable note, the journal or a receipt.
#[derive(Deserialize)]
struct RevisionFields {
    category: String,
    fields: Map<String, Value>,
}

/// Show direct evidence only in the caller's validated selection. The boolean
/// reports additional entries after collapsing hidden references into one stub.
fn published_from(
    conn: &Connection,
    note_id: i64,
    revision: i64,
    selected: &[i64],
    limit: usize,
) -> Result<(Vec<Value>, bool), Failure> {
    provenance::read(conn, note_id, revision, Some(selected), limit)
}

/// Current and exact reads return immutable revision data with today's lifecycle.
/// With no selection, validate staged content against all sources, the longest
/// state and a full-width revision. Withdrawal after undo can skip revision
/// numbers, even when the head being withdrawn has a single digit.
fn point_data(
    tx: &Connection,
    space_id: &str,
    slot: i64,
    id: i64,
    requested: Option<i64>,
    selected: Option<&[i64]>,
) -> Result<Data, Failure> {
    let (_, latest, current_state) = current(tx, id, slot)?;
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
    let (published_from, truncated) = match selected {
        Some(slots) => published_from(tx, id, revision, slots, provenance::MAX_SOURCES)?,
        None => provenance::read(tx, id, revision, None, provenance::MAX_SOURCES)?,
    };
    if truncated {
        return Err(Failure::new("quota_exceeded"));
    }
    let data = Data::Note {
        space_id: space_id.to_owned(),
        note_id: format!("note-{id}"),
        revision,
        current_state,
        published_from,
        category,
        title,
        body,
        fields,
    };
    let reserve = if selected.is_none() {
        State::Superseded
            .as_str()
            .len()
            .saturating_sub(current_state.len())
            + i64::MAX
                .to_string()
                .len()
                .saturating_sub(revision.to_string().len())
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

/// A fresh operation can be charged and committed once. Replays bypass all
/// checks on mutable content, including space closure and mutation budgets.
enum Lookup {
    Replay(String),
    Fresh(Pending),
}

/// Minimal identity of the receipt about to be written in the caller's transaction.
struct Pending {
    actor: String,
    method: String,
    key: String,
    fingerprint: [u8; 32],
}

/// Share one operation-key namespace across batches and space management.
fn lookup(
    tx: &Transaction<'_>,
    author: &Author,
    method: &str,
    key: String,
    fingerprint: impl FnOnce(i64) -> Result<[u8; 32], Failure>,
) -> Result<Lookup, Failure> {
    let actor = format!("v1:{}", author.uid);
    let saved = tx
        .query_row(
            "SELECT actor,fingerprint_version,method,fingerprint,receipt FROM note_write_receipts
         WHERE request_key=? AND fingerprint_version IS NOT NULL",
            [&key],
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
        if saved.method != method || saved.fingerprint != fingerprint(saved.version)? {
            return Err(Failure::new("idempotency_mismatch"));
        }
        return Ok(Lookup::Replay(saved.receipt));
    }
    Ok(Lookup::Fresh(Pending {
        actor,
        method: method.into(),
        key,
        fingerprint: fingerprint(FINGERPRINT_VERSION)?,
    }))
}

impl Pending {
    /// Charge one unit for management or unchanged batches. Journaled changes
    /// already consume quota. A refused charge rolls the entire transaction back.
    fn save(
        self,
        tx: &Transaction<'_>,
        ctx: &Context<'_>,
        author: &Author,
        receipt: &impl Serialize,
        journaled: bool,
    ) -> Result<(), Failure> {
        let (mutation_actor, mutation_at) =
            if !journaled && !author.exempt && !ctx.limits.migration_mode {
                write::check_quota(tx, ctx, author, false, &mut Vec::new())?;
                (Some(author.key()), Some(ctx.now))
            } else {
                (None, None)
            };
        let receipt = serde_json::to_string(receipt).map_err(|_| Failure::new("unavailable"))?;
        tx.execute(
            "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt,fingerprint_version,method,
                                             mutation_actor,mutation_at)
             VALUES(?,?,?,?,?,?,?,?)",
            params![self.actor, self.key, self.fingerprint.as_slice(), receipt, FINGERPRINT_VERSION, self.method,
                    mutation_actor, mutation_at],
        )?;
        Ok(())
    }
}

/// Apply ordered items to a single open space or return the original result.
fn apply(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    method: &str,
    mut args: Batch,
) -> Result<Response, Failure> {
    let pending = match lookup(
        tx,
        author,
        method,
        args.idempotency_key.clone(),
        |version| args.fingerprint(version, method),
    )? {
        Lookup::Fresh(pending) => pending,
        Lookup::Replay(receipt) => {
            let items: Vec<ItemResult> =
                serde_json::from_str(&receipt).map_err(|_| Failure::new("result_unavailable"))?;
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
    };
    let slot = catalog::resolve(tx, &args.space_id, false)?;
    let batch = write::begin_batch_in(tx, author, "write", ctx.now, slot)?;
    let ctx = Context {
        batch: Some(&batch),
        ..*ctx
    };
    let mut items = Vec::with_capacity(args.items.len());
    let mut changed = false;
    for item in args.items {
        let key = item.key().to_owned();
        let outcome = item
            .apply(tx, &ctx, author, slot)
            .map_err(|e| e.item(&key))?;
        point_data(
            tx,
            &args.space_id,
            slot,
            outcome.id,
            Some(outcome.revision),
            None,
        )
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
    batch::finish_journal(tx, ctx.limits, author, &batch, changed)?;
    pending.save(tx, &ctx, author, &items, changed)?;
    Ok(Response::success(
        Data::Batch { items },
        Some(false),
        changed && slot == 1,
    ))
}
