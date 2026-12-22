//! Lifecycle and workspace boundaries shared by the v1 adapter and legacy writer.

use super::*;
use crate::notes::write::{Change, LinkInput};

/// Replays confirm historical writes without undoing a later withdrawal or undo.
#[test]
fn forget_and_undo_change_the_head_without_changing_receipts() -> Result<()> {
    let mut f = Fixture::new()?;
    let add = f.batch(1, json!([task()]));
    let created = f.call(ADD, add.clone());
    let first = f.head(1, 1, "active");
    let edit = f.batch(
        2,
        json!([{"key":"t1","note_id":"note-1","expect_revision":1,"title":"Changed"}]),
    );
    let edited = f.call(UPDATE, edit.clone());
    let second = f.head(1, 2, "active");
    let edit_batch = f.db.query_row(
        "SELECT batch_id FROM note_journal WHERE op='update'",
        [],
        |r| r.get(0),
    )?;

    let tx = write::begin(&mut f.db)?;
    let forgotten = write::forget(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        1,
        "Withdraw",
    )?;
    tx.commit()?;
    let mut history = f.get(1);
    history["revision"] = json!(1);
    let old = f.call(GET, history);
    assert_eq!(old["data"]["current_state"], "forgotten");
    assert_eq!(old["data"]["title"], first["data"]["title"]);
    for (method, args, expected) in [(ADD, add, created), (UPDATE, edit.clone(), edited)] {
        let reply = f.call(method, args);
        assert_eq!(reply["replayed"], true);
        assert_eq!(reply["data"], expected["data"]);
    }
    assert_eq!(f.head(1, 2, "forgotten")["data"]["title"], "Changed");
    f.undo(forgotten.batch)?;
    assert_eq!(f.head(1, 2, "active"), second);
    f.undo(edit_batch)?;
    assert_eq!(f.call(UPDATE, edit)["replayed"], true);
    assert_eq!(f.head(1, 1, "active"), first);
    let mut after_undo = f.get(1);
    after_undo["revision"] = json!(2);
    assert_eq!(f.call(GET, after_undo), second);
    Ok(())
}

/// A legacy document supersession mutates the live extension but does not publish
/// a new revision. Both reads must still return the stored status of revision 1.
#[test]
fn superseded_document_has_one_revision_payload_and_a_separate_state() -> Result<()> {
    let mut f = Fixture::new()?;
    let add = f.batch(1, json!([{"key":"plan","note":{"category":"document","title":"Plan",
        "body":"Original plan","fields":{"summary":"Original","doc_kind":"plan","status":"current"}}}]));
    assert_eq!(f.call(ADD, add.clone())["ok"], true);
    let original = f.head(1, 1, "active");
    let tx = write::begin(&mut f.db)?;
    let replacement = Draft {
        category: "document".into(),
        title: "Updated plan".into(),
        body: "Replacement".into(),
        fields: serde_json::from_value(json!({"doc_kind":"plan","summary":"Updated"}))?,
        ..Default::default()
    };
    let result = write::supersede(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        1,
        &replacement,
        None,
    )?;
    tx.commit()?;
    assert_eq!(
        write::read_fields(&f.db, "document", 1)?["status"],
        "superseded"
    );
    assert_eq!(f.call(ADD, add)["replayed"], true);
    let superseded = f.head(1, 1, "superseded");
    assert_eq!(superseded["data"]["fields"], original["data"]["fields"]);
    assert_eq!(superseded["data"]["fields"]["status"], "current");
    f.undo(result.batch)?;
    assert_eq!(f.head(1, 1, "active"), original);
    f.head(result.id, 1, "forgotten");
    Ok(())
}

/// Seed an experiment with a legacy evidence link after verifying the v1 add refusal.
fn legacy_experiment() -> Result<Fixture> {
    let mut f = Fixture::new()?;
    let fields = json!({
        "subject":"fixture","hypothesis":"A changes B","code_version":"v1","dataset_id":"sample",
        "dataset_version":"v1","period_start":"2026-01-01","period_end":"2026-01-02",
        "methodology":"Compare samples","parameters":{},"limitations":"One sample","verdict":"Uncertain",
        "metrics":{"result":{"value":1,"unit":"count","source":"note-1"}}
    });
    let args = f.batch(1, json!([{"key":"e","note":{"category":"experiment","title":"Test","body":"Trial","fields":fields}}]));
    assert!(validate_arguments(ADD, &args).is_err());
    assert_eq!(f.call(ADD, args)["error"]["code"], "invalid_arguments");
    assert_eq!(f.counts()?, [0; 6]);
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "fact".into(),
            title: "Data".into(),
            body: "One sample".into(),
            ..Default::default()
        },
    )?;
    write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "experiment".into(),
            title: "Test".into(),
            body: "Trial".into(),
            links: vec![LinkInput {
                kind: "run".into(),
                target: "note-1".into(),
            }],
            fields: serde_json::from_value(fields)?,
            ..Default::default()
        },
    )?;
    tx.commit()?;
    assert_eq!(f.head(2, 1, "active")["data"]["category"], "experiment");
    Ok(f)
}

/// A v1 add cannot supply links. Existing linked evidence remains patchable.
/// Replaying a nested map ignores property order but preserves the order of its arrays.
#[test]
fn experiments_require_legacy_creation_but_retain_patch_support() -> Result<()> {
    let mut f = legacy_experiment()?;
    let update = f.batch(
        2,
        json!([{"key":"e","note_id":"note-2","expect_revision":1,
        "fields":{"parameters":{"seed":u64::MAX,"samples":[{"a":1,"b":2},3]}}}]),
    );
    assert_eq!(f.call(UPDATE, update)["ok"], true);
    let mut reordered = f.batch(
        2,
        json!([{
            "fields":{"parameters":{"samples":[{"b":2,"a":1},3],"seed":u64::MAX}},
            "expect_revision":1,"note_id":"note-2","key":"e"
        }]),
    );
    assert_eq!(f.call(UPDATE, reordered.clone())["replayed"], true);
    reordered["items"][0]["fields"]["parameters"]["samples"] = json!([3,{"b":2,"a":1}]);
    assert_eq!(
        f.call(UPDATE, reordered)["error"]["code"],
        "idempotency_mismatch"
    );
    assert_eq!(
        f.head(2, 2, "active")["data"]["fields"]["parameters"]["seed"],
        u64::MAX
    );
    Ok(())
}

/// Metrics use binary64 even for integer tokens. Refusal leaves the key free.
/// Accepted boundary integers and a fractional value must survive the database
/// JSON round trip alongside exact u64 parameters.
#[test]
fn metric_patches_reject_unsafe_integers_but_parameters_remain_exact() -> Result<()> {
    let mut f = legacy_experiment()?;
    let before = f.head(2, 1, "active");
    let counts = f.counts()?;
    let mut args = f.batch(
        2,
        json!([{"key":"e","note_id":"note-2","expect_revision":1,
        "fields":{"metrics":{"result":{"value":1,"unit":"count","source":"note-1"}},
                  "parameters":{"seed":u64::MAX}}}]),
    );
    let bound = 1_i64 << 53;
    for value in [bound, bound + 1, -bound, -bound - 1, i64::MAX, i64::MIN] {
        args["items"][0]["fields"]["metrics"]["result"]["value"] = json!(value);
        assert!(validate_arguments(UPDATE, &args).is_err());
        assert_eq!(
            f.call(UPDATE, args.clone()),
            json!({"ok":false,"error":{
            "code":"invalid_arguments","retryable":false,"details":{"item_key":"e"}}})
        );
        assert_eq!(f.counts()?, counts);
        assert_eq!(f.head(2, 1, "active"), before);
    }
    let fraction = 123.456_789_012_345_67_f64;
    args["items"][0]["fields"]["metrics"] = json!({
        "positive":{"value":bound-1,"unit":"count","source":"note-1"},
        "negative":{"value":1-bound,"unit":"count","source":"note-1"},
        "fraction":{"value":fraction,"unit":"count","source":"note-1"}
    });
    assert_eq!(f.call(UPDATE, args.clone())["replayed"], false);
    assert_eq!(f.call(UPDATE, args)["replayed"], true);
    let updated = f.head(2, 2, "active");
    let metrics = &updated["data"]["fields"]["metrics"];
    let observed = ["positive", "negative", "fraction"].map(|name| metrics[name]["value"].as_f64());
    assert_eq!(
        observed,
        [
            Some(9_007_199_254_740_991.0),
            Some(-9_007_199_254_740_991.0),
            Some(fraction)
        ]
    );
    assert_eq!(updated["data"]["fields"]["parameters"]["seed"], u64::MAX);
    Ok(())
}

/// Simulate the former decoder rounding 123.45678901234567 up by one ULP.
/// A retry with the corrected value must neither overwrite nor bypass that receipt.
#[test]
fn legacy_decimal_receipt_conflicts_without_reexecution() -> Result<()> {
    let mut f = legacy_experiment()?;
    let ctx = context(&f.redactor, &f.limits);
    let submit = |tx: &Transaction<'_>, value: f64| {
        let change = Change {
            expect_revision: Some(1),
            fields: Some(serde_json::from_value(json!({"metrics":{
                "result":{"value":value,"unit":"count","source":"note-1"}
            }}))?),
            ..Default::default()
        };
        let item = batch::Item {
            key: "e".into(),
            mutation: batch::Mutation::Update(2, change),
        };
        batch::apply(tx, &ctx, &f.author, "legacy-decimal", false, vec![item])
    };
    let previous = 123.456_789_012_345_68;
    let corrected = 123.456_789_012_345_67;
    let tx = write::begin(&mut f.db)?;
    let receipt = submit(&tx, previous)?;
    assert!(!receipt.replayed);
    tx.commit()?;
    let changes = f.db.total_changes();
    let tx = write::begin(&mut f.db)?;
    let error = submit(&tx, corrected)
        .err()
        .context("unexpected legacy replay")?;
    let refusal = error
        .downcast_ref::<NoteError>()
        .context("legacy conflict")?;
    assert_eq!(refusal.code, "note_conflict");
    assert!(refusal.reason.contains("idempotency key"));
    tx.rollback()?;
    let tx = write::begin(&mut f.db)?;
    let replay = submit(&tx, previous)?;
    assert!(replay.replayed);
    assert_eq!(json!(replay.items), json!(receipt.items));
    assert_eq!(replay.batch, receipt.batch);
    tx.commit()?;
    assert_eq!(f.db.total_changes(), changes);
    assert_eq!(f.counts()?, [2, 3, 3, 3, 1, 2]);
    Ok(())
}

/// Vacuum must re-read after a concurrent edit regardless of which API created
/// the task. Ordinary legacy callers retain revision-optional updates.
#[test]
fn vacuum_rewrites_pin_legacy_and_independent_revisions() -> Result<()> {
    let mut f = Fixture::new()?;
    assert_eq!(f.call(ADD, f.batch(1, json!([task()])))["ok"], true);
    check_vacuum_rewrite(f)?;
    let mut legacy = Fixture::new()?;
    let tx = write::begin(&mut legacy.db)?;
    write::add(
        &tx,
        &context(&legacy.redactor, &legacy.limits),
        &legacy.author,
        &Draft {
            category: "task".into(),
            title: "Legacy task".into(),
            body: "Prior wording".into(),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    check_vacuum_rewrite(legacy)
}

/// Missing and stale revision refusals roll back the mutation and action budget.
fn check_vacuum_rewrite(mut f: Fixture) -> Result<()> {
    let plan = vacuum::plan(&f.db, &f.limits.vacuum, ("demo", "/demo"), NOW, true, true)?;
    assert!(plan.brief.contains("expect_revision"));
    let batch = plan.batch_id.context("forced vacuum batch")?;
    let edit = f.batch(
        2,
        json!([{"key":"t1","note_id":"note-1","expect_revision":1,"title":"New evidence"}]),
    );
    assert_eq!(f.call(UPDATE, edit)["ok"], true);
    let attempt = |f: &mut Fixture, expect_revision| -> Result<()> {
        let tx = write::begin(&mut f.db)?;
        let admitted = vacuum::admit(&tx, &batch, NOW)?;
        vacuum::check(&tx, &admitted, Action::Update(1), NOW)?;
        let ctx = Context {
            batch: Some(&batch),
            ..context(&f.redactor, &f.limits)
        };
        let author = Author {
            kind: "vacuum".into(),
            exempt: true,
            ..peer()
        };
        write::update(
            &tx,
            &ctx,
            &author,
            1,
            &Change {
                title: Some("Concise".into()),
                expect_revision,
                reason: Some("Shorten wording".into()),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        Ok(())
    };
    for (revision, code) in [(None, "note_invalid"), (Some(1), "note_conflict")] {
        let error = attempt(&mut f, revision)
            .err()
            .context("stale edit accepted")?;
        assert_eq!(
            error
                .downcast_ref::<NoteError>()
                .context("typed error")?
                .code,
            code
        );
        assert_eq!(f.head(1, 2, "active")["data"]["title"], "New evidence");
    }
    attempt(&mut f, Some(2))?;
    assert_eq!(f.head(1, 3, "active")["data"]["title"], "Concise");
    vacuum::close(&f.db, &batch, NOW, "finished", None)?;
    assert_eq!(
        f.db.query_row(
            "SELECT actions FROM vacuum_batches WHERE batch_id=?",
            [&batch],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    let tx = write::begin(&mut f.db)?;
    write::update(
        &tx,
        &context(&f.redactor, &f.limits),
        &f.author,
        1,
        &Change {
            title: Some("Ordinary edit".into()),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    assert_eq!(f.head(1, 4, "active")["data"]["title"], "Ordinary edit");
    Ok(())
}

/// Neither independent IDs nor their protected legacy twins may trigger
/// perpetual vacuum work or displace an eligible legacy forget candidate.
#[test]
fn vacuum_filters_ineligible_forget_reasons_before_min_work() -> Result<()> {
    let mut f = Fixture::new()?;
    let add = f.batch(1,json!([
        {"key":"done","note":{"category":"todo","title":"Finished","body":"Complete","fields":{"status":"done"}}},
        task()
    ]));
    assert_eq!(f.call(ADD, add)["ok"], true);
    let tx = write::begin(&mut f.db)?;
    let ctx = context(&f.redactor, &f.limits);
    write::supersede(
        &tx,
        &ctx,
        &f.author,
        2,
        &Draft {
            category: "task".into(),
            title: "Replacement".into(),
            body: "Updated task".into(),
            ..Default::default()
        },
        None,
    )?;
    let legacy = write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "todo".into(),
            title: "Old task".into(),
            body: "Done long ago".into(),
            fields: serde_json::from_value(json!({"status":"done"}))?,
            ..Default::default()
        },
    )?;
    let twin = write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "todo".into(),
            title: "Twin".into(),
            body: "Finished work".into(),
            fields: serde_json::from_value(json!({"status":"done"}))?,
            ..Default::default()
        },
    )?;
    let retired = write::add(
        &tx,
        &ctx,
        &f.author,
        &Draft {
            category: "task".into(),
            title: "Retired".into(),
            body: "Old work".into(),
            ..Default::default()
        },
    )?;
    write::supersede(
        &tx,
        &ctx,
        &f.author,
        retired.id,
        &Draft {
            category: "task".into(),
            title: "Successor".into(),
            body: "Revised work".into(),
            ..Default::default()
        },
        None,
    )?;
    tx.commit()?;
    let twins = f.batch(2, json!([
        {"key":"twin","on_duplicate":"create","note":{"category":"todo","title":"Twin","body":"Finished work"}},
        {"key":"retired","on_duplicate":"create","note":{"category":"task","title":"Retired","body":"Old work"}}
    ]));
    assert_eq!(f.call(ADD, twins)["ok"], true);
    let mut settings = f.limits.vacuum.clone();
    settings.min_work = 2;
    let initial = vacuum::plan(&f.db, &settings, ("demo", "/demo"), NOW + 1, true, true)?;
    assert!(
        initial
            .work
            .iter()
            .any(|w| w.id == "note-1" && w.why.iter().any(|reason| reason == "new"))
    );
    vacuum::close(
        &f.db,
        &initial.batch_id.context("initial batch")?,
        NOW + 2,
        "finished",
        None,
    )?;
    let now = NOW + 40 * 86_400_000;
    let admitted = vacuum::Admitted {
        batch: "test".into(),
        actions: 1,
        max_actions: 3,
        forget_after_days: 30,
    };
    for id in [twin.id, retired.id] {
        assert!(
            vacuum::check(
                &f.db,
                &admitted,
                Action::Triage {
                    id,
                    action: "forget"
                },
                now
            )
            .is_err()
        );
    }
    let later = vacuum::plan(&f.db, &settings, ("demo", "/demo"), now, false, false)?;
    assert!(!later.due);
    assert_eq!(later.work.len(), 1);
    assert_eq!(later.work[0].id, format!("note-{}", legacy.id));
    assert_eq!(later.work[0].why, ["forget-candidate"]);
    Ok(())
}

/// Re-registering a retained notes file under a different name cannot inspect
/// or amend it, replay receipts, or reuse its unique tracker ID.
#[test]
fn workspace_binding_survives_reopen_and_blocks_legacy_and_v1_conflicts() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut add = f.batch(1, json!([task()]));
    add["items"][0]["note"]["external_id"] = json!("ABC-1");
    assert_eq!(f.call(ADD, add.clone())["ok"], true);
    let get = f.get(1);
    let original = f.head(1, 1, "active");
    drop(f.db);
    f.db = notes::open_writable(&f.dir.path().join("notes.sqlite"))?;
    let before = f.db.total_changes();
    assert!(verify_workspace_binding(&f.db, "other").is_err());
    let mut duplicate = add.clone();
    duplicate["idempotency_key"] = json!(KEY);
    duplicate["items"][0]["on_duplicate"] = json!("create");
    let edit = f.batch(
        2,
        json!([{"key":"e","note_id":"note-1","expect_revision":1,"title":"Wrong workspace"}]),
    );
    for (method, mut args) in [
        (CAPABILITIES, json!({})),
        (GET, get),
        (ADD, add.clone()),
        (ADD, duplicate),
        (UPDATE, edit),
    ] {
        args["workspace"] = json!("other");
        assert_eq!(
            f.call_in("other", method, args),
            json!({"ok":false,"error":{"code":"store_mismatch","retryable":false,"details":{}}})
        );
    }
    let tx = write::begin(&mut f.db)?;
    let other = Context {
        workspace: "other",
        ..context(&f.redactor, &f.limits)
    };
    let draft = Draft {
        category: "task".into(),
        title: "Other task".into(),
        body: "Other content".into(),
        external_id: Some("ABC-1".into()),
        ..Default::default()
    };
    assert!(write::add(&tx, &other, &f.author, &draft).is_err());
    assert!(write::supersede(&tx, &other, &f.author, 1, &draft, None).is_err());
    assert!(
        write::update(
            &tx,
            &other,
            &f.author,
            1,
            &Change {
                title: Some("Other".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(write::forget(&tx, &other, &f.author, 1, "Withdraw").is_err());
    assert!(
        batch::apply(
            &tx,
            &other,
            &f.author,
            "legacy",
            false,
            vec![batch::Item {
                key: "k".into(),
                mutation: batch::Mutation::Add(draft)
            }]
        )
        .is_err()
    );
    tx.commit()?;
    assert_eq!(f.db.total_changes(), before);
    assert_eq!(
        f.call(CAPABILITIES, json!({"workspace":"demo"}))["data"],
        f.caps
    );
    assert_eq!(f.call(ADD, add)["replayed"], true);
    assert_eq!(f.head(1, 1, "active"), original);
    assert_eq!(f.counts()?, [1; 6]);
    Ok(())
}

/// Adoption must inspect all existing labels, including non-live notes. Legacy-only
/// multi-label fixtures remain usable without silently choosing a v1 owner.
#[test]
fn first_success_binds_only_compatible_legacy_notes() -> Result<()> {
    for mixed in [false, true] {
        let mut f = Fixture::new()?;
        let path = f.dir.path().join("legacy.sqlite");
        legacy_store(&path)?;
        f.db = notes::open_writable(&path)?;
        verify_workspace_binding(&f.db, "other")?;
        let tx = write::begin(&mut f.db)?;
        let ctx = context(&f.redactor, &f.limits);
        write::forget(&tx, &ctx, &f.author, 1, "Retired")?;
        if mixed {
            write::add(
                &tx,
                &Context {
                    workspace: "other",
                    ..ctx
                },
                &f.author,
                &Draft {
                    category: "fact".into(),
                    title: "Other".into(),
                    body: "Legacy".into(),
                    ..Default::default()
                },
            )?;
        }
        tx.commit()?;
        let before = f.db.total_changes();
        assert_eq!(
            f.call_in("other", CAPABILITIES, json!({"workspace":"other"}))["error"]["code"],
            "store_mismatch"
        );
        assert_eq!(f.db.total_changes(), before);
        verify_workspace_binding(&f.db, "other")?;
        let caps = f.call(CAPABILITIES, json!({"workspace":"demo"}));
        if mixed {
            assert_eq!(caps["error"]["code"], "store_mismatch");
            assert_eq!(f.db.total_changes(), before);
            verify_workspace_binding(&f.db, "other")?;
        } else {
            assert_eq!(caps["ok"], true);
            assert!(verify_workspace_binding(&f.db, "other").is_err());
            f.caps = caps["data"].clone();
            f.head(1, 1, "forgotten");
        }
    }
    Ok(())
}
