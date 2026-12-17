//! Immutable space identities, explicit lifecycle changes and ordered catalog reads.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Author, CLOSE, CREATE, Context, Data, Failure, LIST, Lookup, Redactor, Response, batch, cursor,
    input::{self, present},
    lookup,
};
use crate::redact::safe_identifier;

pub(super) const MAX_OPEN: i64 = 1024;

/// Catalog output deliberately omits the internal, monotone membership slot.
#[derive(Debug, Serialize)]
pub(super) struct Space {
    #[serde(skip)]
    slot: i64,
    space_id: String,
    client_key: String,
    kind: String,
    name: String,
    state: String,
    revision: i64,
}

const COLUMNS: &str = "slot,space_id,client_key,kind,name,state,revision";

/// Decode a single catalog projection in COLUMNS order.
fn row(r: &Row<'_>) -> rusqlite::Result<Space> {
    Ok(Space {
        slot: r.get(0)?,
        space_id: r.get(1)?,
        client_key: r.get(2)?,
        kind: r.get(3)?,
        name: r.get(4)?,
        state: r.get(5)?,
        revision: r.get(6)?,
    })
}

/// Resolve only service-assigned IDs. Names and client keys are never selectors.
fn by_id(tx: &Connection, id: &str) -> Result<Option<Space>, Failure> {
    Ok(tx
        .query_row(
            &format!("SELECT {COLUMNS} FROM note_spaces WHERE space_id=?"),
            [id],
            row,
        )
        .optional()?)
}

/// Return a slot usable within this transaction, checking closure before note access.
pub(super) fn resolve(tx: &Connection, id: &str, include_closed: bool) -> Result<i64, Failure> {
    let space = by_id(tx, id)?.ok_or_else(|| Failure::new("invalid_selection"))?;
    if space.state == "closed" && !include_closed {
        return Err(Failure::new("space_closed"));
    }
    Ok(space.slot)
}

/// Validate the full point selection before disclosing a closed space. The
/// primary slot stays first and is the only one eligible for note lookup.
pub(super) fn point_slots(tx: &Connection, args: &input::Get) -> Result<Vec<i64>, Failure> {
    let mut slots = Vec::new();
    let mut closed = false;
    for id in std::iter::once(&args.space_id).chain(args.source_spaces.iter().flatten()) {
        let space = by_id(tx, id)?.ok_or_else(|| Failure::new("invalid_selection"))?;
        closed |= space.state == "closed";
        slots.push(space.slot);
    }
    if closed && !args.include_closed {
        return Err(Failure::new("space_closed"));
    }
    Ok(slots)
}

/// Validate both spaces together. The opt-in covers a closed source only.
pub(super) fn publication_slots(
    tx: &Connection,
    source: &str,
    target: &str,
    include_closed: bool,
) -> Result<(i64, i64), Failure> {
    let invalid = || Failure::new("invalid_selection");
    let from = by_id(tx, source)?.ok_or_else(invalid)?;
    let to = by_id(tx, target)?.ok_or_else(invalid)?;
    if to.state == "closed" || (from.state == "closed" && !include_closed) {
        return Err(Failure::new("space_closed"));
    }
    if from.slot == to.slot || to.kind != "durable" {
        return Err(invalid());
    }
    Ok((from.slot, to.slot))
}

/// General is always present and does not consume any managed capacity.
pub(super) fn remaining(tx: &Connection) -> Result<i64, Failure> {
    let used: i64 = tx.query_row(
        "SELECT count(*) FROM note_spaces WHERE state='open' AND slot>1",
        [],
        |r| r.get(0),
    )?;
    Ok((MAX_OPEN - used).max(0))
}

/// Only these two shapes are owner operations. The method must match the shape.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Control {
    Create {
        workspace: String,
        store_id: String,
        idempotency_key: String,
        client_key: String,
        kind: String,
        name: String,
    },
    Close {
        workspace: String,
        store_id: String,
        idempotency_key: String,
        space_id: String,
        expect_revision: i64,
    },
}

impl Control {
    /// Validate names without trimming or redacting them into a different identity.
    pub(super) fn parse(method: &str, value: Value, redactor: &Redactor) -> Result<Self, Failure> {
        let args: Self = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
        let (_, store, key) = args.identity();
        if store.is_empty() || !input::uuid_v4(key) {
            return Err(Failure::invalid());
        }
        batch::validate_key(redactor, "idempotency_key", &key.to_ascii_lowercase())?;
        match &args {
            Self::Create {
                client_key,
                kind,
                name,
                ..
            } if method == CREATE
                && client_key != "general"
                && matches!(kind.as_str(), "work" | "durable")
                && !name.trim().is_empty()
                && name.chars().count() <= 120
                && !name.chars().any(char::is_control)
                && safe_identifier(redactor, name) =>
            {
                batch::validate_key(redactor, "client_key", client_key)?
            }
            Self::Close {
                space_id,
                expect_revision,
                ..
            } if method == CLOSE && !space_id.is_empty() && *expect_revision > 0 => (),
            _ => return Err(Failure::invalid()),
        }
        Ok(args)
    }

    /// Keep client-supplied identity apart from the authenticated author.
    pub(super) fn identity(&self) -> (&str, &str, &str) {
        match self {
            Self::Create {
                workspace,
                store_id,
                idempotency_key,
                ..
            }
            | Self::Close {
                workspace,
                store_id,
                idempotency_key,
                ..
            } => (workspace, store_id, idempotency_key),
        }
    }

    /// Bind all arguments except the operation key to the v1 receipt.
    fn fingerprint(&self, version: i64, method: &str) -> Result<[u8; 32], Failure> {
        if version != 1 {
            return Err(Failure::new("result_unavailable"));
        }
        let mut canonical = json!(self);
        let object = canonical
            .as_object_mut()
            .ok_or_else(|| Failure::new("unavailable"))?;
        object.remove("idempotency_key");
        object.insert("api_version".into(), json!(1));
        object.insert("method".into(), json!(method));
        Ok(input::digest(canonical))
    }
}

/// Only the result ID and historical revision are needed. The name, key and
/// kind are immutable, and revision two is the sole transition to closed.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    space_id: String,
    revision: i64,
}

/// Reconstruct the original result without reopening the space or copying names
/// into permanent receipts. Corrupt or erased results never authorize a retry.
fn replay(tx: &Connection, raw: &str, args: &Control) -> Result<Space, Failure> {
    let unavailable = || Failure::new("result_unavailable");
    let receipt: Receipt = serde_json::from_str(raw).map_err(|_| unavailable())?;
    let mut space = by_id(tx, &receipt.space_id)?.ok_or_else(unavailable)?;
    let matches = match args {
        Control::Create {
            client_key,
            kind,
            name,
            ..
        } => client_key == &space.client_key && kind == &space.kind && name == &space.name,
        Control::Close { space_id, .. } => space_id == &space.space_id && receipt.revision == 2,
    };
    if !matches || !(1..=2).contains(&receipt.revision) || receipt.revision > space.revision {
        return Err(unavailable());
    }
    if receipt.revision == 1 {
        space.state = "open".into();
        space.revision = 1;
    }
    Ok(space)
}

/// Management shares the receipt namespace and mutation meter with note batches.
pub(super) fn manage(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    method: &str,
    args: Control,
) -> Result<Response, Failure> {
    let key = args.identity().2.to_ascii_lowercase();
    let pending = match lookup(tx, author, method, key, |v| args.fingerprint(v, method))? {
        Lookup::Fresh(pending) => pending,
        Lookup::Replay(raw) => {
            return Ok(Response::success(
                Data::Space(replay(tx, &raw, &args)?),
                Some(true),
                false,
            ));
        }
    };
    let space = match args {
        Control::Create {
            client_key,
            kind,
            name,
            ..
        } => create(tx, &client_key, &kind, &name)?,
        Control::Close {
            space_id,
            expect_revision,
            ..
        } => close(tx, &space_id, expect_revision)?,
    };
    pending.save(
        tx,
        ctx,
        author,
        &Receipt {
            space_id: space.space_id.clone(),
            revision: space.revision,
        },
        false,
    )?;
    Ok(Response::success(Data::Space(space), Some(false), false))
}

/// Resolve an existing key before checking capacity. A closed key stays reserved.
fn create(tx: &Connection, key: &str, kind: &str, name: &str) -> Result<Space, Failure> {
    if let Some(space) = tx
        .query_row(
            &format!("SELECT {COLUMNS} FROM note_spaces WHERE client_key=?"),
            [key],
            row,
        )
        .optional()?
    {
        if space.kind != kind || space.name != name {
            return Err(Failure::new("client_key_conflict"));
        }
        return Ok(space);
    }
    if remaining(tx)? == 0 {
        return Err(Failure::new("quota_exceeded"));
    }
    Ok(tx.query_row(
        &format!(
            "INSERT INTO note_spaces(space_id,client_key,kind,name)
            VALUES('sp_'||lower(hex(randomblob(16))),?,?,?) RETURNING {COLUMNS}"
        ),
        [key, kind, name],
        row,
    )?)
}

/// Close only a work space whose tasks are finished under the writer lock.
fn close(tx: &Connection, id: &str, expected: i64) -> Result<Space, Failure> {
    let space = by_id(tx, id)?.ok_or_else(|| Failure::new("invalid_selection"))?;
    if space.kind != "work" {
        return Err(Failure::new("forbidden"));
    }
    if expected != space.revision {
        let mut err = Failure::new("revision_conflict");
        err.details.current_revision = Some(space.revision);
        return Err(err);
    }
    if space.state == "closed" {
        return Ok(space);
    }
    require_finished_tasks(tx, space.slot, None)?;
    Ok(tx.query_row(&format!("UPDATE note_spaces SET state='closed',revision=revision+1 WHERE slot=? RETURNING {COLUMNS}"),[space.slot],row)?)
}

/// Check the whole work space for closure or just the named task for withdrawal.
/// Missing status and backlog both count as unfinished. Durable spaces do not
/// have this lifecycle constraint.
pub(super) fn require_finished_tasks(
    tx: &Connection,
    slot: i64,
    id: Option<i64>,
) -> Result<(), Failure> {
    let count: i64 = tx.query_row(
        "SELECT count(*) FROM notes n JOIN note_spaces s ON s.slot=n.space_slot
         LEFT JOIN note_task t ON t.note_id=n.id
         WHERE n.space_slot=?1 AND s.kind='work' AND (?2 IS NULL OR n.id=?2)
         AND n.category='task' AND n.state IN ('active','unverified')
         AND coalesce(t.status,'') NOT IN ('done','cancelled')",
        params![slot, id],
        |r| r.get(0),
    )?;
    if count != 0 {
        let mut err = Failure::new("open_tasks");
        err.details.count = Some(count);
        return Err(err);
    }
    Ok(())
}

/// Normalized filters also serve as the authenticated pagination binding.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct List {
    pub workspace: String,
    pub store_id: String,
    #[serde(default, deserialize_with = "present")]
    client_key: Option<String>,
    #[serde(default, deserialize_with = "present")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "present")]
    state: Option<String>,
    #[serde(default = "default_limit")]
    limit: u16,
    #[serde(default, deserialize_with = "present", skip_serializing)]
    cursor: Option<String>,
}

/// The default page size is part of the v1 cursor binding.
fn default_limit() -> u16 {
    20
}

impl List {
    /// General is a valid catalog lookup even though its creation is reserved.
    pub(super) fn parse(value: Value, redactor: &Redactor) -> Result<Self, Failure> {
        let args: Self = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
        if args.store_id.is_empty()
            || !(1..=100).contains(&args.limit)
            || args
                .kind
                .as_deref()
                .is_some_and(|k| !matches!(k, "durable" | "work"))
            || args
                .state
                .as_deref()
                .is_some_and(|s| !matches!(s, "open" | "closed"))
            || args.cursor.as_deref().is_some_and(|s| !cursor::valid(s))
        {
            return Err(Failure::invalid());
        }
        if let Some(key) = &args.client_key {
            batch::validate_key(redactor, "client_key", key)?;
        }
        Ok(args)
    }
}

/// Traverse immutable slots up to the first page's high-water mark. Membership
/// filters apply to the current snapshot and new spaces wait for the next scan.
pub(super) fn list(tx: &Connection, uid: u32, now: i64, args: List) -> Result<Data, Failure> {
    let filters = json!(args);
    let (after, upper): (i64, i64) = if let Some(token) = &args.cursor {
        serde_json::from_value(cursor::decode(tx, uid, LIST, &filters, now, token)?)
            .map_err(|_| Failure::invalid())?
    } else {
        (
            0,
            tx.query_row("SELECT max(slot) FROM note_spaces", [], |r| r.get(0))?,
        )
    };
    let mut stmt = tx.prepare(&format!(
        "SELECT {COLUMNS} FROM note_spaces WHERE slot>?1 AND slot<=?2
        AND (?3 IS NULL OR client_key=?3) AND (?4 IS NULL OR kind=?4) AND (?5 IS NULL OR state=?5)
        ORDER BY slot LIMIT ?6"
    ))?;
    let mut items = stmt
        .query_map(
            params![
                after,
                upper,
                args.client_key,
                args.kind,
                args.state,
                args.limit + 1
            ],
            row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if items.len() > usize::from(args.limit) {
        items.truncate(usize::from(args.limit));
        let last = items.last().ok_or_else(Failure::invalid)?;
        Some(cursor::encode(
            tx,
            uid,
            LIST,
            &filters,
            now,
            &json!([last.slot, upper]),
        )?)
    } else {
        None
    };
    Ok(Data::Catalog {
        items,
        truncated: next_cursor.is_some(),
        next_cursor,
    })
}
