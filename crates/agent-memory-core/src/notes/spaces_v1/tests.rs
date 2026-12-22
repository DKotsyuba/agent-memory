//! Offline API checks against private WAL stores, including legacy callers and recovery.

mod lifecycle;
mod limits;
mod publication;
mod spaces;

use std::{
    sync::{Arc, Barrier},
    time::Duration,
};

use anyhow::Context as _;
use serde_json::json;

use super::*;
use crate::notes::{
    self,
    vacuum::{self, Action},
    write::{Draft, UndoTarget},
};

const NOW: i64 = 1_796_000_000_000;
const KEY: &str = "6bc4ff11-f395-424e-ae33-0932499c20f9";

/// Use the same non-exempt UID across fresh connections.
fn peer() -> Author {
    Author {
        kind: "session".into(),
        uid: 1001,
        ..Default::default()
    }
}

/// Build the trusted context independently of public arguments.
fn context<'a>(redactor: &'a Redactor, limits: &'a Limits) -> Context<'a> {
    Context {
        redactor,
        limits,
        index: None,
        now: NOW,
        workspace: "demo",
        batch: None,
    }
}

/// Each test owns a real store, its limits and its authenticated principal.
struct Fixture {
    db: Connection,
    dir: tempfile::TempDir,
    author: Author,
    limits: Limits,
    redactor: Redactor,
    caps: Value,
}

impl Fixture {
    /// Discover actual IDs through the public envelope.
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let mut f = Self {
            db: notes::open_writable(&dir.path().join("notes.sqlite"))?,
            dir,
            author: peer(),
            limits: Limits::default(),
            redactor: Redactor::with_key(Some("synthetic-credential".into()))?,
            caps: Value::Null,
        };
        f.caps = f.call(CAPABILITIES, json!({"workspace":"demo"}))["data"].take();
        assert_eq!(f.caps["api_version"], 1);
        assert_eq!(f.caps["can_manage_spaces"], false);
        assert_eq!(
            f.caps["methods"],
            json!([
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
                WITHDRAW
            ])
        );
        assert_eq!(f.caps["limits"]["max_items"], 20);
        assert_eq!(f.caps["limits"]["max_note_bytes"], 245760);
        Ok(f)
    }

    /// Check the adapter-facing projection and success hints alongside public JSON.
    fn call(&mut self, method: &str, args: Value) -> Value {
        self.call_in("demo", method, args)
    }

    /// Simulate registration routing independently of the untrusted JSON workspace.
    fn call_in(&mut self, workspace: &str, method: &str, args: Value) -> Value {
        let response = execute(
            &mut self.db,
            &Context {
                workspace,
                ..context(&self.redactor, &self.limits)
            },
            &self.author,
            method,
            args,
        );
        let value = json!(response);
        assert_eq!(response.ok(), value["ok"]);
        if !response.ok() || value["replayed"] != false {
            assert!(!response.changed());
        }
        assert!(value.get("changed").is_none());
        value
    }

    /// Supply deterministic, distinct operation keys.
    fn batch(&self, n: u32, items: Value) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"],"space_id":self.caps["general_space_id"],
               "idempotency_key":format!("aaaaaaaa-0000-4000-8000-{n:012}"), "items":items})
    }

    /// Pin the discovered store generation even for a current read.
    fn get(&self, id: i64) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"],"space_id":self.caps["general_space_id"],"note_id":format!("note-{id}")})
    }

    /// Compare the head to an explicit read of the same immutable revision.
    fn head(&mut self, id: i64, revision: i64, state: &str) -> Value {
        let mut args = self.get(id);
        let current = self.call(GET, args.clone());
        assert_eq!(current["data"]["revision"], revision);
        assert_eq!(current["data"]["current_state"], state);
        args["revision"] = json!(revision);
        assert_eq!(self.call(GET, args), current);
        current
    }

    /// Commit an ordinary legacy undo, rejecting partial restores in the fixture.
    fn undo(&mut self, batch: String) -> Result<()> {
        let tx = write::begin(&mut self.db)?;
        let result = write::undo(&tx, &self.author, &UndoTarget::Batch(batch), NOW)?;
        assert!(result.conflicts.is_empty() && !result.restored.is_empty());
        tx.commit()?;
        Ok(())
    }

    /// Check for partial writes to any of the authoritative rows.
    fn counts(&self) -> Result<[i64; 6]> {
        Ok(self.db.query_row(
            "SELECT (SELECT count(*) FROM notes), (SELECT count(*) FROM note_revisions),
             (SELECT count(*) FROM note_journal), (SELECT count(*) FROM note_batches),
             (SELECT count(*) FROM note_write_receipts), (SELECT count(*) FROM notes_fts)",
            [],
            |r| {
                Ok([
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ])
            },
        )?)
    }
}

/// A minimal valid add with default policy and task status.
fn task() -> Value {
    json!({"key":"t1","note":{"category":"task","title":"Check source","body":"Review original data."}})
}

/// Cross-client UTF-8 test vector from the plan, section 8.
#[test]
fn fingerprint_v1_matches_contract_vector() -> Result<()> {
    let args = json!({"workspace":"demo","store_id":"db_07","space_id":"sp_03","idempotency_key":KEY,
        "items":[{"key":"t1","on_duplicate":"create","note":{"category":"task",
            "title":"Перепроверить источник","body":"Сверить входные данные с журналом.",
            "fields":{"status":"open","priority":"p1"}}}]});
    let Ok(Request::Batch(mut batch)) = input::parse(ADD, args, &Redactor::with_key(None)?) else {
        anyhow::bail!("contract vector rejected")
    };
    let hash = batch
        .fingerprint(1, ADD)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let hex = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(
        hex,
        "453ce52524207d071dc56dce10bf9c79ca7afb97b1d7660cc85dcd7a1f00596c"
    );
    Ok(())
}

/// Reject unknown and ambiguous input before opening a database, including explicit nulls.
#[test]
fn strict_preflight_matches_execution() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut add = f.batch(1, json!([task()]));
    for (method, invalid) in [
        (CAPABILITIES, json!({"workspace":"demo","uid":1001})),
        (
            GET,
            json!({"workspace":"demo","space_id":"sp","note_id":"note-1"}),
        ),
        (
            GET,
            json!({"workspace":"demo","space_id":"sp","note_id":"note-1","revision":1}),
        ),
        (
            GET,
            json!({"workspace":"demo","store_id":"db","space_id":"sp","note_id":"1"}),
        ),
        (
            GET,
            json!({"workspace":"demo","store_id":"db","space_id":"sp","note_id":"note-01"}),
        ),
        (
            GET,
            json!({"workspace":"demo","store_id":"db","space_id":"sp","note_id":"note-1","revision":null}),
        ),
        (ADD, f.batch(1, json!([]))),
        (ADD, f.batch(1, json!([task(), task()]))),
        (ADD, f.batch(1, json!(vec![task(); 21]))),
        (
            UPDATE,
            f.batch(
                1,
                json!([{"key":"a","note_id":"note-1","expect_revision":1}]),
            ),
        ),
        (
            UPDATE,
            f.batch(
                1,
                json!([{"key":"a","note_id":"note-1","expect_revision":0,"title":"Edit"}]),
            ),
        ),
        (
            UPDATE,
            f.batch(
                1,
                json!([{"key":"a","note_id":"note-1","expect_revision":1,"title":null}]),
            ),
        ),
        (
            UPDATE,
            f.batch(
                1,
                json!([{"key":"a","note_id":"note-1","expect_revision":1,"fields":{"typo":1}}]),
            ),
        ),
        (
            UPDATE,
            f.batch(
                1,
                json!([{"key":"a","note_id":"note-1","expect_revision":1,"title":"Edit"},
                                {"key":"b","note_id":"note-1","expect_revision":1,"title":"Edit"}]),
            ),
        ),
    ] {
        let Err(response) = validate_arguments(method, &invalid) else {
            anyhow::bail!("accepted {invalid}")
        };
        assert_eq!(json!(response)["error"]["code"], "invalid_arguments");
        assert_eq!(f.call(method, invalid), json!(response));
    }
    for (path, value) in [
        (
            "/idempotency_key",
            json!("aaaaaaaa-0000-1000-8000-000000000001"),
        ),
        (
            "/idempotency_key",
            json!("aaaaaaaa-0000-4000-0000-000000000001"),
        ),
        ("/items/0/key", json!("invalid?")),
        ("/items/0/key", json!("x".repeat(65))),
        ("/items/0/note", json!(["task", "Title", "Body", {}])),
        ("/items/0/note/body", json!("x".repeat(batch::MAX_BYTES))),
        (
            "/items/0/note",
            json!({"category":"task","title":"X","body":"Y","other":1}),
        ),
        (
            "/items/0/note",
            json!({"category":"task","title":"X","body":"Y","fields":{"priority":null}}),
        ),
        (
            "/items/0/note",
            json!({"category":"task","title":"X","body":"Y","fields":{"parent":1}}),
        ),
        (
            "/items/0/note",
            json!({"category":"task","title":"X","body":"Y","fields":{"other":1}}),
        ),
    ] {
        let mut bad = add.clone();
        *bad.pointer_mut(path).context("fixture path")? = value;
        assert!(validate_arguments(ADD, &bad).is_err());
    }
    let mut invalid_policy = add.clone();
    invalid_policy["items"][0]["on_duplicate"] = json!({"create":null});
    assert!(validate_arguments(ADD, &invalid_policy).is_err());
    add["items"][0]["other"] = json!(1);
    assert!(validate_arguments(ADD, &add).is_err());
    assert_eq!(f.counts()?, [0; 6]);
    Ok(())
}

/// A lost reply can be recovered after restart, quota exhaustion and later edits.
#[test]
fn receipts_survive_restart_and_bind_intent_and_uid() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.adds_per_hour = 1;
    let mut add = f.batch(1, json!([task()]));
    add["items"][0]["note"]["body"] =
        json!("Review original source information with synthetic-credential.");
    let first = execute(
        &mut f.db,
        &context(&f.redactor, &f.limits),
        &f.author,
        ADD,
        add.clone(),
    );
    assert!(first.changed());
    let first = json!(first);
    assert_eq!(
        first,
        json!({"ok":true,"data":{"items":[{"key":"t1","space_id":add["space_id"],
        "note_id":"note-1","revision":1,"deduplicated":false}]},"replayed":false})
    );
    let saved: String =
        f.db.query_row("SELECT receipt FROM note_write_receipts", [], |r| r.get(0))?;
    assert!(!saved.contains("synthetic-credential") && !saved.contains("Review"));
    let get = f.get(1);
    assert!(
        f.call(GET, get.clone())["data"]["body"]
            .as_str()
            .is_some_and(|s| s.contains("[REDACTED]"))
    );
    let update = f.batch(
        2,
        json!([{"key":"t1","note_id":"note-1","expect_revision":1,
        "fields":{"priority":"p1","assignee":"team"}}]),
    );
    let changed = f.call(UPDATE, update.clone());
    assert_eq!(changed["data"]["items"][0]["revision"], 2);
    drop(f.db);
    f.db = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    f.limits.mutations_per_hour = 2;
    add["idempotency_key"] = json!(
        add["idempotency_key"]
            .as_str()
            .context("key")?
            .to_uppercase()
    );
    add["items"][0]["on_duplicate"] = json!("reject");
    add["items"][0]["note"]["fields"] = json!({"status":"open"});
    let retry = f.call(ADD, add.clone());
    assert_eq!(first["data"], retry["data"]);
    assert_eq!(retry["replayed"], true);
    assert_eq!(f.call(UPDATE, update.clone())["replayed"], true);
    let mut reordered = update.clone();
    reordered["items"][0]["fields"] = json!({"assignee":"team","priority":"p1"});
    assert_eq!(f.call(UPDATE, reordered)["replayed"], true);
    let mut changed_revision = update.clone();
    changed_revision["items"][0]["expect_revision"] = json!(2);
    assert_eq!(
        f.call(UPDATE, changed_revision)["error"]["code"],
        "idempotency_mismatch"
    );
    let mut changed_policy = add.clone();
    changed_policy["items"][0]["on_duplicate"] = json!("create");
    assert_eq!(
        f.call(ADD, changed_policy)["error"]["code"],
        "idempotency_mismatch"
    );
    let mut altered = add.clone();
    altered["items"][0]["note"]["title"] = json!("Check  source");
    assert_eq!(
        f.call(ADD, altered)["error"]["code"],
        "idempotency_mismatch"
    );
    let mut altered = update;
    altered["idempotency_key"] = add["idempotency_key"].clone();
    assert_eq!(
        f.call(UPDATE, altered)["error"]["code"],
        "idempotency_mismatch"
    );
    f.author.uid += 1;
    assert_eq!(
        f.call(ADD, add.clone()),
        json!({"ok":false,"error":{"code":"result_unavailable","retryable":false,"details":{}}})
    );
    f.author.uid -= 1;
    f.limits.enabled = false;
    assert_eq!(f.call(ADD, add.clone())["error"]["code"], "forbidden");
    f.limits.enabled = true;
    f.db.execute("UPDATE note_write_receipts SET fingerprint_version=42", [])?;
    assert_eq!(
        f.call(ADD, add.clone())["error"]["code"],
        "result_unavailable"
    );
    f.db.execute(
        "UPDATE note_write_receipts SET fingerprint_version=1,receipt='null'",
        [],
    )?;
    assert_eq!(f.call(ADD, add)["error"]["code"], "result_unavailable");
    assert_eq!(f.counts()?, [1, 2, 2, 2, 2, 1]);
    Ok(())
}

/// Patches preserve omitted fields, clear optional values, and retain exact history.
#[test]
fn read_current_and_exact_history_after_patch_and_conflict() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut add = f.batch(1, json!([task()]));
    add["items"][0]["note"]["fields"] = json!({"priority":"p1","assignee":"team"});
    assert!(f.call(ADD, add)["ok"] == true);
    let patch = json!({"key":"t1","note_id":"note-1","expect_revision":1,"fields":{"status":"in_progress","assignee":null}});
    let update = f.batch(2, json!([patch]));
    assert_eq!(f.call(UPDATE, update)["data"]["items"][0]["revision"], 2);
    let stale = f.batch(3, json!([patch]));
    assert_eq!(
        f.call(UPDATE, stale),
        json!({"ok":false,"error":{"code":"revision_conflict","retryable":false,
        "details":{"item_key":"t1","current_revision":2}}})
    );
    let mut get = f.get(1);
    let current = f.call(GET, get.clone());
    assert_eq!(
        current["data"]["fields"],
        json!({"priority":"p1","status":"in_progress"})
    );
    assert!(current.get("replayed").is_none());
    get["revision"] = json!(1);
    assert_eq!(
        f.call(GET, get.clone())["data"]["fields"],
        json!({"priority":"p1","status":"open","assignee":"team"})
    );
    get["revision"] = json!(3);
    assert_eq!(
        f.call(GET, get.clone())["error"]["code"],
        "revision_unavailable"
    );
    get["space_id"] = json!("general");
    assert_eq!(f.call(GET, get)["error"]["code"], "invalid_selection");
    let mut exact = f.get(1);
    exact["revision"] = json!(2);
    assert_eq!(f.call(GET, exact.clone()), current);
    // Historical rows without complete category fields must not borrow current ones.
    f.db.execute("UPDATE note_revisions SET fields='{}' WHERE revision=2", [])?;
    assert_eq!(f.call(GET, exact)["error"]["code"], "revision_unavailable");
    assert_eq!(
        f.call(GET, f.get(1))["error"]["code"],
        "revision_unavailable"
    );
    Ok(())
}

/// Failure at any persistence step, including receipt insertion, leaves the key free.
#[test]
fn transaction_rolls_back_failures_and_quota_as_one_unit() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut second = task();
    second["key"] = json!("t2");
    second["note"]["title"] = json!("Second");
    let add = f.batch(1, json!([task(), second]));
    for table in ["note_revisions", "note_journal", "note_write_receipts"] {
        f.db.execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_write BEFORE INSERT ON {table}
             BEGIN SELECT RAISE(ABORT,'injected failure'); END;"
        ))?;
        let failed = f.call(ADD, add.clone());
        assert_eq!(failed["error"]["code"], "unavailable");
        assert_eq!(f.counts()?, [0; 6]);
        f.db.execute_batch("DROP TRIGGER fail_write")?;
    }
    // A deferred constraint lets every INSERT succeed, then fails COMMIT itself.
    f.db.execute_batch(
        "CREATE TEMP TABLE required(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE deferred_ref(id INTEGER REFERENCES required DEFERRABLE INITIALLY DEFERRED);
         CREATE TEMP TRIGGER fail_commit AFTER INSERT ON note_write_receipts
           BEGIN INSERT INTO deferred_ref VALUES(1); END;",
    )?;
    assert_eq!(f.call(ADD, add.clone())["error"]["code"], "unavailable");
    assert_eq!(f.counts()?, [0; 6]);
    f.db.execute_batch("DROP TRIGGER fail_commit")?;
    f.limits.adds_per_hour = 1;
    let failed = f.call(ADD, add.clone());
    assert_eq!(failed["error"]["details"]["item_key"], "t2");
    assert_eq!(failed["error"]["code"], "quota_exceeded");
    assert_eq!(f.counts()?, [0; 6]);
    f.limits.adds_per_hour = 2;
    let success = f.call(ADD, add.clone());
    assert_eq!(success["replayed"], false);
    assert_eq!(f.call(ADD, add.clone())["replayed"], true);
    let mut reversed = add;
    reversed["items"]
        .as_array_mut()
        .context("ordered items")?
        .reverse();
    assert_eq!(
        f.call(ADD, reversed)["error"]["code"],
        "idempotency_mismatch"
    );
    let patch = f.batch(
        2,
        json!([
            {"key":"t1","note_id":"note-1","expect_revision":1,"fields":{"priority":"p1"}},
            {"key":"t2","note_id":"note-2","expect_revision":2,"fields":{"priority":"p1"}}
        ]),
    );
    assert_eq!(f.call(UPDATE, patch)["error"]["code"], "revision_conflict");
    assert_eq!(f.counts()?, [2, 2, 2, 1, 1, 2]);
    assert_eq!(write::hourly_usage(&f.db, &f.author, NOW)?.adds, 2);
    Ok(())
}

/// All duplicate choices, full-field comparison and immutable IDs across edits.
#[test]
fn duplicates_never_implicitly_merge_or_overwrite() -> Result<()> {
    let mut f = Fixture::new()?;
    let add = f.batch(1, json!([task()]));
    assert_eq!(f.call(ADD, add)["replayed"], false);
    let mut another = f.batch(2, json!([task()]));
    let rejected = f.call(ADD, another.clone());
    assert_eq!(rejected["error"]["code"], "duplicate");
    assert_eq!(rejected["error"]["details"]["note_id"], "note-1");
    another["items"][0]["on_duplicate"] = json!("return_existing");
    another["items"][0]["note"]["fields"] = json!({"status":"done"});
    assert_eq!(f.call(ADD, another.clone())["error"]["code"], "duplicate");
    another["items"][0]["note"]["fields"] = json!({"status":"open"});
    let existing = f.call(ADD, another.clone());
    assert_eq!(existing["data"]["items"][0]["deduplicated"], true);
    assert_eq!(existing["data"]["items"][0]["note_id"], "note-1");
    assert_eq!(f.counts()?, [1, 1, 1, 1, 2, 1]);
    let mut separate = f.batch(3, json!([task()]));
    separate["items"][0]["on_duplicate"] = json!("create");
    let created = f.call(ADD, separate);
    assert_eq!(created["data"]["items"][0]["note_id"], "note-2");
    assert_eq!(f.call(ADD, another.clone())["replayed"], true);
    another["idempotency_key"] = json!(KEY);
    assert_eq!(f.call(ADD, another)["error"]["code"], "duplicate");
    let patch = f.batch(4,json!([
        {"key":"a","note_id":"note-1","expect_revision":1,"fields":{"priority":"p1"}},
        {"key":"b","note_id":"note-2","expect_revision":1,"fields":{"priority":"p2","parent":"note-1"}}
    ]));
    assert_eq!(f.call(UPDATE, patch)["ok"], true);
    assert_eq!(f.call(GET, f.get(1))["data"]["fields"]["priority"], "p1");
    assert_eq!(f.call(GET, f.get(2))["data"]["fields"]["parent"], "note-1");
    let mut external = f.batch(5, json!([task()]));
    external["items"][0]["on_duplicate"] = json!("create");
    external["items"][0]["note"]["external_id"] = json!("ABC-345");
    assert_eq!(f.call(ADD, external.clone())["ok"], true);
    external["idempotency_key"] = json!(KEY);
    external["items"][0]["note"]["external_id"] = json!("abc-345");
    assert_eq!(
        f.call(ADD, external)["error"]["code"],
        "external_id_conflict"
    );
    assert_eq!(write::live_note_count(&f.db)?, 3);
    Ok(())
}

/// Mixed legacy and deliberate duplicates survive both directions of maintenance.
/// Ordinary by-ID withdrawal remains available and does not erase the old receipt.
#[test]
fn vacuum_preserves_both_ids_including_the_legacy_original() -> Result<()> {
    let mut f = Fixture::new()?;
    let draft = Draft {
        category: "task".into(),
        title: "Check source".into(),
        body: "Review original data.".into(),
        ..Default::default()
    };
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    assert_eq!(write::add(&tx, &ctx, &f.author, &draft)?.id, 1);
    assert_eq!(
        write::add(&tx, &ctx, &f.author, &draft)?.action,
        "duplicate"
    );
    tx.commit()?;
    let mut add = f.batch(1, json!([task()]));
    add["items"][0]["on_duplicate"] = json!("create");
    assert_eq!(
        f.call(ADD, add.clone())["data"]["items"][0]["note_id"],
        "note-2"
    );
    let admitted = vacuum::Admitted {
        batch: "vacuum".into(),
        actions: 1,
        max_actions: 10,
        forget_after_days: 30,
    };
    let work = vacuum::work(&f.db, &f.limits.vacuum, NOW)?;
    assert!(
        !work
            .iter()
            .any(|w| w.why.iter().any(|why| why == "similar"))
    );
    for (id, other) in [(1, 2), (2, 1)] {
        for action in [
            Action::Merge {
                survivor: id,
                ids: &[other],
            },
            Action::Supersede(id),
            Action::Triage {
                id,
                action: "forget",
            },
        ] {
            let error = vacuum::check(&f.db, &admitted, action, NOW)
                .err()
                .context("unsafe vacuum")?;
            assert_eq!(
                error
                    .downcast_ref::<NoteError>()
                    .context("typed error")?
                    .code,
                "note_forbidden"
            );
        }
    }
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    assert!(write::add(&tx, &ctx, &f.author, &draft).is_err());
    assert_eq!(write::live_note_count(&tx)?, 2);
    write::forget(&tx, &ctx, &f.author, 2, "owner request")?;
    tx.commit()?;
    assert_eq!(f.call(ADD, add)["replayed"], true);
    assert_eq!(write::live_note_count(&f.db)?, 1);
    Ok(())
}

/// A restored generation can reuse an ID and revision. Old readers and writers
/// must not accidentally address the new content through their previous handles.
#[test]
fn wrong_store_space_and_restored_generation_cannot_write() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut other = Fixture::new()?;
    let request = f.batch(1, json!([task()]));
    assert_ne!(other.caps["general_space_id"], f.caps["general_space_id"]);
    assert_eq!(
        other.call(ADD, request.clone())["error"]["code"],
        "store_mismatch"
    );
    let mut wrong = request.clone();
    wrong["space_id"] = other.caps["general_space_id"].clone();
    assert_eq!(f.call(ADD, wrong)["error"]["code"], "invalid_selection");
    assert_eq!(f.counts()?, [0; 6]);
    let copy = f.dir.path().join("restore.sqlite");
    f.db.execute("VACUUM INTO ?", [copy.to_str().context("path")?])?;
    make_private(&copy)?;
    assert_eq!(f.call(ADD, request.clone())["ok"], true);
    let old_read = f.get(1);
    assert_eq!(f.head(1, 1, "active")["data"]["title"], "Check source");
    f.db = notes::open_writable(&copy)?;
    let caps = json!({"workspace":"demo"});
    assert_eq!(
        f.call(CAPABILITIES, caps.clone())["data"],
        f.caps,
        "raw copies retain stale identity"
    );
    let rotated = rotate_store_id(&mut f.db)?;
    assert_ne!(rotated, f.caps["store_id"]);
    assert_eq!(f.call(ADD, request)["error"]["code"], "store_mismatch");
    assert_eq!(f.counts()?, [0; 6]);
    assert_eq!(
        f.call(CAPABILITIES, caps.clone())["data"]["general_space_id"],
        f.caps["general_space_id"]
    );
    f.caps = f.call(CAPABILITIES, caps)["data"].take();
    let mut replacement = f.batch(2, json!([task()]));
    replacement["items"][0]["note"]["title"] = json!("Different identity");
    assert_eq!(f.call(ADD, replacement)["ok"], true);
    assert_eq!(
        f.head(1, 1, "active")["data"]["title"],
        "Different identity"
    );
    let mut old_exact = old_read.clone();
    old_exact["revision"] = json!(1);
    for read in [old_read, old_exact] {
        assert_eq!(
            f.call(GET, read),
            json!({"ok":false,"error":{"code":"store_mismatch","retryable":false,"details":{}}})
        );
    }
    Ok(())
}

/// Two connections retrying a lost result serialize on the same IMMEDIATE lock.
#[test]
fn concurrent_requests_execute_once_or_report_busy() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut other = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let request = f.batch(1, json!([task()]));
    f.db.busy_timeout(Duration::ZERO)?;
    let held = write::begin(&mut other)?;
    let busy = f.call(ADD, request.clone());
    assert_eq!(busy["error"]["code"], "busy");
    assert_eq!(busy["error"]["retryable"], true);
    held.rollback()?;
    f.db.busy_timeout(Duration::from_secs(5))?;
    let barrier = Arc::new(Barrier::new(2));
    let ready = barrier.clone();
    let retry = request.clone();
    let redactor = Redactor::with_key(None)?;
    let worker = std::thread::spawn(move || {
        ready.wait();
        execute(
            &mut other,
            &context(&redactor, &Limits::default()),
            &peer(),
            ADD,
            retry,
        )
    });
    barrier.wait();
    let a = f.call(ADD, request);
    let b = json!(
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("second writer panicked"))?
    );
    assert_eq!(a["ok"], true);
    assert_eq!(a["data"], b["data"]);
    assert_ne!(a["replayed"], b["replayed"]);
    assert_eq!(f.counts()?, [1; 6]);
    Ok(())
}

/// Admission of a zero-byte private file and a rolled-back first migration must
/// neither create schema nor take ownership of an enclosing transaction.
#[test]
fn workspace_guard_accepts_only_pristine_uninitialized_stores() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let file = tempfile::NamedTempFile::new_in(dir.path())?;
    file.persist(&path)?;
    let read = || Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY);
    let mut pristine = read()?;
    verify_workspace_binding(&pristine, "demo")?;
    assert!(pristine.is_autocommit());
    let tx = pristine.transaction()?;
    verify_workspace_binding(&tx, "demo")?;
    assert!(!tx.is_autocommit());
    tx.commit()?;
    drop(pristine);
    assert_eq!(std::fs::metadata(&path)?.len(), 0);

    let mut db = Connection::open(&path)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("../schema.sql"))?;
    assert!(verify_workspace_binding(&tx, "demo").is_err());
    assert!(!tx.is_autocommit());
    tx.rollback()?;
    drop(db);
    let rolled_back = read()?;
    verify_workspace_binding(&rolled_back, "demo")?;
    assert_eq!(
        rolled_back.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    drop(rolled_back);
    let migrated = notes::open_writable(&path)?;
    verify_workspace_binding(&migrated, "demo")?;
    assert_eq!(
        migrated.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?,
        notes::SCHEMA_VERSION
    );
    Ok(())
}

/// A lookalike metadata table or a malformed header must not admit another database.
#[test]
fn workspace_guard_rejects_foreign_and_malformed_stores() -> Result<()> {
    for (app, version) in [
        (0, 0),
        (0, 1),
        (123, notes::SCHEMA_VERSION),
        (1095585364, 0),
        (1095585364, notes::SCHEMA_VERSION),
        (1095585364, notes::SCHEMA_VERSION + 1),
    ] {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE note_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        db.pragma_update(None, "application_id", app)?;
        db.pragma_update(None, "user_version", version)?;
        assert!(verify_workspace_binding(&db, "demo").is_err());
        assert!(db.is_autocommit());
    }
    let db = Connection::open_in_memory()?;
    db.pragma_update(None, "application_id", 1095585364)?;
    db.pragma_update(None, "user_version", notes::SCHEMA_VERSION)?;
    assert!(verify_workspace_binding(&db, "demo").is_err());
    Ok(())
}

/// A caller-owned snapshot remains pinned even if another connection binds
/// the workspace. A subsequent standalone verification must see that binding.
#[test]
fn workspace_guard_reuses_the_current_read_snapshot() -> Result<()> {
    let mut f = Fixture::new()?;
    let path = f.dir.path().join("unbound.sqlite");
    f.db = notes::open_writable(&path)?;
    let mut reader =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = reader.transaction()?;
    verify_workspace_binding(&tx, "other")?;
    assert_eq!(
        f.call(CAPABILITIES, json!({"workspace":"demo"}))["ok"],
        true
    );
    verify_workspace_binding(&tx, "other")?;
    tx.commit()?;
    let err = verify_workspace_binding(&reader, "other")
        .err()
        .context("missing binding refusal")?;
    assert_eq!(
        err.downcast_ref::<NoteError>()
            .context("binding refusal")?
            .code,
        "note_forbidden"
    );
    verify_workspace_binding(&reader, "demo")?;
    Ok(())
}

/// Inspect the seeded v5 row without depending on v6 membership columns.
fn legacy_snapshot(db: &Connection) -> Result<write::Snapshot> {
    let (title, body, external_id): (String, String, String) = db.query_row(
        "SELECT title,body,external_id FROM notes WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(serde_json::from_value(json!({
        "id":1, "category":"task", "state":"active", "revision":1,
        "title":title,"body":body,"external_id":external_id,"workspace":"demo",
        "created_at":1,"updated_at":1,"author":peer(),"labels":["review"],
        "links":[], "fields":write::read_fields(db,"task",1)?
    }))?)
}

/// Files SQLite creates follow the umask, while note stores must be private.
fn make_private(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

/// Create a pre-upgrade store without depending on the new insert or migration path.
fn legacy_store(path: &std::path::Path) -> Result<(write::Snapshot, String)> {
    let mut db = Connection::open(path)?;
    make_private(path)?;
    for ddl in [
        include_str!("../schema.sql"),
        include_str!("../v2.sql"),
        include_str!("../v3.sql"),
        include_str!("../v4.sql"),
        include_str!("../v5_dependencies.sql"),
        include_str!("../v5_experiments.sql"),
        include_str!("../v5_receipts.sql"),
    ] {
        db.execute_batch(ddl)?;
    }
    db.execute_batch("PRAGMA application_id=1095585364; PRAGMA user_version=5;
        INSERT INTO notes(category,title,body,text_digest,created_at,updated_at,author_kind,author_uid,workspace,seq,external_id)
        VALUES('task','Legacy','Evidence',x'01',1,1,'session',1001,'demo',1,'EX-1');
        INSERT INTO note_task(note_id,status,priority) VALUES(1,'open','p1');
        INSERT INTO note_labels VALUES(1,'review');
        INSERT INTO note_write_receipts VALUES('1001','legacy',x'02','receipt');")?;
    let tx = write::begin(&mut db)?;
    let old = legacy_snapshot(&tx)?;
    write::revision(&tx, &old, "session")?;
    let batch = String::from("b-legacy");
    tx.execute(
        "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at,finished_at)
                VALUES(?1,'session',?2,'write',?3,?3)",
        params![batch, peer().key(), NOW],
    )?;
    write::journal(&tx, (&batch, NOW), "add", 1, None, None, Some(&old))?;
    tx.commit()?;
    Ok((old, batch))
}

/// Exercise a populated v5 store, including rollback copy, legacy receipt and old undo.
#[test]
fn migration_preserves_legacy_evidence_and_journal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let (old, batch) = legacy_store(&path)?;
    let reader = notes::open_readable(&path)?.context("upgraded store")?;
    assert_eq!(write::snapshot(&reader, 1)?, Some(old));
    let backup = Connection::open(dir.path().join("notes.sqlite.v5.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        5
    );
    assert_eq!(
        reader.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        6
    );
    assert_eq!(
        reader.query_row(
            "SELECT receipt FROM note_write_receipts WHERE actor='1001'",
            [],
            |r| r.get::<_, String>(0)
        )?,
        "receipt"
    );
    let mut db = notes::open_writable(&path)?;
    let tx = write::begin(&mut db)?;
    let undo = write::undo(&tx, &peer(), &UndoTarget::Batch(batch), NOW)?;
    assert_eq!(undo.restored, vec![1]);
    tx.commit()?;
    assert_eq!(write::live_note_count(&db)?, 0);
    Ok(())
}

/// Logical equality alone cannot qualify a hard link as an independent rollback image.
#[cfg(unix)]
#[test]
fn migration_rejects_checkpointed_v5_hard_link_before_opening_backup() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let backup = dir.path().join("notes.sqlite.v5.bak");
    let (old, _) = legacy_store(&path)?;
    let db = Connection::open(&path)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    std::fs::hard_link(&path, &backup)?;
    let bytes = std::fs::read(&path)?;
    let error = notes::open_writable(&path)
        .err()
        .context("hard link accepted")?;
    assert!(error.to_string().contains("same file"));
    assert_eq!(std::fs::read(&path)?, bytes);
    assert_eq!(std::fs::read(&backup)?, bytes);
    let db = Connection::open(&path)?;
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        5
    );
    assert_eq!(legacy_snapshot(&db)?, old);
    Ok(())
}

/// A v5 retry must not reuse a stale rollback image, even with identical row counts.
#[test]
fn exact_backup_retry_accepts_header_changes_and_rejects_stale_receipts() -> Result<()> {
    for stale in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        let backup = dir.path().join("notes.sqlite.v5.bak");
        let (old, _) = legacy_store(&path)?;
        let source = Connection::open(&path)?;
        source.execute("VACUUM INTO ?", [backup.to_str().context("backup path")?])?;
        make_private(&backup)?;
        source.pragma_update(None, "journal_mode", "WAL")?;
        if stale {
            source.execute("UPDATE note_write_receipts SET receipt='newer'", [])?;
        }
        let bytes = std::fs::read(&backup)?;
        if stale {
            let error = notes::open_writable(&path)
                .err()
                .context("stale backup accepted")?;
            assert!(error.to_string().contains("stale notes backup"));
            assert_eq!(
                source.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
                5
            );
            assert_eq!(
                source.query_row("SELECT receipt FROM note_write_receipts", [], |r| r
                    .get::<_, String>(0))?,
                "newer"
            );
            assert_eq!(legacy_snapshot(&source)?, old);
            assert_eq!(
                source.query_row(
                    "SELECT count(*) FROM note_meta WHERE key='store_id'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
        } else {
            let db = notes::open_writable(&path)?;
            assert_eq!(
                db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
                6
            );
        }
        assert_eq!(std::fs::read(&backup)?, bytes);
    }
    Ok(())
}

/// An unchanged v5 category registry must still replace the unscoped views once.
#[test]
fn legacy_views_are_general_only_on_creation_and_upgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.sqlite");
    let upgrade = dir.path().join("upgrade.sqlite");
    let registry: String = notes::open_writable(&fresh)?.query_row(
        "SELECT value FROM note_meta WHERE key='registry'",
        [],
        |r| r.get(0),
    )?;
    legacy_store(&upgrade)?;
    let old = Connection::open(&upgrade)?;
    old.execute("INSERT INTO note_meta VALUES('registry',?)", [registry])?;
    old.execute_batch(
        "CREATE VIEW v_task AS SELECT * FROM notes WHERE category='task';
                       CREATE VIEW v_unverified AS SELECT * FROM notes WHERE state='unverified'",
    )?;
    drop(old);
    for path in [fresh, upgrade] {
        let db = notes::open_writable(&path)?;
        db.execute_batch("INSERT INTO note_spaces VALUES(2,'sp_hidden','hidden','work','Hidden','open',1);
            INSERT INTO notes(id,category,state,title,body,text_digest,created_at,updated_at,author_kind,author_uid,workspace,seq,space_slot)
            VALUES(2,'task','unverified','General','body',x'02',1,1,'session',1001,'demo',2,1),
                  (3,'task','unverified','Draft','body',x'02',1,1,'session',1001,'demo',3,2);
            INSERT INTO note_task(note_id,status,priority) VALUES(2,'open','p1'),(3,'open','p1');")?;
        for view in ["v_task", "v_unverified"] {
            assert_eq!(
                db.query_row(
                    &format!("SELECT group_concat(id) FROM {view} WHERE id>=2"),
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "2"
            );
        }
        assert!(write::snapshot(&db, 3)?.is_none());
        assert!(write::snapshot_in(&db, 3, 2)?.is_some());
        let schema: i64 = db.pragma_query_value(None, "schema_version", |r| r.get(0))?;
        drop(db);
        assert_eq!(
            notes::open_writable(&path)?
                .pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?,
            schema
        );
    }
    Ok(())
}
