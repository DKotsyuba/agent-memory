use anyhow::Result;
use rusqlite::{Connection, Transaction};
use serde_json::json;

use super::{
    Author, Limits, curate, dependencies as deps, document, open_writable, read,
    write::{self, Change, Context, Draft, UndoTarget},
};
use crate::redact::Redactor;

fn add(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    title: &str,
    body: &str,
    kind: &str,
) -> Result<deps::NoteVersion> {
    let draft = Draft {
        title: title.into(),
        body: body.into(),
        category: kind.into(),
        fields: if kind == "document" {
            serde_json::from_value(json!({"doc_kind": "research", "summary": title}))?
        } else {
            Default::default()
        },
        ..Draft::default()
    };
    let outcome = write::add(tx, ctx, &Author::cli(0), &draft)?;
    Ok(deps::NoteVersion {
        id: outcome.id,
        revision: outcome.revision,
    })
}

fn issues(conn: &Connection, note: deps::NoteVersion) -> Result<Vec<i64>> {
    Ok(deps::warnings(conn, note.id, Some(note.revision))?
        .into_iter()
        .map(|warning| warning.issue)
        .collect())
}

#[test]
fn stop_bug_reaches_pinned_experiments_and_reports_without_changing_content() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = dir.path().join("notes.sqlite");
    let mut conn = open_writable(&store)?;
    let redactor = Redactor::with_key(None)?;
    let ctx = Context {
        redactor: &redactor,
        index: None,
        limits: &Limits::default(),
        now: 1,
        workspace: "research",
        batch: None,
    };
    let a: deps::Target = format!("code:engine@{}:src/stops.rs:4-8", "a".repeat(40)).parse()?;
    let b: deps::Target = format!("code:engine@{}:src/stops.rs:4-8", "b".repeat(40)).parse()?;
    let other_range: deps::Target =
        format!("code:engine@{}:src/stops.rs:9-11", "a".repeat(40)).parse()?;
    let unknown: deps::Target = "code:engine@?:src/stops.rs:4-8".parse()?;
    let dataset: deps::Target = "data:bars@vendor-v1:2-200".parse()?;
    let tx = write::begin(&mut conn)?;
    let first = add(
        &tx,
        &ctx,
        "Trial one",
        "Confirmed result +27 R.",
        "decision",
    )?;
    let second = add(&tx, &ctx, "Trial two", "Measured +14 R.", "fact")?;
    let independent = add(&tx, &ctx, "Trial B", "Measured +4 R.", "fact")?;
    let unaffected = add(&tx, &ctx, "Other lines", "Independent handler.", "fact")?;
    let mention = add(
        &tx,
        &ctx,
        "An ordinary mention",
        &format!("Mention for context [trial](mem:note-{}).", first.id),
        "document",
    )?;
    let report = add(
        &tx,
        &ctx,
        "Shared report",
        "# Results\nAggregate performance.",
        "document",
    )?;
    let candidate = add(
        &tx,
        &ctx,
        "Unknown version",
        "Path recorded in an early experiment.",
        "fact",
    )?;
    let evidence = add(
        &tx,
        &ctx,
        "Separate rerun",
        "Verified outcome under the corrected stop model.",
        "fact",
    )?;
    curate::review(
        &tx,
        &ctx,
        &Author::cli(0),
        first.id,
        curate::Review::Confirm,
        &Change::default(),
        None,
    )?;
    let content = write::snapshot(&tx, first.id)?
        .ok_or_else(|| anyhow::anyhow!("expected stored fixture"))?;
    assert!(content.confirmed_at.is_some());

    let link = |note, kind, target: &deps::Target| {
        deps::set_link(&tx, ctx.workspace, &redactor, note, kind, target, true)
    };
    for (note, target) in [
        (first, &a),
        (second, &a),
        (independent, &b),
        (unaffected, &other_range),
        (candidate, &unknown),
        (first, &dataset),
    ] {
        link(note, deps::Kind::UsesVersion, target)?;
    }
    link(report, deps::Kind::BasedOn, &deps::Target::Note(first))?;
    link(report, deps::Kind::BasedOn, &deps::Target::Note(second))?;
    link(first, deps::Kind::BasedOn, &deps::Target::Note(report))?;
    link(evidence, deps::Kind::Corrects, &a)?;
    link(
        independent,
        deps::Kind::Replaces,
        &deps::Target::Note(first),
    )?;

    let stop = deps::register_issue(
        &tx,
        ctx.workspace,
        &redactor,
        &a,
        "Stop execution defect",
        2,
    )?;
    assert_eq!(
        deps::register_issue(
            &tx,
            ctx.workspace,
            &redactor,
            &a,
            "Stop execution defect",
            2
        )?,
        stop
    );
    let data = deps::register_issue(
        &tx,
        ctx.workspace,
        &redactor,
        &dataset,
        "Bad source bars",
        3,
    )?;
    assert_eq!(issues(&tx, first)?, vec![stop, data]);
    assert_eq!(issues(&tx, second)?, vec![stop]);
    assert_eq!(issues(&tx, report)?, vec![stop, data]);
    for note in [independent, unaffected, mention, evidence] {
        assert!(issues(&tx, note)?.is_empty(), "{note}");
    }
    let warnings = deps::warnings(&tx, report.id, None)?;
    assert_eq!(warnings[0].reason, "Stop execution defect");
    assert_eq!(warnings[0].target, a.to_string());
    assert_eq!(warnings[0].trace.len(), 2);
    assert_eq!(warnings[0].trace[0].kind, "based_on");
    assert_eq!(warnings[0].trace[0].target, first.to_string());
    assert!(deps::warnings(&tx, candidate.id, None)?[0].possible);

    let page = read::list(
        &tx,
        &read::ListQuery {
            state: Some("needs_recheck".into()),
            ..Default::default()
        },
        None,
        ctx.workspace,
    )?;
    assert_eq!(page.total, 4);
    assert_eq!(document::get(&tx, report.id)?.dependency_warnings.len(), 2);
    assert!(document::show_section(&tx, report.id, "results")?.contains("Stop execution defect"));

    let before = read::stamp(&tx)?;
    deps::review(
        &tx,
        ctx.workspace,
        &redactor,
        (first, stop),
        deps::Review::Rechecked(evidence),
        "Verified by a new run",
        4,
    )?;
    assert!(read::stamp(&tx)? > before);
    assert_eq!(issues(&tx, first)?, vec![data]);
    assert_eq!(issues(&tx, second)?, vec![stop]);
    assert_eq!(issues(&tx, report)?, vec![stop, data]);
    deps::set_issue_status(
        &tx,
        ctx.workspace,
        &redactor,
        data,
        false,
        "Provider notice withdrawn",
        5,
    )?;
    assert!(issues(&tx, first)?.is_empty());
    assert_eq!(issues(&tx, report)?, vec![stop]);
    deps::set_issue_status(
        &tx,
        ctx.workspace,
        &redactor,
        data,
        true,
        "Provider confirmed bad bars",
        6,
    )?;
    assert_eq!(issues(&tx, first)?, vec![data]);
    deps::reconcile(&tx, ctx.workspace)?;
    assert_eq!(
        write::snapshot(&tx, first.id)?
            .ok_or_else(|| anyhow::anyhow!("expected stored fixture"))?,
        content
    );
    tx.commit()?;

    let persisted =
        super::open_readable(&store)?.ok_or_else(|| anyhow::anyhow!("expected stored fixture"))?;
    assert_eq!(issues(&persisted, report)?, vec![stop, data]);
    assert_eq!(issues(&persisted, first)?, vec![data]);
    let show = read::show(&persisted, report.id, None)?;
    assert!(show.contains("Needs recheck") && show.contains("Stop execution defect"));
    Ok(())
}

#[test]
fn pinned_history_survives_undo_and_cannot_cross_workspaces() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut conn = open_writable(&dir.path().join("notes.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let ctx = Context {
        redactor: &redactor,
        index: None,
        limits: &Limits::default(),
        now: 1,
        workspace: "research",
        batch: None,
    };
    let tx = write::begin(&mut conn)?;
    let trial = add(&tx, &ctx, "Pinned trial", "Original result.", "fact")?;
    let report = add(
        &tx,
        &ctx,
        "Pinned report",
        "Uses the original result.",
        "fact",
    )?;
    let foreign_ctx = Context {
        workspace: "elsewhere",
        ..ctx
    };
    let foreign = add(
        &tx,
        &foreign_ctx,
        "Other workspace",
        "Foreign result.",
        "fact",
    )?;
    assert!(
        deps::set_link(
            &tx,
            ctx.workspace,
            &redactor,
            report,
            deps::Kind::BasedOn,
            &deps::Target::Note(foreign),
            true,
        )
        .is_err()
    );
    let owner = Author::cli(0);
    let change = |body: &str| Change {
        body: Some(body.into()),
        ..Change::default()
    };
    let second = write::update(&tx, &ctx, &owner, trial.id, &change("Second version."))?;
    let abandoned = deps::NoteVersion {
        id: trial.id,
        revision: second.revision,
    };
    deps::set_link(
        &tx,
        ctx.workspace,
        &redactor,
        report,
        deps::Kind::BasedOn,
        &deps::Target::Note(abandoned),
        true,
    )?;
    let undone = write::undo(&tx, &owner, &UndoTarget::Batch(second.batch), 2)?;
    assert_eq!(undone.restored, vec![trial.id]);
    let third = write::update(&tx, &ctx, &owner, trial.id, &change("Third version."))?;
    assert!(third.revision > abandoned.revision);
    let issue = deps::register_issue(
        &tx,
        ctx.workspace,
        &redactor,
        &deps::Target::Note(abandoned),
        "Second run faulty",
        3,
    )?;
    assert_eq!(issues(&tx, report)?, vec![issue]);
    assert_eq!(issues(&tx, abandoned)?, vec![issue]);
    assert!(deps::warning_lines(&tx, trial.id)?.is_empty());
    Ok(())
}

#[test]
fn duplicate_metadata_merges_keep_the_same_results_warnings_and_reviews() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut conn = open_writable(&dir.path().join("notes.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let ctx = Context {
        redactor: &redactor,
        index: None,
        limits: &Limits::default(),
        now: 1,
        workspace: "research",
        batch: None,
    };
    let owner = Author::cli(0);
    let tx = write::begin(&mut conn)?;
    let first = add(&tx, &ctx, "Trial A", "Used stop engine A.", "fact")?;
    let independent = add(&tx, &ctx, "Trial B", "Used stop engine B.", "fact")?;
    let report = add(
        &tx,
        &ctx,
        "Comparison",
        "Uses the original trial A.",
        "fact",
    )?;
    let evidence = add(
        &tx,
        &ctx,
        "Evidence",
        "Rechecked the larger sample.",
        "fact",
    )?;
    let a: deps::Target = "data:stops@a".parse()?;
    let b: deps::Target = "data:stops@b".parse()?;
    for (note, target) in [(first, &a), (independent, &b)] {
        deps::set_link(
            &tx,
            ctx.workspace,
            &redactor,
            note,
            deps::Kind::UsesVersion,
            target,
            true,
        )?;
    }
    deps::set_link(
        &tx,
        ctx.workspace,
        &redactor,
        report,
        deps::Kind::BasedOn,
        &deps::Target::Note(first),
        true,
    )?;
    let stop = deps::register_issue(&tx, ctx.workspace, &redactor, &a, "Wrong stop fill", 2)?;
    let sampling = deps::register_issue(&tx, ctx.workspace, &redactor, &a, "Sampling gap", 3)?;
    deps::review(
        &tx,
        ctx.workspace,
        &redactor,
        (first, sampling),
        deps::Review::Rechecked(evidence),
        "The sample was rerun",
        4,
    )?;

    let draft = |title: &str, body: &str, label: &str| Draft {
        category: "fact".into(),
        title: title.into(),
        body: body.into(),
        labels: vec![label.into()],
        ..Draft::default()
    };
    let single = write::add(
        &tx,
        &ctx,
        &owner,
        &draft("Trial A", "Used stop engine A.", "checked"),
    )?;
    assert_eq!(single.action, "duplicate");
    assert_eq!(single.id, first.id);
    assert!(single.revision > first.revision);
    let single_version = deps::NoteVersion {
        id: single.id,
        revision: single.revision,
    };
    assert_eq!(issues(&tx, single_version)?, vec![stop]);
    assert_eq!(deps::links(&tx, single_version)?[0].target, a.to_string());
    tx.commit()?;

    let tx = write::begin(&mut conn)?;
    let batch = write::begin_batch(&tx, &owner, "write", 5)?;
    let batch_ctx = Context {
        batch: Some(&batch),
        now: 5,
        ..ctx
    };
    let batched = write::add(
        &tx,
        &batch_ctx,
        &owner,
        &draft("Trial A", "Used stop engine A.", "batched"),
    )?;
    let mut comparison = draft("Trial B", "Used stop engine B.", "compared");
    comparison.links.push(write::LinkInput {
        kind: "see".into(),
        target: format!("note-{}", first.id),
    });
    let other = write::add(&tx, &batch_ctx, &owner, &comparison)?;
    assert_eq!(batched.batch, batch);
    assert_eq!(other.batch, batch);
    let latest = deps::NoteVersion {
        id: batched.id,
        revision: batched.revision,
    };
    let unrelated = deps::NoteVersion {
        id: other.id,
        revision: other.revision,
    };
    assert!(latest.revision > single_version.revision);
    assert!(issues(&tx, unrelated)?.is_empty());

    let late = deps::register_issue(
        &tx,
        ctx.workspace,
        &redactor,
        &deps::Target::Note(first),
        "Original verdict was wrong",
        6,
    )?;
    let new_pin = deps::register_issue(
        &tx,
        ctx.workspace,
        &redactor,
        &deps::Target::Note(latest),
        "Issue pinned to newest revision",
        7,
    )?;
    deps::reconcile(&tx, ctx.workspace)?;
    tx.commit()?;

    assert_eq!(issues(&conn, first)?, vec![stop, late]);
    assert_eq!(issues(&conn, single_version)?, vec![stop, late]);
    assert_eq!(issues(&conn, latest)?, vec![stop, late, new_pin]);
    assert_eq!(issues(&conn, report)?, vec![stop, sampling, late]);
    assert!(issues(&conn, unrelated)?.is_empty());
    assert_eq!(deps::links(&conn, unrelated)?[0].target, b.to_string());
    Ok(())
}
