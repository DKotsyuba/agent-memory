//! Writer, journal, projection and ranking tests over private temporary stores.

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{
    Author, FieldKind, Limits, NoteError,
    project::fast_path,
    read::{ListQuery, fresh, list, show, status},
    write::{self, Change, Context, Draft, LinkInput, UndoTarget},
};
use crate::redact::Redactor;

const NOW: i64 = 1_796_000_000_000;

struct Fixture {
    _dir: tempfile::TempDir,
    notes: Connection,
    index: Connection,
    redactor: Redactor,
    limits: Limits,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let notes = super::open_writable(&dir.path().join("notes.sqlite"))?;
        let index = crate::store::writable(&dir.path().join("index.sqlite"))?;
        Ok(Self {
            _dir: dir,
            notes,
            index,
            redactor: Redactor::with_key(None)?,
            limits: Limits::default(),
        })
    }

    fn forget(&mut self, id: i64, now: i64) -> Result<write::Outcome> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now,
            workspace: "ws",
            batch: None,
        };
        let outcome = write::forget(&tx, &ctx, &agent(), id, "obsolete")?;
        tx.commit()?;
        Ok(outcome)
    }

    fn add(&mut self, author: &Author, draft: &Draft, now: i64) -> Result<write::Outcome> {
        self.add_in("ws", author, draft, now)
    }

    /// Add a note under the selected workspace in the private store.
    fn add_in(
        &mut self,
        workspace: &str,
        author: &Author,
        draft: &Draft,
        now: i64,
    ) -> Result<write::Outcome> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now,
            workspace,
            batch: None,
        };
        let outcome = write::add(&tx, &ctx, author, draft)?;
        tx.commit()?;
        Ok(outcome)
    }

    fn update(&mut self, id: i64, change: &Change, now: i64) -> Result<write::Outcome> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now,
            workspace: "ws",
            batch: None,
        };
        let outcome = write::update(&tx, &ctx, &agent(), id, change)?;
        tx.commit()?;
        Ok(outcome)
    }
}

fn agent() -> Author {
    Author {
        kind: "run".into(),
        id: Some("ag-20261209-000000-abcdef0123".into()),
        launch: Some("00000000-0000-0000-0000-000000000001".into()),
        model: Some("claude-sonnet-5-5".into()),
        uid: 1000,
        verified: false,
        client: Some("test/1".into()),
        exempt: false,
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

/// Categories, sizes, labels, fields and the link-kind matrix are validated, and secrets
/// never reach any stored column or the journal.
#[test]
fn validation_and_redaction() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    assert_eq!(super::CATEGORIES.len(), 9);
    let bad = f.add(&a, &draft("rumor", "t", "b"), NOW).failure();
    assert_eq!(code(&bad), "note_invalid");
    assert!(bad.to_string().contains("task"));
    let long = f
        .add(&a, &draft("fact", &"x".repeat(121), "b"), NOW)
        .failure();
    assert_eq!(code(&long), "note_too_large");
    let big = f
        .add(&a, &draft("fact", "t", &"y".repeat(4001)), NOW)
        .failure();
    assert_eq!(code(&big), "note_too_large");
    let secret = f
        .add(&a, &draft("fact", "t", "token = abcdefghijklmnop"), NOW)
        .failure();
    assert!(secret.to_string().contains("mostly secret"), "{secret}");
    let mut labels = draft("fact", "t", "b");
    labels.labels = vec!["Has Space".into()];
    assert_eq!(code(&f.add(&a, &labels, NOW).failure()), "note_invalid");
    let mut link = draft("fact", "t", "b");
    link.links = vec![LinkInput {
        kind: "triggered_by".into(),
        target: "note-1".into(),
    }];
    let wrong = f.add(&a, &link, NOW).failure();
    assert!(
        wrong.to_string().contains("not allowed for fact"),
        "{wrong}"
    );
    let mut task = draft("task", "Ship notes", "Phase one");
    task.fields = json!({"status": "someday"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    assert_eq!(code(&f.add(&a, &task, NOW).failure()), "note_invalid");
    // Every refusal names what it accepts.
    let mut d = draft("decision", "t", "b");
    d.fields = json!({"mood": "calm"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    let who = f.add(&a, &d, NOW).failure();
    assert!(
        who.to_string().contains(
            "note_invalid: fields.mood: unknown field for decision; allowed: status, decided_by, decided_at, rationale, alternatives"
        ),
        "{who}"
    );
    let mut d = draft("decision", "t", "b");
    d.fields = json!({"decided_by": "committee"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    let who = f.add(&a, &d, NOW).failure();
    assert!(
        who.to_string()
            .contains("note_invalid: fields.decided_by: use one of owner, orchestrator, agent"),
        "{who}"
    );
    let mut d = draft("task", "t", "b");
    d.fields = json!({"parent": "later"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    assert!(
        f.add(&a, &d, NOW)
            .failure()
            .to_string()
            .contains("fields.parent: expected note-N of an existing task note")
    );
    f.add(
        &a,
        &draft("fact", "Anchor", "A note other notes can link to."),
        NOW,
    )?;
    let mut link = draft("gotcha", "t", "b");
    link.links = vec![
        LinkInput {
            kind: "triggered_by".into(),
            target: "note-1".into(),
        },
        LinkInput {
            kind: "applies_to".into(),
            target: "note-1".into(),
        },
        LinkInput {
            kind: "triggered_by".into(),
            target: "notafile".into(),
        },
        LinkInput {
            kind: "fixed_by".into(),
            target: "app@nothex".into(),
        },
        LinkInput {
            kind: "triggered_by".into(),
            target: " ".into(),
        },
    ];
    for needle in [
        "note_invalid: links: triggered_by links accept code/symbol targets, not note",
        "note_invalid: links: link kind is not allowed for gotcha; allowed: triggered_by, fixed_by, seen_in, see",
        "note_invalid: links: unrecognized link target; use repo@rev:path:A-B, repo@rev:path, symbol:<key>, repo@<sha>, repo:<glob>, ag-…, pool-… or note-N",
        "note_invalid: links: unrecognized commit target; a commit link is repo@<sha>",
        "note_invalid: links: a link target is 1-1024 bytes and holds no credential; use repo@rev:path:A-B, repo@rev:path, symbol:<key>, repo@<sha>, repo:<glob>, ag-…, pool-… or note-N",
    ] {
        let text = f.add(&a, &link.clone(), NOW).failure().to_string();
        assert!(text.contains(needle), "{needle}\n{text}");
        link.links.remove(0);
    }
    let mut d = draft("fact", "t", "b");
    d.labels = (0..9).map(|n| format!("label{n}")).collect();
    assert!(
        f.add(&a, &d, NOW)
            .failure()
            .to_string()
            .contains("note_too_large: labels: at most 8 labels")
    );
    let mut d = draft("fact", "t", "b");
    d.state = Some("draft".into());
    assert!(
        f.add(&a, &d, NOW)
            .failure()
            .to_string()
            .contains("note_invalid: state: use active or unverified")
    );
    let bad = f.add(&a, &draft("rumor", "t", "b"), NOW).failure();
    assert!(
        bad.to_string()
            .contains("note_invalid: category: use one of fact, decision, convention, gotcha, howto, todo, task, document"),
        "{bad}"
    );
    // The help text follows the validation tables: every field, kind and choice is listed.
    let help = super::shape_help();
    assert_eq!(
        help,
        "fact: source_hint; links about(code|file|symbol|path_glob) source(report|pool|commit|code|file) \
         see(note|code|file). \
         decision: status=accepted|rejected|proposed (default accepted), decided_by=owner|orchestrator|agent, \
         decided_at, rationale, alternatives; links affects(code|file|symbol|path_glob|note) \
         decided_in(report|pool|code|file) implemented_by(commit) see(note|code|file). Link each document or note this decision makes outdated with affects. \
         convention: strength=must|should (default should); links applies_to(path_glob|file|symbol) \
         example(code) see(note|code|file). \
         gotcha: symptom, trigger, workaround, severity=low|med|high; links triggered_by(code|symbol) \
         fixed_by(commit) seen_in(report) see(note|code|file). \
         howto: command, verified_at, verified_by, prereqs; links uses(code|file) verified_by(report) \
         requires(note). \
         todo: status=open|done (default open); links touches(code|file|symbol) from(report|pool|code|file) \
         done_by(commit) see(note|code|file). \
         task: status=backlog|open|in_progress|blocked|done|cancelled (default open), priority=p0|p1|p2|p3, \
         assignee, parent=note-N of a task note; links touches(code|file|symbol) from(report|pool|code|file) \
         done_by(commit) blocked_by(note) see(note|code|file). \
         document: doc_kind=plan|research|analysis|review|spec (required), \
         status=draft|current|superseded (default draft), summary (required, ≤300 chars); \
         links about(code|file|symbol|path_glob) see(note|code|file). \
         experiment: subject (required), hypothesis (required), code_version (required), dataset_id (required), \
         dataset_version (required), period_start (required), period_end (required), methodology (required), \
         parameters=object (required), metrics=object (required), limitations (required), verdict (required), \
         market_regime, cost_model; links run(report|pool|note) report(report|code|file|note) \
         source(code|file|commit|report|pool|note) known_issue(note) fixes(note) rerun_of(note) see(note|code|file)."
    );
    assert_eq!(
        super::limits_help(),
        "title ≤120 chars, body ≤4000 bytes (task ≤16000, document ≤65536), labels ≤8, links ≤16"
    );
    assert_eq!(
        super::target_help(),
        "code repo@rev:path:A-B · file repo@rev:path · symbol symbol:<key> · commit repo@<sha> · \
         path_glob repo:<glob> · report ag-… · pool pool-… · note note-N"
    );
    for category in super::CATEGORIES {
        for field in category.fields {
            match field.kind {
                FieldKind::Choice(values) => {
                    let spelled = format!("{}={}", field.name, values.join("|"));
                    assert!(help.contains(&spelled), "{spelled}");
                }
                FieldKind::NoteRef(_) | FieldKind::Text | FieldKind::Object => {
                    assert!(help.contains(&format!(" {}", field.name)), "{}", field.name);
                }
            }
        }
        for (kind, _) in category.links {
            assert!(help.contains(&format!("{kind}(")), "{kind}");
        }
    }

    let mut redacted = draft(
        "gotcha",
        "Socket refresh is owner-only",
        "Calls fail for other users.\nAuthorization: Bearer abcdefghijklmnopqrstuvwxyz\nUse the owner UID.",
    );
    redacted.fields =
        json!({"workaround": "export API_TOKEN=supersecretvalue123", "severity": "HIGH"})
            .as_object()
            .cloned()
            .unwrap_or_default();
    let added = f.add(&a, &redacted, NOW)?;
    assert_eq!(added.action, "added");
    assert_eq!(added.redacted, 2);
    let dump: String = f.notes.query_row(
        "SELECT group_concat(coalesce(before,'')||coalesce(after,'')) FROM note_journal",
        [],
        |r| r.get(0),
    )?;
    let stored: String = f.notes.query_row(
        "SELECT n.body||e.workaround FROM notes n JOIN note_gotcha e ON e.note_id=n.id",
        [],
        |r| r.get(0),
    )?;
    for text in [&dump, &stored] {
        assert!(!text.contains("abcdefghijklmnopqrstuvwxyz"));
        assert!(!text.contains("supersecretvalue123"));
    }
    assert!(show(&f.notes, added.id, None)?.contains("severity: high"));
    Ok(())
}

/// An exact duplicate merges labels; a near duplicate is written and reported.
#[test]
fn exact_and_near_duplicates() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let first = f.add(
        &a,
        &draft("gotcha", "Refresh holds one write transaction", "The refresh holds one IMMEDIATE write transaction for the whole build, embedding included."),
        NOW,
    )?;
    let mut again = draft(
        "gotcha",
        "refresh  holds one WRITE transaction",
        "The refresh holds one IMMEDIATE write transaction for the whole build, embedding included.",
    );
    again.labels = vec!["sqlite".into()];
    let dup = f.add(&a, &again, NOW + 1)?;
    assert_eq!((dup.action, dup.id), ("duplicate", first.id));
    assert_eq!(dup.labels, vec!["sqlite".to_owned()]);
    let near = f.add(
        &a,
        &draft("gotcha", "Refresh holds one write transaction during build", "The refresh holds one IMMEDIATE write transaction for the whole build, embedding included too."),
        NOW + 2,
    )?;
    assert_eq!(near.action, "added");
    assert_eq!(near.similar.first().map(|s| s.id), Some(first.id));
    Ok(())
}

/// Update bumps revisions with optimistic concurrency; accepted decisions must be
/// superseded; supersede and forget leave the live set; tasks validate parents and filter
/// by status.
#[test]
fn update_supersede_forget_and_tasks() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let fact = f.add(
        &a,
        &draft(
            "fact",
            "Pack clamps budgets",
            "Budgets above 8 KiB are clamped.",
        ),
        NOW,
    )?;
    let updated = f.update(
        fact.id,
        &Change {
            body: Some("Budgets above 8192 bytes are clamped and continued.".into()),
            add_labels: vec!["pack".into()],
            expect_revision: Some(1),
            ..Change::default()
        },
        NOW + 10,
    )?;
    assert_eq!(updated.revision, 2);
    let stale = f
        .update(
            fact.id,
            &Change {
                title: Some("x".into()),
                expect_revision: Some(1),
                ..Change::default()
            },
            NOW + 11,
        )
        .failure();
    assert_eq!(code(&stale), "note_conflict");

    let decision = f.add(
        &a,
        &draft(
            "decision",
            "Notes live in notes.sqlite",
            "A separate store keeps writes fast.",
        ),
        NOW,
    )?;
    let reword = f
        .update(
            decision.id,
            &Change {
                body: Some("Changed.".into()),
                ..Change::default()
            },
            NOW + 12,
        )
        .failure();
    assert!(reword.to_string().contains("memory_note_supersede"));
    let tx = write::begin(&mut f.notes)?;
    let ctx = Context {
        redactor: &f.redactor,
        index: Some(&f.index),
        limits: &f.limits,
        now: NOW + 13,
        workspace: "ws",
        batch: None,
    };
    let replaced = write::supersede(
        &tx,
        &ctx,
        &a,
        decision.id,
        &draft(
            "",
            "Notes live in notes.sqlite with WAL",
            "A separate WAL store keeps writes fast.",
        ),
        Some("WAL added"),
    )?;
    assert_eq!(replaced.replaced, Some(decision.id));
    assert_eq!(replaced.category, "decision");
    let forgotten = write::forget(&tx, &ctx, &a, fact.id, "obsolete")?;
    assert_eq!(forgotten.state, "forgotten");
    tx.commit()?;
    let active = list(&f.notes, &ListQuery::default(), None, "ws")?;
    assert_eq!(active.total, 1);
    assert!(
        show(&f.notes, decision.id, None)?.contains(&format!("Superseded by note-{}", replaced.id))
    );

    let parent = f.add(
        &a,
        &draft(
            "task",
            "Ship notes phase one",
            "Deliver write, list and search.",
        ),
        NOW,
    )?;
    let mut child = draft("task", "Write the fast path", "Project dirty notes.");
    child.fields = json!({"status": "in_progress", "priority": "p1", "parent": format!("note-{}", parent.id), "assignee": "ag-worker"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    let child = f.add(&a, &child, NOW)?;
    let mut orphan = draft("task", "Bad parent", "Parent is a fact.");
    orphan.fields = json!({"parent": format!("note-{}", decision.id)})
        .as_object()
        .cloned()
        .unwrap_or_default();
    assert_eq!(code(&f.add(&a, &orphan, NOW).failure()), "note_invalid");
    let cycle = f
        .update(
            parent.id,
            &Change {
                fields: json!({"parent": format!("note-{}", child.id)})
                    .as_object()
                    .cloned(),
                ..Change::default()
            },
            NOW + 20,
        )
        .failure();
    assert!(cycle.to_string().contains("cycle"));
    let doing = list(
        &f.notes,
        &ListQuery {
            category: Some("task".into()),
            status: Some("in_progress".into()),
            ..ListQuery::default()
        },
        None,
        "ws",
    )?;
    assert_eq!(doing.items.len(), 1);
    assert_eq!(doing.items[0].status.as_deref(), Some("in_progress"));
    let children = list(
        &f.notes,
        &ListQuery {
            parent: Some(format!("note-{}", parent.id)),
            ..ListQuery::default()
        },
        None,
        "ws",
    )?;
    assert_eq!(children.items[0].id, format!("note-{}", child.id));
    assert!(status(&f.notes)?.0.contains("2 open tasks"));
    Ok(())
}

/// `append` extends the body as a new paragraph in one revision, separately from `body`, and
/// the joined text obeys the body size limit.
#[test]
fn append_extends_the_body_as_a_paragraph() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let fact = f.add(
        &a,
        &draft(
            "fact",
            "Uploads retry",
            "A fixed budget bounds upload latency.",
        ),
        NOW,
    )?;
    let appended = f.update(
        fact.id,
        &Change {
            append: Some("The retry cap lives in upload_retry_budget.".into()),
            ..Change::default()
        },
        NOW + 1,
    )?;
    assert_eq!((appended.action, appended.revision), ("updated", 2));
    let shown = show(&f.notes, fact.id, None)?;
    assert!(
        shown.contains(
            "A fixed budget bounds upload latency.\n\nThe retry cap lives in upload_retry_budget."
        ),
        "{shown}"
    );
    // An empty paragraph is refused, and body and append cannot be combined.
    let empty = f
        .update(
            fact.id,
            &Change {
                append: Some("   ".into()),
                ..Change::default()
            },
            NOW + 2,
        )
        .failure();
    assert_eq!(code(&empty), "note_invalid");
    let both = f
        .update(
            fact.id,
            &Change {
                body: Some("Replaced.".into()),
                append: Some("More.".into()),
                ..Change::default()
            },
            NOW + 3,
        )
        .failure();
    assert_eq!(code(&both), "note_invalid");
    assert!(both.to_string().contains("either body or append"), "{both}");
    // The limit applies to the joined body, with the body's own clear error.
    let too_long = f
        .update(
            fact.id,
            &Change {
                append: Some("x".repeat(f.limits.body_max_bytes)),
                ..Change::default()
            },
            NOW + 4,
        )
        .failure();
    assert_eq!(code(&too_long), "note_too_large");
    assert!(too_long.to_string().contains("4000 bytes"), "{too_long}");
    Ok(())
}

/// `backlog` is a valid task status: stored, moved to and from every other status
/// (statuses have no transition table), listed by filter, and left out of the open-task count.
#[test]
fn backlog_status_is_stored_listed_and_not_open_work() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let fields = |status: &str| json!({"status": status}).as_object().cloned();
    let mut wish = draft("task", "Maybe add dark mode", "An owner wish, not decided.");
    wish.fields = fields("backlog").unwrap_or_default();
    let wish = f.add(&a, &wish, NOW)?;
    let mut queued = draft("task", "Fix the parser", "Decided and queued.");
    queued.fields = fields("open").unwrap_or_default();
    f.add(&a, &queued, NOW)?;
    let listed = |f: &Fixture, status: &str| -> Result<Vec<String>> {
        Ok(list(
            &f.notes,
            &ListQuery {
                category: Some("task".into()),
                status: Some(status.into()),
                ..ListQuery::default()
            },
            None,
            "ws",
        )?
        .items
        .into_iter()
        .map(|item| item.id)
        .collect())
    };
    let id = format!("note-{}", wish.id);
    assert_eq!(listed(&f, "backlog")?, vec![id.clone()]);
    assert_eq!(listed(&f, "open")?.len(), 1);
    assert!(
        status(&f.notes)?
            .0
            .contains("1 open tasks · 1 backlog tasks")
    );
    // Every move to and from backlog is allowed.
    let mut now = NOW + 10;
    for status in [
        "open",
        "backlog",
        "in_progress",
        "backlog",
        "cancelled",
        "backlog",
        "done",
    ] {
        now += 10;
        f.update(
            wish.id,
            &Change {
                fields: fields(status),
                ..Change::default()
            },
            now,
        )?;
        assert!(listed(&f, status)?.contains(&id), "{status}");
    }
    assert!(listed(&f, "backlog")?.is_empty());
    Ok(())
}

/// Undo restores the before snapshot, skips entries changed later and is itself undoable.
#[test]
fn journal_undo_and_redo() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let note = f.add(
        &a,
        &draft("howto", "Run the gate", "cargo xtask check"),
        NOW,
    )?;
    let gone = f.forget(note.id, NOW + 1)?;
    let tx = write::begin(&mut f.notes)?;
    let undo = write::undo(
        &tx,
        &Author::cli(0),
        &UndoTarget::Batch(gone.batch.clone()),
        NOW + 2,
    )?;
    tx.commit()?;
    assert_eq!(undo.restored, vec![note.id]);
    assert!(write::snapshot(&f.notes, note.id)?.is_some_and(|s| s.state == "active"));
    let tx = write::begin(&mut f.notes)?;
    let again = write::undo(
        &tx,
        &Author::cli(0),
        &UndoTarget::Batch(gone.batch.clone()),
        NOW + 3,
    );
    assert_eq!(code(&again.failure()), "note_conflict");
    let redo = write::undo(
        &tx,
        &Author::cli(0),
        &UndoTarget::Batch(undo.batch.clone()),
        NOW + 3,
    )?;
    tx.commit()?;
    assert_eq!(redo.restored, vec![note.id]);
    assert!(write::snapshot(&f.notes, note.id)?.is_some_and(|s| s.state == "forgotten"));

    // Undoing the add after a later change is a conflict and changes nothing.
    let other = f.add(
        &a,
        &draft("fact", "Gate is offline", "Checks run with --offline."),
        NOW,
    )?;
    f.update(
        other.id,
        &Change {
            add_labels: vec!["gate".into()],
            ..Change::default()
        },
        NOW + 5,
    )?;
    let tx = write::begin(&mut f.notes)?;
    let conflict = write::undo(
        &tx,
        &Author::cli(0),
        &UndoTarget::Batch(other.batch.clone()),
        NOW + 6,
    )?;
    tx.commit()?;
    assert!(conflict.restored.is_empty());
    assert!(
        conflict.conflicts[0].contains("changed after this entry by update"),
        "{conflict:?}"
    );
    let log = super::read::journal(&f.notes, None, Some(note.id), 10)?;
    assert!(log.contains("undo") && log.contains("forget"), "{log}");
    Ok(())
}

/// Hourly add quotas come from the journal with an injected clock; exempt authors pass.
#[test]
fn quotas_use_a_sliding_window() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.adds_per_hour = 2;
    let a = agent();
    let one = f.add(&a, &draft("fact", "one", "first fact"), NOW)?;
    assert_eq!(one.quota.map(|q| (q.used, q.limit)), Some((1, 2)));
    f.add(&a, &draft("fact", "two", "second fact"), NOW + 1)?;
    let third = f
        .add(&a, &draft("fact", "three", "third fact"), NOW + 2)
        .failure();
    assert_eq!(code(&third), "note_quota");
    assert!(third.to_string().contains("memory_note_update"));
    let mut owner = agent();
    owner.exempt = true;
    assert!(
        f.add(&owner, &draft("fact", "owner", "owner fact"), NOW + 3)?
            .quota
            .is_none()
    );
    f.add(
        &a,
        &draft("fact", "later", "an hour later"),
        NOW + 3_600_001,
    )?;
    Ok(())
}

/// The fast path projects chunk, node and edges once, is idempotent, hides dirty rows
/// through the fresh lane, and removes forgotten notes.
#[test]
fn projection_fast_path_and_fresh_lane() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let first = f.add(
        &a,
        &draft(
            "gotcha",
            "Ledger sync stalls",
            "The ledgerproof sync stalls when the outbox is full.",
        ),
        NOW,
    )?;
    let mut second = draft(
        "convention",
        "Name ledger tables in singular",
        "Ledgerproof tables use singular names.",
    );
    second.links = vec![LinkInput {
        kind: "see".into(),
        target: format!("note-{}", first.id),
    }];
    second.links.push(LinkInput {
        kind: "applies_to".into(),
        target: "repo:src/**/*.sql".into(),
    });
    let second = f.add(&a, &second, NOW)?;
    let lane = fresh(&f.notes, "\"ledgerproof\"")?;
    assert_eq!(lane.hits.len(), 2);
    assert_eq!(lane.hidden.len(), 2);
    let report = fast_path(&mut f.index, &f.notes, None)?;
    assert_eq!(report.projected, 2);
    let generation = crate::store::meta(&f.index, "generation")?;
    assert_eq!(fast_path(&mut f.index, &f.notes, None)?, Default::default());
    assert_eq!(crate::store::meta(&f.index, "generation")?, generation);
    assert!(fresh(&f.notes, "\"ledgerproof\"")?.hits.is_empty());
    assert_eq!(
        crate::store::lexical(&f.index, "\"ledgerproof\"", 5)?.len(),
        2
    );
    let edge: String = f.index.query_row(
        "SELECT e.type FROM edges e JOIN nodes s ON s.id=e.src JOIN nodes d ON d.id=e.dst WHERE s.ref=? AND d.ref=?",
        [format!("note-{}", second.id), format!("note-{}", first.id)],
        |r| r.get(0),
    )?;
    assert_eq!(edge, "note_see");
    let footer = super::project::attached(
        &f.index,
        &["repo@0123456789012345678901234567890123456789:src/db/ledger.sql:1-3".into()],
        &Default::default(),
    )?;
    assert!(footer.is_some_and(|text| text.contains("convention (should)")));
    f.forget(first.id, NOW + 5)?;
    assert!(
        fresh(&f.notes, "\"ledgerproof\"")?
            .hidden
            .contains(&format!("note-{}", first.id))
    );
    assert_eq!(fast_path(&mut f.index, &f.notes, None)?.removed, 1);
    assert_eq!(
        crate::store::lexical(&f.index, "\"ledgerproof\"", 5)?.len(),
        1
    );
    // The see edge into the forgotten note went with its node; the other note survives.
    let edges: i64 = f
        .index
        .query_row("SELECT count(*) FROM edges", [], |r| r.get(0))?;
    assert_eq!(edges, 0);
    Ok(())
}

/// Unverified notes always rank below documentation; at most two note seeds per page;
/// closed todos leave search unless the query asks for todos.
#[test]
fn ranking_tiers_and_seed_cap() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let rows = crate::chunk::chunks(
        crate::chunk::Origin::GitFile {
            repo: "repo",
            rev: "0123456789012345678901234567890123456789",
            path: "guide.md",
            kind: crate::classify::FileKind::Doc,
        },
        None,
        "guide",
        "The zephyr outbox drains every minute.",
    );
    let tx = f.index.transaction()?;
    crate::store::insert(&tx, &rows, None)?;
    tx.commit()?;
    let mut doubt = draft(
        "gotcha",
        "Zephyr outbox drains zephyr zephyr",
        "Zephyr outbox zephyr drains zephyr every zephyr minute zephyr.",
    );
    doubt.state = Some("unverified".into());
    f.add(&a, &doubt, NOW)?;
    for i in 0..3 {
        f.add(
            &a,
            &draft(
                "fact",
                &format!("Zephyr outbox fact {i}"),
                &format!("Zephyr outbox detail {i}."),
            ),
            NOW,
        )?;
    }
    let mut done = draft(
        "todo",
        "Zephyr outbox cleanup",
        "Zephyr outbox cleanup is finished.",
    );
    done.fields = json!({"status": "done"})
        .as_object()
        .cloned()
        .unwrap_or_default();
    f.add(&a, &done, NOW)?;
    fast_path(&mut f.index, &f.notes, None)?;
    let mut search = crate::search::Search::new(&f.index, None, &f.redactor)?;
    let hits = search.query("zephyr outbox drains", 10)?;
    let refs: Vec<_> = hits
        .iter()
        .map(|h| (h.role.as_str(), h.tag.clone()))
        .collect();
    assert_eq!(hits[0].role, "doc", "{refs:?}");
    assert_eq!(
        hits.iter().filter(|h| h.role == "note").count(),
        2,
        "{refs:?}"
    );
    assert!(
        hits.iter().all(|h| h.tag.as_deref() != Some("UNVERIFIED")),
        "{refs:?}"
    );
    assert!(!hits.iter().any(|h| h.hit.title.contains("cleanup")));
    let about = search.query("zephyr outbox todo notes", 10)?;
    assert!(about.iter().any(|h| h.hit.title.contains("cleanup")));
    let last = about.last().map(|h| h.tag.clone());
    assert_eq!(last, Some(Some("UNVERIFIED".into())));
    Ok(())
}

/// A v9 index migrates to v10 with unchanged chunk ids, vectors and FTS, and then admits
/// note chunks.
#[test]
fn index_v9_migrates_in_place() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.sqlite");
    {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut permissions = file.metadata()?.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
        file.set_permissions(permissions)?;
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("../schema.sql"))?;
        for sql in [
            include_str!("../graph/v2.sql"),
            include_str!("../graph/v3.sql"),
            include_str!("../graph/v4.sql"),
            include_str!("../graph/v5.sql"),
            include_str!("../graph/v6.sql"),
        ] {
            conn.execute_batch(sql)?;
        }
        conn.execute_batch("DROP TABLE embeddings_v5;")?;
        for sql in [
            include_str!("../graph/v7.sql"),
            include_str!("../graph/v8.sql"),
            include_str!("../graph/v9.sql"),
        ] {
            conn.execute_batch(sql)?;
        }
        conn.pragma_update(None, "application_id", 0x414D454D)?;
        conn.pragma_update(None, "user_version", 9)?;
        conn.execute_batch(
            "INSERT INTO chunks(id,ref,source,role,first_line,last_line,title,body)
               VALUES(41,'doc-ref','doc','doc',1,1,'Guide','quasarword lives here');
             INSERT INTO embeddings VALUES(41,'m',2,x'0000803F00000000');
             INSERT INTO nodes(id,ref,kind,title) VALUES(7,'doc-ref','file','Guide');
             INSERT INTO chunk_nodes VALUES(41,7);",
        )?;
        let note = conn.execute(
            "INSERT INTO chunks(ref,source,role,first_line,last_line,title,body) VALUES('note-1','note','note',1,1,'t','b')",
            [],
        );
        assert!(note.is_err());
    }
    let conn = crate::store::writable(&path)?;
    assert_eq!(crate::store::lexical(&conn, "\"quasarword\"", 5)?, vec![41]);
    let kept: (i64, i64) = conn.query_row(
        "SELECT (SELECT count(*) FROM embeddings WHERE chunk_id=41),(SELECT count(*) FROM chunk_nodes WHERE chunk_id=41)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(kept, (1, 1));
    conn.execute(
        "INSERT INTO chunks(ref,source,role,first_line,last_line,title,body) VALUES('note-1','note','note',1,1,'t','b')",
        [],
    )?;
    conn.execute("DELETE FROM chunks WHERE id=41", [])?;
    let cascade: i64 = conn.query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))?;
    assert_eq!(cascade, 0);
    assert!(crate::store::lexical(&conn, "\"quasarword\"", 5)?.is_empty());
    Ok(())
}

impl Fixture {
    fn supersede(&mut self, id: i64, draft: &Draft, now: i64) -> Result<write::Outcome> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now,
            workspace: "ws",
            batch: None,
        };
        let outcome = write::supersede(&tx, &ctx, &agent(), id, draft, Some("changed"))?;
        tx.commit()?;
        Ok(outcome)
    }

    fn undo(&mut self, batch: &str, now: i64) -> Result<write::UndoReport> {
        let tx = write::begin(&mut self.notes)?;
        let report = write::undo(&tx, &Author::cli(0), &UndoTarget::Batch(batch.into()), now)?;
        tx.commit()?;
        Ok(report)
    }
}

fn external(category: &str, title: &str, external_id: &str) -> Draft {
    Draft {
        external_id: Some(external_id.into()),
        ..draft(category, title, &format!("Body of {title}."))
    }
}

/// A tracker id is stored, listed exactly, found by lookup, kept unique among live notes
/// (ASCII case-insensitive) with a refusal naming the holder, carried over by supersede and
/// freed by forget; undoing a supersede restores the old holder.
#[test]
fn external_ids_are_unique_listed_and_follow_supersede() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let task = f.add(&a, &external("task", "Ship the export", " AB-225 "), NOW)?;
    let snap = write::snapshot(&f.notes, task.id)?.ok_or_else(|| anyhow::anyhow!("stored"))?;
    assert_eq!(snap.external_id.as_deref(), Some("AB-225"));
    assert!(show(&f.notes, task.id, None)?.contains("external_id: AB-225"));
    f.add(&a, &external("task", "Review MR", "!386"), NOW)?;
    f.add(&a, &draft("task", "No tracker", "Plain task."), NOW)?;

    // Exact list filter, case-insensitive, no substring matches.
    let by = |f: &Fixture, id: &str| -> Result<Vec<String>> {
        Ok(list(
            &f.notes,
            &ListQuery {
                external_id: Some(id.into()),
                ..ListQuery::default()
            },
            None,
            "ws",
        )?
        .items
        .into_iter()
        .map(|item| item.id)
        .collect())
    };
    assert_eq!(by(&f, "ab-225")?, vec![format!("note-{}", task.id)]);
    assert!(by(&f, "AB-22")?.is_empty());
    assert_eq!(by(&f, "!386")?.len(), 1);
    let found = super::read::by_external_id(&f.notes, "ws", "AB-225")?;
    assert_eq!(found[0].id, format!("note-{}", task.id));
    assert_eq!(found[0].external_id.as_deref(), Some("AB-225"));
    assert!(super::read::by_external_id(&f.notes, "ws", "AB 225")?.is_empty());
    assert!(super::read::by_external_id(&f.notes, "other", "AB-225")?.is_empty());

    // A second live note with the same id is refused, naming the holder.
    let twice = f
        .add(&a, &external("decision", "Export format", "ab-225"), NOW)
        .failure();
    assert_eq!(code(&twice), "note_conflict");
    let text = twice.to_string();
    assert!(
        text.contains(&format!(
            "external_id: live note-{} already has this external_id (Ship the export)",
            task.id
        )),
        "{text}"
    );
    // Invalid ids are refused with the accepted shape.
    let bad = f
        .add(&a, &external("task", "Spaced", "AB 225"), NOW)
        .failure();
    assert!(
        bad.to_string()
            .contains("note_invalid: external_id: a tracker id such as AB-225 or !386"),
        "{bad}"
    );
    // An exact duplicate text adopts the id instead of adding a note.
    let plain = f.add(&a, &draft("fact", "Gate", "Runs offline."), NOW)?;
    let same = f.add(
        &a,
        &Draft {
            external_id: Some("GH-7".into()),
            ..draft("fact", "Gate", "Runs offline.")
        },
        NOW,
    )?;
    assert_eq!((same.action, same.id), ("duplicate", plain.id));
    assert_eq!(by(&f, "gh-7")?, vec![format!("note-{}", plain.id)]);

    // Update: taking a held id is refused; setting a free one and clearing work.
    let refused = f
        .update(
            plain.id,
            &Change {
                external_id: Some("AB-225".into()),
                ..Change::default()
            },
            NOW + 1,
        )
        .failure();
    assert_eq!(code(&refused), "note_conflict");
    f.update(
        plain.id,
        &Change {
            external_id: Some(String::new()),
            ..Change::default()
        },
        NOW + 1,
    )?;
    assert!(by(&f, "GH-7")?.is_empty());

    // Supersede keeps the id on the replacement; undo brings the old holder back.
    let replaced = f.supersede(
        task.id,
        &draft("task", "Ship the CSV export", "Scope narrowed to CSV."),
        NOW + 2,
    )?;
    assert_eq!(by(&f, "AB-225")?, vec![format!("note-{}", replaced.id)]);
    let all = list(
        &f.notes,
        &ListQuery {
            external_id: Some("AB-225".into()),
            state: Some("all".into()),
            ..ListQuery::default()
        },
        None,
        "ws",
    )?;
    assert_eq!(all.total, 2, "the superseded note keeps its id on record");
    let undone = f.undo(&replaced.batch, NOW + 3)?;
    assert!(undone.conflicts.is_empty(), "{:?}", undone.conflicts);
    assert_eq!(by(&f, "AB-225")?, vec![format!("note-{}", task.id)]);

    // A forgotten holder frees the id.
    f.forget(task.id, NOW + 4)?;
    let again = f.add(
        &a,
        &external("task", "Ship the export again", "AB-225"),
        NOW + 5,
    )?;
    assert_eq!(by(&f, "AB-225")?, vec![format!("note-{}", again.id)]);
    let fts: i64 = f.notes.query_row(
        "SELECT count(*) FROM notes_fts WHERE notes_fts MATCH '\"225\"'",
        [],
        |r| r.get(0),
    )?;
    assert!(fts >= 1, "the id is full-text searchable");
    Ok(())
}

/// A version 2 store (before `external_id`) upgrades in place: a read-only open migrates it
/// once and existing notes read unchanged; writes then use the new column.
#[test]
fn notes_store_v2_upgrades_in_place() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    {
        let mut options = std::fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.write(true).create_new(true).open(&path)?;
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute_batch(include_str!("v2.sql"))?;
        conn.execute_batch(
            "PRAGMA application_id=1095585364; PRAGMA user_version=2;
             INSERT INTO notes(category,title,body,text_digest,created_at,updated_at,author_kind,
                 author_uid,workspace,seq)
             VALUES('fact','Old fact','Written by 0.8.10.',x'00',1,1,'cli',0,'ws',1);
             INSERT INTO note_fact(note_id) VALUES(1);",
        )?;
    }
    let conn = super::open_readable(&path)?.ok_or_else(|| anyhow::anyhow!("store exists"))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(version, 6);
    assert!(
        dir.path().join("notes.sqlite.v2.bak").exists(),
        "the old store is copied before the upgrade"
    );
    let old = write::snapshot(&conn, 1)?.ok_or_else(|| anyhow::anyhow!("old note"))?;
    assert_eq!((old.title.as_str(), old.external_id), ("Old fact", None));
    drop(conn);
    let mut notes = super::open_writable(&path)?;
    let index_dir = tempfile::tempdir()?;
    let index = crate::store::writable(&index_dir.path().join("index.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let limits = Limits::default();
    let ctx = Context {
        redactor: &redactor,
        index: Some(&index),
        limits: &limits,
        now: NOW,
        workspace: "ws",
        batch: None,
    };
    let tx = write::begin(&mut notes)?;
    write::update(
        &tx,
        &ctx,
        &Author::cli(0),
        1,
        &Change {
            external_id: Some("AB-1".into()),
            ..Change::default()
        },
    )?;
    let twice = write::add(&tx, &ctx, &agent(), &external("fact", "Other", "ab-1")).failure();
    assert_eq!(code(&twice), "note_conflict");
    tx.commit()?;
    let indexes: i64 = notes.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name='note_live_external'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(indexes, 1);
    assert_eq!(
        write::snapshot(&notes, 1)?
            .and_then(|s| s.external_id)
            .as_deref(),
        Some("AB-1")
    );
    Ok(())
}

fn experiment_draft(evidence: &str, metrics: Value) -> Draft {
    let mut run = draft("experiment", "Synthetic baseline run", "Measured outcomes.");
    run.fields = json!({
        "subject": "stop-execution",
        "hypothesis": "The strategy yields positive return",
        "code_version": "strategy-1.0.0",
        "dataset_id": "ticks",
        "dataset_version": "ticks-build-13",
        "period_start": "2026-01-01",
        "period_end": "2026-02-01",
        "methodology": "Replay stops against recorded bid and ask",
        "parameters": {"window": 24, "folds": [1, 2]},
        "metrics": metrics,
        "limitations": "One instrument",
        "verdict": "Positive return in the sample",
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    run.links.push(LinkInput {
        kind: "run".into(),
        target: evidence.into(),
    });
    run
}

fn experiment_evidence(f: &mut Fixture, title: &str) -> Result<String> {
    let note = f.add(
        &agent(),
        &draft("fact", title, "Recorded experiment output."),
        NOW,
    )?;
    Ok(format!("note-{}", note.id))
}

fn return_metric(value: f64, source: &str, basis: Option<&str>) -> Value {
    json!({"return": {"value": value, "unit": "R", "source": source, "cost_basis": basis}})
}

#[test]
fn experiment_fields_require_reproducibility_and_round_trip() -> Result<()> {
    let mut f = Fixture::new()?;
    let evidence = experiment_evidence(&mut f, "Synthetic benchmark report")?;
    let original = experiment_draft(
        &evidence,
        json!({"latency": {"value": 1.25, "unit": "ms", "source": evidence}}),
    );
    for (field, invalid) in [
        ("hypothesis", Value::Null),
        ("code_version", json!("\n")),
        ("parameters", json!("{}")),
        ("metrics", json!({})),
        ("period_start", json!("2026-01-32")),
        ("period_end", json!("2026-01-01")),
        ("period_end", json!("2026-02-01T04:00:00Z")),
        ("period_end", json!("2026-02-01T04:00:00+00:00")),
        ("verdict", Value::Null),
    ] {
        let mut bad = original.clone();
        bad.fields.insert(field.into(), invalid);
        assert_eq!(
            code(&f.add(&agent(), &bad, NOW).failure()),
            "note_invalid",
            "{field}"
        );
    }
    let mut no_source = original.clone();
    no_source.links.clear();
    assert_eq!(
        code(&f.add(&agent(), &no_source, NOW).failure()),
        "note_invalid"
    );

    let added = f.add(&agent(), &original, NOW)?;
    let repeated = f.add(&agent(), &original, NOW + 1)?;
    assert_ne!(added.id, repeated.id);
    assert_eq!(repeated.action, "added");
    let stored = write::snapshot(&f.notes, added.id)?.context("experiment was saved")?;
    assert_eq!(stored.fields, original.fields);
    let shown = show(&f.notes, added.id, None)?;
    assert!(shown.contains("metrics: {\"latency\""), "{shown}");
    assert!(shown.contains(&evidence), "{shown}");

    let updated = f.update(
        added.id,
        &Change {
            fields: json!({"parameters":{"window":48}}).as_object().cloned(),
            expect_revision: Some(1),
            ..Change::default()
        },
        NOW + 2,
    )?;
    assert_eq!(updated.revision, 2);
    assert_eq!(
        write::snapshot(&f.notes, repeated.id)?
            .context("second run was saved")?
            .fields,
        original.fields
    );
    let cleared = f.update(
        added.id,
        &Change {
            remove_links: vec![evidence.clone()],
            ..Change::default()
        },
        NOW + 3,
    );
    assert_eq!(code(&cleared.failure()), "note_invalid");
    assert_eq!(
        write::snapshot(&f.notes, added.id)?
            .context("experiment still exists")?
            .revision,
        2
    );
    Ok(())
}

#[test]
fn experiment_filters_require_explicit_after_cost_measurements() -> Result<()> {
    let mut f = Fixture::new()?;
    let evidence = experiment_evidence(&mut f, "Synthetic cost report")?;
    let mut make_run = |value, basis, regime, state, model: bool| -> Result<write::Outcome> {
        let mut run = experiment_draft(&evidence, return_metric(value, &evidence, basis));
        run.fields.insert("market_regime".into(), json!(regime));
        if model {
            run.fields.insert(
                "cost_model".into(),
                json!("Fee 1 bp each side, zero slippage"),
            );
        }
        run.state = state;
        f.add(&agent(), &run, NOW)
    };
    assert_eq!(
        code(&make_run(4.0, Some("after_costs"), "sideways", None, false).failure()),
        "note_invalid"
    );
    let qualifying = make_run(4.0, Some("after_costs"), "sideways", None, true)?;
    make_run(27.0, Some("before_costs"), "sideways", None, true)?;
    make_run(7.0, None, "sideways", None, true)?;
    make_run(0.0, Some("after_costs"), "sideways", None, true)?;
    make_run(-3.0, Some("after_costs"), "sideways", None, true)?;
    make_run(4.0, Some("after_costs"), "trend", None, true)?;
    let doubtful = make_run(
        4.0,
        Some("after_costs"),
        "sideways",
        Some("unverified".into()),
        true,
    )?;
    let stale = make_run(4.0, Some("after_costs"), "sideways", None, true)?;
    f.notes.execute(
        "UPDATE notes SET stale_since=?, stale_reason='review needed' WHERE id=?",
        (NOW, stale.id),
    )?;
    let query: ListQuery = serde_json::from_value(json!({
        "experiment": {
            "subject": "stop-execution",
            "market_regime": "sideways",
            "metric": {"name": "return", "unit": "R", "min_exclusive": 0, "after_costs": true}
        },
        "limit": 1
    }))?;
    let result = serde_json::to_value(list(&f.notes, &query, None, "ws")?)?;
    assert_eq!(result["total"], 1);
    assert_eq!(result["items"][0]["id"], format!("note-{}", qualifying.id));
    assert_eq!(result["items"][0]["metric"]["source"], evidence);
    assert_eq!(result["items"][0]["metric"]["cost_basis"], "after_costs");
    assert_eq!(result["experiment"]["metric"]["min_exclusive"], 0.0);
    assert_eq!(
        list(&f.notes, &query, None, "different-workspace")?.total,
        0
    );

    // A version warning removes a matching run from current evidence, but keeps it reviewable.
    {
        use super::dependencies as deps;
        let tx = write::begin(&mut f.notes)?;
        let target = "data:bars@vendor-v1:2-200".parse()?;
        let run = deps::NoteVersion {
            id: qualifying.id,
            revision: qualifying.revision,
        };
        deps::set_link(
            &tx,
            "ws",
            &f.redactor,
            run,
            deps::Kind::UsesVersion,
            &target,
            true,
        )?;
        deps::register_issue(&tx, "ws", &f.redactor, &target, "Incorrect timestamps", NOW)?;
        tx.commit()?;
        assert_eq!(list(&f.notes, &query, None, "ws")?.total, 0);
        let review: ListQuery =
            serde_json::from_value(json!({"category":"experiment","state":"needs_recheck"}))?;
        let rows = list(&f.notes, &review, None, "ws")?;
        assert_eq!(rows.total, 1);
        assert_eq!(rows.items[0].id, format!("note-{}", qualifying.id));
        assert!(!rows.items[0].dependency_warnings.is_empty());
    }

    let query = ListQuery {
        state: Some("unverified".into()),
        ..query
    };
    let page = list(&f.notes, &query, None, "ws")?;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, format!("note-{}", doubtful.id));
    Ok(())
}

/// Discovers a disagreement outside the requested page with no explicit comparison.
#[test]
fn experiment_list_discovers_local_metric_disagreements() -> Result<()> {
    let mut f = Fixture::new()?;
    let first_report = experiment_evidence(&mut f, "Baseline evidence")?;
    let second_report = experiment_evidence(&mut f, "Replication evidence")?;
    let mut baseline = experiment_draft(&first_report, return_metric(4.0, &first_report, None));
    baseline.labels.push("baseline".into());
    let reference = f.add(&agent(), &baseline, NOW)?;
    let agreeing = experiment_draft(&second_report, return_metric(4.0, &second_report, None));
    f.add(&agent(), &agreeing, NOW + 1)?;
    let mut replication =
        experiment_draft(&second_report, return_metric(-2.0, &second_report, None));
    let candidate = f.add(&agent(), &replication, NOW + 2)?;
    replication.repo = Some("other-repo".into());
    f.add(&agent(), &replication, NOW + 3)?;
    replication.repo = None;
    replication
        .fields
        .insert("subject".into(), json!("other-subject"));
    f.add(&agent(), &replication, NOW + 4)?;
    replication
        .fields
        .insert("subject".into(), json!("stop-execution"));
    replication.fields.insert(
        "metrics".into(),
        json!({"drawdown":{"value":-4.0,"unit":"R","source":second_report}}),
    );
    f.add(&agent(), &replication, NOW + 5)?;
    let report = f.add_in(
        "other-workspace",
        &agent(),
        &draft(
            "fact",
            "Isolated evidence",
            "An unrelated workspace's run output.",
        ),
        NOW,
    )?;
    let other_report = format!("note-{}", report.id);
    f.add_in(
        "other-workspace",
        &agent(),
        &experiment_draft(&other_report, return_metric(-3.0, &other_report, None)),
        NOW + 6,
    )?;

    let query = ListQuery {
        category: Some("experiment".into()),
        label: Some("baseline".into()),
        limit: Some(1),
        ..Default::default()
    };
    let before = f.notes.total_changes();
    let page = list(&f.notes, &query, None, "ws")?;
    assert_eq!(page.total, 1);
    assert!(page.items[0].comparison.is_none());
    let conflicts = &page.items[0].experiment_conflicts;
    assert_eq!(conflicts.len(), 1);
    let conflict = serde_json::to_value(&conflicts[0])?;
    assert_eq!(conflict["relation"], "different_results");
    assert_eq!(conflict["reference"], format!("note-{}", reference.id));
    assert_eq!(conflict["candidate"], format!("note-{}", candidate.id));
    assert_eq!(
        conflict["measurements"][0]["reference"]["source"],
        first_report
    );
    assert_eq!(
        conflict["measurements"][0]["candidate"]["source"],
        second_report
    );
    assert!(conflict["review_supersession_of"].is_null());
    assert_eq!(f.notes.total_changes(), before);

    let query = ListQuery {
        category: Some("fact".into()),
        ..Default::default()
    };
    let page = serde_json::to_value(list(&f.notes, &query, None, "ws")?)?;
    assert!(page["items"][0].get("experiment_conflicts").is_none());
    Ok(())
}

#[test]
fn experiment_compares_corrective_reruns_and_explains_incomparable_periods() -> Result<()> {
    let mut f = Fixture::new()?;
    let old_report = experiment_evidence(&mut f, "Initial run report")?;
    let new_report = experiment_evidence(&mut f, "Corrective run report")?;
    let issue = f.add(
        &agent(),
        &draft(
            "gotcha",
            "Stop bug",
            "The stop filled at an unavailable price.",
        ),
        NOW,
    )?;
    let issue = format!("note-{}", issue.id);
    let cost_model = json!("Fee 1 bp each side, zero slippage");
    let mut initial = experiment_draft(
        &old_report,
        return_metric(27.0, &old_report, Some("after_costs")),
    );
    initial
        .fields
        .insert("cost_model".into(), cost_model.clone());
    initial
        .fields
        .insert("market_regime".into(), json!("sideways"));
    initial.links.push(LinkInput {
        kind: "known_issue".into(),
        target: issue.clone(),
    });
    let old = f.add(&agent(), &initial, NOW)?;
    let old_ref = format!("note-{}", old.id);

    let mut rerun = experiment_draft(
        &new_report,
        return_metric(4.0, &new_report, Some("after_costs")),
    );
    rerun
        .fields
        .insert("code_version".into(), json!("strategy-1.0.1"));
    rerun.fields.insert("cost_model".into(), cost_model);
    rerun
        .fields
        .insert("market_regime".into(), json!("sideways"));
    rerun.links.extend([
        LinkInput {
            kind: "rerun_of".into(),
            target: old_ref.clone(),
        },
        LinkInput {
            kind: "fixes".into(),
            target: issue.clone(),
        },
    ]);
    let corrected = f.add(&agent(), &rerun, NOW + 1)?;
    let corrected_ref = format!("note-{}", corrected.id);
    let mut gross = rerun.clone();
    gross.fields.insert(
        "metrics".into(),
        return_metric(6.0, &new_report, Some("before_costs")),
    );
    let gross_ref = format!("note-{}", f.add(&agent(), &gross, NOW + 2)?.id);
    rerun
        .fields
        .insert("period_start".into(), json!("2026-01-15"));
    rerun
        .fields
        .insert("period_end".into(), json!("2026-03-01"));
    rerun.fields.insert("market_regime".into(), json!("trend"));
    let different_period = f.add(&agent(), &rerun, NOW + 3)?;
    let different_ref = format!("note-{}", different_period.id);

    let query: ListQuery = serde_json::from_value(json!({"experiment": {"compare_to": old_ref}}))?;
    let result = serde_json::to_value(list(&f.notes, &query, None, "ws")?)?;
    let results = result["items"].as_array().context("comparison items")?;
    let review = |id: &str| {
        results
            .iter()
            .find(|item| item["id"] == id)
            .map(|item| &item["comparison"])
            .with_context(|| format!("comparison for {id}"))
    };
    let comparable = review(&corrected_ref)?;
    assert_eq!(comparable["relation"], "possible_supersession");
    assert_eq!(comparable["review_supersession_of"], old_ref);
    assert_eq!(comparable["issue"], issue);
    assert_eq!(comparable["reference_dependency_warnings"], json!([]));
    assert_eq!(comparable["candidate_dependency_warnings"], json!([]));
    let delta = &comparable["measurements"][0];
    assert_eq!(delta["reference"]["value"], 27.0);
    assert_eq!(delta["reference"]["source"], old_report);
    assert_eq!(delta["candidate"]["value"], 4.0);
    assert_eq!(delta["candidate"]["source"], new_report);
    assert_eq!(delta["candidate"]["note"], corrected_ref);

    let incomparable = review(&different_ref)?;
    assert_eq!(incomparable["relation"], "incomparable");
    assert!(incomparable["review_supersession_of"].is_null());
    let differences = incomparable["differences"]
        .as_array()
        .context("scope differences")?;
    assert!(
        differences
            .iter()
            .any(|d| d["field"] == "period_start" && d["candidate"] == "2026-01-15")
    );
    assert!(
        differences
            .iter()
            .any(|d| d["field"] == "market_regime" && d["candidate"] == "trend")
    );

    let gross_comparison = review(&gross_ref)?;
    assert_eq!(gross_comparison["relation"], "incomparable");
    assert_eq!(
        gross_comparison["differences"][1]["field"],
        "metrics.return.unit_or_cost_basis"
    );
    assert!(gross_comparison["review_supersession_of"].is_null());

    let original = write::snapshot(&f.notes, old.id)?.context("initial run was preserved")?;
    assert_eq!(original.state, "active");
    assert_eq!(original.revision, 1);
    assert!(original.superseded_by.is_none());
    assert_eq!(original.fields["metrics"]["return"]["value"], 27.0);

    let corrected =
        write::snapshot(&f.notes, corrected.id)?.context("corrective rerun was preserved")?;
    let old_warnings = vec!["The original stop model needs recheck.".to_owned()];
    let new_warnings = vec!["The rerun depends on an invalid fee model.".to_owned()];
    let review = super::experiment::Comparison::between(
        &original,
        &old_warnings,
        &corrected,
        &new_warnings,
    )?;
    let text = review.text();
    assert!(text.contains(&format!(
        "Dependency warning for {old_ref}: {}",
        old_warnings[0]
    )));
    assert!(text.contains(&format!(
        "Dependency warning for {corrected_ref}: {}",
        new_warnings[0]
    )));
    assert!(!text.contains("Review whether to supersede"));
    let review = serde_json::to_value(review)?;
    assert_eq!(review["reference_dependency_warnings"], json!(old_warnings));
    assert_eq!(review["candidate_dependency_warnings"], json!(new_warnings));
    assert_eq!(review["relation"], "different_results");
    assert!(review["review_supersession_of"].is_null());
    assert_eq!(review["measurements"], comparable["measurements"]);

    let reversed = super::experiment::Comparison::between(
        &corrected,
        &new_warnings,
        &original,
        &old_warnings,
    )?;
    let reversed = serde_json::to_value(reversed)?;
    assert_eq!(reversed["relation"], "different_results");
    assert_eq!(
        reversed["reference_dependency_warnings"],
        json!(new_warnings)
    );
    assert!(reversed["review_supersession_of"].is_null());

    let cleared_rerun =
        super::experiment::Comparison::between(&original, &old_warnings, &corrected, &[])?;
    let cleared_rerun = serde_json::to_value(cleared_rerun)?;
    assert_eq!(cleared_rerun["relation"], "possible_supersession");
    assert_eq!(cleared_rerun["review_supersession_of"], old_ref);

    let query = ListQuery {
        category: Some("experiment".into()),
        ..Default::default()
    };
    let page = list(&f.notes, &query, None, "ws")?;
    let findings = page
        .items
        .into_iter()
        .flat_map(|item| item.experiment_conflicts)
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let correction = findings
        .iter()
        .filter(|finding| finding["reference"] == old_ref && finding["candidate"] == corrected_ref)
        .collect::<Vec<_>>();
    assert_eq!(correction, vec![comparable]);
    assert!(findings.iter().any(|finding| {
        finding["candidate"] == different_ref
            && finding["relation"] == "incomparable"
            && finding["review_supersession_of"].is_null()
    }));

    let before = f.notes.total_changes();
    let lines = super::experiment::recent_conflict_lines(&f.notes, "ws")?;
    assert_eq!(lines.len(), 3);
    let first = &lines[0];
    for expected in [&*old_report, &*new_report, &*issue, "possible_supersession"] {
        assert!(first.contains(expected), "{first}");
    }
    assert_eq!(
        lines,
        super::experiment::recent_conflict_lines(&f.notes, "ws")?
    );
    assert!(super::experiment::recent_conflict_lines(&f.notes, "elsewhere")?.is_empty());
    assert_eq!(f.notes.total_changes(), before);

    // The automatic review still sees the rerun after it has left the active list.
    use super::dependencies as deps;
    let tx = write::begin(&mut f.notes)?;
    let target = deps::Target::Note(deps::NoteVersion {
        id: corrected.id,
        revision: corrected.revision,
    });
    deps::register_issue(
        &tx,
        "ws",
        &f.redactor,
        &target,
        "Fee model needs checking",
        NOW,
    )?;
    tx.commit()?;
    let page = list(&f.notes, &query, None, "ws")?;
    assert!(!page.items.iter().any(|item| item.id == corrected_ref));
    let findings = page
        .items
        .into_iter()
        .flat_map(|item| item.experiment_conflicts)
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let correction = findings
        .iter()
        .find(|finding| finding["reference"] == old_ref && finding["candidate"] == corrected_ref)
        .context("review of flagged rerun")?;
    assert_eq!(correction["relation"], "different_results");
    assert!(correction["review_supersession_of"].is_null());
    assert!(
        correction["candidate_dependency_warnings"][0]
            .as_str()
            .is_some_and(|warning| warning.contains("Fee model needs checking"))
    );
    Ok(())
}

/// A WAL commit between schema inspection and authorization is visible only to the
/// next reader. The original binding and the data it authorizes stay together.
#[test]
fn current_reader_pins_binding_and_data_across_a_wal_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let writer = super::open_writable(&path)?;
    let reader = super::open_current(&path)?.context("missing reader")?;
    writer.execute_batch(
        "INSERT INTO note_meta(key,value) VALUES ('spaces_workspace','other'),('marker','new')",
    )?;
    super::spaces_v1::verify_workspace_binding(&reader, "ws")?;
    let visible = |conn: &Connection| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM note_meta WHERE key='marker')",
            [],
            |row| row.get::<_, bool>(0),
        )
    };
    assert!(!visible(&reader)?);
    let next = super::open_current(&path)?.context("missing next reader")?;
    assert!(super::spaces_v1::verify_workspace_binding(&next, "ws").is_err());
    assert!(visible(&next)?);
    Ok(())
}

/// A store held exclusively by a writer refuses the strict reader instead of waiting, and an
/// opened reader carries no busy wait into its later queries.
#[test]
fn current_reader_refuses_a_busy_store_without_waiting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let writer = super::open_writable(&path)?;
    let reader = super::open_current(&path)?.context("missing reader")?;
    assert_eq!(
        reader.pragma_query_value(None, "busy_timeout", |r| r.get::<_, i64>(0))?,
        0
    );
    drop(reader);
    drop(writer);
    let holder = Connection::open(&path)?;
    holder.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE;
         BEGIN EXCLUSIVE;
         INSERT INTO note_meta(key,value) VALUES ('marker','held');
         COMMIT;",
    )?;
    let started = std::time::Instant::now();
    let refused = super::open_current(&path)
        .err()
        .context("busy store opened")?;
    // Below the five-second default wait that an ordinary connection would spend here.
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(
        refused
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    Ok(())
}

/// The non-upgrading reader leaves an older store, and its directory, byte for byte as it
/// was and refuses it; a missing store stays missing; a current store opens.
#[test]
fn current_reader_refuses_older_stores_without_writing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    assert!(super::open_current(&path)?.is_none());
    assert!(!path.exists());
    {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.write(true).create_new(true).open(&path)?;
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute_batch(include_str!("v2.sql"))?;
        conn.execute_batch(include_str!("v3.sql"))?;
        conn.execute_batch(include_str!("v4.sql"))?;
        conn.execute_batch("PRAGMA application_id=1095585364; PRAGMA user_version=4;")?;
    }
    let files = || -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
        let mut files = std::fs::read_dir(dir.path())?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), std::fs::read(entry.path())?))
            })
            .collect::<Result<Vec<_>>>()?;
        files.sort();
        Ok(files)
    };
    let before = files()?;
    let refused = super::open_current(&path)
        .err()
        .context("older store opened")?;
    assert_eq!(
        refused.downcast_ref::<super::UpgradeRequired>(),
        Some(&super::UpgradeRequired)
    );
    assert_eq!(files()?, before);
    drop(super::open_readable(&path)?.context("upgraded store")?);
    let conn = super::open_current(&path)?.context("current store")?;
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?,
        super::SCHEMA_VERSION
    );
    Ok(())
}

#[test]
fn v4_upgrade_preserves_notes_and_registers_experiments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.write(true).create_new(true).open(&path)?;
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute_batch(include_str!("v2.sql"))?;
        conn.execute_batch(include_str!("v3.sql"))?;
        conn.execute_batch(include_str!("v4.sql"))?;
        conn.execute_batch(
            "PRAGMA application_id=1095585364; PRAGMA user_version=4;
             INSERT INTO notes(category,title,body,text_digest,created_at,updated_at,author_kind,author_uid,workspace,seq)
             VALUES('document','Historical report','Old result',x'12',1,1,'cli',1000,'ws',1);
             INSERT INTO note_document(note_id,doc_kind,status,summary) VALUES(1,'research','current','Old summary');",
        )?;
    }
    let backup = path.with_file_name("notes.sqlite.v4.bak");
    std::fs::write(&backup, [])?;
    assert!(super::open_readable(&path).is_err());
    std::fs::remove_file(&backup)?;
    let other = path.clone();
    let concurrent = std::thread::spawn(move || super::open_writable(&other).map(drop));
    let conn = super::open_readable(&path)?.context("upgraded store")?;
    concurrent
        .join()
        .map_err(|_| anyhow::anyhow!("concurrent migration panicked"))??;
    let snapshot = Connection::open(&backup)?;
    assert_eq!(
        snapshot.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        4
    );
    assert_eq!(
        snapshot.query_row("SELECT body FROM notes WHERE id=1", [], |r| r
            .get::<_, String>(0))?,
        "Old result"
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        6
    );
    assert!(path.with_file_name("notes.sqlite.v4.bak").exists());
    let count: i64 = conn.query_row("SELECT count(*) FROM v_experiment", [], |r| r.get(0))?;
    assert_eq!(count, 0);
    let old = write::snapshot(&conn, 1)?.context("migration kept the original document")?;
    assert_eq!(old.fields["summary"], "Old summary");
    assert_eq!(old.revision, 1);
    Ok(())
}

/// Documents are removed before counting and paging. The same row's redacted detail stays intact.
#[test]
fn notes_only_list_and_status_share_the_selected_population() -> Result<()> {
    let mut f = Fixture::new()?;
    let owner = Author::cli(0);
    let mut document = draft("document", "Document awaiting review", "# Document");
    document.fields = serde_json::from_value(json!({"doc_kind": "plan", "summary": "A plan."}))?;
    document.state = Some("unverified".into());
    let older_document = f.add(&owner, &document, NOW - 86_400_000)?;
    let older_note = f.add(
        &owner,
        &draft("fact", "Oldest queued note", "Fact body"),
        NOW,
    )?;
    let body = "Original note body.\n\nLinks\n  This is part of the body.";
    let mut note = draft("task", "Task awaiting review", body);
    note.fields = serde_json::from_value(
        json!({"status": "in_progress", "priority": "p1", "assignee": "ag-worker"}),
    )?;
    let task = f.add(&owner, &note, NOW + 100)?;
    document.title = "Another document".into();
    document.body = "# Another document".into();
    let newer_document = f.add(&owner, &document, NOW + 200)?;
    for (id, updated_at) in [
        (older_document.id, NOW - 86_400_000),
        (older_note.id, NOW),
        (task.id, NOW + 100),
        (newer_document.id, NOW + 200),
    ] {
        f.notes.execute(
            "UPDATE notes SET state='unverified',updated_at=?2,stale_since=?2 WHERE id=?1",
            rusqlite::params![id, updated_at],
        )?;
    }
    let mut query = ListQuery {
        state: Some("unverified".into()),
        limit: Some(1),
        ..Default::default()
    };
    let legacy = list(&f.notes, &query, None, "ws")?;
    assert_eq!(legacy.total, 4);
    assert_eq!(legacy.items[0].category, "document");
    assert!(legacy.items[0].detail.is_none());

    query.notes_only = true;
    query.include_detail = true;
    let first = list(&f.notes, &query, None, "ws")?;
    assert_eq!(first.total, 2);
    assert_eq!(first.items[0].id, format!("note-{}", task.id));
    assert_eq!(first.cursor.as_deref(), Some("o1"));
    let detail = first.items[0]
        .detail
        .as_ref()
        .context("missing task detail")?;
    assert_eq!(detail["body"], body);
    assert_eq!(detail["revision"], 1);
    assert_eq!(detail["priority"], "p1");
    assert_eq!(detail["assignee"], "ag-worker");
    assert_eq!(detail["authorKind"], "cli");
    assert_eq!(detail["staleSince"], super::date(NOW));
    let second = list(&f.notes, &query, first.cursor.as_deref(), "ws")?;
    assert_eq!(second.items[0].id, format!("note-{}", older_note.id));
    assert!(second.cursor.is_none());

    let (legacy_status, summary) = status(&f.notes)?;
    assert!(legacy_status.starts_with("Notes: 4 live (document 2, fact 1, task 1)"));
    assert_eq!(summary["live"], 2);
    assert_eq!(summary["unverified"], 2);
    assert_eq!(summary["oldest"], super::date(NOW));
    assert_eq!(summary["stale"], 2);
    assert_eq!(summary["openTasks"], 1);
    assert_eq!(
        summary["categories"],
        json!([{"name":"fact","count":1},{"name":"task","count":1}])
    );

    let digest = super::vacuum::notes_review_digest(&f.notes, "ws", NOW + 250)?;
    assert_eq!(digest["notes_only"], true);
    assert_eq!(digest["unverified"], 2);
    assert_eq!(digest["oldest_at"], super::vacuum::iso(NOW));
    assert_eq!(digest["sample"][0]["id"], format!("note-{}", older_note.id));
    assert_eq!(digest["sample"][1]["id"], format!("note-{}", task.id));
    assert_eq!(digest["notify"], false);
    assert!(digest["why"].is_null());
    Ok(())
}

/// Every id of a paged listing, following the cursors.
fn all_pages(conn: &Connection, query: &ListQuery) -> Result<Vec<String>> {
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = list(conn, query, cursor.as_deref(), "ws")?;
        seen.extend(page.items.into_iter().map(|item| item.id));
        cursor = page.cursor;
        if cursor.is_none() {
            return Ok(seen);
        }
    }
}

/// `sort=priority` orders p0, p1, p2, p3, then unset tasks before pagination, so an older
/// p0 leads and the same order holds on every page. It is the default for tasks only;
/// explicit orders, other categories and the priority field are unchanged.
#[test]
fn priority_sort_precedes_pagination_and_defaults_for_tasks() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = agent();
    let mut add = |title: &str, fields: Value, at: i64| {
        let mut task = draft("task", title, "One work item.");
        task.fields = fields.as_object().cloned().unwrap_or_default();
        f.add(&a, &task, at)
    };
    let old_p0 = add("Old p0", json!({"priority": "p0"}), NOW + 1)?;
    let p3 = add("Low", json!({"priority": "p3"}), NOW + 2)?;
    let p2 = add("New p2", json!({"priority": "p2"}), NOW + 3)?;
    let p1 = add("Middle", json!({"priority": "p1"}), NOW + 4)?;
    let new_p0 = add("New p0", json!({"priority": "p0"}), NOW + 5)?;
    let unset = add("Unranked", json!({}), NOW + 6)?;
    let fact = f.add(&a, &draft("fact", "Not a task", "A fact."), NOW + 7)?;
    let ref_of = |note: &write::Outcome| format!("note-{}", note.id);
    let by_priority = [&new_p0, &old_p0, &p1, &p2, &p3, &unset].map(&ref_of);
    let newest_first = [&fact, &unset, &new_p0, &p1, &p2, &p3, &old_p0].map(&ref_of);
    let tasks = |sort: Option<&str>, limit| ListQuery {
        category: Some("task".into()),
        sort: sort.map(str::to_owned),
        limit: Some(limit),
        ..ListQuery::default()
    };
    let expected = [&by_priority[..2], &by_priority[2..4], &by_priority[4..]].concat();

    // Default for tasks: three pages, priority order across page breaks, no repeats or gaps.
    let query = tasks(None, 2);
    let mut cursor = None;
    let mut seen = Vec::new();
    let mut pages = 0;
    loop {
        let page = list(&f.notes, &query, cursor.as_deref(), "ws")?;
        pages += 1;
        assert_eq!(page.total, 6);
        seen.extend(page.items.iter().map(|item| item.id.clone()));
        match page.cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, expected);
    // Explicit priority gives the same whole listing.
    assert_eq!(all_pages(&f.notes, &tasks(Some("priority"), 3))?, expected);
    assert_eq!(
        all_pages(&f.notes, &tasks(Some(" priority "), 20))?,
        expected
    );
    // The page shows the priority it sorted by.
    let first = list(&f.notes, &query, None, "ws")?;
    assert_eq!(
        (
            first.items[0].priority.as_deref(),
            first.items[1].priority.as_deref()
        ),
        (Some("p0"), Some("p0"))
    );

    // Explicit orders win, and the default stays `updated` elsewhere.
    assert_eq!(
        all_pages(&f.notes, &tasks(Some("updated"), 3))?,
        &newest_first[1..]
    );
    let everything = |sort: Option<&str>| ListQuery {
        sort: sort.map(str::to_owned),
        ..ListQuery::default()
    };
    assert_eq!(all_pages(&f.notes, &everything(None))?, newest_first);
    // Without a task row a note ranks with unset tasks, newest change first.
    assert_eq!(
        all_pages(&f.notes, &everything(Some("priority")))?,
        [&by_priority[..5], &[ref_of(&fact), ref_of(&unset)]].concat()
    );
    let facts = ListQuery {
        category: Some("fact".into()),
        sort: Some("priority".into()),
        ..ListQuery::default()
    };
    assert_eq!(all_pages(&f.notes, &facts)?, [ref_of(&fact)]);
    let blank = ListQuery {
        category: Some("task".into()),
        sort: Some("  ".into()),
        ..ListQuery::default()
    };
    assert_eq!(all_pages(&f.notes, &blank)?, expected);
    for (sort, message) in [
        ("urgency", "use updated, created, stale or priority"),
        ("P0", "use updated, created, stale or priority"),
    ] {
        let error = list(&f.notes, &tasks(Some(sort), 5), None, "ws").failure();
        assert_eq!(
            (code(&error), error.to_string()),
            ("note_invalid", format!("note_invalid: sort: {message}"))
        );
    }
    Ok(())
}
