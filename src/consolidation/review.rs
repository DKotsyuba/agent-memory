//! Scoped human decisions on immutable consolidation previews.
//!
//! The caller authenticates the human reviewer and derives the scope from a
//! verified binding. Review state lives beside its source cycle and is purged
//! with it. An accepted preview is a handoff for the owner.

use agent_memory_core::redact::Redactor;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::{Scope, cycle};

const PENDING: &str = "pending_review";

fn init(db: &Connection) -> Result<()> {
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

fn items(db: &Connection, scope: &Scope) -> Result<Vec<Value>> {
    let Value::Array(mut items) = cycle::pending(db, scope)? else {
        bail!("invalid consolidation review queue");
    };
    init(db)?;
    let mut statement = db.prepare(
        "SELECT status, reason FROM consolidation_reviews
         WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3",
    )?;
    for item in &mut items {
        let id = item["id"]
            .as_str()
            .context("missing consolidation cycle ID")?;
        let review: Option<(String, String)> = statement
            .query_row(params![scope.workspace, scope.principal, id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((status, reason)) = review {
            item["status"] = Value::String(status);
            item["reason"] = Value::String(reason);
        }
    }
    Ok(items)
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
    let mut item = items(&tx, scope)?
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
pub(crate) fn list(db: &Connection, scope: &Scope) -> Result<Value> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Deferred)?;
    let items = items(&tx, scope)?;
    tx.commit()?;
    Ok(Value::Array(items))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::consolidation::Event;

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    fn create_preview(db: &mut Connection, scope: &Scope) -> Result<(String, String)> {
        let event = Event {
            id: "fixture-event".into(),
            session: "fixture-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 20,
            text: "Fixture evidence".into(),
        };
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
        assert_eq!(cycle::pending(&db, &scope)?, pending);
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
            assert_eq!(list(&db, &other)?, json!([]));
            assert!(decide(&mut db, &other, &id, "reject", "wrong scope").is_err());
        }
        assert_eq!(list(&db, &owner)?, json!([accepted]));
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
