//! Request, point-read and durable receipt bounds on real private stores.

use super::*;
use crate::notes::write::Change;

/// The locked JSON decoder turns overflowing integers into floats. Check nested
/// objects before hashing while retaining exact integer endpoints as integers.
#[test]
fn numeric_preflight_rejects_colliding_floats_in_object_fields() -> Result<()> {
    let mut f = Fixture::new()?;
    let request = |seed: Value| {
        f.batch(
            1,
            json!([{
                "key":"e","note_id":"note-1","expect_revision":1,
                "fields":{"parameters":{"trials":[{"seed":seed}]}}
            }]),
        )
    };
    let a: Value = serde_json::from_str("18446744073709551616")?;
    let b: Value = serde_json::from_str("18446744073709551617")?;
    assert_eq!(a, b);
    assert!(a.is_f64());
    for seed in [
        json!(i64::MIN),
        json!(u64::MAX),
        json!(1.25),
        json!(9_007_199_254_740_991.0),
    ] {
        assert!(validate_arguments(UPDATE, &request(seed)).is_ok());
    }
    let bad = [
        a,
        b,
        serde_json::from_str("-9223372036854775809")?,
        serde_json::from_str("9007199254740992.0")?,
        serde_json::from_str("-9.007199254740992e15")?,
    ]
    .map(request);
    for args in bad {
        assert!(validate_arguments(UPDATE, &args).is_err());
        assert_eq!(f.call(UPDATE, args)["error"]["code"], "invalid_arguments");
    }
    assert_eq!(f.counts()?, [0; 6]);
    Ok(())
}

/// Two individually small patches can create one unreadable note. Reserve the
/// longest state and a full revision number before committing a batch.
#[test]
fn point_bytes_bound_accumulated_patches_and_oversized_legacy_reads() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.body_max_bytes = 180_000;
    f.limits.field_max_bytes = 180_000;
    let mut second = task();
    second["key"] = json!("t2");
    second["note"]["title"] = json!("Another note");
    assert_eq!(f.call(ADD, f.batch(1, json!([task(), second])))["ok"], true);
    let first = f.batch(
        2,
        json!([{"key":"body","note_id":"note-1","expect_revision":1,
        "body":"é".repeat(65_000)}]),
    );
    assert_eq!(f.call(UPDATE, first)["ok"], true);
    let before = f.head(1, 2, "active");
    let mut target = before["data"].clone();
    target["fields"]["assignee"] = json!("");
    target["current_state"] = json!("superseded");
    target["revision"] = json!(i64::MAX);
    let fits = MAX_NOTE_BYTES - serde_json::to_vec(&target)?.len();
    let mut update = f.batch(3, json!([
        {"key":"t2","note_id":"note-2","expect_revision":1,"title":"Do not commit"},
        {"key":"t1","note_id":"note-1","expect_revision":2,"fields":{"assignee":"x".repeat(fits+1)}}
    ]));
    let counts = f.counts()?;
    assert_eq!(
        f.call(UPDATE, update.clone()),
        json!({"ok":false,"error":{
        "code":"note_too_large","retryable":false,"details":{"item_key":"t1"}}})
    );
    assert_eq!(f.counts()?, counts);
    assert_eq!(f.head(1, 2, "active"), before);
    assert_eq!(f.head(2, 1, "active")["data"]["title"], "Another note");
    update["items"][1]["fields"]["assignee"] = json!("x".repeat(fits));
    assert_eq!(f.call(UPDATE, update)["ok"], true);
    let accepted = f.head(1, 3, "active");
    let spare = "superseded".len() - "active".len() + i64::MAX.to_string().len() - 1;
    assert_eq!(
        serde_json::to_vec(&accepted["data"])?.len(),
        MAX_NOTE_BYTES - spare
    );

    let tx = write::begin(&mut f.db)?;
    write::update(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        1,
        &Change {
            fields: Some(serde_json::from_value(
                json!({"assignee":"x".repeat(fits+spare+1)}),
            )?),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    let mut exact = f.get(1);
    exact["revision"] = json!(4);
    for args in [f.get(1), exact.clone()] {
        assert_eq!(
            f.call(GET, args),
            json!({"ok":false,"error":{
            "code":"note_too_large","retryable":false,"details":{}}})
        );
    }
    exact["revision"] = json!(3);
    assert_eq!(f.call(GET, exact.clone()), accepted);
    let withdraw = f.withdraw(4, 1, 4);
    let result = f.call(WITHDRAW, withdraw.clone());
    assert_eq!(result["data"]["current_state"], "withdrawn");
    assert_eq!(f.call(GET, exact)["data"]["current_state"], "withdrawn");
    assert_eq!(f.call(GET, f.get(1))["error"]["code"], "note_too_large");
    let before = f.counts()?;
    assert_eq!(f.call(WITHDRAW, withdraw)["replayed"], true);
    assert_eq!(
        f.call(WITHDRAW, f.withdraw(5, 1, 5))["error"]["code"],
        "not_found"
    );
    assert_eq!(f.counts()?, before);
    Ok(())
}

/// A legacy claim that fits at revision 9 can exceed the point limit by one
/// byte at revision 10. Its withdrawal must still commit exactly once.
#[test]
fn withdrawal_can_cross_the_point_limit_at_a_revision_boundary() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.body_max_bytes = MAX_NOTE_BYTES;
    assert_eq!(f.call(ADD, f.batch(1, json!([task()])))["ok"], true);
    let mut target = f.head(1, 1, "active")["data"].clone();
    target["body"] = json!("");
    target["current_state"] = json!("withdrawn");
    let bytes = MAX_NOTE_BYTES - serde_json::to_vec(&target)?.len();
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    for rev in 2..=9 {
        let body = if rev == 9 {
            "x".repeat(bytes)
        } else {
            format!("Edit {rev}")
        };
        write::update(
            &tx,
            &ctx,
            &f.author,
            1,
            &Change {
                body: Some(body),
                ..Default::default()
            },
        )?;
    }
    tx.commit()?;
    let intent = f.withdraw(2, 1, 9);
    let result = f.call(WITHDRAW, intent.clone());
    assert_eq!(result["data"]["revision"], 10);
    let mut history = f.get(1);
    history["revision"] = json!(9);
    let exact = f.call(GET, history);
    assert_eq!(exact["data"]["current_state"], "withdrawn");
    assert_eq!(serde_json::to_vec(&exact["data"])?.len(), MAX_NOTE_BYTES);
    assert_eq!(f.call(GET, f.get(1))["error"]["code"], "note_too_large");
    assert_eq!(f.call(WITHDRAW, intent)["replayed"], true);
    assert!(write::snapshot(&f.db, 1)?.context("head")?.withdrawn);
    Ok(())
}

/// Redaction may expand a compact add into a larger stored note.
#[test]
fn oversized_redacted_add_fails_before_publication() -> Result<()> {
    let mut f = Fixture::new()?;
    f.redactor = Redactor::with_key(Some("xy".into()))?;
    f.limits.field_max_bytes = 400_000;
    let mut add = f.batch(1, json!([task()]));
    add["items"][0]["note"]["fields"] = json!({"assignee":"xy".repeat(25_000)});
    assert!(validate_arguments(ADD, &add).is_ok());
    assert_eq!(f.call(ADD, add)["error"]["code"], "note_too_large");
    assert_eq!(f.counts()?, [0; 6]);
    Ok(())
}

/// A batch with a real change is metered by its journal alone. Migration mode
/// suspends the receipt-only charge under the same policy as journal charges.
#[test]
fn mixed_batches_do_not_double_charge_or_meter_migration_receipts() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut second = task();
    second["key"] = json!("t2");
    second["note"]["title"] = json!("Second");
    f.limits.migration_mode = true;
    let add = f.batch(1, json!([task(), second]));
    assert_eq!(f.call(ADD, add)["ok"], true);
    let unchanged =
        json!({"key":"t1","note_id":"note-1","expect_revision":1,"fields":{"status":"open"}});
    let unmetered = f.batch(2, json!([unchanged]));
    assert_eq!(f.call(UPDATE, unmetered.clone())["ok"], true);
    f.limits.migration_mode = false;
    f.limits.mutations_per_hour = 1;
    assert_eq!(write::hourly_usage(&f.db, &f.author, NOW)?.mutations, 0);
    let mixed = f.batch(
        3,
        json!([unchanged,{"key":"t2","note_id":"note-2","expect_revision":1,"title":"Edited"}]),
    );
    assert_eq!(f.call(UPDATE, mixed.clone())["ok"], true);
    assert_eq!(f.call(UPDATE, mixed)["replayed"], true);
    assert_eq!(f.call(UPDATE, unmetered)["replayed"], true);
    assert_eq!(write::hourly_usage(&f.db, &f.author, NOW)?.mutations, 1);
    assert_eq!(f.head(2, 2, "active")["data"]["title"], "Edited");
    Ok(())
}

/// New keys on unchanged results consume one hourly mutation. A replay is free
/// even after exhaustion, and no synthetic journal entry can participate in undo.
#[test]
fn unchanged_batches_charge_one_unit_without_affecting_undo_or_replay() -> Result<()> {
    for method in [ADD, UPDATE] {
        let mut f = Fixture::new()?;
        f.limits.mutations_per_hour = 1;
        let tx = write::begin(&mut f.db)?;
        let ctx = context(&f.redactor, &f.limits);
        let seed = write::add(
            &tx,
            &ctx,
            &Author::cli(0),
            &Draft {
                category: "task".into(),
                title: "Check source".into(),
                body: "Review original data.".into(),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        let mut args = if method == ADD {
            let mut item = task();
            item["on_duplicate"] = json!("return_existing");
            let mut other = item.clone();
            other["key"] = json!("t2");
            f.batch(1, json!([item, other]))
        } else {
            f.batch(1,json!([{"key":"t1","note_id":"note-1","expect_revision":1,"fields":{"status":"open"}}]))
        };
        let success = f.call(method, args.clone());
        assert_eq!(success["replayed"], false);
        assert_eq!(success["data"]["items"][0]["revision"], 1);
        assert_eq!(f.call(method, args.clone())["replayed"], true);
        args["idempotency_key"] = json!(KEY);
        assert_eq!(f.call(method, args)["error"]["code"], "quota_exceeded");
        let change = f.batch(
            3,
            json!([{"key":"t1","note_id":"note-1","expect_revision":1,"title":"New"}]),
        );
        assert_eq!(f.call(UPDATE, change)["error"]["code"], "quota_exceeded");
        assert_eq!(f.counts()?, [1; 6]);
        let usage = write::hourly_usage(&f.db, &f.author, NOW)?;
        assert_eq!((usage.mutations, usage.adds), (1, 0));
        assert_eq!(
            write::hourly_usage(&f.db, &f.author, NOW + 3_600_001)?.mutations,
            0
        );
        f.undo(seed.batch)?;
        f.head(1, 1, "forgotten");
    }
    Ok(())
}
