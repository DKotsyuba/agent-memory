//! Vacuum, curation and review tests (design §10–§12): a seeded store is vacuumed by a
//! scripted agent within its budget, the resident rules hold, the digest throttles notices
//! and one undo restores everything.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::json;

use super::{
    Author, Limits, NoteError, VacuumSettings,
    curate::{self, Review, Triage},
    vacuum::{self, Action},
    write::{self, Change, Context, Draft, Outcome, UndoTarget},
};
use crate::redact::Redactor;

const NOW: i64 = 1_796_000_000_000;
const DAY: i64 = 86_400_000;
const MINUTE: i64 = 60_000;

/// id, state, title, body, confirmed_at.
type Row = (i64, String, String, String, Option<i64>);

struct Fixture {
    _dir: tempfile::TempDir,
    notes: Connection,
    redactor: Redactor,
    limits: Limits,
}

fn agent() -> Author {
    Author {
        kind: "run".into(),
        id: Some("ag-20261209-000000-abcdef0123".into()),
        launch: Some("00000000-0000-0000-0000-000000000001".into()),
        model: Some("claude-sonnet-5-5".into()),
        uid: 1000,
        client: Some("test/1".into()),
        ..Author::default()
    }
}

fn owner() -> Author {
    Author {
        kind: "owner".into(),
        uid: 1000,
        exempt: true,
        ..Author::default()
    }
}

fn vacuum_author() -> Author {
    Author {
        kind: "vacuum".into(),
        id: Some("ag-vacuum".into()),
        uid: 1000,
        exempt: true,
        ..Author::default()
    }
}

fn draft(category: &str, title: &str, body: &str) -> Draft {
    Draft {
        category: category.into(),
        title: title.into(),
        body: body.into(),
        ..Draft::default()
    }
}

/// The error of a call expected to fail.
trait Fails {
    fn failure(self) -> anyhow::Error;
}

impl<T: std::fmt::Debug> Fails for Result<T> {
    fn failure(self) -> anyhow::Error {
        match self {
            Ok(value) => panic!("expected an error, got {value:?}"),
            Err(error) => error,
        }
    }
}

fn code(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<NoteError>()
        .map_or("other", |e| e.code)
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let notes = super::open_writable(&dir.path().join("notes.sqlite"))?;
        let limits = Limits {
            vacuum: fx_settings(),
            ..Limits::default()
        };
        Ok(Self {
            _dir: dir,
            notes,
            redactor: Redactor::with_key(None)?,
            limits,
        })
    }

    /// Run `f` in one transaction joined to `batch`, committing only on success.
    fn with<T>(
        &mut self,
        now: i64,
        batch: Option<&str>,
        f: impl FnOnce(&rusqlite::Transaction<'_>, &Context<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: None,
            limits: &self.limits,
            now,
            workspace: "ws",
            batch,
        };
        let value = f(&tx, &ctx)?;
        tx.commit()?;
        Ok(value)
    }

    fn add(&mut self, draft: &Draft, now: i64) -> Result<i64> {
        Ok(self
            .with(now, None, |tx, ctx| write::add(tx, ctx, &agent(), draft))?
            .id)
    }

    /// One vacuum tool call as the resident runs it: admit, check the rules, then mutate
    /// inside the batch.
    fn vacuum(
        &mut self,
        batch: &str,
        now: i64,
        action: Action<'_>,
        mutate: impl FnOnce(&rusqlite::Transaction<'_>, &Context<'_>, &Author) -> Result<Outcome>,
    ) -> Result<Outcome> {
        self.with(now, Some(batch), |tx, ctx| {
            let admitted = vacuum::admit(tx, batch, now)?;
            vacuum::check(tx, &admitted, action, now)?;
            mutate(tx, ctx, &vacuum_author())
        })
    }

    fn review(&mut self, id: i64, action: Review, why: &str, now: i64) -> Result<Outcome> {
        let tx = write::begin(&mut self.notes)?;
        let batch = vacuum::review_batch(&tx, &owner(), now)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: None,
            limits: &self.limits,
            now,
            workspace: "ws",
            batch: Some(&batch),
        };
        let outcome = curate::review(
            &tx,
            &ctx,
            &owner(),
            id,
            action,
            &Change::default(),
            Some(why),
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    fn state(&self, id: i64) -> Result<(String, String, Option<i64>)> {
        Ok(self.notes.query_row(
            "SELECT state,body,superseded_by FROM notes WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    fn snapshots(&self) -> Result<Vec<Row>> {
        Ok(self
            .notes
            .prepare("SELECT id,state,title,body,confirmed_at FROM notes ORDER BY id")?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// The phase 3 acceptance on the memory side: planted duplicates merge, a wrong claim
/// lands in unverified, confirmed notes are untouched, the budget and deadline hold,
/// forget needs one of the §10.4 cases, the digest reports the queue and one undo of the
/// batch restores everything.
#[test]
fn scripted_vacuum_within_budget_and_one_undo() -> Result<()> {
    let mut fx = Fixture::new()?;
    let old = NOW - 40 * DAY;
    let dup_a = fx.add(
        &draft(
            "fact",
            "Pack budget defaults to 6 KiB",
            "memory_pack uses 6144 bytes by default.",
        ),
        NOW - 3 * DAY,
    )?;
    let dup_b = fx.add(
        &draft(
            "fact",
            "Default pack budget is 6144 bytes",
            "The pack budget default is 6 KiB per call.",
        ),
        NOW - 2 * DAY,
    )?;
    let wrong = fx.add(
        &draft(
            "gotcha",
            "Search ignores facets",
            "Facets are dropped by memory_search.",
        ),
        NOW - 2 * DAY,
    )?;
    let confirmed = fx.add(
        &draft(
            "convention",
            "Errors use anyhow",
            "Binary errors use anyhow::Result.",
        ),
        NOW - 2 * DAY,
    )?;
    let replaced = fx.add(
        &draft("fact", "Old socket path", "The socket lived in /run/old."),
        old,
    )?;
    let current = fx.with(old, None, |tx, ctx| {
        write::supersede(
            tx,
            ctx,
            &agent(),
            replaced,
            &draft(
                "fact",
                "Socket path",
                "The socket lives under /run/agent-memory.",
            ),
            Some("moved"),
        )
    })?;
    let mut done = draft(
        "todo",
        "Drop the v8 shim",
        "Remove the v8 compatibility shim.",
    );
    done.fields.insert("status".into(), json!("done"));
    let done = fx.add(&done, old)?;
    fx.review(confirmed, Review::Confirm, "owner checked", NOW - DAY)?;
    let before = fx.snapshots()?;

    // Plan: due with enough work, then the batch opens once.
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW, false, false)
    })?;
    assert!(plan.due && plan.batch_id.is_none(), "{}", plan.reason);
    let ids: Vec<&str> = plan.work.iter().map(|item| item.id.as_str()).collect();
    for id in [dup_a, dup_b, wrong, replaced, done] {
        assert!(
            ids.contains(&format!("note-{id}").as_str()),
            "{id} in {ids:?}"
        );
    }
    assert!(
        !ids.contains(&format!("note-{confirmed}").as_str()),
        "confirmed and fresh"
    );
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW, true, false)
    })?;
    let batch = plan
        .batch_id
        .clone()
        .ok_or_else(|| anyhow::anyhow!("batch opened"))?;
    assert!(plan.mcp_args.ends_with(&["--batch".into(), batch.clone()]));
    assert!(
        plan.brief.contains(&format!("note-{wrong}")) && plan.brief.contains("move_unverified")
    );
    let again = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW, true, true)
    })?;
    assert!(
        !again.due && again.batch_id.is_none(),
        "one open batch at a time"
    );

    // 1. Merge the duplicates.
    let merged = fx.vacuum(
        &batch,
        NOW + MINUTE,
        Action::Merge {
            survivor: dup_a,
            ids: &[dup_b],
        },
        |tx, ctx, author| {
            curate::merge(
                tx,
                ctx,
                author,
                dup_a,
                &[dup_b],
                (
                    "Pack budget defaults to 6 KiB",
                    "memory_pack uses 6144 bytes (6 KiB) by default.",
                ),
                "same claim",
            )
        },
    )?;
    assert_eq!(merged.merged, vec![dup_b]);
    assert_eq!(fx.state(dup_b)?.0, "superseded");
    assert_eq!(fx.state(dup_b)?.2, Some(dup_a));
    // 2. The wrong claim goes to unverified.
    fx.vacuum(
        &batch,
        NOW + MINUTE,
        Action::Triage {
            id: wrong,
            action: "move_unverified",
        },
        |tx, ctx, author| {
            curate::triage(
                tx,
                ctx,
                author,
                wrong,
                Triage::MoveUnverified,
                "code contradicts it",
                (None, None),
            )
        },
    )?;
    assert_eq!(fx.state(wrong)?.0, "unverified");
    // 3. Confirmed notes are protected; refusals do not use budget.
    let error = fx
        .vacuum(
            &batch,
            NOW + MINUTE,
            Action::Update(confirmed),
            |tx, ctx, author| {
                write::update(
                    tx,
                    ctx,
                    author,
                    confirmed,
                    &Change {
                        body: Some("rewritten".into()),
                        expect_revision: Some(1),
                        reason: Some("tighter".into()),
                        ..Change::default()
                    },
                )
            },
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    let error = fx
        .vacuum(
            &batch,
            NOW + MINUTE,
            Action::Merge {
                survivor: dup_a,
                ids: &[confirmed],
            },
            |_, _, _| unreachable!(),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    // 4. Forget only in the allowed cases.
    let error = fx
        .vacuum(
            &batch,
            NOW + MINUTE,
            Action::Triage {
                id: wrong,
                action: "forget",
            },
            |_, _, _| unreachable!(),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    for id in [replaced, done] {
        fx.vacuum(
            &batch,
            NOW + MINUTE,
            Action::Triage {
                id,
                action: "forget",
            },
            |tx, ctx, author| {
                curate::triage(
                    tx,
                    ctx,
                    author,
                    id,
                    Triage::Forget,
                    "obsolete",
                    (None, None),
                )
            },
        )?;
        assert_eq!(fx.state(id)?.0, "forgotten");
    }
    // Merge across categories is refused by the merge itself.
    let error = fx
        .vacuum(
            &batch,
            NOW + MINUTE,
            Action::Merge {
                survivor: dup_a,
                ids: &[current.id],
            },
            |tx, ctx, author| curate::merge(tx, ctx, author, dup_a, &[wrong], ("t", "b"), "x"),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    // 5. Budget: 4 actions used of 6; two more pass, the seventh is refused.
    let mut revision = current.revision;
    for _ in 0..2 {
        let updated = fx.vacuum(
            &batch,
            NOW + MINUTE,
            Action::Update(current.id),
            |tx, ctx, author| {
                write::update(
                    tx,
                    ctx,
                    author,
                    current.id,
                    &Change {
                        add_labels: vec!["socket".into()],
                        expect_revision: Some(revision),
                        reason: Some("label".into()),
                        ..Change::default()
                    },
                )
            },
        )?;
        revision = updated.revision;
    }
    let error = fx
        .vacuum(
            &batch,
            NOW + MINUTE,
            Action::Update(current.id),
            |_, _, _| unreachable!(),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    assert!(
        error.to_string().contains("max_actions") || format!("{error:#}").contains("budget"),
        "{error:#}"
    );
    // Deadline: refused after max_minutes even with budget left (checked on a second batch below).

    // The untouched confirmed note and the queue.
    let digest = fx.with(NOW + 2 * MINUTE, None, |tx, _| {
        vacuum::close(
            tx,
            &batch,
            NOW + 2 * MINUTE,
            "finished",
            Some("ag-vacuum-exec"),
        )?;
        vacuum::review_digest(tx, "ws", NOW + 2 * MINUTE)
    })?;
    assert_eq!(digest.unverified, 1);
    assert!(digest.notify, "{}", digest.why);
    assert_eq!(digest.batch.as_deref(), Some(batch.as_str()));
    assert_eq!(digest.sample[0].id, format!("note-{wrong}"));
    assert!(digest.notice.lines().count() <= 6 && digest.notice.contains("memory_note_list"));
    let summary: String = fx.notes.query_row(
        "SELECT summary FROM note_batches WHERE id=?",
        [&batch],
        |r| r.get(0),
    )?;
    assert!(
        summary.contains("1 move_unverified") && summary.contains("6/6 actions"),
        "{summary}"
    );
    assert_eq!(
        vacuum::executions(&fx.notes)?,
        vec!["ag-vacuum-exec".to_owned()]
    );
    // Status readers see the recorded operations of the closed batch.
    let stats = vacuum::last_completed(&fx.notes)?.ok_or_else(|| anyhow::anyhow!("completed"))?;
    assert_eq!(stats.batch, batch);
    assert_eq!(stats.closed_reason.as_deref(), Some("finished"));
    assert_eq!((stats.actions, stats.max_actions), (6, 6));
    assert_eq!(stats.started_at, NOW);
    assert_eq!(stats.finished_at, Some(NOW + 2 * MINUTE));
    assert_eq!(stats.by_action.get("move_unverified"), Some(&1));
    let journal: i64 = fx.notes.query_row(
        "SELECT count(*) FROM note_journal WHERE batch_id=?",
        [&batch],
        |r| r.get(0),
    )?;
    assert_eq!(stats.by_action.values().sum::<i64>(), journal);
    assert_eq!(vacuum::batch_stats(&fx.notes, &batch)?, Some(stats));
    assert_eq!(vacuum::batch_stats(&fx.notes, "b-missing")?, None);
    let error = fx
        .vacuum(
            &batch,
            NOW + 2 * MINUTE,
            Action::Update(current.id),
            |_, _, _| unreachable!(),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    let (_, _, confirmed_at) = (0, 0, before.iter().find(|n| n.0 == confirmed).map(|n| n.4));
    assert_eq!(
        fx.snapshots()?.iter().find(|n| n.0 == confirmed),
        before.iter().find(|n| n.0 == confirmed),
        "confirmed note untouched"
    );
    assert!(confirmed_at.flatten().is_some());

    // Acknowledge: the same digest does not notify again.
    fx.with(NOW + 3 * MINUTE, None, |tx, _| {
        vacuum::acknowledge(tx, "ws", &digest.digest, NOW + 3 * MINUTE)
    })?;
    let quiet = fx.with(NOW + 4 * MINUTE, None, |tx, _| {
        vacuum::review_digest(tx, "ws", NOW + 4 * MINUTE)
    })?;
    assert!(!quiet.notify, "{}", quiet.why);
    let error = fx
        .with(NOW + 4 * MINUTE, None, |tx, _| {
            vacuum::acknowledge(tx, "ws", "sha256:other", NOW)
        })
        .failure();
    assert_eq!(code(&error), "note_conflict");

    // One undo of the batch restores every note it touched.
    let report = fx.with(NOW + 5 * MINUTE, None, |tx, _| {
        write::undo(
            tx,
            &owner(),
            &UndoTarget::Batch(batch.clone()),
            NOW + 5 * MINUTE,
        )
    })?;
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    let after: Vec<_> = fx.snapshots()?;
    let strip = |rows: &[Row]| {
        rows.iter()
            .map(|r| (r.0, r.1.clone(), r.2.clone(), r.3.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&after), strip(&before));
    // An undone batch is no longer the last completed vacuum.
    assert_eq!(vacuum::last_completed(&fx.notes)?, None);
    Ok(())
}

fn fx_settings() -> VacuumSettings {
    VacuumSettings {
        min_work: 3,
        max_actions: 6,
        ..VacuumSettings::default()
    }
}

/// Deadline, disabled and min_work gates, expiry close and execution binding.
#[test]
fn plan_gates_and_deadline() -> Result<()> {
    let mut fx = Fixture::new()?;
    let id = fx.add(
        &draft("fact", "Only note", "One note is not enough work."),
        NOW - DAY,
    )?;
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW, true, false)
    })?;
    assert!(!plan.due && plan.batch_id.is_none() && plan.reason.contains("min_work"));
    let disabled = VacuumSettings {
        enabled: false,
        ..fx_settings()
    };
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &disabled, ("ws", "/w"), NOW, true, false)
    })?;
    assert!(!plan.due && plan.reason.contains("enabled"));
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &disabled, ("ws", "/w"), NOW, true, true)
    })?;
    let batch = plan.batch_id.ok_or_else(|| anyhow::anyhow!("forced"))?;
    let late = NOW + 21 * MINUTE;
    let error = fx
        .vacuum(&batch, late, Action::Update(id), |_, _, _| unreachable!())
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    // The next plan closes the expired batch with reason `deadline`.
    fx.with(late, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), late, false, false)
    })?;
    let reason: String = fx.notes.query_row(
        "SELECT closed_reason FROM vacuum_batches WHERE batch_id=?",
        [&batch],
        |r| r.get(0),
    )?;
    assert_eq!(reason, "deadline");
    // No agent was bound and nothing was journaled: not a completed vacuum run.
    assert_eq!(vacuum::last_completed(&fx.notes)?, None);
    let stats = vacuum::batch_stats(&fx.notes, &batch)?.ok_or_else(|| anyhow::anyhow!("stats"))?;
    assert_eq!((stats.actions, stats.by_action.len()), (0, 0));
    // Binding keeps the first execution and ignores invalid ids.
    vacuum::bind_execution(&fx.notes, &batch, "bad id with spaces")?;
    vacuum::bind_execution(&fx.notes, &batch, "ag-1")?;
    vacuum::bind_execution(&fx.notes, &batch, "ag-2")?;
    assert_eq!(vacuum::executions(&fx.notes)?, vec!["ag-1".to_owned()]);
    let completed = vacuum::last_completed(&fx.notes)?.map(|stats| stats.batch);
    assert_eq!(completed.as_deref(), Some(batch.as_str()));
    // A later batch closed because its launch started no agent does not replace it.
    let plan = fx.with(late, None, |tx, _| {
        vacuum::plan(tx, &disabled, ("ws", "/w"), late, true, true)
    })?;
    let refused = plan.batch_id.ok_or_else(|| anyhow::anyhow!("forced"))?;
    fx.with(late + MINUTE, None, |tx, _| {
        vacuum::close(tx, &refused, late + MINUTE, "launch refused", None)
    })?;
    let completed = vacuum::last_completed(&fx.notes)?.map(|stats| stats.batch);
    assert_eq!(completed.as_deref(), Some(batch.as_str()));
    Ok(())
}

/// Review: confirm protects, reject makes the note forgettable by the vacuum, one session
/// is one batch, a review snoozes notices, and undoing an owner review batch is owner-only.
#[test]
fn review_session_reject_and_snooze() -> Result<()> {
    let mut fx = Fixture::new()?;
    let mut ids = Vec::new();
    for n in 0..3 {
        let mut note = draft(
            "fact",
            &format!("Doubtful claim {n}"),
            &format!("Body {n} that may be wrong."),
        );
        note.state = Some("unverified".into());
        ids.push(fx.add(&note, NOW - DAY)?);
    }
    let digest = fx.with(NOW, None, |tx, _| vacuum::review_digest(tx, "ws", NOW))?;
    assert!(digest.notify && digest.unverified == 3);
    let first = fx.review(ids[0], Review::Confirm, "right", NOW)?;
    let second = fx.review(
        ids[1],
        Review::Reject,
        "the code says otherwise",
        NOW + MINUTE,
    )?;
    assert_eq!(first.batch, second.batch, "one review session");
    assert!(curate::owner_only(&fx.notes, &first.batch)?);
    let (state, _, _) = fx.state(ids[1])?;
    assert_eq!(state, "unverified");
    let snoozed = fx.with(NOW + 2 * MINUTE, None, |tx, _| {
        vacuum::review_digest(tx, "ws", NOW + 2 * MINUTE)
    })?;
    assert!(
        !snoozed.notify && snoozed.why.contains("review"),
        "{}",
        snoozed.why
    );
    // A later session is a new batch.
    let later = fx.review(ids[2], Review::Fix, "fine after all", NOW + 40 * MINUTE)?;
    assert_ne!(later.batch, first.batch);
    // The rejected note may now be forgotten by a vacuum.
    let plan = fx.with(NOW + HOUR, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW + HOUR, true, true)
    })?;
    let batch = plan.batch_id.ok_or_else(|| anyhow::anyhow!("forced"))?;
    fx.vacuum(
        &batch,
        NOW + HOUR,
        Action::Triage {
            id: ids[1],
            action: "forget",
        },
        |tx, ctx, author| {
            curate::triage(
                tx,
                ctx,
                author,
                ids[1],
                Triage::Forget,
                "rejected by the owner",
                (None, None),
            )
        },
    )?;
    // Now confirmed: the vacuum may not move it.
    let error = fx
        .vacuum(
            &batch,
            NOW + HOUR,
            Action::Triage {
                id: ids[0],
                action: "move_unverified",
            },
            |_, _, _| unreachable!(),
        )
        .failure();
    assert_eq!(code(&error), "note_forbidden");
    // Reject needs a reason.
    let error = fx.review(ids[2], Review::Reject, " ", NOW + HOUR).failure();
    assert_eq!(code(&error), "note_invalid");
    Ok(())
}

const HOUR: i64 = 60 * MINUTE;

/// Merge and triage refuse bad input: self merge, mixed categories, survivor not live,
/// reanchor without a broken link, unstale of a fresh note, and a full queue.
#[test]
fn curation_input_rules() -> Result<()> {
    let mut fx = Fixture::new()?;
    let a = fx.add(&draft("fact", "Alpha claim", "Alpha body text."), NOW)?;
    let b = fx.add(&draft("fact", "Beta claim", "Beta body text."), NOW)?;
    let plan = fx.with(NOW, None, |tx, _| {
        vacuum::plan(tx, &fx_settings(), ("ws", "/w"), NOW, true, true)
    })?;
    let batch = plan.batch_id.ok_or_else(|| anyhow::anyhow!("forced"))?;
    let call =
        |fx: &mut Fixture,
         f: &dyn Fn(&rusqlite::Transaction<'_>, &Context<'_>, &Author) -> Result<Outcome>| {
            fx.with(NOW, Some(&batch), |tx, ctx| f(tx, ctx, &vacuum_author()))
        };
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::merge(tx, ctx, au, a, &[a], ("t", "b"), "r")
    })
    .failure();
    assert_eq!(code(&error), "note_invalid");
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::merge(tx, ctx, au, a, &[b], ("t", "b"), " ")
    })
    .failure();
    assert_eq!(code(&error), "note_invalid");
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::triage(
            tx,
            ctx,
            au,
            a,
            Triage::Reanchor,
            "moved",
            (None, Some("repo@main:a.rs")),
        )
    })
    .failure();
    assert_eq!(code(&error), "note_invalid");
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::triage(tx, ctx, au, a, Triage::Unstale, "fine", (None, None))
    })
    .failure();
    assert_eq!(code(&error), "note_invalid");
    fx.limits.max_unverified = 0;
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::triage(
            tx,
            ctx,
            au,
            b,
            Triage::MoveUnverified,
            "doubt",
            (None, None),
        )
    })
    .failure();
    assert_eq!(code(&error), "note_forbidden");
    fx.limits.max_unverified = 50;
    call(&mut fx, &|tx, ctx, au| {
        curate::merge(
            tx,
            ctx,
            au,
            a,
            &[b],
            ("Alpha and beta", "Both bodies."),
            "same",
        )
    })?;
    let error = call(&mut fx, &|tx, ctx, au| {
        curate::merge(tx, ctx, au, b, &[a], ("t", "b"), "again")
    })
    .failure();
    assert_ne!(code(&error), "other");
    let journal: i64 = fx.notes.query_row(
        "SELECT count(*) FROM note_journal WHERE batch_id=? AND op='merge'",
        params![batch],
        |r| r.get(0),
    )?;
    assert_eq!(journal, 2);
    Ok(())
}
