//! Terminal-only Run evidence and explicit post-authorization storage tests.
//! No managed worker or live launch identity is created by these fixtures.

use super::*;
use crate::checkpoint::tests::{draft, empty_snapshot};

impl Fixture {
    /// Count authored rows, receipts and the legacy namespace independently.
    fn counts(&self) -> Result<(i64, i64, i64)> {
        let db = store::open(&self.ws, false)?.context("checkpoint reader")?;
        Ok(db.query_row(
            "SELECT (SELECT count(*) FROM checkpoint_v1_heads),
            (SELECT count(*) FROM checkpoint_v1_receipts),(SELECT count(*) FROM checkpoints)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    /// Supply an actor directly to the transaction boundary after verification.
    /// This exercises assignment and receipt policy, never Linux authentication.
    fn save_as_worker(&self, execution: &str, mut args: Value) -> Result<Value> {
        args["execution"] = json!("self");
        let (selector, intent) =
            parse_task(SAVE, args, &self.redactor).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut db = store::open(&self.ws, true)?.context("fixture writer")?;
        let tx = store::begin(&mut db)?;
        let head = storage::head(&tx, &selector.task).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let result = storage::save(
            &tx,
            &selector,
            &intent.context("missing save")?,
            1001,
            &Actor::Worker(execution.into()),
            head.as_ref(),
        );
        match result {
            Ok(value) => {
                tx.commit()?;
                Ok(value)
            }
            Err(error) => Ok(error.envelope()),
        }
    }
}

/// A terminal execution establishes workspace visibility only. Omitted
/// execution and self-claims still require current authority on every retry.
#[test]
fn same_uid_roles_and_sibling_execution_do_not_share_receipts() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let create = f.save(1, "a", 0);
    assert_eq!(
        f.owner(SAVE, create.clone()),
        json!({"ok":true,"replayed":false,"data":{"task":"a","revision":1}})
    );
    for owner in [true, false] {
        let peer = caller(1001, owner);
        for claim in ["self", "ag-assigned", "ag-sibling"] {
            for (method, mut args) in [(GET, f.get("a")), (SAVE, create.clone())] {
                args["execution"] = json!(claim);
                assert_eq!(f.call(&peer, method, args)["error"]["code"], "forbidden");
            }
        }
    }
    assert_eq!(
        f.call(&caller(1001, false), SAVE, create.clone())["error"]["code"],
        "forbidden"
    );
    assert_eq!(
        f.call(&caller(1002, true), SAVE, create.clone())["error"]["code"],
        "result_unavailable"
    );
    assert_eq!(
        f.save_as_worker("ag-assigned", create)?["error"]["code"],
        "result_unavailable"
    );
    assert_eq!(
        f.save_as_worker("ag-assigned", f.save(2, "missing", 0))?["error"]["code"],
        "forbidden"
    );
    let edit = f.save(2, "a", 1);
    assert_eq!(
        f.save_as_worker("ag-sibling", edit.clone())?["error"]["code"],
        "forbidden"
    );
    assert_eq!(
        f.save_as_worker("ag-assigned", edit.clone())?["data"]["revision"],
        2
    );
    assert_eq!(
        f.save_as_worker("ag-sibling", edit.clone())?["error"]["code"],
        "forbidden"
    );
    assert_eq!(
        f.save_as_worker("ag-assigned", edit.clone())?["replayed"],
        true
    );
    assert_eq!(f.owner(SAVE, edit)["error"]["code"], "result_unavailable");
    let mut handoff = f.save(3, "a", 2);
    handoff["draft"]["assignee"] = json!("ag-sibling");
    assert_eq!(f.owner(SAVE, handoff.clone())["error"]["code"], "forbidden");
    assert_eq!(
        f.save_as_worker("ag-sibling", handoff)?["error"]["code"],
        "forbidden"
    );
    assert_eq!(f.counts()?, (1, 2, 0));
    Ok(())
}

/// The original strings and array order bind intent. Omitted optional fields
/// and explicit v1 defaults produce the same fingerprint across reconnects.
#[test]
fn lost_reply_replays_original_revision_without_storing_authored_text() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let mut first = f.save(1, "a", 0);
    first["draft"]["runs"] = json!([{"id":"ag-assigned"}]);
    first["draft"]["remaining_checks"] = json!(["one", "two"]);
    let created = f.owner(SAVE, first.clone());
    assert_eq!(created["ok"], true, "{created}");
    let mut update = f.save(2, "a", 1);
    update["draft"]["stage"] = json!("Second");
    assert_eq!(f.owner(SAVE, update)["data"]["revision"], 2);
    let mut retry = first.clone();
    retry["draft"]["runs"][0]["review_required"] = json!(false);
    retry["draft"]["links"] = json!([]);
    retry["draft"]["experiments"] = json!([]);
    retry["idempotency_key"] = json!(
        retry["idempotency_key"]
            .as_str()
            .context("key")?
            .to_ascii_uppercase()
    );
    assert_eq!(
        f.owner(SAVE, retry),
        json!({"ok":true,"replayed":true,"data":{"task":"a","revision":1}})
    );
    for (field, changed) in [
        ("goal", json!(" Check synthetic-value")),
        ("remaining_checks", json!(["two", "one"])),
    ] {
        let mut different = first.clone();
        different["draft"][field] = changed;
        assert_eq!(
            f.owner(SAVE, different)["error"]["code"],
            "idempotency_mismatch"
        );
    }
    first["task"] = json!("b");
    assert_eq!(
        f.owner(SAVE, first)["error"]["code"],
        "idempotency_mismatch"
    );
    let stale = f.owner(SAVE, f.save(3, "a", 1));
    assert_eq!(
        stale["error"],
        json!({"code":"revision_conflict","retryable":false,"details":{"current_revision":2}})
    );
    let current = f.owner(GET, f.get("a"));
    assert_eq!(current["data"]["saved"]["stage"], "Second");
    assert_eq!(current["data"]["saved"]["goal"], "Check [REDACTED]");
    assert!(!current.to_string().contains("synthetic-value"));
    assert_eq!(f.counts()?, (1, 2, 0));
    let bytes = std::fs::read(f.path())?;
    assert!(
        !bytes
            .windows(b"synthetic-value".len())
            .any(|w| w == b"synthetic-value")
    );
    Ok(())
}

/// An assignment becomes ambiguous under a second registration. Reads may
/// recover authored content for the owner, but observations must become unknown.
#[test]
fn get_reconciles_current_membership_and_redaction_without_capturing() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let mut request = f.save(1, "a", 0);
    request["draft"]["runs"] =
        json!([{"id":"ag-assigned"},{"id":"ag-sibling","review_required":true}]);
    request["draft"]["links"] =
        json!([{"kind":"report","reference":"ag-assigned"},{"kind":"note","reference":"note-1"}]);
    request["draft"]["experiments"] = json!(["note-1"]);
    assert_eq!(f.owner(SAVE, request.clone())["ok"], true);
    let db = store::open(&f.ws, false)?.context("reader")?;
    let version = || db.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0));
    let original = version()?;
    for _ in 0..2 {
        let get = f.owner(GET, f.get("a"));
        let data = &get["data"];
        assert_eq!(data["task"], "a");
        assert_eq!(data["revision"], 1);
        assert!(data["saved"].get("last_capture").is_none());
        assert_eq!(data["current"]["runs"][0]["status"], "completed");
        assert_eq!(data["current"]["runs"][1]["status"], "review");
        assert_eq!(data["current"]["experiments"][0]["status"], "unknown");
        assert_eq!(data["current"]["links"][0]["available"], false);
        assert_eq!(data["current"]["links"][1]["available"], false);
    }
    let competitor = config::discover(Some(&f.ws.root), None, None)?;
    let ambiguous = |method, args| {
        execute(
            &f.ws,
            &[&f.ws, &competitor],
            &f.redactor,
            &caller(1001, true),
            method,
            args,
        )
        .data
        .unwrap_or_default()
    };
    assert_eq!(
        ambiguous(GET, f.get("a"))["data"]["current"]["runs"][0]["status"],
        "unknown"
    );
    assert_eq!(
        ambiguous(SAVE, request.clone())["error"]["code"],
        "forbidden"
    );
    f.ws.run.enabled = false;
    f.redactor = Redactor::with_key(Some("First".into()))?;
    let get = f.owner(GET, f.get("a"));
    assert_eq!(get["data"]["current"]["runs"][0]["status"], "unknown");
    assert_eq!(get["data"]["saved"]["stage"], "[REDACTED]");
    assert_eq!(f.owner(SAVE, request)["error"]["code"], "forbidden");
    assert_eq!(version()?, original);
    assert_eq!(f.counts()?, (1, 1, 0));
    Ok(())
}

/// Failure before receipt insertion must revert the entire staged head. A
/// held writer returns bounded contention, leaving the key free for retry.
#[test]
fn receipt_failure_and_writer_contention_preserve_the_head() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let mut db = store::open(&f.ws, true)?.context("fixture writer")?;
    let first = f.save(1, "a", 0);
    let fail = "CREATE TRIGGER refuse_receipt BEFORE INSERT ON checkpoint_v1_receipts BEGIN SELECT RAISE(ABORT,'offline'); END";
    db.execute_batch(fail)?;
    assert_eq!(
        f.owner(SAVE, first.clone())["error"]["code"],
        "result_unavailable"
    );
    assert_eq!(f.counts()?, (0, 0, 0));
    db.execute_batch("DROP TRIGGER refuse_receipt")?;
    let held = store::begin(&mut db)?;
    let denied = f.owner(SAVE, first.clone());
    assert_eq!(denied["error"]["code"], "busy");
    assert_eq!(denied["error"]["retryable"], true);
    held.rollback()?;
    assert_eq!(f.owner(SAVE, first)["replayed"], false);
    let mut next = f.save(2, "a", 1);
    next["draft"]["stage"] = json!("Second");
    db.execute_batch("CREATE TRIGGER refuse_receipt BEFORE INSERT ON checkpoint_v1_receipts BEGIN SELECT RAISE(IGNORE); END")?;
    assert_eq!(
        f.owner(SAVE, next.clone())["error"]["code"],
        "result_unavailable"
    );
    assert_eq!(f.counts()?, (1, 1, 0));
    assert_eq!(f.owner(GET, f.get("a"))["data"]["saved"]["stage"], "First");
    db.execute_batch("DROP TRIGGER refuse_receipt")?;
    assert_eq!(f.owner(SAVE, next)["data"]["revision"], 2);
    Ok(())
}

/// Different intents race on the same head. Retrying one intent concurrently
/// must produce one commit and one matching receipt from separate connections.
#[test]
fn concurrent_create_and_update_are_serialized() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    // A writer that waits too long for the lock gets the retryable `busy`; a client repeats
    // the same intent, and so does this one.
    let save = |intent: Value| {
        let mut reply = f.owner(SAVE, intent.clone());
        for _ in 0..20 {
            if reply["error"]["code"] != "busy" {
                break;
            }
            reply = f.owner(SAVE, intent.clone());
        }
        reply
    };
    let race = |a: Value, b: Value| -> Result<[Value; 2]> {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let other = s.spawn(|| {
                barrier.wait();
                save(b)
            });
            barrier.wait();
            let mine = save(a);
            Ok([
                mine,
                other.join().map_err(|_| anyhow::anyhow!("writer failed"))?,
            ])
        })
    };
    let create = f.save(1, "a", 0);
    let [a, b] = race(create.clone(), create)?;
    assert_eq!(a["ok"], true, "{a}");
    assert_eq!(a["data"], b["data"]);
    assert_ne!(a["replayed"], b["replayed"]);
    let mut edit = f.save(2, "a", 1);
    edit["draft"]["stage"] = json!("Other");
    let updates = race(edit, f.save(3, "a", 1))?;
    assert_eq!(updates.iter().filter(|v| v["ok"] == true).count(), 1);
    assert_eq!(
        updates
            .iter()
            .filter(|v| v["error"]["code"] == "revision_conflict")
            .count(),
        1
    );
    assert_eq!(f.owner(GET, f.get("a"))["data"]["revision"], 2);
    assert_eq!(f.counts()?, (1, 2, 0));
    Ok(())
}

/// The same task in the legacy namespace can be reassigned and captured without
/// altering any authored v1 revision, and vice versa.
#[test]
fn legacy_reassignment_and_hook_capture_are_isolated() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let scope = Scope::of(&f.ws)?;
    let mut db = store::open(&f.ws, true)?.context("checkpoint store")?;
    let tx = store::begin(&mut db)?;
    assert!(store::save(
        &tx,
        scope,
        "a",
        0,
        &draft(),
        &empty_snapshot(1)
    )?);
    tx.commit()?;
    assert_eq!(f.owner(GET, f.get("a"))["error"]["code"], "not_found");
    assert_eq!(f.owner(SAVE, f.save(1, "a", 0))["data"]["revision"], 1);
    let tx = store::begin(&mut db)?;
    let mut next = draft();
    next.assignee = "ag-sibling".into();
    assert!(store::save(&tx, scope, "a", 1, &next, &empty_snapshot(2))?);
    let legacy = store::get(&tx, scope, "a")?.context("legacy")?;
    store::capture(
        &tx,
        scope,
        &legacy,
        &empty_snapshot(3),
        crate::checkpoint::CheckpointEvent::SessionStart,
    )?;
    tx.commit()?;
    let get = f.owner(GET, f.get("a"));
    assert_eq!(get["data"]["revision"], 1);
    assert_eq!(get["data"]["saved"]["assignee"], "ag-assigned");
    assert!(store::assigned(&db, scope, "ag-assigned")?.is_empty());
    assert_eq!(
        store::get(&db, scope, "a")?
            .context("legacy capture")?
            .last_capture
            .checked_at_ms,
        3
    );
    assert_eq!(f.counts()?, (1, 1, 1));
    Ok(())
}

/// Rehearse a quiescent checkpoint-only restore. A stale client's read or
/// retry cannot see the earlier claim, even with the same task and revision.
#[test]
fn independent_restore_rotates_checkpoint_and_fences_old_notes_heads() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let first = f.save(1, "a", 0);
    assert_eq!(f.owner(SAVE, first.clone())["ok"], true);
    let backup = f._root.path().join("offline.sqlite");
    assert!(
        !f.path()
            .with_file_name("checkpoints.sqlite-journal")
            .exists()
    );
    std::fs::copy(f.path(), &backup)?;
    let next = f.save(2, "a", 1);
    assert_eq!(f.owner(SAVE, next.clone())["data"]["revision"], 2);
    let old_get = f.get("a");
    std::fs::copy(&backup, f.path())?;
    let db = store::open(&f.ws, true)?.context("offline writer")?;
    assert_eq!(db.execute("UPDATE checkpoint_v1_identity SET checkpoint_store_id='cp_'||lower(hex(randomblob(16)))
        WHERE singleton=1 AND checkpoint_store_id=?", [&f.cp_id])?,1);
    drop(db);
    for (method, args) in [(GET, old_get), (SAVE, next)] {
        assert_eq!(f.owner(method, args)["error"]["code"], "store_mismatch");
    }
    let old_cp = f.cp_id.clone();
    f.provision()?;
    assert_ne!(old_cp, f.cp_id);
    assert_eq!(f.owner(GET, f.get("a"))["data"]["revision"], 1);
    assert_eq!(
        f.owner(SAVE, f.save(1, "a", 0))["error"]["code"],
        "idempotency_mismatch"
    );
    let old_get = f.get("a");
    let old_caps = f.caps();
    let mut notes = notes::open_writable(&notes::path_for(&f.ws.db))?;
    f.notes_id = notes::spaces_v1::rotate_store_id(&mut notes)?;
    drop(notes);
    for (method, args) in [(GET, old_get), (CAPABILITIES, old_caps), (SAVE, first)] {
        assert_eq!(f.owner(method, args)["error"]["code"], "store_mismatch");
    }
    let cp = f.cp_id.clone();
    f.provision()?;
    assert_eq!(f.cp_id, cp);
    assert_eq!(f.owner(GET, f.get("a"))["error"]["code"], "store_mismatch");
    assert_eq!(
        f.owner(SAVE, f.save(3, "a", 1))["error"]["code"],
        "store_mismatch"
    );
    assert_eq!(f.counts()?, (1, 1, 0));
    assert_eq!(
        f.owner(SAVE, f.save(4, "new-task", 0))["data"]["revision"],
        1
    );
    Ok(())
}

/// A new assignment gets a distinct task and a deliberately authored handoff.
/// A retry never changes the source, even after an interrupted transfer.
#[test]
fn handoff_to_a_new_task_is_independent_and_repeatable() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let mut first = f.save(1, "a", 0);
    first["draft"]["remaining_checks"] = json!(["Internal draft"]);
    assert_eq!(f.owner(SAVE, first.clone())["ok"], true);
    let old = f.owner(GET, f.get("a"));
    let mut handoff = f.save(2, "b", 0);
    handoff["draft"] = json!({"assignee":"ag-sibling","goal":"Approved scope","stage":"Start"});
    assert_eq!(
        f.call(&caller(1001, false), SAVE, handoff.clone())["error"]["code"],
        "forbidden"
    );
    assert_eq!(f.owner(SAVE, handoff.clone())["replayed"], false);
    assert_eq!(f.owner(SAVE, handoff)["replayed"], true);
    assert_eq!(f.owner(SAVE, first)["replayed"], true);
    let b = f.owner(GET, f.get("b"));
    assert_eq!(b["data"]["saved"]["assignee"], "ag-sibling");
    assert!(
        b["data"]["saved"]["remaining_checks"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(!b.to_string().contains("Internal draft"));
    assert_eq!(
        f.owner(GET, f.get("a"))["data"]["saved"],
        old["data"]["saved"]
    );
    assert_eq!(f.counts()?, (2, 2, 0));
    Ok(())
}

/// The pinned notes snapshot supports ordinary evidence without widening
/// references to a work space. Reconciliation writes neither database.
#[test]
fn pinned_general_evidence_does_not_capture_or_broaden_selection() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let mut db = notes::open_writable(&notes::path_for(&f.ws.db))?;
    let ctx = notes::write::Context {
        workspace: &f.ws.name,
        now: notes::now_ms(),
        batch: None,
        redactor: &f.redactor,
        index: None,
        limits: &notes::Limits::default(),
    };
    let author = notes::Author {
        kind: "session".into(),
        uid: 1001,
        ..Default::default()
    };
    let tx = notes::write::begin(&mut db)?;
    let general = notes::write::add(
        &tx,
        &ctx,
        &author,
        &notes::write::Draft {
            category: "fact".into(),
            title: "General".into(),
            body: "Reference".into(),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    assert_eq!(general.id, 1);
    let ids = crate::notes::add_work_drafts(
        &mut db,
        &ctx,
        &author,
        json!([{"key":"d","note":{
            "category":"fact","title":"Draft","body":"Hidden content"
        }}]),
    )?;
    assert_eq!(ids, [2]);
    let mut intent = f.save(1, "a", 0);
    intent["draft"]["links"] = json!([
        {"kind":"note","reference":"note-1"},{"kind":"note","reference":"note-2"}
    ]);
    assert_eq!(f.owner(SAVE, intent)["ok"], true);
    let cp = store::open(&f.ws, false)?.context("checkpoint reader")?;
    let version =
        |conn: &Connection| conn.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0));
    let before = (version(&db)?, version(&cp)?);
    for _ in 0..2 {
        let response = f.owner(GET, f.get("a"));
        let links = &response["data"]["current"]["links"];
        assert_eq!(links[0]["available"], true);
        assert_eq!(links[1]["available"], false);
        assert!(!response.to_string().contains("Hidden content"));
    }
    assert_eq!(before, (version(&db)?, version(&cp)?));
    Ok(())
}
