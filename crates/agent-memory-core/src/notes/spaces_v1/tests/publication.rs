//! Offline publication, evidence branching, quota and replay checks on private WAL stores.

use super::*;

impl Fixture {
    /// Seed independent facts in two work spaces. Neither may enter General implicitly.
    fn sources(&mut self) -> (Value, Value) {
        let a = self.provision(1, "a");
        let b = self.provision(2, "b");
        for (n, id) in [(3, &a), (4, &b)] {
            let item = json!({"key":"draft","note":{"category":"fact","title":"Draft","body":"Private discussion."}});
            assert_eq!(
                self.call(ADD, self.scoped(n, id, json!([item])))["ok"],
                true
            );
        }
        (a, b)
    }

    /// Build an explicit conclusion, with no inherited text or author hints.
    fn publish(&self, n: u32, space: &Value, source: i64) -> Value {
        json!({"workspace":"demo","store_id":self.caps["store_id"],
            "idempotency_key":format!("aaaaaaaa-0000-4000-8000-{n:012}"),
            "source":{"space_id":space,"note_id":format!("note-{source}"),"expect_revision":1},
            "target_space_id":self.caps["general_space_id"],
            "content":{"category":"fact","title":"Conclusion","body":"Explicit finding."}})
    }

    /// Pin an existing publication rather than implicitly creating a copy.
    fn attach(&self, n: u32, space: &Value, source: i64, target: i64, revision: i64) -> Value {
        let mut args = self.publish(n, space, source);
        args["on_duplicate"] = json!("return_existing");
        args["target_note_id"] = json!(format!("note-{target}"));
        args["expect_target_revision"] = json!(revision);
        args
    }

    /// Build a withdrawal of exactly one revision.
    pub(super) fn withdraw(&self, n: u32, id: i64, revision: i64) -> Value {
        let mut args = self.get(id);
        args["idempotency_key"] = json!(format!("aaaaaaaa-0000-4000-8000-{n:012}"));
        args["expect_revision"] = json!(revision);
        args
    }

    /// Exercise server-side authorization and projection signaling independently.
    fn mutation(&mut self, method: &str, args: Value, owner: bool, projection: bool) -> Value {
        let response = execute_with_access(
            &mut self.db,
            &context(&self.redactor, &self.limits),
            &self.author,
            owner,
            method,
            args,
        );
        assert!(response.ok(), "{response:?}");
        assert_eq!(response.changed(), projection);
        json!(response)
    }

    /// Locate a specific committed journal to exercise legacy undo on General.
    fn journal_batch(&self, id: i64, op: &str) -> Result<String> {
        Ok(self.db.query_row(
            "SELECT batch_id FROM note_journal WHERE note_id=? AND op=? ORDER BY id DESC LIMIT 1",
            params![id, op],
            |r| r.get(0),
        )?)
    }
}

/// Conditional pins, typed booleans and exact content have identical preflight
/// and execution behavior before any receipt or journal can be reserved.
#[test]
fn publication_preflight_is_strict() -> Result<()> {
    let mut f = Fixture::new()?;
    let add = f.publish(1, &json!("sp"), 1);
    let mut requests = vec![];
    for (field, bad) in [
        ("source", json!(["sp", "note-1", 1])),
        ("content", json!(["fact", "Test", "Body"])),
        ("verified", json!(1)),
        ("include_closed", Value::Null),
        ("on_duplicate", json!("return_existing")),
        ("on_duplicate", json!({"create":null})),
        ("target_note_id", json!("note-71")),
        ("expect_target_revision", json!(1)),
        ("idempotency_key", json!("x")),
        ("client_attribution", json!("owner")),
    ] {
        let mut args = add.clone();
        args[field] = bad;
        requests.push((PUBLISH, args));
    }
    let mut wrong = add.clone();
    wrong["source"]["revision"] = json!(1);
    requests.push((PUBLISH, wrong));
    let mut attached = f.attach(2, &json!("sp"), 1, 2, 1);
    attached["expect_target_revision"] = json!(0);
    requests.push((PUBLISH, attached));
    let mut withdrawn = f.withdraw(3, 1, 1);
    withdrawn["include_closed"] = json!(true);
    requests.push((WITHDRAW, withdrawn));
    for selection in [
        Value::Null,
        json!([]),
        json!(["x", "x"]),
        json!([f.caps["general_space_id"]]),
        json!(["a", "b", "c", "d", "e", "f", "g", "h"]),
    ] {
        let mut args = f.get(1);
        args["source_spaces"] = selection;
        requests.push((GET, args));
    }
    for (method, args) in requests {
        assert!(validate_arguments(method, &args).is_err(), "{args}");
        assert_eq!(f.call(method, args)["error"]["code"], "invalid_arguments");
    }
    assert_eq!(f.counts()?, [0; 6]);
    Ok(())
}

/// A trusted grant is required even on replay, independently of Run lineage.
/// Defaults hash identically and neither closure nor restart reexecutes a receipt.
#[test]
fn publication_authority_receipts_and_closure() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    let mut verified = f.publish(5, &a, 1);
    verified["verified"] = json!(true);
    f.author.verified = true;
    assert_eq!(
        f.call(PUBLISH, verified.clone())["error"]["code"],
        "forbidden"
    );
    f.author.verified = false;
    let result = f.mutation(PUBLISH, verified.clone(), true, true);
    assert_eq!(
        result,
        json!({"ok":true,"replayed":false,
        "data":{"space_id":f.caps["general_space_id"],"note_id":"note-3","revision":1,"deduplicated":false,
        "published_from":[{"space_id":a,"note_id":"note-1","revision":1}]}})
    );
    let copy = write::snapshot(&f.db, 3)?.context("copy")?;
    assert_eq!(copy.state, "active");
    assert!(!copy.author.verified && copy.confirmed_at.is_none());
    assert_eq!(copy.body, "Explicit finding.");
    assert_eq!(
        f.call(PUBLISH, verified.clone())["error"]["code"],
        "forbidden"
    );
    let mut changed = verified.clone();
    changed["verified"] = json!(false);
    assert_eq!(
        f.call(PUBLISH, changed)["error"]["code"],
        "idempotency_mismatch"
    );
    let mut wrong_target = f.publish(6, &a, 1);
    wrong_target["target_space_id"] = b.clone();
    assert_eq!(
        f.call(PUBLISH, wrong_target.clone())["error"]["code"],
        "invalid_selection"
    );
    assert_eq!(f.manage(CLOSE, f.close_args(7, &b, 1))["ok"], true);
    assert_eq!(
        f.call(PUBLISH, wrong_target)["error"]["code"],
        "space_closed"
    );
    assert_eq!(f.manage(CLOSE, f.close_args(8, &a, 1))["ok"], true);
    let mut closed = f.publish(9, &a, 1);
    assert_eq!(
        f.call(PUBLISH, closed.clone())["error"]["code"],
        "space_closed"
    );
    closed["include_closed"] = json!(true);
    closed["on_duplicate"] = json!("create");
    let second = f.mutation(PUBLISH, closed.clone(), false, true);
    assert_eq!(second["data"]["note_id"], "note-4");
    assert_eq!(
        f.head(4, 1, "unverified")["data"]["body"],
        "Explicit finding."
    );
    let mut read = f.get(4);
    read["source_spaces"] = json!([a]);
    assert_eq!(f.call(GET, read.clone())["error"]["code"], "space_closed");
    read["include_closed"] = json!(true);
    assert_eq!(
        f.call(GET, read)["data"]["published_from"][0]["note_id"],
        "note-1"
    );
    f.db = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let before = f.counts()?;
    f.limits.mutations_per_hour = 0;
    f.author.uid += 1;
    assert_eq!(
        f.call(PUBLISH, closed.clone())["error"]["code"],
        "result_unavailable"
    );
    f.author = peer();
    verified["include_closed"] = json!(false);
    verified["on_duplicate"] = json!("reject");
    verified["content"]["fields"] = json!({});
    let replay = f.mutation(PUBLISH, verified, true, false);
    assert_eq!(replay["data"], result["data"]);
    assert_eq!(replay["replayed"], true);
    assert_eq!(f.call(PUBLISH, closed)["replayed"], true);
    assert_eq!(before, f.counts()?);
    Ok(())
}

/// Both direct sources survive in history, but an edit after undo must inherit
/// only the restored branch. A historical receipt can never reattach an edge.
#[test]
fn attachment_branch_replay_and_recheck() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    let first = f.publish(5, &a, 1);
    let created = f.mutation(PUBLISH, first.clone(), false, true);
    assert_eq!(created["data"]["note_id"], "note-3");
    let second = f.attach(6, &b, 2, 3, 1);
    let attached = f.mutation(PUBLISH, second.clone(), false, true);
    assert_eq!(attached["data"]["revision"], 2);
    assert_eq!(attached["data"]["deduplicated"], true);
    assert_eq!(
        attached["data"]["published_from"],
        json!([{"space_id":b,"note_id":"note-2","revision":1}])
    );
    assert_eq!(
        f.call(GET, f.get(3))["data"]["published_from"],
        json!([{"outside_selection":true}])
    );
    let mut get = f.get(3);
    get["source_spaces"] = json!([a, b]);
    let both = f.call(GET, get.clone())["data"]["published_from"].clone();
    assert_eq!(
        both,
        json!([
            {"space_id":a,"note_id":"note-1","revision":1,"target_revision":1,"needs_recheck":false},
            {"space_id":b,"note_id":"note-2","revision":1,"target_revision":2,"needs_recheck":false}
        ])
    );
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM note_publications WHERE publisher_uid=1001 AND note_id=3",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        3
    );
    let metered = write::hourly_usage(&f.db, &f.author, NOW)?.mutations;
    let no_op = f.attach(7, &b, 2, 3, 2);
    assert_eq!(
        f.mutation(PUBLISH, no_op.clone(), false, false)["data"]["revision"],
        2
    );
    assert_eq!(f.call(PUBLISH, no_op)["replayed"], true);
    assert_eq!(
        write::hourly_usage(&f.db, &f.author, NOW)?.mutations,
        metered + 1
    );
    assert_eq!(
        f.call(PUBLISH, f.attach(8, &a, 1, 3, 1))["error"]["code"],
        "revision_conflict"
    );
    f.undo(f.journal_batch(3, "publish")?)?;
    assert_eq!(
        f.call(GET, get.clone())["data"]["published_from"],
        json!([both[0]])
    );
    assert_eq!(f.call(PUBLISH, second.clone())["data"], attached["data"]);
    let edit = f.batch(
        9,
        json!([{"key":"update","note_id":"note-3","expect_revision":1,"body":"Reworded"}]),
    );
    assert_eq!(f.call(UPDATE, edit)["data"]["items"][0]["revision"], 3);
    let edited = f.call(GET, get.clone());
    assert_eq!(
        edited["data"]["published_from"]
            .as_array()
            .context("pins")?
            .len(),
        1
    );
    assert_eq!(edited["data"]["published_from"][0]["needs_recheck"], true);
    assert_eq!(edited["data"]["published_from"][0]["target_revision"], 1);
    get["revision"] = json!(2);
    assert_eq!(f.call(GET, get)["data"]["published_from"], both);
    f.undo(f.journal_batch(3, "update")?)?;
    assert_eq!(
        f.mutation(PUBLISH, f.attach(10, &b, 2, 3, 1), false, true)["data"]["revision"],
        4
    );
    assert_eq!(f.call(PUBLISH, second)["data"], attached["data"]);
    assert_eq!(f.call(PUBLISH, first)["data"], created["data"]);
    Ok(())
}

/// Withdrawal preserves the original claim and reservations. Disposal alone
/// frees capacity, after which the previously refused operation can commit.
#[test]
fn withdrawal_reserves_quota_and_external_id_until_disposal() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    let mut intent = f.publish(5, &a, 1);
    intent["content"]["external_id"] = json!("KEY-17");
    let made = f.mutation(PUBLISH, intent.clone(), false, true);
    f.limits.max_live = 3;
    let withdraw = f.withdraw(6, 3, 1);
    let response = f.mutation(WITHDRAW, withdraw.clone(), false, true);
    assert_eq!(
        response,
        json!({"ok":true,"replayed":false,
        "data":{"space_id":f.caps["general_space_id"],"note_id":"note-3","revision":2,"current_state":"withdrawn"}})
    );
    assert_eq!(write::live_note_count(&f.db)?, 3);
    let snap = write::snapshot(&f.db, 3)?.context("withdrawn")?;
    assert_eq!(snap.state, "forgotten");
    assert!(snap.withdrawn);
    let mut get = f.get(3);
    get["source_spaces"] = json!([a]);
    let latest = f.call(GET, get.clone());
    get["revision"] = json!(1);
    let old = f.call(GET, get);
    assert_eq!(old["data"]["current_state"], "withdrawn");
    assert_eq!(
        latest["data"]["published_from"],
        old["data"]["published_from"]
    );
    assert_eq!(latest["data"]["revision"], 2);
    assert_eq!(old["data"]["body"], "Explicit finding.");
    let before = f.counts()?;
    assert_eq!(
        f.call(WITHDRAW, f.withdraw(7, 3, 2))["error"]["code"],
        "not_found"
    );
    let update = f.batch(
        7,
        json!([{"key":"x","note_id":"note-3","expect_revision":2,"title":"Reactivate"}]),
    );
    assert_eq!(f.call(UPDATE, update)["error"]["code"], "not_found");
    let mut retry = f.publish(8, &b, 2);
    retry["content"]["external_id"] = json!("key-17");
    assert_eq!(
        f.call(PUBLISH, retry.clone())["error"]["code"],
        "external_id_conflict"
    );
    let mut full = f.publish(9, &b, 2);
    full["content"]["title"] = json!("Another");
    assert_eq!(
        f.call(PUBLISH, full.clone())["error"]["code"],
        "quota_exceeded"
    );
    assert_eq!(before, f.counts()?);
    assert_eq!(f.call(PUBLISH, intent)["data"], made["data"]);
    f.undo(f.journal_batch(3, "withdraw")?)?;
    assert_eq!(f.head(3, 1, "unverified")["data"]["revision"], 1);
    assert_eq!(f.call(WITHDRAW, withdraw)["data"], response["data"]);
    assert_eq!(f.head(3, 1, "unverified")["data"]["revision"], 1);
    assert_eq!(
        f.call(WITHDRAW, f.withdraw(10, 3, 1))["data"]["revision"],
        3
    );
    let tx = write::begin(&mut f.db)?;
    let disposed = write::forget(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        3,
        "explicit disposal",
    )?;
    tx.commit()?;
    assert_eq!(write::live_note_count(&f.db)?, 2);
    assert!(!write::snapshot(&f.db, 3)?.context("disposed")?.withdrawn);
    f.undo(disposed.batch)?;
    assert_eq!(write::live_note_count(&f.db)?, 3);
    assert!(write::snapshot(&f.db, 3)?.context("restored")?.withdrawn);
    let tx = write::begin(&mut f.db)?;
    write::forget(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        3,
        "dispose",
    )?;
    tx.commit()?;
    assert_eq!(f.call(PUBLISH, full)["data"]["note_id"], "note-4");
    f.limits.max_live = 4;
    assert_eq!(f.call(PUBLISH, retry)["data"]["note_id"], "note-5");
    Ok(())
}

/// The final copy has direct evidence only. A changed ancestor is discoverable
/// through the pinned chain, even if an intermediate space is the only selection.
#[test]
fn pinned_ancestry_survives_edits_withdrawal_and_undo_add() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, _) = f.sources();
    let mut create = f.create_args(5, "durable");
    create["kind"] = json!("durable");
    let durable = f.manage(CREATE, create)["data"]["space_id"].clone();
    let mut middle = f.publish(6, &a, 1);
    middle["target_space_id"] = durable.clone();
    f.mutation(PUBLISH, middle.clone(), false, false);
    let mut same_space = f.publish(7, &durable, 3);
    same_space["target_space_id"] = durable.clone();
    assert_eq!(
        f.call(PUBLISH, same_space)["error"]["code"],
        "invalid_selection"
    );
    let general = f.publish(7, &durable, 3);
    let original = f.mutation(PUBLISH, general.clone(), false, true);
    let mut read = f.get(4);
    read["source_spaces"] = json!([durable]);
    let item = f.call(GET, read.clone());
    assert_eq!(
        item["data"]["published_from"],
        json!([{"space_id":durable,"note_id":"note-3","revision":1,"target_revision":1,"needs_recheck":false}])
    );
    assert!(!item.to_string().contains(a.as_str().context("source")?));
    let mut back = f.publish(11, &f.caps["general_space_id"], 4);
    back["target_space_id"] = durable.clone();
    back["content"]["title"] = json!("Derived");
    assert_eq!(f.call(PUBLISH, back)["data"]["note_id"], "note-5");
    let mut last = f.get(5);
    last["space_id"] = durable.clone();
    last["source_spaces"] = json!([f.caps["general_space_id"]]);
    assert_eq!(
        f.call(GET, last.clone())["data"]["published_from"][0]["needs_recheck"],
        false
    );
    f.undo(f.journal_batch(4, "add")?)?;
    let before = f.counts()?;
    assert_eq!(f.call(PUBLISH, general.clone())["replayed"], true);
    assert_eq!(f.counts()?, before);
    assert_eq!(
        f.call(GET, read.clone())["data"]["current_state"],
        "forgotten"
    );
    assert_eq!(
        f.call(GET, last.clone())["data"]["published_from"][0]["needs_recheck"],
        true
    );
    f.undo(f.journal_batch(4, "undo")?)?;
    assert_eq!(
        f.call(GET, last)["data"]["published_from"][0]["needs_recheck"],
        false
    );
    let edit = f.scoped(
        8,
        &a,
        json!([{"key":"edit","note_id":"note-1","expect_revision":1,"title":"Updated source"}]),
    );
    assert_eq!(f.call(UPDATE, edit)["ok"], true);
    assert_eq!(
        f.call(GET, read.clone())["data"]["published_from"][0]["needs_recheck"],
        true
    );
    let mut stale = f.publish(9, &a, 1);
    stale["target_space_id"] = durable.clone();
    assert_eq!(f.call(PUBLISH, stale)["error"]["code"], "revision_conflict");
    let mut withdraw = f.withdraw(10, 3, 1);
    withdraw["space_id"] = durable.clone();
    assert_eq!(
        f.mutation(WITHDRAW, withdraw, false, false)["data"]["current_state"],
        "withdrawn"
    );
    assert_eq!(
        f.call(GET, read.clone())["data"]["current_state"],
        "unverified"
    );
    assert_eq!(f.call(PUBLISH, middle)["replayed"], true);
    assert_eq!(f.call(PUBLISH, general)["data"], original["data"]);
    Ok(())
}

/// Pinning the wrong target or an ambiguous equal body cannot create or attach.
/// Source and target must both retain immutable history.
#[test]
fn publication_requires_unambiguous_equivalence_and_retained_history() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    let mut wrong_slot = f.publish(5, &b, 1);
    assert_eq!(
        f.call(PUBLISH, wrong_slot.clone())["error"]["code"],
        "not_found"
    );
    wrong_slot["source"]["space_id"] = a.clone();
    assert_eq!(f.call(PUBLISH, wrong_slot)["ok"], true);
    let mut attach = f.attach(6, &b, 2, 3, 1);
    let before = f.counts()?;
    attach["content"]["title"] = json!("No match");
    assert_eq!(
        f.call(PUBLISH, attach.clone())["error"]["code"],
        "duplicate"
    );
    attach["content"]["title"] = json!("Conclusion");
    attach["content"]["external_id"] = json!("Different");
    assert_eq!(
        f.call(PUBLISH, attach.clone())["error"]["code"],
        "duplicate"
    );
    assert_eq!(before, f.counts()?);
    let mut duplicate = f.publish(7, &b, 2);
    assert_eq!(
        f.call(PUBLISH, duplicate.clone())["error"]["code"],
        "duplicate"
    );
    duplicate["on_duplicate"] = json!("create");
    assert_eq!(f.call(PUBLISH, duplicate)["data"]["note_id"], "note-4");
    assert_eq!(
        f.call(PUBLISH, f.attach(8, &b, 2, 3, 1))["error"]["code"],
        "duplicate"
    );
    let general = f.batch(9, json!([task()]));
    assert_eq!(
        f.call(ADD, general)["data"]["items"][0]["note_id"],
        "note-5"
    );
    f.db.execute("UPDATE note_revisions SET revision=7 WHERE note_id=5", [])?;
    let before = f.counts()?;
    let mut target = f.attach(10, &b, 2, 5, 1);
    target["verified"] = json!(true);
    target["content"] = task()["note"].clone();
    let mut source = f.publish(11, &f.caps["general_space_id"], 5);
    let mut create = f.create_args(12, "other");
    create["kind"] = json!("durable");
    source["target_space_id"] = f.manage(CREATE, create)["data"]["space_id"].clone();
    for (method, args) in [
        (PUBLISH, source),
        (PUBLISH, target),
        (WITHDRAW, f.withdraw(13, 5, 1)),
    ] {
        assert_eq!(
            f.manage(method, args)["error"]["code"],
            "revision_unavailable"
        );
    }
    let mut expected = before;
    expected[4] += 1;
    assert_eq!(f.counts()?, expected);
    Ok(())
}

/// Simulated receipt failure rolls back the copy, edge, journal and closure
/// state. A later retry can still acquire the key for the original intent.
#[test]
fn publication_and_withdrawal_rollback_and_race_close() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    let intent = f.publish(5, &a, 1);
    let fail = "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON note_write_receipts BEGIN SELECT RAISE(ABORT,'offline'); END";
    let before = f.counts()?;
    f.db.execute_batch(fail)?;
    assert_eq!(
        f.call(PUBLISH, intent.clone())["error"]["code"],
        "unavailable"
    );
    assert_eq!(f.counts()?, before);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM note_publications", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    f.db.execute_batch("DROP TRIGGER fail_receipt")?;
    f.mutation(PUBLISH, intent, false, true);
    let before = f.counts()?;
    f.db.execute_batch(fail)?;
    for (method, args) in [
        (PUBLISH, f.attach(6, &b, 2, 3, 1)),
        (WITHDRAW, f.withdraw(7, 3, 1)),
    ] {
        assert_eq!(f.call(method, args)["error"]["code"], "unavailable");
        assert_eq!(f.counts()?, before);
        f.head(3, 1, "unverified");
    }
    f.db.execute_batch("DROP TRIGGER fail_receipt")?;
    let mut other = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let barrier = Arc::new(Barrier::new(2));
    let ready = barrier.clone();
    let args = f.attach(6, &b, 2, 3, 1);
    let redactor = Redactor::with_key(None)?;
    let writer = std::thread::spawn(move || {
        ready.wait();
        execute(
            &mut other,
            &context(&redactor, &Limits::default()),
            &peer(),
            PUBLISH,
            args,
        )
    });
    barrier.wait();
    let closed = f.manage(CLOSE, f.close_args(8, &b, 1));
    let published = json!(
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("publisher panicked"))?
    );
    assert_eq!(closed["ok"], true);
    if published["ok"] == true {
        f.head(3, 2, "unverified");
    } else {
        assert_eq!(published["error"]["code"], "space_closed");
        f.head(3, 1, "unverified");
    }
    Ok(())
}

/// Bound the direct set per revision. Section previews report truncation
/// independently of the complete point read, and a hidden set yields one stub.
#[test]
fn evidence_limit_applies_to_distinct_pins_only() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.adds_per_hour = 64;
    f.limits.mutations_per_hour = 100;
    let a = f.provision(1, "a");
    for (n, range) in [(2, 1..21), (3, 21..34)] {
        let items: Vec<_> = range
            .map(|i| {
                json!({"key":format!("s{i}"),"note":{
            "category":"fact","title":format!("Source {i}"),"body":"Evidence"}})
            })
            .collect();
        assert_eq!(f.call(ADD, f.scoped(n, &a, json!(items)))["ok"], true);
    }
    assert_eq!(
        f.call(PUBLISH, f.publish(4, &a, 1))["data"]["note_id"],
        "note-34"
    );
    for i in 2..=32 {
        let revision = i64::from(i);
        let args = f.attach(10 + i, &a, revision, 34, revision - 1);
        assert_eq!(f.call(PUBLISH, args)["data"]["revision"], revision);
    }
    let before = f.counts()?;
    assert_eq!(
        f.call(PUBLISH, f.attach(43, &a, 33, 34, 32))["error"]["code"],
        "quota_exceeded"
    );
    assert_eq!(f.counts()?, before);
    assert_eq!(
        f.call(PUBLISH, f.attach(44, &a, 32, 34, 32))["data"]["revision"],
        32
    );
    let mut read = f.get(34);
    assert_eq!(
        f.call(GET, read.clone())["data"]["published_from"],
        json!([{"outside_selection":true}])
    );
    read["source_spaces"] = json!([a]);
    let pins = f.call(GET, read)["data"]["published_from"].clone();
    assert_eq!(pins.as_array().context("pins")?.len(), 32);
    let (preview, truncated) =
        published_from(&f.db, 34, 32, &[1, 2], 2).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert!(truncated);
    assert_eq!(preview, vec![pins[0].clone(), pins[1].clone()]);
    Ok(())
}

/// Metadata-only attachment and duplicate ingestion retain General research
/// evidence. A subsequent merge marks the survivor's evidence as derived.
#[test]
fn general_metadata_and_merge_keep_the_correct_branch() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, b) = f.sources();
    assert_eq!(f.call(PUBLISH, f.publish(5, &a, 1))["ok"], true);
    f.db.execute(
        "INSERT INTO research_dependencies VALUES('demo',3,1,'uses_version','fixture')",
        [],
    )?;
    assert_eq!(
        f.call(PUBLISH, f.attach(6, &b, 2, 3, 1))["data"]["revision"],
        2
    );
    let mut another = f.publish(7, &b, 2);
    another["content"]["title"] = json!("Second target");
    assert_eq!(f.call(PUBLISH, another)["data"]["note_id"], "note-4");
    let ctx = context(&f.redactor, &f.limits);
    let tx = write::begin(&mut f.db)?;
    let duplicate = write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "fact".into(),
            title: "Conclusion".into(),
            body: "Explicit finding.".into(),
            labels: vec!["review".into()],
            ..Default::default()
        },
    )?;
    assert_eq!(duplicate.revision, 3);
    tx.commit()?;
    let mut get = f.get(3);
    get["source_spaces"] = json!([a, b]);
    let pins = f.call(GET, get.clone())["data"]["published_from"].clone();
    assert_eq!(pins[0]["needs_recheck"], false);
    assert_eq!(pins[1]["target_revision"], 2);
    let tx = write::begin(&mut f.db)?;
    let merged = notes::curate::merge(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        3,
        &[4],
        ("Combined", "Material edit."),
        "consolidated",
    )?;
    tx.commit()?;
    let changed = f.call(GET, get.clone());
    assert_eq!(changed["data"]["revision"], 4);
    assert_eq!(changed["data"]["published_from"][0]["needs_recheck"], true);
    assert_eq!(changed["data"]["published_from"][1]["needs_recheck"], true);
    let count: i64 = f.db.query_row(
        "SELECT count(*) FROM research_dependencies WHERE note_id=3 AND target='fixture'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(count, 4);
    f.undo(merged.batch)?;
    assert_eq!(f.call(GET, get)["data"]["published_from"], pins);
    Ok(())
}

/// A hidden source is cheaper to serialize than a visible pin. Reject a patch
/// that would fit only when the caller omitted the source selection.
#[test]
fn point_size_accounts_for_authorized_evidence_before_commit() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.body_max_bytes = 180_000;
    f.limits.field_max_bytes = 180_000;
    let (a, _) = f.sources();
    let mut publish = f.publish(5, &a, 1);
    publish["content"] = task()["note"].clone();
    publish["content"]["body"] = json!("x".repeat(130_000));
    assert_eq!(f.call(PUBLISH, publish)["ok"], true);
    let mut read = f.get(3);
    read["source_spaces"] = json!([a]);
    let mut worst = f.call(GET, read.clone())["data"].clone();
    worst["fields"]["assignee"] = json!("");
    worst["current_state"] = json!("superseded");
    worst["revision"] = json!(i64::MAX);
    let fits = MAX_NOTE_BYTES - serde_json::to_vec(&worst)?.len();
    let mut patch = f.batch(
        6,
        json!([{"key":"patch","note_id":"note-3","expect_revision":1,
        "fields":{"assignee":"y".repeat(fits+1)}}]),
    );
    let before = f.counts()?;
    assert_eq!(
        f.call(UPDATE, patch.clone())["error"]["code"],
        "note_too_large"
    );
    assert_eq!(f.counts()?, before);
    patch["items"][0]["fields"]["assignee"] = json!("y".repeat(fits));
    assert_eq!(f.call(UPDATE, patch)["ok"], true);
    assert_eq!(f.call(GET, read)["data"]["revision"], 2);
    Ok(())
}

/// Review and triage flag the same revision. A default, unverified conclusion
/// has no adverse reason, and undo must restore that distinction at every hop.
#[test]
fn review_and_triage_propagate_recheck_without_changing_revisions() -> Result<()> {
    use crate::notes::curate::{self, Review, Triage};
    for verified in [false, true] {
        let mut f = Fixture::new()?;
        let (a, _) = f.sources();
        let mut source = f.publish(5, &a, 1);
        source["verified"] = json!(verified);
        f.mutation(PUBLISH, source, verified, true);
        let general = f.caps["general_space_id"].clone();
        let mut reads = Vec::new();
        let mut previous = general;
        for (n, id) in [(6, 4), (8, 5)] {
            let mut create = f.create_args(n, &format!("durable-{n}"));
            create["kind"] = json!("durable");
            let space = f.manage(CREATE, create)["data"]["space_id"].clone();
            let mut next = f.publish(n + 1, &previous, id - 1);
            next["target_space_id"] = space.clone();
            f.mutation(PUBLISH, next, false, false);
            let mut read = f.get(id);
            read["space_id"] = space.clone();
            read["source_spaces"] = json!([previous]);
            reads.push(read);
            previous = space;
        }
        let check = |f: &mut Fixture, expected: bool| {
            for args in &reads {
                let data = f.call(GET, args.clone());
                assert_eq!(
                    data["data"]["published_from"][0]["needs_recheck"], expected,
                    "{data}"
                );
            }
        };
        check(&mut f, false);
        let tx = write::begin(&mut f.db)?;
        let ctx = context(&f.redactor, &f.limits);
        let result = if verified {
            curate::triage(
                &tx,
                &ctx,
                &f.author,
                3,
                Triage::MoveUnverified,
                "Evidence in doubt",
                (None, None),
            )?
        } else {
            curate::review(
                &tx,
                &ctx,
                &Author::cli(123),
                3,
                Review::Reject,
                &Default::default(),
                Some("Incorrect"),
            )?
        };
        tx.commit()?;
        assert_eq!(result.revision, 1);
        check(&mut f, true);
        f.undo(result.batch)?;
        check(&mut f, false);
    }
    Ok(())
}

/// Only finished work tasks can be withdrawn. Refusals reserve no keys, and
/// a successful withdrawal can still be replayed after the space closes.
#[test]
fn unfinished_work_tasks_cannot_be_withdrawn_to_bypass_close() -> Result<()> {
    let mut f = Fixture::new()?;
    let space = f.provision(1, "tasks");
    let items: Vec<_> = [
        "backlog",
        "open",
        "in_progress",
        "blocked",
        "done",
        "cancelled",
    ]
    .into_iter()
    .map(|status| {
        json!({"key":status,"note":{"category":"task","title":status,
            "body":"Work item","fields":{"status":status}}})
    })
    .collect();
    assert_eq!(f.call(ADD, f.scoped(2, &space, json!(items)))["ok"], true);
    let intent = |f: &Fixture, id: u32, revision: i64| {
        let mut args = f.withdraw(id + 2, i64::from(id), revision);
        args["space_id"] = space.clone();
        args
    };
    let before = f.counts()?;
    for id in 1..=4 {
        assert_eq!(
            f.call(WITHDRAW, intent(&f, id, 1))["error"],
            json!({"code":"open_tasks","retryable":false,"details":{"count":1}})
        );
    }
    assert_eq!(before, f.counts()?);
    for id in [5, 6] {
        assert_eq!(
            f.call(WITHDRAW, intent(&f, id, 1))["data"]["current_state"],
            "withdrawn"
        );
    }
    let close = f.close_args(9, &space, 1);
    assert_eq!(
        f.manage(CLOSE, close.clone())["error"]["details"]["count"],
        4
    );
    let updates: Vec<_> = (1..=4)
        .map(|id| {
            json!({"key":format!("t{id}"),"note_id":format!("note-{id}"),
         "expect_revision":1,"fields":{"status":"done"}})
        })
        .collect();
    assert_eq!(
        f.call(UPDATE, f.scoped(10, &space, json!(updates)))["ok"],
        true
    );
    assert_eq!(
        f.call(WITHDRAW, intent(&f, 1, 1))["error"]["code"],
        "revision_conflict"
    );
    let corrected = intent(&f, 1, 2);
    assert_eq!(f.call(WITHDRAW, corrected.clone())["data"]["revision"], 3);
    assert_eq!(f.manage(CLOSE, close)["data"]["state"], "closed");
    assert_eq!(f.call(WITHDRAW, corrected)["replayed"], true);
    assert_eq!(
        f.call(WITHDRAW, intent(&f, 2, 2))["error"]["code"],
        "space_closed"
    );
    Ok(())
}

/// An attachment can arrive after the vacuum was planned. Protect the current
/// branch in both roles of a merge, without permanently changing the legacy ID.
#[test]
fn preplanned_vacuum_preserves_tracker_on_a_newly_published_legacy_note() -> Result<()> {
    let mut f = Fixture::new()?;
    let (a, _) = f.sources();
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    for (title, status, tracker) in [("First", "done", Some("ABC-1")), ("Second", "open", None)] {
        write::add(
            &tx,
            &ctx,
            &f.author,
            &Draft {
                category: "todo".into(),
                title: title.into(),
                body: "Evidence".into(),
                fields: serde_json::from_value(json!({"status":status}))?,
                external_id: tracker.map(str::to_owned),
                ..Default::default()
            },
        )?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO note_similar(a,b,score,seen_at) VALUES(3,4,0.9,?)",
        [NOW],
    )?;
    tx.commit()?;
    let plan = vacuum::plan(&f.db, &f.limits.vacuum, ("demo", "/demo"), NOW, true, true)?;
    let batch = plan.batch_id.context("missing vacuum batch")?;
    let similar = |work: &[vacuum::WorkItem]| {
        work.iter()
            .filter(|item| item.why.iter().any(|why| why == "similar"))
            .count()
    };
    assert_eq!(similar(&plan.work), 2);
    f.db.execute(
        "UPDATE note_similar SET seen_at=? WHERE a=3 AND b=4",
        [NOW + 1],
    )?;
    let mut attach = f.attach(5, &a, 1, 3, 1);
    attach["verified"] = json!(true);
    attach["content"] = json!({"category":"todo","title":"First","body":"Evidence",
        "fields":{"status":"done"},"external_id":"ABC-1"});
    f.mutation(PUBLISH, attach, true, true);
    let later = NOW + 40 * 86_400_000;
    let work = vacuum::work(&f.db, &f.limits.vacuum, later)?;
    assert_eq!(similar(&work), 0);
    assert!(
        !work
            .iter()
            .any(|item| item.why.iter().any(|why| why == "forget-candidate"))
    );
    let attempt = |f: &mut Fixture| -> Result<()> {
        let tx = write::begin(&mut f.db)?;
        let admitted = vacuum::admit(&tx, &batch, NOW + 2)?;
        vacuum::check(
            &tx,
            &admitted,
            Action::Merge {
                survivor: 4,
                ids: &[3],
            },
            NOW + 2,
        )?;
        let ctx = Context {
            batch: Some(&batch),
            now: NOW + 2,
            ..context(&f.redactor, &f.limits)
        };
        let author = Author {
            kind: "vacuum".into(),
            exempt: true,
            ..peer()
        };
        notes::curate::merge(
            &tx,
            &ctx,
            &author,
            4,
            &[3],
            ("Combined", "Evidence"),
            "merge similar notes",
        )?;
        tx.commit()?;
        Ok(())
    };
    let before = f.counts()?;
    let error = attempt(&mut f).err().context("unexpected merge")?;
    assert_eq!(
        error.downcast_ref::<NoteError>().context("guard")?.code,
        "note_forbidden"
    );
    assert_eq!(f.counts()?, before);
    let published = write::snapshot(&f.db, 3)?.context("target")?;
    assert_eq!(published.state, "active");
    assert_eq!(published.external_id.as_deref(), Some("ABC-1"));
    assert!(
        write::snapshot(&f.db, 4)?
            .context("partner")?
            .external_id
            .is_none()
    );
    let tx = write::begin(&mut f.db)?;
    let admitted = vacuum::admit(&tx, &batch, NOW + 2)?;
    for action in [
        Action::Merge {
            survivor: 3,
            ids: &[4],
        },
        Action::Supersede(3),
        Action::Triage {
            id: 3,
            action: "forget",
        },
    ] {
        assert!(vacuum::check(&tx, &admitted, action, later).is_err());
    }
    tx.rollback()?;
    f.undo(f.journal_batch(3, "publish")?)?;
    let work = vacuum::work(&f.db, &f.limits.vacuum, later)?;
    assert_eq!(similar(&work), 2);
    assert!(work.iter().any(|item|item.id=="note-3" && item.why.iter().any(|why|why=="forget-candidate")));
    attempt(&mut f)?;
    assert_eq!(
        write::snapshot(&f.db, 3)?.context("merged")?.superseded_by,
        Some(4)
    );
    assert_eq!(
        write::snapshot(&f.db, 4)?
            .context("survivor")?
            .external_id
            .as_deref(),
        Some("ABC-1")
    );
    Ok(())
}
