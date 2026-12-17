//! Curation of existing notes: merge, triage (vacuum) and owner review (design §10, §12).
//!
//! Every function runs in the caller's `IMMEDIATE` transaction and journals into the
//! context's batch: the vacuum batch, the review session, or a new `write` batch.

use anyhow::Result;
use rusqlite::{Connection, Transaction};

use super::{
    Author, NoteError, State, TargetType,
    write::{
        self, Change, Context, LinkInput, Outcome, Snapshot, batch_for, check_quota, clean_body,
        clean_labels, clean_title, journal, live, outcome, redact, store, update_as,
    },
};
use crate::reference::Labels;

/// Most notes merged in one call.
pub const MAX_MERGE: usize = 10;

fn reason(ctx: &Context<'_>, text: &str) -> Result<String> {
    let mut ignored = 0;
    let text = redact(ctx, crate::chunk::prefix(text.trim(), 300), &mut ignored);
    if text.is_empty() {
        return Err(NoteError::invalid("reason", "say why").into());
    }
    Ok(text)
}

/// Merge General notes. The survivor gets new text, combined links and labels
/// and its own inherited publication evidence. Other notes become superseded.
#[allow(clippy::too_many_arguments)]
pub fn merge(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    survivor: i64,
    ids: &[i64],
    (title, body): (&str, &str),
    why: &str,
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let why = reason(ctx, why)?;
    let mut others: Vec<i64> = ids.iter().copied().filter(|id| *id != survivor).collect();
    others.sort_unstable();
    others.dedup();
    if others.is_empty() || others.len() > MAX_MERGE {
        return Err(NoteError::invalid(
            "ids",
            format!("merge 1 to {MAX_MERGE} notes other than the survivor"),
        )
        .into());
    }
    let before = live(tx, survivor, "merge")?;
    if before.category == super::experiment::CATEGORY {
        return Err(NoteError::forbidden("each experiment keeps its own run and evidence").into());
    }
    if before.category == super::document::CATEGORY {
        return Err(NoteError::forbidden(
            "documents are not merged; supersede one with memory_note_supersede",
        )
        .into());
    }
    let mut merged = Vec::with_capacity(others.len());
    for id in &others {
        let snap = live(tx, *id, "merge")?;
        if snap.category != before.category {
            return Err(NoteError::forbidden(format!(
                "note-{id} is a {}, note-{survivor} a {}; merge only within one category",
                snap.category, before.category
            ))
            .into());
        }
        merged.push(snap);
    }
    let mut redacted = 0;
    let mut after = before.clone();
    after.title = clean_title(ctx, title, &mut redacted)?;
    after.body = clean_body(ctx, &before.category, body, &mut redacted)?;
    if (after.title != before.title || after.body != before.body)
        && before.category == "decision"
        && before
            .fields
            .get("status")
            .and_then(serde_json::Value::as_str)
            == Some("accepted")
    {
        return Err(NoteError::invalid(
            "body",
            "an accepted decision keeps its wording; merge with the survivor's own title and body",
        )
        .into());
    }
    let mut labels = before.labels.clone();
    for snap in &merged {
        labels.extend(snap.labels.iter().cloned());
    }
    labels.sort();
    labels.dedup();
    labels.truncate(ctx.limits.max_labels);
    after.labels = clean_labels(ctx, &labels)?;
    for snap in &merged {
        for link in &snap.links {
            let self_link = link.target_type == TargetType::Note
                && (link.target == format!("note-{survivor}")
                    || others.iter().any(|id| link.target == format!("note-{id}")));
            if !self_link
                && !after
                    .links
                    .iter()
                    .any(|known| known.kind == link.kind && known.target == link.target)
            {
                after.links.push(link.clone());
            }
        }
    }
    if after.links.len() > ctx.limits.max_links {
        return Err(NoteError::too_large(
            "links",
            format!(
                "the merged note would have more than {} links; drop some with memory_note_update first",
                ctx.limits.max_links
            ),
        )
        .into());
    }
    // A survivor without a tracker id adopts the first merged note's id.
    if after.external_id.is_none() {
        after.external_id = merged.iter().find_map(|snap| snap.external_id.clone());
    }
    super::stale::after_edit(&before, &mut after, ctx.limits, ctx.now);
    after.revision = write::next_revision(tx, &before)?;
    let dependency_sources: Vec<_> = std::iter::once(&before)
        .chain(&merged)
        .map(super::dependencies::NoteVersion::from)
        .collect();
    after.updated_at = ctx.now;
    check_quota(tx, ctx, author, false, &mut Vec::new())?;
    let batch = batch_for(tx, ctx, author)?;
    // The merged notes leave the live set first, so the survivor may take their text.
    for old in merged {
        let mut gone = old.clone();
        gone.state = State::Superseded.as_str().to_owned();
        gone.superseded_by = Some(survivor);
        gone.updated_at = ctx.now;
        store(tx, &gone)?;
        journal(
            tx,
            (&batch, ctx.now),
            "merge",
            old.id,
            Some(&format!("merged into note-{survivor}: {why}")),
            Some(&old),
            Some(&gone),
        )?;
    }
    if let Some(other) = write::duplicate_of(tx, &after.category, &after.title, &after.body)?
        .filter(|o| *o != survivor)
    {
        return Err(NoteError::conflict(format!(
            "note-{other} already records the merged text; merge it too"
        ))
        .into());
    }
    store(tx, &after)?;
    write::revision_from(tx, &before, &after, &author.kind)?;
    super::dependencies::inherit(tx, &after, &dependency_sources)?;
    journal(
        tx,
        (&batch, ctx.now),
        "merge",
        survivor,
        Some(&why),
        Some(&before),
        Some(&after),
    )?;
    let mut result = outcome("merged", &after, batch, redacted, ctx);
    result.merged = others;
    Ok(result)
}

/// Vacuum triage of one note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Triage {
    /// Move a doubtful note to the unverified queue.
    MoveUnverified,
    /// Replace a broken or moved anchor with a current ref.
    Reanchor,
    /// Re-fingerprint broken anchors where they are: the change does not affect the claim.
    Unstale,
    /// Soft-delete (vacuum preconditions are checked by the caller).
    Forget,
}

impl Triage {
    /// Parse the tool spelling.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "move_unverified" => Self::MoveUnverified,
            "reanchor" => Self::Reanchor,
            "unstale" => Self::Unstale,
            "forget" => Self::Forget,
            _ => return None,
        })
    }
}

fn broken(link: &write::LinkRow) -> bool {
    link.status != "fresh"
        && matches!(
            link.target_type,
            TargetType::Code | TargetType::File | TargetType::Symbol
        )
}

/// Triage a note in the bound workspace. Anchor edits pin the revision read in
/// this transaction. `link` selects the anchor and `reference` supplies its new ref.
pub fn triage(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    action: Triage,
    why: &str,
    (link, reference): (Option<&str>, Option<&str>),
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let why = reason(ctx, why)?;
    match action {
        Triage::MoveUnverified => move_unverified(tx, ctx, author, id, &why, "move_unverified"),
        Triage::Forget => write::forget(tx, ctx, author, id, &why),
        Triage::Reanchor => {
            let before = live(tx, id, "reanchor")?;
            let reference = reference
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .ok_or_else(|| NoteError::invalid("ref", "reanchor needs the current ref"))?;
            let old = match link {
                Some(target) => {
                    let target = crate::reference::normalize_copy(target.trim()).into_owned();
                    before
                        .links
                        .iter()
                        .find(|l| l.target == target)
                        .ok_or_else(|| {
                            NoteError::invalid("link", "the note has no link with this target")
                        })?
                }
                None => before.links.iter().find(|l| broken(l)).ok_or_else(|| {
                    NoteError::invalid(
                        "link",
                        "no broken or moved anchor; name the link to replace",
                    )
                })?,
            };
            let change = Change {
                expect_revision: Some(before.revision),
                remove_links: vec![old.target.clone()],
                add_links: vec![LinkInput {
                    kind: old.kind.clone(),
                    target: reference.to_owned(),
                }],
                reason: Some(why),
                ..Change::default()
            };
            update_as(tx, ctx, author, id, &change, "reanchor")
        }
        Triage::Unstale => {
            let before = live(tx, id, "unstale")?;
            if before.stale_reason.is_none() {
                return Err(NoteError::invalid("id", format!("note-{id} is not stale")).into());
            }
            let labels = match ctx.index {
                Some(index) => Labels::from_snapshot(index)?,
                None => Labels::default(),
            };
            let mut add = Vec::new();
            for link in before
                .links
                .iter()
                .filter(|l| l.status == "stale" || l.status == "gone")
            {
                let target = match (link.target_type, &link.repo, &link.path, &link.symbol_key) {
                    (TargetType::Symbol, _, _, Some(key)) => format!("symbol:{key}"),
                    (TargetType::Code, Some(repo), Some(path), _) => {
                        match (link.first_line, link.last_line) {
                            (Some(a), Some(b)) => {
                                format!("{repo}@{}:{path}:{a}-{b}", labels.base(repo))
                            }
                            _ => format!("{repo}@{}:{path}", labels.base(repo)),
                        }
                    }
                    (TargetType::File, Some(repo), Some(path), _) => {
                        format!("{repo}@{}:{path}", labels.base(repo))
                    }
                    _ => {
                        return Err(NoteError::invalid(
                            "links",
                            format!(
                                "{} {} cannot be re-fingerprinted; replace or remove it with memory_note_update",
                                link.kind, link.target
                            ),
                        )
                        .into());
                    }
                };
                add.push(LinkInput {
                    kind: link.kind.clone(),
                    target,
                });
            }
            if add.is_empty() {
                return Err(NoteError::invalid(
                    "id",
                    format!(
                        "note-{id} has no broken anchor ({}); update the note instead",
                        before.stale_reason.unwrap_or_default()
                    ),
                )
                .into());
            }
            let change = Change {
                expect_revision: Some(before.revision),
                add_links: add,
                reason: Some(why),
                ..Change::default()
            };
            update_as(tx, ctx, author, id, &change, "unstale")
        }
    }
}

/// Move one General note to the legacy review queue without counting private drafts.
fn move_unverified(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    why: &str,
    op: &str,
) -> Result<Outcome> {
    let before = live(tx, id, op)?;
    if before.state() == State::Unverified && op == "move_unverified" {
        return Err(NoteError::invalid("id", format!("note-{id} is already unverified")).into());
    }
    let queued: i64 = tx.query_row(
        "SELECT count(*) FROM notes WHERE space_slot=1 AND state='unverified'",
        [],
        |r| r.get(0),
    )?;
    if op == "move_unverified" && queued >= i64::from(ctx.limits.max_unverified) {
        return Err(NoteError::forbidden(format!(
            "queue full: {queued} unverified notes (max_unverified); leave note-{id} for the owner review"
        ))
        .into());
    }
    let mut after = before.clone();
    after.state = State::Unverified.as_str().to_owned();
    after.unverified_reason = Some(if op == "reject" {
        format!("rejected by review: {why}")
    } else {
        why.to_owned()
    });
    after.confirmed_at = None;
    after.confirmed_by = None;
    after.updated_at = ctx.now;
    check_quota(tx, ctx, author, false, &mut Vec::new())?;
    let batch = batch_for(tx, ctx, author)?;
    store(tx, &after)?;
    journal(
        tx,
        (&batch, ctx.now),
        op,
        id,
        Some(why),
        Some(&before),
        Some(&after),
    )?;
    Ok(outcome(
        if op == "reject" {
            "rejected"
        } else {
            "moved to unverified"
        },
        &after,
        batch,
        0,
        ctx,
    ))
}

/// Owner review decision on one note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Review {
    /// The note is right: active and confirmed (protected from vacuum changes).
    Confirm,
    /// Correct it, then confirm.
    Fix,
    /// The note is wrong: unverified with the reason; the vacuum may then forget it.
    Reject,
    /// Forget it now.
    Delete,
}

impl Review {
    /// Parse the tool spelling.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "confirm" => Self::Confirm,
            "fix" => Self::Fix,
            "reject" => Self::Reject,
            "delete" => Self::Delete,
            _ => return None,
        })
    }
}

/// Apply one review decision in the bound workspace. `change` is used by `fix`.
pub fn review(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    action: Review,
    change: &Change,
    why: Option<&str>,
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    match action {
        Review::Confirm => confirm(tx, ctx, author, id, why),
        Review::Fix => {
            let fixed = update_as(tx, ctx, author, id, change, "fix")?;
            let mut confirmed = confirm(tx, ctx, author, id, why)?;
            confirmed.redacted = fixed.redacted;
            confirmed.action = "fixed and confirmed";
            Ok(confirmed)
        }
        Review::Reject => {
            let why = reason(ctx, why.unwrap_or_default())?;
            move_unverified(tx, ctx, author, id, &why, "reject")
        }
        Review::Delete => {
            let why = reason(ctx, why.unwrap_or_default())?;
            write::forget(tx, ctx, author, id, &why)
        }
    }
}

fn confirm(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    why: Option<&str>,
) -> Result<Outcome> {
    let before: Snapshot = live(tx, id, "confirm")?;
    let mut after = before.clone();
    after.state = State::Active.as_str().to_owned();
    after.unverified_reason = None;
    after.confirmed_at = Some(ctx.now);
    after.confirmed_by = Some(match &author.id {
        Some(id) => format!("{} {id}", author.kind),
        None => author.kind.clone(),
    });
    let batch = batch_for(tx, ctx, author)?;
    store(tx, &after)?;
    let why = why.map(|text| {
        let mut ignored = 0;
        redact(ctx, crate::chunk::prefix(text.trim(), 300), &mut ignored)
    });
    journal(
        tx,
        (&batch, ctx.now),
        "confirm",
        id,
        why.as_deref(),
        Some(&before),
        Some(&after),
    )?;
    Ok(outcome("confirmed", &after, batch, 0, ctx))
}

/// Only General owner review batches participate in the legacy undo permission check.
pub fn owner_only(conn: &Connection, batch: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_batches WHERE id=? AND space_slot=1 AND kind='review' AND actor_kind='owner')",
        [batch],
        |r| r.get(0),
    )?)
}
