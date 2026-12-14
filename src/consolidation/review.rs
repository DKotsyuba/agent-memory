//! Scoped human decisions on immutable consolidation previews.
//!
//! The caller authenticates the human reviewer and derives the scope from a
//! verified binding. Review state lives beside its source cycle and is purged
//! with it. An accepted preview is a handoff for the owner.
//!
//! Each item also carries an `audit`: one label per preview group, recorded at
//! completion (`manual_only`, `ineligible`, or `draft_eligible`, which is not
//! proof of writing), plus the outcome its scoped archive receipts
//! substantiate, or `unconfirmed` when none is recorded. The stored labels
//! hold no target or evidence; previews that predate them get none, and
//! inspection never writes.

use std::collections::BTreeMap;

use agent_memory_core::redact::Redactor;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::{Event, Scope, application, cycle};

const PENDING: &str = "pending_review";

fn init_ledger(db: &Connection) -> Result<()> {
    // The trigger also covers connections that have foreign keys disabled.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_reviews (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             cycle_id TEXT NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('accepted', 'rejected', 'pending_review')),
             reason TEXT NOT NULL,
             PRIMARY KEY (workspace, principal, cycle_id)
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS consolidation_reviews_purge
         AFTER DELETE ON consolidation_cycles
         BEGIN
             DELETE FROM consolidation_reviews
             WHERE workspace = OLD.workspace AND principal = OLD.principal AND cycle_id = OLD.id;
         END;",
    )?;
    Ok(())
}

/// Collect pending previews with their decisions and audit. A write (`init`)
/// only happens on the decision path; listing leaves the schema untouched.
fn items(db: &Connection, scope: &Scope, id: Option<&str>, init: bool) -> Result<Vec<Value>> {
    let Value::Array(mut items) = cycle::pending(db, scope, id)? else {
        bail!("invalid consolidation review queue");
    };
    if init {
        init_ledger(db)?;
    }
    let mut decisions = (!items.is_empty() && cycle::has_table(db, "consolidation_reviews")?)
        .then(|| {
            db.prepare(
                "SELECT status, reason FROM consolidation_reviews
                 WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3",
            )
        })
        .transpose()?;
    for item in &mut items {
        let id = item["id"]
            .as_str()
            .context("missing consolidation cycle ID")?
            .to_owned();
        let review = match &mut decisions {
            Some(statement) => statement
                .query_row(params![scope.workspace, scope.principal, &id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?,
            None => None,
        };
        if let Some((status, reason)) = review {
            item["status"] = Value::String(status);
            item["reason"] = Value::String(reason);
        }
        // Labels are read as stored at completion, never from preview text.
        if let Some(stored) = cycle::stored_audit(db, scope, &id)? {
            item["audit"] = audit(db, scope, &id, &stored)?;
        }
    }
    Ok(items)
}

/// Join the labels stored at completion with this scope's current receipts.
///
/// Groups sharing a draft key share its outcome. A missing receipt is
/// `unconfirmed`: it is not proof that nothing was written.
fn audit(db: &Connection, scope: &Scope, id: &str, stored: &Value) -> Result<Value> {
    let receipts: BTreeMap<_, _> = application::outcomes(db, scope, id)?.into_iter().collect();
    let mut rows = stored.as_array().context("invalid stored audit")?.clone();
    for row in &mut rows {
        if let Some(key) = row["key"].as_str() {
            row["outcome"] = receipts
                .get(key)
                .cloned()
                .unwrap_or_else(|| json!({"state": "unconfirmed"}));
        }
    }
    Ok(Value::Array(rows))
}

/// Record an authenticated owner's accept, reject, or undo for one reviewable cycle.
///
/// Undo returns the cycle to pending review. Repeating the current state preserves
/// its recorded reason. The receipt includes the original preview and evidence
/// citations. This operation only writes the review ledger.
pub(crate) fn decide(
    db: &mut Connection,
    scope: &Scope,
    id: &str,
    action: &str,
    reason: &str,
) -> Result<Value> {
    let status = match action {
        "accept" => "accepted",
        "reject" => "rejected",
        "undo" => PENDING,
        _ => bail!("unknown consolidation review action"),
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut item = items(&tx, scope, Some(id), true)?
        .into_iter()
        .find(|item| item["id"] == id)
        .context("unknown scoped consolidation review")?;
    if item["status"] != status {
        let reason = Redactor::with_key(None)?.text(reason.trim());
        tx.execute(
            "INSERT INTO consolidation_reviews (workspace, principal, cycle_id, status, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (workspace, principal, cycle_id) DO UPDATE
             SET status = excluded.status, reason = excluded.reason",
            params![scope.workspace, scope.principal, id, status, reason],
        )?;
        item["status"] = Value::String(status.to_owned());
        item["reason"] = Value::String(reason);
    }
    tx.commit()?;
    Ok(item)
}

/// List a verified scope's reviewable cycles in creation order, with current decisions.
#[cfg(test)]
pub(crate) fn list(db: &Connection, scope: &Scope) -> Result<Value> {
    Ok(Value::Array(items(db, scope, None, false)?))
}

/// List reviewable cycles after checking their frozen evidence. A supplied
/// selector must identify an exact cycle by ID or by calendar day.
pub(crate) fn filtered(
    db: &Connection,
    scope: &Scope,
    events: &[Event],
    id: Option<&Value>,
    day: Option<&Value>,
) -> Result<Value> {
    ensure!(
        id.is_none() || day.is_none(),
        "choose one consolidation cycle selector"
    );
    let id = match id {
        None => None,
        Some(Value::String(id)) if cycle::valid_id(id) => Some(id.as_str()),
        Some(_) => bail!("invalid consolidation cycle ID"),
    };
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Deferred)?;
    let day_id;
    let id = if let Some(day) = day {
        let day = day.as_str().context("invalid consolidation cycle day")?;
        ensure!(
            day.len() == 10
                && chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
                    .is_ok_and(|date| date.format("%Y-%m-%d").to_string() == day),
            "invalid consolidation cycle day"
        );
        day_id = cycle::id_for_day(&tx, scope, day)?;
        let Some(id) = day_id.as_deref() else {
            return Ok(Value::Array(Vec::new()));
        };
        Some(id)
    } else {
        id
    };
    let items = items(&tx, scope, id, false)?;
    cycle::validate_pending(&tx, scope, events, &items)?;
    tx.commit()?;
    Ok(Value::Array(items))
}

#[cfg(test)]
mod tests {
    use agent_memory_core::notes::{Author, Limits, open_writable, write::Context as WriteContext};
    use serde_json::{Map, json};

    use super::super::promotion;

    use super::*;
    use crate::consolidation::Event;
    use application::{
        Preparation, apply_promotion, outcome, prepare_undo, promote, record_promotion,
        record_result, undo_notes,
    };

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    /// One synthetic native event used by the preview and visibility checks.
    fn fixture_event() -> Event {
        Event {
            id: "fixture-event".into(),
            session: "fixture-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 20,
            text: "Fixture evidence".into(),
        }
    }

    fn create_preview(db: &mut Connection, scope: &Scope) -> Result<(String, String)> {
        let event = fixture_event();
        let request = cycle::prepare(db, scope, std::slice::from_ref(&event), "2026-12-11", 4096)?;
        let id = request["id"].as_str().context("missing fixture cycle ID")?;
        let proposals = json!([{
            "kind": "fact",
            "target": "Fixture report",
            "evidence": [{"id": event.id, "quote": event.text}]
        }]);
        let preview = cycle::complete(db, scope, id, &[event], &proposals)?;
        Ok((id.into(), preview))
    }

    /// Retrying each decision preserves its receipt, including the original citations.
    #[test]
    fn decisions_are_idempotent_and_preserve_evidence() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        assert_eq!(list(&db, &scope)?, json!([]));
        let (id, preview) = create_preview(&mut db, &scope)?;
        let pending = list(&db, &scope)?;
        assert_eq!(pending[0]["status"], PENDING);
        assert!(decide(&mut db, &scope, &id, "delete", "invalid action").is_err());
        assert_eq!(
            decide(&mut db, &scope, &id, "undo", "already pending")?,
            pending[0]
        );
        for (action, status) in [
            ("accept", "accepted"),
            ("undo", PENDING),
            ("reject", "rejected"),
            ("undo", PENDING),
        ] {
            let item = decide(&mut db, &scope, &id, action, " owner reason ")?;
            assert_eq!(item["status"], status);
            assert_eq!(item["reason"], "owner reason");
            assert_eq!(item["preview"], preview);
            assert_eq!(item["evidence"], json!(["fixture-event"]));
            assert_eq!(decide(&mut db, &scope, &id, action, "repeat")?, item);
            assert_eq!(list(&db, &scope)?, json!([item]));
        }
        // Decisions change neither the native preview nor its stored labels.
        assert_eq!(cycle::pending(&db, &scope, None)?[0]["preview"], preview);
        assert!(cycle::pending(&db, &scope, None)?[0].get("audit").is_none());
        assert_eq!(list(&db, &scope)?[0]["audit"], pending[0]["audit"]);
        Ok(())
    }

    /// A scoped open notes writer, as the resident's promotion path uses.
    struct Notes {
        dir: tempfile::TempDir,
        redactor: Redactor,
        limits: Limits,
        author: Author,
    }

    impl Notes {
        fn open() -> Result<(Self, Connection)> {
            let dir = tempfile::tempdir()?;
            let notes = Self {
                redactor: Redactor::with_key(None)?,
                limits: Limits::default(),
                author: Author::cli(123),
                dir,
            };
            let db = open_writable(&notes.dir.path().join("notes.sqlite"))?;
            Ok((notes, db))
        }

        fn context(&self) -> WriteContext<'_> {
            WriteContext {
                redactor: &self.redactor,
                index: None,
                limits: &self.limits,
                now: 1_796_000_000_000,
                workspace: "project",
                batch: None,
            }
        }

        /// Reserve, write and acknowledge the single draft of a completed cycle.
        fn promote(
            &self,
            notes: &mut Connection,
            archive: &mut Connection,
            scope: &Scope,
            id: &str,
            visible: &[Event],
            proposals: &Value,
        ) -> Result<Value> {
            let expected = promotion::candidates(visible, proposals)?;
            let reserved = promote(archive, scope, id, visible, proposals)?;
            let [state] = reserved.as_slice() else {
                bail!("expected one synthetic draft")
            };
            let request = match state {
                Preparation::Dispatch(request) => request,
                Preparation::Recorded(_) => bail!("expected a dispatched draft"),
            };
            let result = apply_promotion(
                notes,
                scope,
                &self.context(),
                &self.author,
                request,
                id,
                &expected,
            )?;
            Ok(outcome(&record_promotion(archive, scope, &result)?))
        }
    }

    /// Labels are deterministic, and only real receipts report an outcome.
    #[test]
    fn audit_labels_proposals_and_reports_recorded_outcomes() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let event = Event {
            id: "fixture-event".into(),
            session: "fixture-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 20,
            text: "Fixture evidence".into(),
        };
        let citation = json!({"id": event.id, "quote": event.text});
        let long = "a".repeat(Limits::default().title_max_chars + 1);
        let proposals = json!([
            {"kind": "fact", "target": "Fixture report", "evidence": [citation]},
            {"kind": "completion", "target": "Fixture report", "evidence": [citation]},
            {"kind": "backlog", "target": "evidence", "evidence": [citation]},
            {"kind": "fact", "target": long, "evidence": [citation]},
        ]);
        let id = cycle::prepare(
            &mut db,
            &scope,
            std::slice::from_ref(&event),
            "2026-12-11",
            4096,
        )?["id"]
            .as_str()
            .context("missing fixture cycle ID")?
            .to_owned();
        cycle::complete(
            &mut db,
            &scope,
            &id,
            std::slice::from_ref(&event),
            &proposals,
        )?;
        let read_audit = |db: &Connection, scope: &Scope, index: usize| -> Result<Value> {
            let Value::Array(audit) = &list(db, scope)?[index]["audit"] else {
                bail!("missing stored audit")
            };
            Ok(Value::Array(audit.clone()))
        };
        let manual =
            |n: usize, kind: &str| json!({"n": n, "kind": kind, "disposition": "manual_only"});
        let ineligible = json!({"n": 4, "kind": "fact", "disposition": "ineligible",
                                "reason": "title exceeds the note title limit"});
        // A missing receipt is unconfirmed, never proof that nothing was written.
        let claim = application::promotion_proposal(
            &id,
            &promotion::candidates(std::slice::from_ref(&event), &proposals)?[0].external_id,
        )?;
        let unconfirmed = json!({"state": "unconfirmed"});
        let mut first = read_audit(&db, &scope, 0)?;
        assert_eq!(
            first,
            json!([
                manual(1, "backlog"),
                manual(2, "completion"),
                {"n": 3, "kind": "fact", "disposition": "draft_eligible",
                 "key": claim, "outcome": unconfirmed},
                ineligible
            ])
        );
        // The stored record holds labels and an opaque key only.
        let stored: String = db.query_row(
            "SELECT audit FROM consolidation_cycles WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        for private in [
            "Fixture",
            long.as_str(),
            event.id.as_str(),
            event.text.as_str(),
        ] {
            assert!(!stored.contains(private));
        }

        let (notes, mut notes_db) = Notes::open()?;
        let visible = std::slice::from_ref(&event);
        let added = notes.promote(&mut notes_db, &mut db, &scope, &id, visible, &proposals)?;
        assert_eq!(added["state"], "added");
        let note = added["notes"][0].clone();
        assert_eq!(note.as_object().map(Map::len), Some(2));
        first[2]["outcome"] = added.clone();
        assert_eq!(read_audit(&db, &scope, 0)?, first);

        let later = Event {
            id: "later-event".into(),
            at: 30,
            ..event.clone()
        };
        // Two preview groups of one claim share a key and its outcome.
        let repeated = json!([
            {"kind": "fact", "target": "Fixture report",
             "evidence": [{"id": later.id, "quote": later.text}]},
            {"kind": "fact", "target": "fixture  report",
             "evidence": [{"id": later.id, "quote": "evidence"}]}
        ]);
        let next = cycle::prepare(
            &mut db,
            &scope,
            &[event.clone(), later.clone()],
            "2026-12-12",
            4096,
        )?;
        let next_id = next["id"].as_str().context("missing next cycle ID")?;
        cycle::complete(
            &mut db,
            &scope,
            next_id,
            &[event.clone(), later.clone()],
            &repeated,
        )?;
        let reserved = promote(
            &mut db,
            &scope,
            next_id,
            std::slice::from_ref(&later),
            &repeated,
        )?;
        assert!(matches!(reserved.as_slice(), [Preparation::Dispatch(_)]));
        // Keys are opaque and cycle-bound, and shared by both groups.
        let next_claim = read_audit(&db, &scope, 1)?[0]["key"].clone();
        assert_ne!(next_claim, claim);
        let shared = |outcome: &Value| {
            json!([
                {"n": 1, "kind": "fact", "disposition": "draft_eligible",
                 "key": next_claim, "outcome": outcome},
                {"n": 2, "kind": "fact", "disposition": "draft_eligible",
                 "key": next_claim, "outcome": outcome}
            ])
        };
        assert_eq!(read_audit(&db, &scope, 1)?, shared(&unconfirmed));

        // The first cycle's live application already records this claim.
        let skipped = notes.promote(
            &mut notes_db,
            &mut db,
            &scope,
            next_id,
            std::slice::from_ref(&later),
            &repeated,
        )?;
        assert_eq!(skipped, json!({"state": "skipped"}));
        assert_eq!(read_audit(&db, &scope, 1)?, shared(&skipped));

        let undo = match prepare_undo(&mut db, &scope, &claim)? {
            Preparation::Dispatch(request) => request,
            Preparation::Recorded(_) => bail!("expected a dispatched undo"),
        };
        let pending = json!({"state": "undo_pending", "notes": [note]});
        assert_eq!(read_audit(&db, &scope, 0)?[2]["outcome"], pending);
        let undone = undo_notes(
            &mut notes_db,
            &scope,
            &notes.context(),
            &notes.author,
            &undo,
        )?;
        assert_eq!(
            outcome(&record_result(&mut db, &scope, &undone)?),
            json!({"state": "undone"})
        );
        assert_eq!(read_audit(&db, &scope, 1)?, shared(&skipped));

        // Inspection reads only, and nothing crosses a scope or survives a purge.
        let changes = db.total_changes();
        let listed = list(&db, &scope)?;
        assert_eq!(db.total_changes(), changes);
        assert_eq!(listed[0]["audit"][0], manual(1, "backlog"));
        assert_eq!(listed[0]["audit"][2]["outcome"], json!({"state": "undone"}));
        let other = Scope {
            principal: "other".into(),
            ..scope.clone()
        };
        assert_eq!(list(&db, &other)?, json!([]));
        cycle::purge(&db, &scope)?;
        assert_eq!(list(&db, &scope)?, json!([]));
        let rows: i64 = db.query_row(
            "SELECT count(*) FROM consolidation_applications
             WHERE workspace = ?1 AND principal = ?2",
            params![scope.workspace, scope.principal],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 0);
        Ok(())
    }

    /// A preview stored without its audit record gets no inferred audit.
    #[test]
    fn legacy_previews_get_no_fabricated_audit() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let (id, _) = create_preview(&mut db, &scope)?;
        db.execute("UPDATE consolidation_cycles SET audit = NULL", [])?;
        assert_eq!(cycle::stored_audit(&db, &scope, &id)?, None);
        assert!(list(&db, &scope)?[0].get("audit").is_none());

        // A ledger from before the record existed has no column to read.
        db.execute("ALTER TABLE consolidation_cycles DROP COLUMN audit", [])?;
        assert_eq!(cycle::stored_audit(&db, &scope, &id)?, None);
        assert!(list(&db, &scope)?[0].get("audit").is_none());
        assert_eq!(
            decide(&mut db, &scope, &id, "accept", "legacy")?["status"],
            "accepted"
        );
        Ok(())
    }

    /// Audit entries follow the preview's bullets: a repeated target with new
    /// citations is its own bullet and shares the claim's key and outcome.
    #[test]
    fn audit_follows_preview_bullets_for_repeated_targets() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events = ["fixture-a", "fixture-b"].map(|id| Event {
            id: id.into(),
            session: "fixture-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 20,
            text: "Fixture evidence".into(),
        });
        let cite = |event: &Event| json!({"id": event.id, "quote": event.text});
        let proposals = json!([
            {"kind": "todo", "target": "Fixture report", "evidence": [cite(&events[0])]},
            {"kind": "fact", "target": "Fixture report", "evidence": [cite(&events[1])]},
            {"kind": "fact", "target": "Fixture report", "evidence": [cite(&events[0])]},
        ]);
        let id = cycle::prepare(&mut db, &scope, &events, "2026-12-11", 4096)?["id"]
            .as_str()
            .context("missing fixture cycle ID")?
            .to_owned();
        let preview = cycle::complete(&mut db, &scope, &id, &events, &proposals)?;
        assert_eq!(preview.matches("· Fixture report").count(), 3);
        let audit = list(&db, &scope)?[0]["audit"].clone();
        let (kinds, keys): (Vec<_>, Vec<_>) = audit
            .as_array()
            .context("missing audit")?
            .iter()
            .map(|row| (row["kind"].clone(), row["key"].clone()))
            .unzip();
        assert_eq!(json!(kinds), json!(["fact", "fact", "todo"]));
        assert_eq!(keys[0], keys[1]);
        assert_ne!(keys[0], keys[2]);
        // The stored record holds labels and an opaque key, never evidence.
        let stored: String = db.query_row(
            "SELECT audit FROM consolidation_cycles WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        for private in ["Fixture", "fixture-a", "fixture-b"] {
            assert!(!stored.contains(private));
        }

        let (notes, mut notes_db) = Notes::open()?;
        let expected = promotion::candidates(&events, &proposals)?;
        assert_eq!(expected.len(), 2);
        let reserved = promote(&mut db, &scope, &id, &events, &proposals)?;
        assert_eq!(reserved.len(), 2);
        for state in reserved {
            let Preparation::Dispatch(request) = state else {
                bail!("expected a dispatched draft")
            };
            let result = apply_promotion(
                &mut notes_db,
                &scope,
                &notes.context(),
                &notes.author,
                &request,
                &id,
                &expected,
            )?;
            record_promotion(&mut db, &scope, &result)?;
        }
        let audit = list(&db, &scope)?[0]["audit"].clone();
        assert_eq!(audit[0]["outcome"], audit[1]["outcome"]);
        assert_eq!(audit[0]["outcome"]["state"], "added");
        assert_eq!(audit[0]["outcome"]["notes"][0]["id"], 1);
        assert_eq!(audit[2]["outcome"]["notes"][0]["id"], 2);
        Ok(())
    }

    /// Listing never creates schema, works on a read-only connection and can
    /// select one exact cycle.
    #[test]
    fn pending_reads_are_schema_free_and_filterable() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events = [fixture_event()];
        let schema = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?)
        };
        let before = schema(&db)?;
        assert_eq!(list(&db, &scope)?, json!([]));
        assert_eq!(schema(&db)?, before);
        assert_eq!(
            filtered(&db, &scope, &events, Some(&json!("a".repeat(32))), None)?,
            json!([])
        );

        let (first, _) = create_preview(&mut db, &scope)?;
        let all = list(&db, &scope)?;
        assert_eq!(all.as_array().map(Vec::len), Some(1));
        let before = schema(&db)?;
        db.pragma_update(None, "query_only", "ON")?;
        assert_eq!(
            filtered(&db, &scope, &events, Some(&json!(first)), None)?,
            all
        );
        assert_eq!(filtered(&db, &scope, &events, None, None)?, all);
        assert_eq!(
            filtered(&db, &scope, &events, Some(&json!("0".repeat(32))), None)?,
            json!([])
        );
        let day = json!("2026-12-11");
        assert_eq!(filtered(&db, &scope, &events, None, Some(&day))?, all);
        assert_eq!(
            filtered(&db, &scope, &events, None, Some(&json!("2026-12-12")))?,
            json!([])
        );
        assert!(filtered(&db, &scope, &events, Some(&json!(first)), Some(&day)).is_err());
        for invalid in [
            json!(null),
            json!("2026-2-01"),
            json!("2026-02-29"),
            json!(20261211),
        ] {
            assert!(filtered(&db, &scope, &events, None, Some(&invalid)).is_err());
        }
        // A present `id` of the wrong shape never widens to every cycle.
        for invalid in [
            json!("short"),
            json!(format!("{}z", "a".repeat(31))),
            json!(null),
            json!(7),
            json!({"id": first}),
            json!(""),
        ] {
            assert!(filtered(&db, &scope, &events, Some(&invalid), None).is_err());
        }
        assert!(decide(&mut db, &scope, &first, "accept", "read-only").is_err());
        db.pragma_update(None, "query_only", "OFF")?;
        assert_eq!(schema(&db)?, before);
        let changes = db.total_changes();
        assert_eq!(list(&db, &scope)?, all);
        assert_eq!(db.total_changes(), changes);
        Ok(())
    }

    /// A cycle lookup is scoped by both workspace and principal.
    #[test]
    fn review_is_scoped() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let owner = scope("project", "owner");
        let (id, _) = create_preview(&mut db, &owner)?;
        let accepted = decide(&mut db, &owner, &id, "accept", "verified")?;
        for other in [scope("project", "other"), scope("other", "owner")] {
            let events = [fixture_event()];
            for (id, day) in [
                (None, None),
                (Some(json!(id)), None),
                (None, Some(json!("2026-12-11"))),
            ] {
                assert_eq!(
                    filtered(&db, &other, &events, id.as_ref(), day.as_ref())?,
                    json!([])
                );
            }
            assert!(decide(&mut db, &other, &id, "reject", "wrong scope").is_err());
        }
        assert_eq!(list(&db, &owner)?, json!([accepted]));
        Ok(())
    }

    #[test]
    fn pending_refuses_invalid_frozen_membership_and_citations() -> Result<()> {
        for corruption in [
            "UPDATE consolidation_cycle_members SET ordinal = 1",
            "DELETE FROM consolidation_cycle_members",
            "UPDATE consolidation_cycles SET citations = '[\"outside\"]'",
        ] {
            let mut db = Connection::open_in_memory()?;
            let scope = scope("project", "owner");
            let (id, _) = create_preview(&mut db, &scope)?;
            let events = [fixture_event()];
            db.execute(corruption, [])?;
            assert!(filtered(&db, &scope, &events, Some(&json!(id)), None).is_err());
        }
        Ok(())
    }

    /// Purging a cycle removes its decision and leaves the other scope intact.
    #[test]
    fn purge_removes_review_rows() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "OFF")?;
        let owner = scope("project", "owner");
        let other = scope("project", "other");
        let (id, _) = create_preview(&mut db, &owner)?;
        let (other_id, _) = create_preview(&mut db, &other)?;
        decide(&mut db, &owner, &id, "accept", "verified")?;
        let other_item = decide(&mut db, &other, &other_id, "reject", "outdated")?;
        cycle::purge(&db, &owner)?;
        assert_eq!(list(&db, &owner)?, json!([]));
        let count: i64 = db.query_row(
            "SELECT count(*) FROM consolidation_reviews WHERE workspace = ?1 AND principal = ?2",
            params![owner.workspace, owner.principal],
            |row| row.get(0),
        )?;
        assert_eq!(count, 0);
        assert_eq!(list(&db, &other)?, json!([other_item]));
        assert!(decide(&mut db, &owner, &id, "undo", "purged").is_err());
        create_preview(&mut db, &owner)?;
        assert_eq!(list(&db, &owner)?[0]["status"], PENDING);
        Ok(())
    }
}
