//! Atomic publication and withdrawal. Authority and generation are checked
//! before receipt lookup. Mutable note and catalog state matter only on a miss.

use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Author, Context, Data, Failure, Lookup, PUBLISH, Redactor, Response, State, batch, catalog,
    input::{self, Note, note_id, present},
    live_pin, lookup, point_data, provenance, write,
};
use crate::notes::{
    dependencies,
    write::{OnDuplicate, Snapshot},
};

/// A caller-supplied source selector always pins the current revision.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    space_id: String,
    note_id: String,
    expect_revision: i64,
}

/// All target content is explicit. Only the return_existing policy takes a
/// target pin, and neither the policy nor the verification flag is inferred.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Publish {
    workspace: String,
    store_id: String,
    #[serde(skip_serializing)]
    idempotency_key: String,
    source: Source,
    target_space_id: String,
    content: Note,
    #[serde(default)]
    include_closed: bool,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    on_duplicate: OnDuplicate,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    target_note_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    expect_target_revision: Option<i64>,
}

/// Withdrawing always names a single live ID in an open space.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Withdraw {
    workspace: String,
    store_id: String,
    #[serde(skip_serializing)]
    idempotency_key: String,
    space_id: String,
    note_id: String,
    expect_revision: i64,
}

/// Method-directed decoding prevents positional inputs and mixed request shapes.
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Command {
    Publish(Box<Publish>),
    Withdraw(Withdraw),
}

/// Only the supplied source appears in the receipt, even when a target already
/// has other evidence. Resolving other pins requires a new scoped read.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    space_id: String,
    note_id: String,
    revision: i64,
}

/// Minimal, immutable result of one authorized action. No body or attribution
/// can be recovered from the receipt, including after erasure.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Receipt {
    Published {
        space_id: String,
        note_id: String,
        revision: i64,
        deduplicated: bool,
        published_from: [Pin; 1],
    },
    Withdrawn {
        space_id: String,
        note_id: String,
        revision: i64,
        current_state: String,
    },
}

impl Receipt {
    /// Identify the target for receipt validation without consulting current heads.
    fn target(&self) -> (&str, &str, i64) {
        match self {
            Self::Published {
                space_id,
                note_id,
                revision,
                ..
            }
            | Self::Withdrawn {
                space_id,
                note_id,
                revision,
                ..
            } => (space_id, note_id, *revision),
        }
    }

    /// Validate the stored receipt against the original request alone. Never
    /// replace an unavailable receipt by executing against today's head.
    fn replay(raw: &str, command: &Command) -> Result<Self, Failure> {
        let unavailable = || Failure::new("result_unavailable");
        let receipt: Self = serde_json::from_str(raw).map_err(|_| unavailable())?;
        let (space, id, revision) = receipt.target();
        let valid = match (&receipt, command) {
            (
                Self::Published {
                    deduplicated,
                    published_from: [pin],
                    ..
                },
                Command::Publish(args),
            ) => {
                space == args.target_space_id
                    && pin.space_id == args.source.space_id
                    && pin.note_id == args.source.note_id
                    && pin.revision == args.source.expect_revision
                    && *deduplicated == args.target_note_id.is_some()
                    && args
                        .target_note_id
                        .as_ref()
                        .is_none_or(|target| target == id)
            }
            (Self::Withdrawn { current_state, .. }, Command::Withdraw(args)) => {
                space == args.space_id
                    && id == args.note_id
                    && revision > args.expect_revision
                    && current_state == "withdrawn"
            }
            _ => false,
        };
        if !valid || revision < 1 || note_id(id).is_err() {
            return Err(unavailable());
        }
        Ok(receipt)
    }
}

impl Command {
    /// Enforce exact request shapes, UUID grammar and paired target pins during
    /// preflight. Conditional authorization is checked separately on every call.
    pub(super) fn parse(method: &str, value: Value, redactor: &Redactor) -> Result<Self, Failure> {
        let command = if method == PUBLISH {
            if !value.get("source").is_some_and(Value::is_object)
                || !value.get("content").is_some_and(Value::is_object)
                || value
                    .get("on_duplicate")
                    .is_some_and(|policy| !policy.is_string())
            {
                return Err(Failure::invalid());
            }
            let args: Publish = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            args.content.validate()?;
            note_id(&args.source.note_id)?;
            if args.store_id.is_empty()
                || args.source.space_id.is_empty()
                || args.target_space_id.is_empty()
                || args.source.expect_revision < 1
            {
                return Err(Failure::invalid());
            }
            match (
                &args.target_note_id,
                args.expect_target_revision,
                args.on_duplicate,
            ) {
                (Some(id), Some(rev), OnDuplicate::ReturnExisting) if rev > 0 => {
                    note_id(id)?;
                }
                (None, None, OnDuplicate::Reject | OnDuplicate::Create) => {}
                _ => return Err(Failure::invalid()),
            }
            Self::Publish(Box::new(args))
        } else {
            let args: Withdraw = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            note_id(&args.note_id)?;
            if args.store_id.is_empty() || args.space_id.is_empty() || args.expect_revision < 1 {
                return Err(Failure::invalid());
            }
            Self::Withdraw(args)
        };
        let key = command.key();
        if !input::uuid_v4(&key) {
            return Err(Failure::invalid());
        }
        batch::validate_key(redactor, "idempotency_key", &key)?;
        Ok(command)
    }

    /// Canonicalize UUID spelling before consulting the shared namespace.
    fn key(&self) -> String {
        match self {
            Self::Publish(args) => &args.idempotency_key,
            Self::Withdraw(args) => &args.idempotency_key,
        }
        .to_ascii_lowercase()
    }

    /// Only a resident management grant may authorize a verified publication.
    pub(super) fn authorize(&self, can_manage_spaces: bool) -> Result<(&str, &str), Failure> {
        match self {
            Self::Publish(args) if args.verified && !can_manage_spaces => {
                Err(Failure::new("forbidden"))
            }
            Self::Publish(args) => Ok((&args.workspace, &args.store_id)),
            Self::Withdraw(args) => Ok((&args.workspace, &args.store_id)),
        }
    }

    /// Freeze semantic defaults before both comparison and application.
    fn fingerprint(&mut self, version: i64, method: &str) -> Result<[u8; 32], Failure> {
        if version != 1 {
            return Err(Failure::new("result_unavailable"));
        }
        if let Self::Publish(args) = self {
            args.content.defaults_v1();
        }
        let mut canonical = json!(self);
        canonical["api_version"] = json!(1);
        canonical["method"] = json!(method);
        Ok(input::digest(canonical))
    }

    /// Journal and bill a fresh operation exactly once. A no-op attachment
    /// consumes one receipt unit without leaving an empty undo batch.
    pub(super) fn apply(
        mut self,
        tx: &Transaction<'_>,
        ctx: &Context<'_>,
        author: &Author,
        method: &str,
    ) -> Result<Response, Failure> {
        let pending = match lookup(tx, author, method, self.key(), |version| {
            self.fingerprint(version, method)
        })? {
            Lookup::Replay(raw) => {
                return Ok(Response::success(
                    Data::Publication(Receipt::replay(&raw, &self)?),
                    Some(true),
                    false,
                ));
            }
            Lookup::Fresh(pending) => pending,
        };
        let (source_slot, slot) = match &self {
            Self::Publish(args) => catalog::publication_slots(
                tx,
                &args.source.space_id,
                &args.target_space_id,
                args.include_closed,
            )?,
            Self::Withdraw(args) => {
                let slot = catalog::resolve(tx, &args.space_id, false)?;
                let (id, category) = live_pin(tx, slot, &args.note_id, args.expect_revision)?;
                if category == "task" {
                    catalog::require_finished_tasks(tx, slot, Some(id))?;
                }
                (slot, slot)
            }
        };
        let batch = write::begin_batch_in(tx, author, "write", ctx.now, slot)?;
        let ctx = Context {
            batch: Some(&batch),
            ..*ctx
        };
        let (receipt, changed) = match self {
            Self::Publish(args) => args.publish(tx, &ctx, author, source_slot, slot)?,
            Self::Withdraw(args) => (args.withdraw(tx, &ctx, author, slot)?, true),
        };
        batch::finish_journal(tx, ctx.limits, author, &batch, changed)?;
        pending.save(tx, &ctx, author, &receipt, changed)?;
        Ok(Response::success(
            Data::Publication(receipt),
            Some(false),
            changed && slot == 1,
        ))
    }
}

impl Publish {
    /// Create a new copy or append a direct pin to a unique, equivalent target.
    fn publish(
        self,
        tx: &Transaction<'_>,
        ctx: &Context<'_>,
        author: &Author,
        source_slot: i64,
        slot: i64,
    ) -> Result<(Receipt, bool), Failure> {
        let (source, _) = live_pin(
            tx,
            source_slot,
            &self.source.note_id,
            self.source.expect_revision,
        )?;
        let mut draft = self.content.draft();
        draft.state = Some(
            if self.verified {
                State::Active
            } else {
                State::Unverified
            }
            .as_str()
            .to_owned(),
        );
        let (id, revision, changed) = if let (Some(target), Some(expect)) =
            (self.target_note_id, self.expect_target_revision)
        {
            let (id, _) = live_pin(tx, slot, &target, expect)?;
            let before = write::publication_target(tx, ctx, &draft, slot, id)?;
            if provenance::needs_attachment(tx, id, expect, source, self.source.expect_revision)? {
                (id, revise(tx, ctx, author, slot, &before, false)?, true)
            } else {
                (id, expect, false)
            }
        } else {
            let added = write::add_independent(tx, ctx, author, &draft, self.on_duplicate, slot)?;
            (added.id, added.revision, true)
        };
        if changed {
            provenance::attach(
                tx,
                id,
                revision,
                source,
                self.source.expect_revision,
                source_slot,
                author.uid,
            )?;
        }
        point_data(tx, &self.target_space_id, slot, id, Some(revision), None)?;
        Ok((
            Receipt::Published {
                space_id: self.target_space_id,
                note_id: format!("note-{id}"),
                revision,
                deduplicated: self.on_duplicate == OnDuplicate::ReturnExisting,
                published_from: [Pin {
                    space_id: self.source.space_id,
                    note_id: self.source.note_id,
                    revision: self.source.expect_revision,
                }],
            },
            changed,
        ))
    }
}

impl Withdraw {
    /// Deactivate the checked head without requiring a point read. Even an
    /// oversized legacy note can be withdrawn and retain its evidence and quota.
    fn withdraw(
        self,
        tx: &Transaction<'_>,
        ctx: &Context<'_>,
        author: &Author,
        slot: i64,
    ) -> Result<Receipt, Failure> {
        let id = note_id(&self.note_id)?;
        let before = write::snapshot_in(tx, id, slot)?.ok_or_else(|| Failure::new("not_found"))?;
        let revision = revise(tx, ctx, author, slot, &before, true)?;
        Ok(Receipt::Withdrawn {
            space_id: self.space_id,
            note_id: self.note_id,
            revision,
            current_state: "withdrawn".into(),
        })
    }
}

/// Advance a metadata-only revision without replacing authorship or evidence.
/// General research metadata stays attached to the same claim on the new head.
fn revise(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    slot: i64,
    before: &Snapshot,
    withdraw: bool,
) -> Result<i64, Failure> {
    write::check_quota(tx, ctx, author, false, &mut Vec::new())?;
    let mut after = before.clone();
    after.revision = write::next_revision(tx, before)?;
    after.updated_at = ctx.now;
    if withdraw {
        after.state = State::Forgotten.as_str().to_owned();
        after.withdrawn = true;
    }
    write::store_in(tx, &after, slot)?;
    write::revision_from(tx, before, &after, &author.kind)?;
    if slot == 1 {
        dependencies::inherit_exact_duplicate(tx, before, &after)?;
    }
    let batch = ctx.batch.ok_or_else(|| Failure::new("unavailable"))?;
    write::journal(
        tx,
        (batch, ctx.now),
        if withdraw { "withdraw" } else { "publish" },
        after.id,
        None,
        Some(before),
        Some(&after),
    )?;
    Ok(after.revision)
}
