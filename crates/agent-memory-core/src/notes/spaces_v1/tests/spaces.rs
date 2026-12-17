//! Offline lifecycle, scoped mutations and legacy isolation in shared WAL stores.

use super::*;
use crate::notes::write::Change;

impl Fixture {
    /// Simulate a verified resident grant without changing the quota identity.
    pub(super) fn manage(&mut self, method: &str, args: Value) -> Value {
        let response = execute_with_access(
            &mut self.db,
            &context(&self.redactor, &self.limits),
            &self.author,
            true,
            method,
            args,
        );
        assert!(!response.changed());
        json!(response)
    }

    /// Build a creation intent independently of its operation UUID.
    pub(super) fn create_args(&self, n: u32, key: &str) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"],"name":"Shared name","client_key":key,"kind":"work","idempotency_key":format!("aaaaaaaa-0000-4000-8000-{n:012}")})
    }

    /// Provision a work space through the same dispatch as a real resident.
    pub(super) fn provision(&mut self, n: u32, key: &str) -> Value {
        let response = self.manage(CREATE, self.create_args(n, key));
        assert_eq!(response["ok"], true, "{response}");
        response["data"]["space_id"].clone()
    }

    /// Build a closure intent against the observed revision.
    pub(super) fn close_args(&self, n: u32, id: &Value, revision: i64) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"],"space_id":id,"expect_revision":revision,"idempotency_key":format!("aaaaaaaa-0000-4000-8000-{n:012}")})
    }

    /// Select a space explicitly instead of implicitly using the general fixture.
    pub(super) fn scoped(&self, n: u32, id: &Value, items: Value) -> Value {
        let mut args = self.batch(n, items);
        args["space_id"] = id.clone();
        args
    }

    /// Request the full catalog independent of closure state.
    fn catalog(&self) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"]})
    }
}

/// Management authority comes from the current verified grant, including on replay.
#[test]
fn management_binds_owner_uid_intent_and_store() -> Result<()> {
    let mut f = Fixture::new()?;
    let caps = f.manage(CAPABILITIES, json!({"workspace":"demo"}));
    assert_eq!(caps["data"]["can_manage_spaces"], true);
    assert_eq!(caps["data"]["limits"]["max_open_spaces"], 1024);
    assert_eq!(caps["data"]["open_spaces_remaining"], 1024);
    let args = f.create_args(1, "work.A");
    assert_eq!(f.call(CREATE, args.clone())["error"]["code"], "forbidden");
    let made = f.manage(CREATE, args.clone());
    let id = made["data"]["space_id"].clone();
    assert!(id.as_str().is_some_and(|s| s.starts_with("sp_")));
    assert_eq!(
        made,
        json!({"ok":true,"replayed":false,"data":{"space_id":id,"client_key":"work.A","name":"Shared name","kind":"work","state":"open","revision":1}})
    );
    assert_eq!(f.call(CREATE, args.clone())["error"]["code"], "forbidden");
    f.author.uid += 1;
    assert_eq!(
        f.manage(CREATE, args.clone())["error"]["code"],
        "result_unavailable"
    );
    f.author = peer();
    let mut retry = args.clone();
    retry["idempotency_key"] = json!(
        retry["idempotency_key"]
            .as_str()
            .context("key")?
            .to_ascii_uppercase()
    );
    assert_eq!(f.manage(CREATE, retry)["replayed"], true);
    let mut conflict = args.clone();
    conflict["name"] = json!("Another");
    assert_eq!(
        f.manage(CREATE, conflict.clone())["error"]["code"],
        "idempotency_mismatch"
    );
    conflict["idempotency_key"] = f.create_args(2, "work.A")["idempotency_key"].clone();
    assert_eq!(
        f.manage(CREATE, conflict)["error"]["code"],
        "client_key_conflict"
    );
    assert_eq!(f.provision(2, "work.A"), id);
    assert_ne!(f.provision(3, "work.B"), id);
    let mut other = Fixture::new()?;
    assert_eq!(
        other.manage(CREATE, args)["error"]["code"],
        "store_mismatch"
    );
    assert_ne!(other.provision(1, "work.A"), id);
    assert_eq!(
        f.call(ADD, f.batch(1, json!([task()])))["error"]["code"],
        "idempotency_mismatch"
    );
    let mut durable = f.create_args(4, "permanent");
    durable["kind"] = json!("durable");
    let permanent = f.manage(CREATE, durable)["data"]["space_id"].clone();
    for target in [permanent, f.caps["general_space_id"].clone()] {
        assert_eq!(
            f.manage(CLOSE, f.close_args(5, &target, 1))["error"]["code"],
            "forbidden"
        );
    }
    assert_eq!(f.counts()?, [0, 0, 0, 0, 4, 0]);
    Ok(())
}

/// Reject aliases, unknown keys, nulls and out-of-range values before opening.
#[test]
fn lifecycle_preflight_is_strict() -> Result<()> {
    let f = Fixture::new()?;
    for (method, base, key, values) in [
        (
            CREATE,
            f.create_args(1, "a"),
            "name",
            vec![
                json!("  "),
                json!("ab\nc"),
                json!("💡".repeat(121)),
                json!(null),
            ],
        ),
        (
            CREATE,
            f.create_args(1, "a"),
            "kind",
            vec![json!("general"), json!(1)],
        ),
        (
            CREATE,
            f.create_args(1, "a"),
            "client_key",
            vec![json!("general"), json!("x y"), json!("x".repeat(65))],
        ),
        (
            CREATE,
            f.create_args(1, "a"),
            "can_manage_spaces",
            vec![json!(true)],
        ),
        (
            CREATE,
            f.create_args(1, "a"),
            "idempotency_key",
            vec![json!("1234")],
        ),
        (
            CLOSE,
            f.close_args(1, &json!("sp"), 1),
            "expect_revision",
            vec![json!(0), json!(1.0)],
        ),
        (
            LIST,
            f.catalog(),
            "limit",
            vec![json!(0), json!(101), json!(null)],
        ),
        (LIST, f.catalog(), "state", vec![json!("all"), json!(null)]),
        (
            LIST,
            f.catalog(),
            "cursor",
            vec![json!(""), json!("ä"), json!("x".repeat(2049))],
        ),
        (GET, f.get(1), "include_closed", vec![json!(null), json!(1)]),
    ] {
        for value in values {
            let mut args = base.clone();
            args[key] = value;
            assert!(
                validate_arguments(method, &args).is_err(),
                "{method} {args}"
            );
        }
    }
    for (method, args) in [
        (CREATE, f.close_args(1, &json!("sp"), 1)),
        (CLOSE, f.create_args(1, "a")),
    ] {
        assert!(validate_arguments(method, &args).is_err());
    }
    let mut valid = f.create_args(1, &"a".repeat(64));
    valid["name"] = json!("💡".repeat(120));
    assert!(validate_arguments(CREATE, &valid).is_ok());
    Ok(())
}

/// Pagination keeps its upper slot, original filters, peer and generation across opens.
#[test]
fn catalog_cursor_binds_actor_time_filters_and_generation() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = f.provision(1, "a");
    let b = f.provision(2, "b");
    let mut args = f.catalog();
    args["limit"] = json!(1);
    let first = f.call(LIST, args.clone());
    let general = &first["data"]["items"][0];
    assert_eq!(general["space_id"], f.caps["general_space_id"]);
    assert_eq!(general["client_key"], "general");
    assert_eq!(general["name"], "General");
    assert_eq!(first["data"]["truncated"], true);
    args["cursor"] = first["data"]["next_cursor"].clone();
    let token = args["cursor"].as_str().context("cursor")?;
    assert!(token.is_ascii() && token.len() <= 2048);
    f.provision(3, "c");
    f.db = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let mut bad = args.clone();
    bad["kind"] = json!("work");
    assert_eq!(f.call(LIST, bad)["error"]["code"], "invalid_arguments");
    let mut corrupt = args.clone();
    corrupt["cursor"] = json!(format!("{token}0"));
    assert_eq!(f.call(LIST, corrupt)["error"]["code"], "invalid_arguments");
    f.author.uid += 1;
    assert_eq!(
        f.call(LIST, args.clone())["error"]["code"],
        "invalid_arguments"
    );
    f.author = peer();
    let expired = execute(
        &mut f.db,
        &Context {
            now: NOW + 3_600_000,
            ..context(&f.redactor, &f.limits)
        },
        &f.author,
        LIST,
        args.clone(),
    );
    assert_eq!(json!(expired)["error"]["code"], "stale_cursor");
    let second = f.call(LIST, args.clone());
    assert_eq!(second["data"]["items"][0]["space_id"], a);
    args["cursor"] = second["data"]["next_cursor"].clone();
    let last = f.call(LIST, args.clone());
    assert_eq!(last["data"]["items"][0]["space_id"], b);
    assert_eq!(last["data"]["truncated"], false);
    assert_eq!(last["data"]["next_cursor"], Value::Null);
    let mut filtered = f.catalog();
    filtered["client_key"] = json!("general");
    assert_eq!(f.call(LIST, filtered)["data"]["items"], json!([general]));
    let rotated = rotate_store_id(&mut f.db)?;
    assert_eq!(
        f.call(LIST, args.clone())["error"]["code"],
        "store_mismatch"
    );
    args["store_id"] = json!(rotated);
    assert_eq!(f.call(LIST, args)["error"]["code"], "invalid_arguments");
    Ok(())
}

/// Closed records remain readable by explicit selection. Replay restores the
/// original operation result even after restart, edits and irreversible closure.
#[test]
fn close_checks_all_unfinished_tasks_and_replays_original_results() -> Result<()> {
    let mut f = Fixture::new()?;
    let create = f.create_args(1, "a");
    let original = f.manage(CREATE, create.clone());
    let id = original["data"]["space_id"].clone();
    let close = f.close_args(2, &id, 1);
    assert_eq!(f.call(CLOSE, close.clone())["error"]["code"], "forbidden");
    let add=f.scoped(3,&id,json!([task(),{"key":"t2","note":{"category":"task","title":"Later","body":"Backlog","fields":{"status":"backlog"}}}]));
    let added = f.call(ADD, add.clone());
    assert_eq!(added["data"]["items"][1]["note_id"], "note-2");
    let refused = f.manage(CLOSE, close.clone());
    assert_eq!(
        refused["error"],
        json!({"code":"open_tasks","retryable":false,"details":{"count":2}})
    );
    let patch = f.scoped(
        4,
        &id,
        json!([
            {"key":"t1","note_id":"note-1","expect_revision":1,"fields":{"status":"done"}},
            {"key":"t2","note_id":"note-2","expect_revision":1,"fields":{"status":"cancelled"}}
        ]),
    );
    let updated = f.call(UPDATE, patch.clone());
    assert_eq!(updated["data"]["items"][0]["revision"], 2);
    let closed = f.manage(CLOSE, close.clone());
    assert_eq!(closed["data"]["revision"], 2);
    assert_eq!(closed["data"]["state"], "closed");
    assert_eq!(
        f.manage(CLOSE, f.close_args(5, &id, 1))["error"]["code"],
        "revision_conflict"
    );
    assert_eq!(
        f.manage(CLOSE, f.close_args(5, &id, 2))["data"],
        closed["data"]
    );
    assert_eq!(
        f.manage(CREATE, f.create_args(6, "a"))["data"],
        closed["data"]
    );
    f.db = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    for (method, args, result) in [
        (CREATE, create, original),
        (ADD, add, added),
        (UPDATE, patch.clone(), updated),
        (CLOSE, close, closed),
    ] {
        let retry = f.manage(method, args);
        assert_eq!(retry["replayed"], true);
        assert_eq!(retry["data"], result["data"]);
    }
    let before = f.counts()?;
    let mut fresh = patch;
    fresh["idempotency_key"] = json!(KEY);
    assert_eq!(f.call(UPDATE, fresh)["error"]["code"], "space_closed");
    assert_eq!(
        f.call(ADD, f.scoped(7, &id, json!([task()])))["error"]["code"],
        "space_closed"
    );
    let mut get = f.get(1);
    get["space_id"] = id;
    assert_eq!(f.call(GET, get.clone())["error"]["code"], "space_closed");
    get["include_closed"] = json!(true);
    assert_eq!(f.call(GET, get.clone())["data"]["fields"]["status"], "done");
    get["revision"] = json!(1);
    assert_eq!(f.call(GET, get)["data"]["fields"]["status"], "open");
    let mut filter = f.catalog();
    filter["state"] = json!("closed");
    filter["kind"] = json!("work");
    assert_eq!(
        f.call(LIST, filter)["data"]["items"]
            .as_array()
            .context("closed")?
            .len(),
        1
    );
    assert_eq!(before, f.counts()?);
    Ok(())
}

/// A receipt failure or a quota failure must leave no new space or closure.
#[test]
fn management_is_metered_and_rolls_back_with_receipts() -> Result<()> {
    let mut f = Fixture::new()?;
    let create = f.create_args(1, "a");
    let fail = "CREATE TEMP TRIGGER fail_space BEFORE INSERT ON note_write_receipts BEGIN SELECT RAISE(ABORT,'offline'); END";
    f.db.execute_batch(fail)?;
    assert_eq!(
        f.manage(CREATE, create.clone())["error"]["code"],
        "unavailable"
    );
    assert_eq!(f.counts()?, [0; 6]);
    assert_eq!(catalog::remaining(&f.db).ok(), Some(1024));
    f.db.execute_batch("DROP TRIGGER fail_space")?;
    f.limits.mutations_per_hour = 1;
    let id = f.provision(1, "a");
    assert_eq!(f.manage(CREATE, create)["replayed"], true);
    let close = f.close_args(3, &id, 1);
    for (method, args) in [(CREATE, f.create_args(2, "a")), (CLOSE, close.clone())] {
        assert_eq!(f.manage(method, args)["error"]["code"], "quota_exceeded");
    }
    f.limits.mutations_per_hour = 2;
    f.db.execute_batch(fail)?;
    assert_eq!(
        f.manage(CLOSE, close.clone())["error"]["code"],
        "unavailable"
    );
    assert_eq!(catalog::remaining(&f.db).ok(), Some(1023));
    f.db.execute_batch("DROP TRIGGER fail_space")?;
    assert_eq!(f.manage(CLOSE, close.clone())["replayed"], false);
    assert_eq!(f.manage(CLOSE, close)["replayed"], true);
    assert_eq!(catalog::remaining(&f.db).ok(), Some(1024));
    assert_eq!(write::hourly_usage(&f.db, &f.author, NOW)?.mutations, 2);
    assert_eq!(f.counts()?, [0, 0, 0, 0, 2, 0]);
    Ok(())
}

/// Closed work and General leave capacity for new assignments. Existing client
/// keys can still resolve when an allocation would exceed the open-space bound.
#[test]
fn capacity_counts_only_open_managed_spaces() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = f.provision(1, "a");
    f.db.execute_batch(
        "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM seq WHERE x<1023)
        INSERT INTO note_spaces(space_id,client_key,kind,name)
        SELECT 'sp_'||x,'test'||x,'durable','Existing' FROM seq",
    )?;
    let caps = json!({"workspace":"demo"});
    assert_eq!(
        f.call(CAPABILITIES, caps.clone())["data"]["open_spaces_remaining"],
        0
    );
    assert_eq!(f.provision(2, "a"), id);
    assert_eq!(
        f.manage(CREATE, f.create_args(3, "b"))["error"]["code"],
        "quota_exceeded"
    );
    assert_eq!(f.manage(CLOSE, f.close_args(4, &id, 1))["ok"], true);
    assert_eq!(
        f.call(CAPABILITIES, caps)["data"]["open_spaces_remaining"],
        1
    );
    assert_ne!(f.provision(3, "b"), id);
    Ok(())
}

/// Two writers can commit either the first task or the closure, never both.
#[test]
fn adding_a_task_races_atomic_close() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = f.provision(1, "race");
    let mut other = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let barrier = Arc::new(Barrier::new(2));
    let ready = barrier.clone();
    let add = f.scoped(2, &id, json!([task()]));
    let redactor = Redactor::with_key(None)?;
    let writer = std::thread::spawn(move || {
        ready.wait();
        execute(
            &mut other,
            &context(&redactor, &Limits::default()),
            &peer(),
            ADD,
            add,
        )
    });
    barrier.wait();
    let close = f.manage(CLOSE, f.close_args(3, &id, 1));
    let add = json!(
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("task writer panicked"))?
    );
    if close["ok"] == true {
        assert_eq!(add["error"]["code"], "space_closed");
        assert_eq!(f.counts()?, [0, 0, 0, 0, 2, 0]);
    } else {
        assert_eq!(close["error"]["code"], "open_tasks");
        assert_eq!(add["ok"], true);
        assert_eq!(f.counts()?, [1, 1, 1, 1, 2, 1]);
    }
    Ok(())
}

/// Dedupe and revisions are local. Tracker IDs remain workspace-wide and errors
/// cannot identify a conflicting holder in an unselected space.
#[test]
fn scoped_writes_are_atomic_and_never_redirect_to_general() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = f.provision(1, "a");
    let b = f.provision(2, "b");
    let mut first = f.scoped(3, &a, json!([task()]));
    first["items"][0]["note"]["external_id"] = json!("ABC-1");
    let response = execute(
        &mut f.db,
        &context(&f.redactor, &f.limits),
        &f.author,
        ADD,
        first,
    );
    assert!(response.ok() && !response.changed());
    let mut same = f.scoped(4, &b, json!([task()]));
    same["items"][0]["on_duplicate"] = json!("return_existing");
    let added = f.call(ADD, same.clone());
    assert_eq!(added["data"]["items"][0]["note_id"], "note-2");
    assert_eq!(added["data"]["items"][0]["deduplicated"], false);
    same["idempotency_key"] = json!(KEY);
    assert_eq!(f.call(ADD, same)["data"]["items"][0]["deduplicated"], true);
    let mut twin = f.scoped(5, &b, json!([task()]));
    assert_eq!(
        f.call(ADD, twin.clone())["error"]["details"]["note_id"],
        "note-2"
    );
    twin["items"][0]["on_duplicate"] = json!("create");
    assert_eq!(f.call(ADD, twin)["data"]["items"][0]["note_id"], "note-3");
    let before = f.counts()?;
    let mut get = f.get(1);
    for space in [&b, &f.caps["general_space_id"].clone()] {
        get["space_id"] = space.clone();
        assert_eq!(f.call(GET, get.clone())["error"]["code"], "not_found");
        get["revision"] = json!(1);
        assert_eq!(f.call(GET, get.clone())["error"]["code"], "not_found");
    }
    let patch = f.scoped(
        6,
        &b,
        json!([
            {"key":"t2","note_id":"note-2","expect_revision":1,"title":"Changed"},
            {"key":"t1","note_id":"note-1","expect_revision":99,"title":"Foreign"}
        ]),
    );
    assert_eq!(
        f.call(UPDATE, patch)["error"],
        json!({"code":"not_found","retryable":false,"details":{"item_key":"t1"}})
    );
    assert_eq!(
        write::snapshot_in(&f.db, 2, 3)?
            .context("original")?
            .revision,
        1
    );
    let mut child = f.scoped(6, &b, json!([task()]));
    child["items"][0]["note"]["title"] = json!("Child");
    child["items"][0]["note"]["fields"] = json!({"parent":"note-1"});
    assert_eq!(
        f.call(ADD, child.clone())["error"]["code"],
        "invalid_arguments"
    );
    child["items"][0]["note"]["fields"] = json!({"parent":"note-2"});
    child["items"][0]["note"]["external_id"] = json!("abc-1");
    assert_eq!(
        f.call(ADD, child.clone())["error"],
        json!({"code":"external_id_conflict","retryable":false,"details":{"item_key":"t1"}})
    );
    assert_eq!(f.counts()?, before);
    child["items"][0]["note"]["external_id"] = json!("ABC-2");
    assert_eq!(f.call(ADD, child)["ok"], true);
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM notes WHERE space_slot=1 OR seq<>projected_seq",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}

/// A guessed ID, a stale journal reference and a reanchor action all have the
/// same scope boundary. A legacy add can still use identical work-space text.
#[test]
fn legacy_journal_references_and_vacuum_are_general_only() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = f.provision(1, "a");
    assert_eq!(f.call(ADD, f.scoped(2, &id, json!([task()])))["ok"], true);
    let (batch, entry): (String, i64) = f.db.query_row(
        "SELECT batch_id,id FROM note_journal WHERE note_id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let before = f.counts()?;
    let ctx = context(&f.redactor, &f.limits);
    let draft = Draft {
        category: "task".into(),
        title: "Check source".into(),
        body: "Review original data.".into(),
        ..Default::default()
    };
    let tx = write::begin(&mut f.db)?;
    assert!(
        write::update(
            &tx,
            &ctx,
            &f.author,
            1,
            &Change {
                title: Some("wrong".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(write::forget(&tx, &ctx, &f.author, 1, "wrong").is_err());
    assert!(write::supersede(&tx, &ctx, &f.author, 1, &draft, None).is_err());
    assert!(write::resolve_target(&ctx, &tx, "note-1").is_err());
    assert!(write::undo(&tx, &f.author, &UndoTarget::Batch(batch), NOW).is_err());
    assert!(write::undo(&tx, &f.author, &UndoTarget::Journal(entry), NOW).is_err());
    let mut child = draft.clone();
    child.fields.insert("parent".into(), json!("note-1"));
    assert!(write::add(&tx, &ctx, &f.author, &child).is_err());
    tx.rollback()?;
    assert_eq!(before, f.counts()?);
    assert!(vacuum::work(&f.db, &f.limits.vacuum, NOW)?.is_empty());
    let tx = write::begin(&mut f.db)?;
    assert_eq!(write::add(&tx, &ctx, &f.author, &draft)?.id, 2);
    assert!(notes::curate::merge(&tx, &ctx, &f.author, 2, &[1], ("t", "b"), "merge").is_err());
    tx.commit()?;
    let plan = vacuum::plan(&f.db, &f.limits.vacuum, ("demo", "/demo"), NOW, true, true)?;
    let batch = plan.batch_id.context("vacuum")?;
    let admitted = vacuum::admit(&f.db, &batch, NOW)?;
    for action in [
        Action::Update(1),
        Action::Supersede(1),
        Action::Triage {
            id: 1,
            action: "reanchor",
        },
        Action::Merge {
            survivor: 2,
            ids: &[1],
        },
    ] {
        assert!(vacuum::check(&f.db, &admitted, action, NOW).is_err());
    }
    vacuum::check(&f.db, &admitted, Action::Update(2), NOW)?;
    f.db.execute(
        "INSERT INTO note_links(note_id,kind,target_type,target) VALUES(2,'see','note','note-1')",
        [],
    )?;
    assert!(
        write::snapshot(&f.db, 2)?
            .context("general")?
            .links
            .is_empty()
    );
    let tx = write::begin(&mut f.db)?;
    write::update(
        &tx,
        &ctx,
        &f.author,
        2,
        &Change {
            title: Some("Updated".into()),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM note_links WHERE note_id=2", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        write::snapshot_in(&f.db, 1, 2)?.context("work")?.revision,
        1
    );
    // The journal must reject a foreign integer and noncanonical values before
    // SQLite can coerce a numeric string to a foreign or local ID.
    for parent in [
        json!(1),
        json!("1"),
        json!("2"),
        json!(0),
        json!(1.5),
        json!(false),
        Value::Null,
    ] {
        let tx = write::begin(&mut f.db)?;
        let entry: i64 = tx.query_row(
            "UPDATE note_journal SET before=json_set(before,'$.fields.parent',json(?))
               WHERE note_id=2 AND op='update' RETURNING id",
            [parent.to_string()],
            |r| r.get(0),
        )?;
        let result = write::undo(&tx, &f.author, &UndoTarget::Journal(entry), NOW);
        if parent.is_null() {
            assert_eq!(result?.restored, [2]);
        } else {
            let error = result.err().context("unexpected journal restore")?;
            assert_eq!(
                error
                    .downcast_ref::<NoteError>()
                    .context("restore error")?
                    .code,
                "note_conflict"
            );
        }
        tx.rollback()?;
    }
    Ok(())
}

/// Validate embedded document references in the writing space on both add and patch.
#[test]
fn scoped_document_mentions_require_a_local_target() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = f.provision(1, "a");
    assert_eq!(f.call(ADD, f.batch(2, json!([task()])))["ok"], true);
    assert_eq!(f.call(ADD, f.scoped(3, &id, json!([task()])))["ok"], true);
    let mut doc = f.scoped(
        4,
        &id,
        json!([{"key":"d","note":{"category":"document","title":"Plan",
            "body":"See [task](mem:note-1).","fields":{"doc_kind":"plan","summary":"Plan"}}}]),
    );
    let before = f.counts()?;
    assert_eq!(f.call(ADD, doc.clone())["ok"], false);
    assert_eq!(before, f.counts()?);
    doc["items"][0]["note"]["body"] = json!("See [task](mem:note-2).");
    assert_eq!(f.call(ADD, doc)["data"]["items"][0]["note_id"], "note-3");
    let before = f.counts()?;
    let patch=f.scoped(5,&id,json!([{"key":"d","note_id":"note-3","expect_revision":1,"body":"See [task](mem:note-1)."}]));
    assert_eq!(f.call(UPDATE, patch)["ok"], false);
    assert_eq!(f.counts()?, before);
    assert_eq!(
        write::snapshot_in(&f.db, 3, 2)?.context("draft")?.links[0].target,
        "note-2"
    );
    Ok(())
}
