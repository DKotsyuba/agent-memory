//! Direct, immutable publication evidence. Readers walk only pinned revisions.
//! No publication borrows the source's content, note links or research metadata.

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::Failure;

pub(super) const MAX_SOURCES: usize = 32;

/// Determine whether a pin is new before allocating a revision or charging for
/// a change. A repeated pin remains a no-op even at the attachment limit.
pub(super) fn needs_attachment(
    tx: &Connection,
    id: i64,
    revision: i64,
    source: i64,
    source_revision: i64,
) -> Result<bool, Failure> {
    let (count, exists): (u16, bool) = tx.query_row(
        "SELECT count(*),count(*) FILTER(WHERE source_id=?3 AND source_revision=?4)>0
         FROM note_publications WHERE note_id=?1 AND revision=?2",
        params![id, revision, source, source_revision],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !exists && usize::from(count) >= MAX_SOURCES {
        return Err(Failure::new("quota_exceeded"));
    }
    Ok(!exists)
}

/// Store the publisher of this particular attachment, separate from the
/// original author and from the service's verified-lineage attribution.
pub(super) fn attach(
    tx: &Connection,
    id: i64,
    revision: i64,
    source: i64,
    source_revision: i64,
    source_slot: i64,
    uid: u32,
) -> Result<(), Failure> {
    tx.execute(
        "INSERT INTO note_publications(note_id,revision,source_id,source_revision,source_slot,
                                       publisher_uid,attached_revision)
         VALUES(?1,?2,?3,?4,?5,?6,?2)",
        params![id, revision, source, source_revision, source_slot, uid],
    )?;
    Ok(())
}

/// Traverse the evidence DAG using UNION to visit a shared ancestor only once
/// per pinned revision. Undo, review and triage can change a head's standing
/// without revising it. Only an explicit reason flags an unverified head.
fn needs_recheck(tx: &Connection, id: i64, revision: i64) -> Result<bool, Failure> {
    Ok(tx
        .prepare_cached(
            "WITH RECURSIVE ancestry(id,rev) AS (
            VALUES(?1,?2)
            UNION
            SELECT p.source_id,p.source_revision FROM ancestry a
            JOIN note_publications p ON p.note_id=a.id AND p.revision=a.rev
         )
         SELECT EXISTS(
            SELECT 1 FROM ancestry a
            LEFT JOIN notes n ON n.id=a.id
            LEFT JOIN note_revisions r ON r.note_id=a.id AND r.revision=a.rev
            WHERE r.note_id IS NULL OR n.id IS NULL OR n.revision<>a.rev
               OR n.state NOT IN ('active','unverified')
               OR (n.state='unverified' AND n.unverified_reason IS NOT NULL)
               OR EXISTS(SELECT 1 FROM note_publications p
                         WHERE p.note_id=a.id AND p.revision=a.rev AND p.derived=1)
         )",
        )?
        .query_row([id, revision], |r| r.get(0))?)
}

/// Render authorized direct pins in attachment order, collapsing all other
/// spaces to one trailing stub. During a write, no selection means measuring
/// every reference with the longer boolean spelling, without traversing ancestry.
pub(super) fn read(
    tx: &Connection,
    id: i64,
    revision: i64,
    selected: Option<&[i64]>,
    limit: usize,
) -> Result<(Vec<Value>, bool), Failure> {
    let mut statement = tx.prepare_cached(
        "SELECT p.source_slot,s.space_id,p.source_id,p.source_revision,p.attached_revision,p.derived
         FROM note_publications p JOIN note_spaces s ON s.slot=p.source_slot
         WHERE p.note_id=? AND p.revision=? ORDER BY p.attached_revision",
    )?;
    let mut rows = statement.query([id, revision])?;
    let mut items = Vec::new();
    let mut hidden = false;
    while let Some(row) = rows.next()? {
        let slot: i64 = row.get(0)?;
        if selected.is_some_and(|slots| !slots.contains(&slot)) {
            hidden = true;
            continue;
        }
        if items.len() == limit {
            return Ok((items, true));
        }
        let source: i64 = row.get(2)?;
        let pinned: i64 = row.get(3)?;
        let recheck =
            selected.is_some() && (row.get::<_, bool>(5)? || needs_recheck(tx, source, pinned)?);
        items.push(json!({
            "space_id":row.get::<_,String>(1)?,
            "note_id":format!("note-{source}"),
            "revision":pinned,
            "target_revision":row.get::<_,i64>(4)?,
            "needs_recheck":recheck
        }));
    }
    if hidden {
        if items.len() == limit {
            return Ok((items, true));
        }
        items.push(json!({"outside_selection":true}));
    }
    Ok((items, false))
}
