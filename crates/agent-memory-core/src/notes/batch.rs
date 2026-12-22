//! Atomic, revision-checked note batches with durable, author-scoped receipts.

use std::{collections::BTreeSet, sync::LazyLock};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    Author, Limits, NoteError,
    write::{self, Change, Context, Draft},
};
use crate::redact::{Redactor, safe_identifier};

/// Maximum writes staged under a workspace's writer lock in one call.
pub const MAX_ITEMS: usize = 20;
/// Maximum encoded mutation payload. The resident's frame limit also applies.
pub const MAX_BYTES: usize = 192 * 1024;
/// Maximum bytes in an input key or idempotency key.
pub const MAX_KEY_BYTES: usize = 64;

/// Reserved receipt actor for the verified Markdown plan.
pub const MARKDOWN_MIGRATION_PLAN_ACTOR: &str = "agent-memory:migration:v1";
/// Reserved receipt actor for a batch produced by that plan.
pub const MARKDOWN_MIGRATION_BATCH_ACTOR: &str = "agent-memory:migration-batch:v1";
/// Reserved receipt actor for a batch written in the workspace's manual migration mode.
pub const MIGRATION_MODE_BATCH_ACTOR: &str = "agent-memory:migration-mode-batch:v1";

/// Predicate for metered journal batches in schema v5 and newer. The batch
/// table must be aliased as `b`. For a Markdown migration batch, both reserved
/// receipts must identify the exact batch and agree on the committed plan
/// fingerprint. A migration-mode batch carries its own reserved receipt. Ordinary
/// batch callers can only create receipts in their authenticated UID namespace.
pub fn metered_journal_batch_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "NOT EXISTS (
               SELECT 1 FROM note_write_receipts AS migration_batch
               JOIN note_write_receipts AS migration_plan
                 ON migration_plan.actor='{MARKDOWN_MIGRATION_PLAN_ACTOR}'
                AND migration_plan.request_key=migration_batch.receipt
                AND migration_plan.fingerprint=migration_batch.fingerprint
               WHERE migration_batch.actor='{MARKDOWN_MIGRATION_BATCH_ACTOR}'
                 AND migration_batch.request_key=b.id
             ) AND NOT EXISTS (
               SELECT 1 FROM note_write_receipts AS unmetered
               WHERE unmetered.actor='{MIGRATION_MODE_BATCH_ACTOR}'
                 AND unmetered.request_key=b.id
             )"
        )
    });
    SQL.as_str()
}

/// Metered quota events for enforcement and the settings reader. Only schema
/// v6 records standalone receipt charges. Earlier readers need journal rows alone.
pub fn metered_mutations_sql(version: i32) -> String {
    let mut sql = String::from(
        "SELECT b.actor_id,j.at,j.op FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE b.actor_id NOT LIKE 'exempt:%'",
    );
    if version >= 5 {
        sql.push_str(" AND ");
        sql.push_str(metered_journal_batch_sql());
    }
    if version >= 6 {
        sql.push_str(
            " UNION ALL SELECT mutation_actor,mutation_at,'receipt' FROM note_write_receipts
              WHERE mutation_at IS NOT NULL",
        );
    }
    sql
}

/// Whether a write by `author` is an unmetered migration-mode write. Exempt authors are
/// never metered, so their batches need no mark.
pub fn unmetered(limits: &Limits, author: &Author) -> bool {
    limits.migration_mode && !author.exempt
}

/// Record that `batch` was written in migration mode. Its journal rows then stay out of
/// the rate quota windows after the workspace returns to the default mode.
pub fn mark_unmetered(tx: &Connection, batch: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO note_write_receipts(actor,request_key,fingerprint,receipt)
         VALUES(?,?,x'','migration_mode')",
        params![MIGRATION_MODE_BATCH_ACTOR, batch],
    )?;
    Ok(())
}

/// An input key and its add or update.
#[derive(Debug, Serialize)]
pub struct Item {
    /// Correlates this item with its ordered result.
    pub key: String,
    /// Proposed write.
    pub mutation: Mutation,
}

/// One operation using the ordinary note writer.
#[derive(Debug, Serialize)]
pub enum Mutation {
    /// Add a note or merge its exact duplicate.
    Add(Draft),
    /// Change an existing note at its expected revision.
    Update(i64, Change),
}

/// The small receipt returned for each input.
#[derive(Debug, Serialize, Deserialize)]
pub struct ItemResult {
    /// Echoed input key.
    pub key: String,
    /// Note ID, absent for hypothetical creations in a dry run.
    pub id: Option<i64>,
    /// Mutation outcome.
    pub action: String,
    /// Resulting revision, absent alongside a hypothetical ID.
    pub revision: Option<i64>,
}

/// Ordered result for a committed or previewed batch.
#[derive(Debug, Serialize, Deserialize)]
pub struct Receipt {
    /// Journal batch for undo, present only for a committed mutation.
    pub batch: Option<String>,
    /// Results in input order.
    pub items: Vec<ItemResult>,
    /// True for a preview that was rolled back.
    pub dry_run: bool,
    /// True when this call returned the stored result.
    pub replayed: bool,
}

/// Stage a legacy batch only within the bound workspace. The caller must commit
/// only on success and roll back previews. The ordinary writer sees earlier staged
/// journal rows when checking quotas, so any quota or validation failure aborts all items.
pub fn apply(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    key: &str,
    dry_run: bool,
    items: Vec<Item>,
) -> Result<Receipt> {
    if !ctx.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    if ctx.batch.is_some() {
        return Err(
            NoteError::forbidden("note batches cannot join an existing journal batch").into(),
        );
    }
    if !(1..=MAX_ITEMS).contains(&items.len()) {
        return Err(
            NoteError::invalid("items", format!("provide 1 through {MAX_ITEMS} items")).into(),
        );
    }
    validate_key(ctx.redactor, "idempotency_key", key)?;
    let mut keys = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        validate_key(ctx.redactor, &format!("items[{index}].key"), &item.key)?;
        if !keys.insert(&item.key) {
            return Err(NoteError::invalid(
                "items",
                format!("item {} repeats an input key", index + 1),
            )
            .into());
        }
        if let Mutation::Update(id, change) = &item.mutation {
            if change.expect_revision.is_none_or(|revision| revision <= 0) {
                return Err(NoteError::invalid(
                    "expect_revision",
                    format!(
                        "item {} (note-{id}) requires a positive expected revision",
                        index + 1
                    ),
                )
                .into());
            }
            if !targets.insert(*id) {
                return Err(NoteError::invalid(
                    "items",
                    format!("item {} repeats note-{id}", index + 1),
                )
                .into());
            }
        }
    }

    let mut canonical = serde_json::to_value(&items)?;
    canonical.sort_all_objects();
    let payload = serde_json::to_vec(&canonical)?;
    if payload.len() > MAX_BYTES {
        return Err(NoteError::too_large(
            "items",
            format!("batch exceeds {MAX_BYTES} encoded bytes"),
        )
        .into());
    }
    // Each workspace owns its receipt table. Only the authenticated UID is stable across
    // reconnects and changes in author attribution or quota identity.
    let receipt_key = (!dry_run).then(|| {
        let fingerprint: [u8; 32] = Sha256::digest(payload).into();
        (author.uid.to_string(), fingerprint)
    });
    if let Some((actor, fingerprint)) = &receipt_key {
        let saved: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT fingerprint,receipt FROM note_write_receipts WHERE actor=? AND request_key=?",
                params![actor, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((saved_fingerprint, saved_receipt)) = saved {
            if saved_fingerprint.as_slice() != fingerprint.as_slice() {
                return Err(NoteError::conflict(
                    "this idempotency key has a different committed payload",
                )
                .into());
            }
            let mut receipt: Receipt = serde_json::from_str(&saved_receipt)?;
            receipt.replayed = true;
            return Ok(receipt);
        }
    }

    let batch = write::begin_batch(tx, author, "write", ctx.now)?;
    let ctx = Context {
        batch: Some(&batch),
        ..*ctx
    };
    let mut results = Vec::with_capacity(items.len());
    let mut provisional = BTreeSet::new();
    let mut changed = false;
    for (index, item) in items.into_iter().enumerate() {
        let (target, result) = match item.mutation {
            Mutation::Add(draft) => (None, write::add(tx, &ctx, author, &draft)),
            Mutation::Update(id, change) => {
                (Some(id), write::update(tx, &ctx, author, id, &change))
            }
        };
        let outcome = result.map_err(|error| match error.downcast::<NoteError>() {
            Ok(mut failure) => {
                let target = target.map_or_else(String::new, |id| format!(" (note-{id})"));
                failure.reason = format!("item {}{target}: {}", index + 1, failure.reason);
                failure.into()
            }
            Err(error) => error,
        })?;
        changed |= !outcome.batch.is_empty();
        if dry_run && outcome.action == "added" {
            provisional.insert(outcome.id);
        }
        let stable = !provisional.contains(&outcome.id);
        results.push(ItemResult {
            key: item.key,
            id: stable.then_some(outcome.id),
            action: outcome.action.to_owned(),
            revision: stable.then_some(outcome.revision),
        });
    }
    finish_journal(tx, ctx.limits, author, &batch, changed)?;
    let receipt = Receipt {
        batch: (!dry_run && changed).then_some(batch),
        items: results,
        dry_run,
        replayed: false,
    };
    if let Some((actor, fingerprint)) = receipt_key {
        tx.execute(
            "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt) VALUES(?,?,?,?)",
            params![actor, key, fingerprint.as_slice(), serde_json::to_string(&receipt)?],
        )?;
    }
    Ok(receipt)
}

/// Discard empty journal batches and record migration-mode accounting exactly once.
pub(super) fn finish_journal(
    tx: &Transaction<'_>,
    limits: &Limits,
    author: &Author,
    batch: &str,
    changed: bool,
) -> Result<()> {
    if !changed {
        tx.execute("DELETE FROM note_batches WHERE id=?", [batch])?;
    } else if unmetered(limits, author) {
        mark_unmetered(tx, batch)?;
    }
    Ok(())
}

/// Keys are opaque and echoed in responses. Keep them compact and safe to display.
pub(super) fn validate_key(redactor: &Redactor, field: &str, key: &str) -> Result<()> {
    if !(1..=MAX_KEY_BYTES).contains(&key.len())
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        || !safe_identifier(redactor, key)
    {
        return Err(NoteError::invalid(
            field,
            "use a short identifier with letters, digits, dot, underscore, colon or hyphen",
        )
        .into());
    }
    Ok(())
}
