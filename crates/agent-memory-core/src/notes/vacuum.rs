//! Vacuum batches and the review digest (design §10–§12).
//!
//! Memory decides whether a vacuum is due and what it may touch; Agent Run launches the
//! agent. A batch is a `note_batches` row of kind `vacuum` plus a `vacuum_batches` row with
//! its budget, work list and the Run execution bound to it. Every vacuum mutation joins the
//! batch, so one undo of the batch reverts the whole run.

use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{NoteError, VacuumSettings};

/// Version of the generated brief; bump when its rules or format change.
pub const BRIEF_VERSION: u32 = 3;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// A review session is one batch until it has been idle this long.
pub const REVIEW_IDLE: i64 = 30 * MINUTE;
/// A review call snoozes notices for this long.
pub const REVIEW_SNOOZE: i64 = 12 * HOUR;
/// At most one notice per workspace in this window, unless the queue grew.
pub const NOTICE_WINDOW: i64 = 24 * HOUR;
/// Queue growth that justifies a notice inside the window.
pub const NOTICE_GROWTH: i64 = 10;

/// SQL shared by planning and execution, using only fixed internal aliases.
/// A legacy note gains protection while its current revision carries publication
/// evidence. Undo can restore a branch without those edges. Live twins also
/// protect against automatic replacement or disposal.
fn protected_identity(note: &str) -> String {
    let retained = |alias: &str| {
        format!(
            "{alias}.independent=1 OR EXISTS (
            SELECT 1 FROM note_publications p
            WHERE p.note_id={alias}.id AND p.revision={alias}.revision)"
        )
    };
    format!(
        "{direct} OR EXISTS (
            SELECT 1 FROM notes twin
            WHERE twin.space_slot={note}.space_slot AND twin.text_digest={note}.text_digest
              AND twin.state IN ('active','unverified') AND ({twin}))",
        direct = retained(note),
        twin = retained("twin"),
    )
}

/// id, category, title, state, created, updated, stale reason, confirmed, similar partner, forget candidate.
type WorkRow = (
    i64,
    String,
    String,
    String,
    i64,
    i64,
    Option<String>,
    bool,
    Option<i64>,
    bool,
);
/// finished, undone by, actions, max actions, deadline, forget after days.
type BatchRow = (Option<i64>, Option<String>, u32, u32, i64, u32);

/// One note the vacuum should look at, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkItem {
    /// `note-N`.
    pub id: String,
    /// Category.
    pub category: String,
    /// Title.
    pub title: String,
    /// `stale`, `similar`, `new`, `changed`, `unverified` or `forget-candidate`.
    pub why: Vec<String>,
    /// Stale reason or near-duplicate partner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The answer of `notes vacuum plan|apply`: what Run's launcher needs to start the agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    /// Whether a batch is due (or was forced).
    pub due: bool,
    /// Why it is or is not due.
    pub reason: String,
    /// The created batch (`apply` only, when due).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// Workspace name.
    pub workspace: String,
    /// Workspace root: the vacuum agent's workdir.
    pub workdir: String,
    /// Model for the agent.
    pub model: String,
    /// Reasoning effort for the agent.
    pub effort: String,
    /// Mutating tool calls the resident accepts in the batch.
    pub max_actions: u32,
    /// Minutes until the batch refuses mutations and closes.
    pub max_minutes: u32,
    /// Batch deadline (unix ms), `apply` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<i64>,
    /// The bounded work list (at most 3 × `max_actions`).
    pub work: Vec<WorkItem>,
    /// Arguments for the agent's memory MCP server, after the `agent-memory` binary.
    pub mcp_args: Vec<String>,
    /// The agent prompt.
    pub brief: String,
    /// Version of the brief's rules and format.
    pub brief_version: u32,
}

/// An open vacuum batch admitted for one mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    /// Batch id.
    pub batch: String,
    /// Mutations used, including this one.
    pub actions: u32,
    /// Budget.
    pub max_actions: u32,
    /// Age after which superseded notes and done todos may be forgotten.
    pub forget_after_days: u32,
}

/// The result of closing a batch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Closed {
    /// Batch id.
    pub batch: String,
    /// `summary` written to the batch.
    pub summary: String,
    /// Run execution bound to the batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Whether this call closed it (false when it was already closed).
    pub closed_now: bool,
}

/// Latest start of a vacuum batch, the "since" of the next work list.
fn last_vacuum(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT max(started_at) FROM note_batches WHERE kind='vacuum' AND undone_by IS NULL",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0))
}

/// `--batch open`: the vacuum MCP joins whichever batch of its workspace is open. A Run
/// MCP catalog entry has fixed arguments, so the resident's scheduler cannot name the batch.
pub const OPEN_BATCH: &str = "open";

/// The open vacuum batch (at most one per workspace) and the Run execution bound to it.
pub fn current(conn: &Connection) -> Result<Option<(String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT b.id,v.execution_id FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.kind='vacuum' AND b.finished_at IS NULL ORDER BY b.started_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn open_batch(conn: &Connection) -> Result<Option<(String, i64)>> {
    Ok(conn
        .query_row(
            "SELECT b.id,v.deadline FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.kind='vacuum' AND b.finished_at IS NULL ORDER BY b.started_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Collect stale, similar, new and changed General notes and eligible old records.
/// Exclude protected IDs from merge suggestions and age-based forgetting.
pub fn work(conn: &Connection, settings: &VacuumSettings, now: i64) -> Result<Vec<WorkItem>> {
    let since = last_vacuum(conn)?;
    let cap = usize::try_from(settings.max_actions)?
        .saturating_mul(3)
        .max(1);
    let forget_before = now - i64::from(settings.forget_after_days) * DAY;
    let rows: Vec<WorkRow> = conn
        .prepare(&format!(
            "SELECT n.id,n.category,n.title,n.state,n.created_at,n.updated_at,n.stale_reason,
                    n.confirmed_at IS NOT NULL,
                    (SELECT CASE WHEN s.a=n.id THEN s.b ELSE s.a END FROM note_similar s
                      JOIN notes o ON o.id=CASE WHEN s.a=n.id THEN s.b ELSE s.a END
                      WHERE o.space_slot=1 AND (s.a=n.id OR s.b=n.id)
                        AND NOT ({candidate}) AND NOT ({partner})
                        AND s.seen_at>?1 AND o.state IN ('active','unverified')
                      ORDER BY s.score DESC LIMIT 1),
                    CASE WHEN n.updated_at<?2 AND n.confirmed_at IS NULL
                         AND (n.state='superseded' OR (n.state IN ('active','unverified')
                              AND n.category='todo' AND EXISTS (
                                  SELECT 1 FROM note_todo WHERE note_id=n.id AND status='done')))
                         THEN NOT ({candidate}) ELSE 0 END
             FROM notes n WHERE n.space_slot=1 ORDER BY n.id",
            candidate = protected_identity("n"),
            partner = protected_identity("o"),
        ))?
        .query_map([since, forget_before], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut buckets: [Vec<WorkItem>; 5] = Default::default();
    for (
        id,
        category,
        title,
        state,
        created,
        updated,
        stale,
        confirmed,
        similar,
        forget_candidate,
    ) in rows
    {
        let live = state == "active" || state == "unverified";
        let mut why = Vec::new();
        let mut detail = None;
        let mut bucket = 4;
        if live {
            if let Some(reason) = stale.filter(|reason| !super::stale::hint(reason)) {
                why.push("stale".to_owned());
                detail = Some(reason);
                bucket = 0;
            }
            if confirmed {
                // Confirmed notes may only be re-anchored or flagged.
                if why.is_empty() {
                    continue;
                }
            } else {
                if let Some(other) = similar {
                    why.push("similar".to_owned());
                    detail.get_or_insert(format!("note-{other}"));
                    bucket = bucket.min(1);
                }
                if created > since {
                    why.push("new".to_owned());
                    bucket = bucket.min(2);
                } else if updated > since {
                    why.push("changed".to_owned());
                    bucket = bucket.min(3);
                }
            }
        }
        if forget_candidate {
            why.push("forget-candidate".to_owned());
        }
        if why.is_empty() {
            continue;
        }
        buckets[bucket].push(WorkItem {
            id: format!("note-{id}"),
            category,
            title,
            why,
            detail,
        });
    }
    let mut out: Vec<WorkItem> = buckets.into_iter().flatten().collect();
    out.truncate(cap);
    Ok(out)
}

/// Plan a vacuum batch; with `create`, open it when due. `force` ignores `enabled` and
/// `min_work`. An expired open batch is closed first.
pub fn plan(
    conn: &Connection,
    settings: &VacuumSettings,
    (workspace, workdir): (&str, &str),
    now: i64,
    create: bool,
    force: bool,
) -> Result<Plan> {
    close_expired(conn, now)?;
    let work = work(conn, settings, now)?;
    let open = open_batch(conn)?;
    let (due, reason) = if let Some((batch, deadline)) = &open {
        (
            false,
            format!("batch {batch} is still open until {}", iso(*deadline)),
        )
    } else if force {
        (true, format!("forced with {} work items", work.len()))
    } else if !settings.enabled {
        (false, "[notes.vacuum] enabled = false".to_owned())
    } else if work.len() < settings.min_work.max(1) {
        (
            false,
            format!(
                "{} work items, fewer than min_work {}",
                work.len(),
                settings.min_work
            ),
        )
    } else {
        (true, format!("{} work items", work.len()))
    };
    let mut plan = Plan {
        due,
        reason,
        batch_id: None,
        workspace: workspace.to_owned(),
        workdir: workdir.to_owned(),
        model: settings.model.clone(),
        effort: settings.effort.clone(),
        max_actions: settings.max_actions,
        max_minutes: settings.max_minutes,
        deadline: None,
        work,
        mcp_args: Vec::new(),
        brief: String::new(),
        brief_version: BRIEF_VERSION,
    };
    if !(due && create) {
        plan.brief = brief(&plan, "<batch>");
        return Ok(plan);
    }
    let id: String = conn.query_row("SELECT 'b-'||lower(hex(randomblob(8)))", [], |r| r.get(0))?;
    let deadline = now + i64::from(settings.max_minutes) * MINUTE;
    let ids: Vec<&str> = plan.work.iter().map(|item| item.id.as_str()).collect();
    conn.execute(
        "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at,finished_at)
         VALUES(?1,'vacuum',NULL,'vacuum',?2,NULL)",
        params![id, now],
    )?;
    conn.execute(
        "INSERT INTO vacuum_batches(batch_id,max_actions,deadline,forget_after_days,work)
         VALUES(?,?,?,?,?)",
        params![
            id,
            settings.max_actions,
            deadline,
            settings.forget_after_days,
            serde_json::to_string(&ids)?
        ],
    )?;
    plan.mcp_args = vec![
        "--root".into(),
        workdir.to_owned(),
        "--workspace".into(),
        workspace.to_owned(),
        "mcp".into(),
        "--notes-profile".into(),
        "vacuum".into(),
        "--batch".into(),
        id.clone(),
    ];
    plan.deadline = Some(deadline);
    plan.brief = brief(&plan, &id);
    plan.batch_id = Some(id);
    Ok(plan)
}

/// Give the vacuum agent its work list and revision-safe update rules.
fn brief(plan: &Plan, batch: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are the agent-memory vacuum for workspace {} (batch {batch}, brief v{BRIEF_VERSION}).",
        plan.workspace
    );
    let _ = writeln!(
        out,
        "Goal: keep the workspace's notes few, correct and anchored. You compress and verify; you never invent new notes.\n"
    );
    let _ = writeln!(
        out,
        "Budget: at most {} mutating tool calls and {} minutes; the memory service refuses more.",
        plan.max_actions, plan.max_minutes
    );
    let _ = writeln!(
        out,
        "Tools: memory_search, memory_show, memory_pack, memory_trace and memory_note_list to read; memory_note_update, memory_note_supersede, memory_note_merge and memory_note_triage to change notes. Every change needs a short reason.\n"
    );
    let _ = writeln!(out, "Rules:");
    for rule in [
        "Read each note with memory_show before judging it. Check code using exact references from memory_search, never guessed paths. Do not treat missing code as a contradiction.",
        "Use memory_note_list with at most 20 items per page and follow its next cursor with unchanged filters.",
        "Near duplicates (why: similar): merge them into one tighter note with memory_note_merge (same category only; the survivor must be live).",
        "Stale notes: if the claim still holds, re-anchor with memory_note_triage action reanchor and the current ref; if the code change is irrelevant to the claim, action unstale.",
        "When the code contradicts a note, or its provenance is thin, use memory_note_triage action move_unverified with the reason. When in doubt, move to unverified with a reason.",
        "For memory_note_update, pass the revision you read with memory_show as expect_revision. On conflict, read again and reassess before editing.",
        "Rewrite verbose notes with memory_note_update. Use memory_note_supersede only when the claim itself changed. Never merge, supersede or forget independent records or publications.",
        "Forget (memory_note_triage action forget) only exact duplicates, superseded notes and done todos listed as forget-candidate, or unverified notes an owner review rejected. Everything else goes to unverified.",
        "Notes confirmed by the owner can only be re-anchored; leave everything else about them alone.",
        "Close todos whose done_by commit is visible by setting status done with memory_note_update.",
    ] {
        let _ = writeln!(out, "- {rule}");
    }
    let _ = writeln!(out, "\nWork list ({} notes):", plan.work.len());
    for item in &plan.work {
        let detail = item
            .detail
            .as_deref()
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- {} [{}] {} · {}{detail}",
            item.id,
            item.category,
            item.title,
            item.why.join(", ")
        );
    }
    let _ = writeln!(
        out,
        "\nFor a consolidation task, follow only the appendix JSON finish format. Otherwise finish with one line per change, `<tool> note-N: <reason>`, then one summary line with the counts. Stop when the list is done or the budget is used."
    );
    out
}

/// Admit one vacuum mutation: the batch must be open, inside its deadline and budget. The
/// action counter is part of the caller's transaction, so a refused or failed mutation does
/// not use budget.
pub fn admit(conn: &Connection, batch: &str, now: i64) -> Result<Admitted> {
    let row: Option<BatchRow> = conn
        .query_row(
            "SELECT b.finished_at,b.undone_by,v.actions,v.max_actions,v.deadline,v.forget_after_days
             FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.id=? AND b.kind='vacuum'",
            [batch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    let Some((finished, undone, actions, max_actions, deadline, forget_after_days)) = row else {
        return Err(
            NoteError::forbidden("unknown vacuum batch; start from `notes vacuum apply`").into(),
        );
    };
    if finished.is_some() || undone.is_some() {
        return Err(NoteError::forbidden(format!("vacuum batch {batch} is closed")).into());
    }
    if now > deadline {
        // The refused call rolls back; plan, close and the digest close the batch.
        return Err(NoteError::forbidden(format!(
            "vacuum batch {batch} passed its max_minutes deadline"
        ))
        .into());
    }
    if actions >= max_actions {
        return Err(NoteError::forbidden(format!(
            "vacuum batch {batch} used its {max_actions} actions (max_actions)"
        ))
        .into());
    }
    conn.execute(
        "UPDATE vacuum_batches SET actions=actions+1 WHERE batch_id=?",
        [batch],
    )?;
    Ok(Admitted {
        batch: batch.to_owned(),
        actions: actions + 1,
        max_actions,
        forget_after_days,
    })
}

/// A vacuum mutation, for the rules of design §10.4.
#[derive(Debug, Clone, Copy)]
pub enum Action<'a> {
    /// `memory_note_update`.
    Update(i64),
    /// `memory_note_supersede`.
    Supersede(i64),
    /// `memory_note_merge` of `ids` into `survivor`.
    Merge {
        /// The note that stays.
        survivor: i64,
        /// Notes merged into it.
        ids: &'a [i64],
    },
    /// `memory_note_triage`.
    Triage {
        /// The note.
        id: i64,
        /// `move_unverified`, `reanchor`, `unstale` or `forget`.
        action: &'a str,
    },
}

/// Vacuum is limited to General. Confirmed notes may only be re-anchored.
/// Recheck independent IDs, publications and their twins even for previously planned actions.
/// `forget` needs an exact duplicate, an old superseded note, an old done todo, or an
/// unverified note rejected by an owner review.
pub fn check(conn: &Connection, admitted: &Admitted, action: Action<'_>, now: i64) -> Result<()> {
    let protect = |id: i64| -> Result<()> {
        let (confirmed, protected_identity) = conn
            .query_row(
                &format!(
                    "SELECT n.confirmed_at IS NOT NULL, ({})
                          FROM notes n WHERE n.id=? AND n.space_slot=1",
                    protected_identity("n")
                ),
                [id],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?
            .ok_or_else(|| NoteError::not_found(id))?;
        if matches!(
            action,
            Action::Triage {
                action: "reanchor",
                ..
            }
        ) {
            return Ok(());
        }
        if protected_identity
            && matches!(
                action,
                Action::Merge { .. }
                    | Action::Supersede(_)
                    | Action::Triage {
                        action: "forget",
                        ..
                    }
            )
        {
            return Err(NoteError::forbidden(
                "the vacuum cannot replace or forget an independent note or publication",
            )
            .into());
        }
        if confirmed {
            return Err(NoteError::forbidden(format!(
                "note-{id} is confirmed by the owner; the vacuum may only re-anchor it"
            ))
            .into());
        }
        Ok(())
    };
    match action {
        Action::Update(id) | Action::Supersede(id) => protect(id),
        Action::Merge { survivor, ids } => {
            protect(survivor)?;
            ids.iter().try_for_each(|id| protect(*id))
        }
        Action::Triage { id, action } => match action {
            "forget" => {
                protect(id)?;
                forgettable(conn, id, admitted.forget_after_days, now)
            }
            _ => protect(id),
        },
    }
}

/// Only an ordinary General note can justify forgetting a legacy duplicate.
fn forgettable(conn: &Connection, id: i64, days: u32, now: i64) -> Result<()> {
    let Some(snap) = super::write::snapshot(conn, id)? else {
        return Err(NoteError::not_found(id).into());
    };
    if snap.category == super::experiment::CATEGORY {
        return Err(NoteError::forbidden(
            "the vacuum cannot forget independent experiment evidence",
        )
        .into());
    }
    let old = snap.updated_at < now - i64::from(days) * DAY;
    let normalized = |text: &str| super::normalized(text);
    let duplicate = conn
        .prepare(&format!(
            "SELECT title,body FROM notes n WHERE id<>? AND space_slot=1
             AND state IN ('active','unverified') AND NOT ({})",
            protected_identity("n")
        ))?
        .query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .any(|(title, body)| {
            normalized(&title) == normalized(&snap.title)
                && normalized(&body) == normalized(&snap.body)
        });
    let done_todo = snap.category == "todo"
        && snap
            .fields
            .get("status")
            .and_then(serde_json::Value::as_str)
            == Some("done");
    let rejected = snap.state == "unverified"
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
              WHERE j.note_id=? AND j.op='reject' AND b.kind='review' AND b.undone_by IS NULL)",
            [id],
            |r| r.get::<_, bool>(0),
        )?;
    if duplicate || (snap.state == "superseded" && old) || (done_todo && old) || rejected {
        return Ok(());
    }
    Err(NoteError::forbidden(format!(
        "note-{id} may not be forgotten by the vacuum: only exact duplicates, superseded notes and done todos older than {days} days, or unverified notes rejected by a review; use move_unverified"
    ))
    .into())
}

/// Record the Run execution of a batch once, from the agent's attribution or the launcher.
pub fn bind_execution(conn: &Connection, batch: &str, execution: &str) -> Result<()> {
    if !execution.is_empty()
        && execution.len() <= 128
        && execution
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    {
        conn.execute(
            "UPDATE vacuum_batches SET execution_id=? WHERE batch_id=? AND execution_id IS NULL",
            params![execution, batch],
        )?;
    }
    Ok(())
}

/// Close a vacuum batch and write its per-action summary. Closing a closed batch only
/// binds a missing execution id.
pub fn close(
    conn: &Connection,
    batch: &str,
    now: i64,
    reason: &str,
    execution: Option<&str>,
) -> Result<Closed> {
    let row: Option<(Option<i64>, Option<String>, u32, u32)> = conn
        .query_row(
            "SELECT b.finished_at,b.summary,v.actions,v.max_actions FROM note_batches b
             JOIN vacuum_batches v ON v.batch_id=b.id WHERE b.id=? AND b.kind='vacuum'",
            [batch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((finished, summary, actions, max_actions)) = row else {
        return Err(NoteError::invalid("batch", "no such vacuum batch").into());
    };
    if let Some(execution) = execution {
        bind_execution(conn, batch, execution)?;
    }
    let execution_id: Option<String> = conn.query_row(
        "SELECT execution_id FROM vacuum_batches WHERE batch_id=?",
        [batch],
        |r| r.get(0),
    )?;
    if finished.is_some() {
        return Ok(Closed {
            batch: batch.to_owned(),
            summary: summary.unwrap_or_default(),
            execution_id,
            closed_now: false,
        });
    }
    let counts: Vec<(String, i64)> = conn
        .prepare("SELECT op,count(*) FROM note_journal WHERE batch_id=? GROUP BY op ORDER BY op")?
        .query_map([batch], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let ops = if counts.is_empty() {
        "no changes".to_owned()
    } else {
        counts
            .iter()
            .map(|(op, n)| format!("{n} {op}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let summary = format!("vacuum: {ops}; {actions}/{max_actions} actions; closed: {reason}");
    conn.execute(
        "UPDATE note_batches SET finished_at=?,summary=? WHERE id=?",
        params![now, summary, batch],
    )?;
    conn.execute(
        "UPDATE vacuum_batches SET closed_reason=? WHERE batch_id=?",
        params![reason, batch],
    )?;
    Ok(Closed {
        batch: batch.to_owned(),
        summary,
        execution_id,
        closed_now: true,
    })
}

/// Close every open vacuum batch past its deadline.
pub fn close_expired(conn: &Connection, now: i64) -> Result<usize> {
    let expired: Vec<String> = conn
        .prepare(
            "SELECT b.id FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.kind='vacuum' AND b.finished_at IS NULL AND v.deadline<?",
        )?
        .query_map([now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for batch in &expired {
        close(conn, batch, now, "deadline", None)?;
    }
    Ok(expired.len())
}

/// Whether the store has vacuum batch tables; a store of schema version 1 has none yet.
fn has_vacuum_batches(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='vacuum_batches')",
        [],
        |r| r.get(0),
    )?)
}

/// Close reasons the resident's scheduler writes when its launch started no agent.
const NO_RUN_REASONS: [&str; 3] = ["launch refused", "launch failed", "launch interrupted"];

/// What the store recorded for one vacuum batch, for status readers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchStats {
    /// Batch id.
    pub batch: String,
    /// When the batch opened (unix ms).
    pub started_at: i64,
    /// When it closed (unix ms); `None` while open.
    pub finished_at: Option<i64>,
    /// The close reason as recorded (`finished`, `deadline`, a caller's reason, …).
    pub closed_reason: Option<String>,
    /// Mutating tool calls the resident admitted in the batch.
    pub actions: u32,
    /// The batch's budget of admitted calls.
    pub max_actions: u32,
    /// Journal entries of the batch per recorded operation name.
    pub by_action: std::collections::BTreeMap<String, i64>,
}

/// The recorded counts of one vacuum batch, or `None` when the store has no such batch.
/// Read-only.
pub fn batch_stats(conn: &Connection, batch: &str) -> Result<Option<BatchStats>> {
    if !has_vacuum_batches(conn)? {
        return Ok(None);
    }
    let stats = conn
        .query_row(
            "SELECT b.started_at,b.finished_at,v.closed_reason,v.actions,v.max_actions
             FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.id=? AND b.kind='vacuum'",
            [batch],
            |r| {
                Ok(BatchStats {
                    batch: batch.to_owned(),
                    started_at: r.get(0)?,
                    finished_at: r.get(1)?,
                    closed_reason: r.get(2)?,
                    actions: r.get(3)?,
                    max_actions: r.get(4)?,
                    by_action: std::collections::BTreeMap::new(),
                })
            },
        )
        .optional()?;
    let Some(mut stats) = stats else {
        return Ok(None);
    };
    stats.by_action = conn
        .prepare_cached("SELECT op,count(*) FROM note_journal WHERE batch_id=? GROUP BY op")?
        .query_map([batch], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(stats))
}

/// The most recently closed vacuum batch that an agent worked in: bound to a Run execution
/// or holding journal entries, not undone, and not closed by a launch that never started an
/// agent. `None` when there is none. Read-only.
pub fn last_completed(conn: &Connection) -> Result<Option<BatchStats>> {
    if !has_vacuum_batches(conn)? {
        return Ok(None);
    }
    let id: Option<String> = conn
        .query_row(
            "SELECT b.id FROM note_batches b JOIN vacuum_batches v ON v.batch_id=b.id
             WHERE b.kind='vacuum' AND b.finished_at IS NOT NULL AND b.undone_by IS NULL
               AND coalesce(v.closed_reason,'') NOT IN (?1,?2,?3)
               AND (v.execution_id IS NOT NULL
                    OR EXISTS(SELECT 1 FROM note_journal j WHERE j.batch_id=b.id))
             ORDER BY b.finished_at DESC, b.started_at DESC LIMIT 1",
            NO_RUN_REASONS,
            |r| r.get(0),
        )
        .optional()?;
    match id {
        Some(id) => batch_stats(conn, &id),
        None => Ok(None),
    }
}

/// Run executions bound to vacuum batches; the Run source excludes their reports.
pub fn executions(conn: &Connection) -> Result<Vec<String>> {
    if !has_vacuum_batches(conn)? {
        return Ok(Vec::new());
    }
    Ok(conn
        .prepare(
            "SELECT execution_id FROM vacuum_batches WHERE execution_id IS NOT NULL ORDER BY 1",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The open review batch of an author (idle less than [`REVIEW_IDLE`]), or a new one. Each
/// call keeps the session alive.
pub fn review_batch(conn: &Connection, author: &super::Author, now: i64) -> Result<String> {
    let actor = super::write::batch_actor(author);
    let open: Option<String> = conn
        .query_row(
            "SELECT id FROM note_batches WHERE kind='review' AND actor_id=? AND undone_by IS NULL
               AND finished_at>=? ORDER BY finished_at DESC LIMIT 1",
            params![actor, now - REVIEW_IDLE],
            |r| r.get(0),
        )
        .optional()?;
    let id = match open {
        Some(id) => id,
        None => super::write::begin_batch(conn, author, "review", now)?,
    };
    conn.execute(
        "UPDATE note_batches SET finished_at=? WHERE id=?",
        params![now, id],
    )?;
    Ok(id)
}

/// One sample of the unverified queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Sample {
    /// `note-N`.
    pub id: String,
    /// Category.
    pub category: String,
    /// Title.
    pub title: String,
    /// Why it is unverified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The `review_digest` contract read by Agent Run to send the orchestrator notice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewDigest {
    /// Always `agent-memory/notes-review`.
    pub kind: String,
    /// Workspace name.
    pub workspace: String,
    /// Unverified notes waiting for review.
    pub unverified: i64,
    /// When the oldest one became unverified (UTC, ISO 8601).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_at: Option<String>,
    /// Up to three oldest items.
    pub sample: Vec<Sample>,
    /// Latest closed vacuum batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// `sha256:` of the sorted unverified ids; identical digests are not notified twice.
    pub digest: String,
    /// The call that lists the queue.
    pub next: String,
    /// Whether Run should send a notice now.
    pub notify: bool,
    /// Why or why not.
    pub why: String,
    /// Notice text, at most six lines.
    pub notice: String,
}

fn latest_closed_vacuum(conn: &Connection) -> Result<Option<(String, i64, i64)>> {
    Ok(conn
        .query_row(
            "SELECT b.id,b.finished_at,
                    (SELECT count(*) FROM note_journal j WHERE j.batch_id=b.id AND j.op='move_unverified')
             FROM note_batches b WHERE b.kind='vacuum' AND b.finished_at IS NOT NULL AND b.undone_by IS NULL
             ORDER BY b.finished_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

/// ID, category, title, reason and update time of one queued note.
type QueuedNote = (i64, String, String, Option<String>, i64);

/// Unverified General entries, oldest first.
fn review_queue(conn: &Connection) -> Result<Vec<QueuedNote>> {
    Ok(conn
        .prepare(
            "SELECT id,category,title,unverified_reason,updated_at FROM notes
             WHERE space_slot=1 AND state='unverified' ORDER BY updated_at,id",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// An entry projected into the oldest-first review sample.
fn sample_item((id, category, title, reason, _): &QueuedNote) -> Sample {
    Sample {
        id: format!("note-{id}"),
        category: category.clone(),
        title: title.clone(),
        reason: reason.clone(),
    }
}

/// A pure read of the non-document queue for Hub. The maintenance notification and its
/// acknowledgements concern the full queue and are reported only when their scope matches.
pub fn notes_review_digest(
    conn: &Connection,
    workspace: &str,
    now: i64,
) -> Result<serde_json::Value> {
    let consistent = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let queue = review_queue(conn)?;
    let document = |row: &QueuedNote| row.1 == super::document::CATEGORY;
    if queue.iter().any(document) {
        let mut notes = queue.iter().filter(|row| !document(row));
        let sample: Vec<_> = notes.by_ref().take(3).collect();
        return Ok(serde_json::json!({
            "notes_only": true, "unverified": sample.len() + notes.count(),
            "oldest_at": sample.first().map(|row| iso(row.4)),
            "sample": sample.into_iter().map(sample_item).collect::<Vec<_>>(),
            "batch": latest_closed_vacuum(conn)?.map(|(id, _, _)| id),
            "notify": false, "why": null,
        }));
    }
    let mut result = serde_json::to_value(review_digest_for_queue(conn, workspace, now, &queue)?)?;
    result["notes_only"] = true.into();
    Ok(result)
}

/// Build the review digest and decide whether a notice is due: never for an empty queue or
/// an unchanged digest; once for each vacuum batch that queued notes after the last notice
/// and review; otherwise not within 12 h of a review call, and at most one per 24 h unless
/// the queue grew by 10. Close expired batches as part of the maintenance operation.
pub fn review_digest(conn: &Connection, workspace: &str, now: i64) -> Result<ReviewDigest> {
    close_expired(conn, now)?;
    review_digest_for_queue(conn, workspace, now, &review_queue(conn)?)
}

/// Calculate the existing maintenance notice for the full selected review queue.
fn review_digest_for_queue(
    conn: &Connection,
    workspace: &str,
    now: i64,
    queue: &[QueuedNote],
) -> Result<ReviewDigest> {
    let unverified = i64::try_from(queue.len())?;
    let mut ids: Vec<i64> = queue.iter().map(|row| row.0).collect();
    ids.sort_unstable();
    let joined = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let digest = format!("sha256:{:x}", Sha256::digest(joined.as_bytes()));
    let sample: Vec<Sample> = queue.iter().take(3).map(sample_item).collect();
    let oldest = queue.first().map(|row| row.4);
    let vacuum = latest_closed_vacuum(conn)?;
    let last: Option<(i64, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT at,digest,unverified,batch FROM review_notices ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let reviewed: Option<i64> = conn.query_row(
        "SELECT max(finished_at) FROM note_batches WHERE kind='review'",
        [],
        |r| r.get(0),
    )?;
    // A closed vacuum batch that queued notes after the last notice and the last review
    // earns one notice of its own.
    let fresh_batch = vacuum.as_ref().filter(|(id, finished, produced)| {
        *produced > 0
            && last.as_ref().is_none_or(|(at, _, _, batch)| {
                *finished > *at && batch.as_deref() != Some(id.as_str())
            })
            && reviewed.is_none_or(|at| *finished > at)
    });
    let (notify, why) = if unverified == 0 {
        (false, "the unverified queue is empty".to_owned())
    } else if last.as_ref().is_some_and(|(_, sent, _, _)| *sent == digest) {
        (false, "unchanged since the last notice".to_owned())
    } else if let Some((id, _, produced)) = fresh_batch {
        (
            true,
            format!("vacuum batch {id} moved {produced} notes to unverified"),
        )
    } else if reviewed.is_some_and(|at| now - at < REVIEW_SNOOZE) {
        (false, "snoozed by a review in the last 12 hours".to_owned())
    } else {
        match &last {
            Some((at, _, count, _)) if now - at < NOTICE_WINDOW => {
                if unverified >= count + NOTICE_GROWTH {
                    (true, format!("the queue grew by {}", unverified - count))
                } else {
                    (false, "a notice was sent in the last 24 hours".to_owned())
                }
            }
            _ => (true, format!("{unverified} notes need review")),
        }
    };
    let next = r#"memory_note_list {"state":"unverified"}"#.to_owned();
    let age = oldest.map(|at| (now - at).max(0) / DAY);
    let mut notice = format!(
        "agent-memory: {unverified} notes need confirmation in {workspace}{}. Review them with the owner: {next}\n",
        age.map(|days| format!(" (oldest {days} days)"))
            .unwrap_or_default()
    );
    for item in &sample {
        let _ = writeln!(
            notice,
            "- {} [{}] {}{}",
            item.id,
            item.category,
            crate::chunk::prefix(&item.title, 80),
            item.reason
                .as_deref()
                .map(|reason| format!(": {}", crate::chunk::prefix(reason, 80)))
                .unwrap_or_default()
        );
    }
    let _ = writeln!(
        notice,
        "Decide each with memory_note_review (confirm, fix, reject or delete)."
    );
    Ok(ReviewDigest {
        kind: "agent-memory/notes-review".into(),
        workspace: workspace.to_owned(),
        unverified,
        oldest_at: oldest.map(iso),
        sample,
        batch: vacuum.map(|(id, _, _)| id),
        digest,
        next,
        notify,
        why,
        notice,
    })
}

/// Record that Run delivered the notice for `digest`. Refused when the queue changed since
/// the digest was read, so a notice is never recorded for a queue it did not describe.
pub fn acknowledge(
    conn: &Connection,
    workspace: &str,
    digest: &str,
    now: i64,
) -> Result<ReviewDigest> {
    let current = review_digest(conn, workspace, now)?;
    if current.digest != digest {
        return Err(NoteError::conflict(
            "the unverified queue changed; read review_digest again before acknowledging",
        )
        .into());
    }
    conn.execute(
        "INSERT INTO review_notices(at,digest,unverified,batch) VALUES(?,?,?,?)",
        params![now, digest, current.unverified, current.batch],
    )?;
    review_digest(conn, workspace, now)
}

/// Unix milliseconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn iso(ms: i64) -> String {
    let seconds = ms.div_euclid(1000).rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        super::date(ms),
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
