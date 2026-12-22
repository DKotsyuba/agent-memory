//! Brief selection, ordering, budget trimming, digest stability and the counts line.

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use serde_json::json;

use super::{
    Author, Limits,
    brief::{self, Options},
    write::{self, Context, Draft},
};
use crate::redact::Redactor;

const NOW: i64 = 1_796_000_000_000;
const DAY: i64 = 86_400_000;

struct Fixture {
    _dir: tempfile::TempDir,
    notes: Connection,
    redactor: Redactor,
    limits: Limits,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let notes = super::open_writable(&dir.path().join("notes.sqlite"))?;
        Ok(Self {
            _dir: dir,
            notes,
            redactor: Redactor::with_key(None)?,
            limits: Limits::default(),
        })
    }

    /// Add a note and return its id.
    fn add(
        &mut self,
        category: &str,
        title: &str,
        fields: serde_json::Value,
        repo: Option<&str>,
    ) -> Result<i64> {
        let tx = write::begin(&mut self.notes)?;
        let ctx = Context {
            redactor: &self.redactor,
            index: None,
            limits: &self.limits,
            now: NOW,
            workspace: "ws",
            batch: None,
        };
        let draft = Draft {
            category: category.into(),
            title: title.into(),
            body: format!("Body of {title}."),
            fields: fields.as_object().cloned().unwrap_or_default(),
            repo: repo.map(str::to_owned),
            ..Draft::default()
        };
        let author = Author {
            kind: "owner".into(),
            exempt: true,
            ..Author::default()
        };
        let outcome = write::add(&tx, &ctx, &author, &draft)?;
        tx.commit()?;
        Ok(outcome.id)
    }

    fn sql(&self, sql: &str) -> Result<()> {
        self.notes.execute_batch(sql)?;
        Ok(())
    }
}

fn options<'a>(repo: Option<&'a str>, budget: usize) -> Options<'a> {
    Options {
        workspace: "ws",
        repo,
        budget,
        now: NOW,
        focus: brief::Focus::default(),
        branch: None,
    }
}

fn lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// The fixture of the selection tests: every section has material.
fn populated() -> Result<Fixture> {
    let mut f = Fixture::new()?;
    f.add(
        "convention",
        "Should rule",
        json!({"strength": "should"}),
        None,
    )?;
    f.add("convention", "Must rule", json!({"strength": "must"}), None)?;
    f.add(
        "convention",
        "Second must",
        json!({"strength": "must"}),
        None,
    )?;
    f.add(
        "gotcha",
        "Low severity trap",
        json!({"severity": "low"}),
        Some("app"),
    )?;
    f.add(
        "gotcha",
        "High severity trap",
        json!({"severity": "high", "workaround": "Run it twice"}),
        Some("app"),
    )?;
    f.add(
        "gotcha",
        "Other repo trap",
        json!({"severity": "high"}),
        Some("lib"),
    )?;
    f.add(
        "task",
        "Wire the hook",
        json!({"status": "in_progress", "assignee": "ag-1"}),
        None,
    )?;
    f.add(
        "task",
        "Unassigned work",
        json!({"status": "in_progress"}),
        None,
    )?;
    f.add(
        "task",
        "Fix prod",
        json!({"status": "open", "priority": "p0"}),
        None,
    )?;
    f.add(
        "task",
        "Someday",
        json!({"status": "open", "priority": "p2"}),
        None,
    )?;
    f.add(
        "task",
        "Waiting",
        json!({"status": "blocked", "priority": "p0"}),
        None,
    )?;
    f.add(
        "decision",
        "Use sockets",
        json!({"status": "accepted"}),
        None,
    )?;
    f.add(
        "decision",
        "Maybe polling",
        json!({"status": "proposed"}),
        None,
    )?;
    f.add("fact", "Unconfirmed fact", json!({}), None)?;
    f.add("fact", "App fact", json!({}), Some("app"))?;
    let confirmed = f.add("fact", "Confirmed fact", json!({}), Some("lib"))?;
    f.sql(&format!(
        "UPDATE notes SET confirmed_at={NOW} WHERE id={confirmed}"
    ))?;
    f.add("howto", "Not in the brief", json!({}), None)?;
    Ok(f)
}

#[test]
fn empty_store_has_no_brief_or_counts() -> Result<()> {
    let f = Fixture::new()?;
    assert!(brief::build(&f.notes, &options(None, 1800))?.is_none());
    assert!(brief::counts(&f.notes, "ws")?.is_none());
    Ok(())
}

#[test]
fn selection_and_ordering() -> Result<()> {
    let f = populated()?;
    let brief = brief::build(&f.notes, &options(Some("app"), 4000))?.context("brief")?;
    let text = &brief.text;
    let rows = lines(text);
    assert!(
        rows[0].starts_with("Project memory brief — ws (app) · 17 notes · digest "),
        "{}",
        rows[0]
    );
    assert_eq!(rows[0].rsplit(' ').next().map(str::len), Some(16));
    assert_eq!(*rows.last().context("last")?, brief::MORE);
    let heads: Vec<&str> = rows.iter().copied().filter(|l| l.ends_with(':')).collect();
    assert_eq!(
        heads,
        [
            "Conventions:",
            "Gotchas:",
            "Tasks in progress:",
            "Urgent open tasks:",
            "Recent decisions:",
            "Facts:"
        ]
    );
    let body = rows[1..rows.len() - 1].join("\n");
    assert_eq!(
        body,
        "Conventions:\n\
         - Second must [note-3]\n\
         - Must rule [note-2]\n\
         - Should rule [note-1]\n\
         Gotchas:\n\
         - High severity trap [note-5] → Run it twice\n\
         - Low severity trap [note-4]\n\
         Tasks in progress:\n\
         - note-7 Wire the hook (in_progress, ag-1)\n\
         - note-8 Unassigned work (in_progress)\n\
         Urgent open tasks:\n\
         - note-9 Fix prod (open)\n\
         Recent decisions:\n\
         - Use sockets [note-12]\n\
         Facts:\n\
         - Confirmed fact [note-16]\n\
         - App fact [note-15]"
    );
    assert!(!text.contains("Not in the brief") && !text.contains("Someday"));
    assert!(!text.contains("Maybe polling") && !text.contains("Unconfirmed"));
    assert!(!text.contains("Review:"), "no unverified or stale notes");
    assert_eq!(brief.bytes, text.len());
    assert_eq!(brief.sections["Conventions"][0]["strength"], "must");
    assert_eq!(brief.sections["Gotchas"][0]["workaround"], "Run it twice");
    Ok(())
}

#[test]
fn repo_scopes_gotchas_and_facts_and_workspace_view_shows_all() -> Result<()> {
    let f = populated()?;
    let app = brief::build(&f.notes, &options(Some("app"), 4000))?.context("brief")?;
    assert!(app.text.contains("(app)"));
    assert!(!app.text.contains("Other repo trap"));
    let all = brief::build(&f.notes, &options(None, 4000))?.context("brief")?;
    assert!(all.text.contains("(all repos)"));
    assert!(all.text.contains("Other repo trap"));
    // Without a repo only owner-confirmed facts qualify.
    assert!(all.text.contains("Confirmed fact") && !all.text.contains("App fact"));
    assert_ne!(app.digest, all.digest);
    Ok(())
}

#[test]
fn old_decisions_and_non_active_notes_are_left_out_without_review_counts() -> Result<()> {
    let mut f = populated()?;
    f.sql(&format!(
        "UPDATE notes SET created_at={} WHERE title='Use sockets'",
        NOW - 8 * DAY
    ))?;
    let fresh = f.add("decision", "Fresh call", json!({}), None)?;
    let doubt = f.add(
        "convention",
        "Doubtful rule",
        json!({"strength": "must"}),
        None,
    )?;
    f.sql(&format!(
        "UPDATE notes SET state='unverified' WHERE id={doubt}"
    ))?;
    f.sql("UPDATE notes SET stale_since=1 WHERE title='Must rule'")?;
    let brief = brief::build(&f.notes, &options(None, 4000))?.context("brief")?;
    assert!(!brief.text.contains("Use sockets"));
    assert!(brief.text.contains(&format!("Fresh call [note-{fresh}]")));
    assert!(!brief.text.contains("Doubtful rule"));
    assert!(
        !brief.text.contains("Review:") && !brief.text.contains("stale"),
        "no bare counts: {}",
        brief.text
    );
    assert!(
        brief.text.contains("agent-memory brief \"…\""),
        "{}",
        brief.text
    );
    let counts = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert!(!counts.text.contains("stale"), "{}", counts.text);
    assert_eq!((counts.stale, counts.unverified), (1, 1));
    Ok(())
}

#[test]
fn titles_stay_whole_and_workarounds_are_cut_between_words() -> Result<()> {
    let mut f = Fixture::new()?;
    let title = "word ".repeat(24).trim_end().to_owned();
    f.add(
        "gotcha",
        &title,
        json!({"workaround": format!("first\nsecond {}", "tail ".repeat(60))}),
        None,
    )?;
    let brief = brief::build(&f.notes, &options(None, 4000))?.context("brief")?;
    let line = lines(&brief.text)
        .into_iter()
        .find(|l| l.starts_with("- word"))
        .context("gotcha line")?;
    let (shown, fix) = line.split_once(" → ").context("workaround")?;
    assert_eq!(shown, format!("- {title} [note-1]"));
    assert!(fix.starts_with("first second") && fix.chars().count() <= 90);
    assert!(fix.ends_with("tail…"), "cut between words: {fix}");
    Ok(())
}

/// Lines of one section: the items and the marker, without the heading.
fn section<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let heading = format!("{name}:");
    text.lines()
        .skip_while(|line| *line != heading)
        .skip(1)
        .take_while(|line| line.starts_with("- ") || line.starts_with("(+"))
        .collect()
}

fn items<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    section(text, name)
        .into_iter()
        .filter(|line| line.starts_with("- "))
        .collect()
}

#[test]
fn sections_have_caps_and_no_counts_of_what_is_left_out() -> Result<()> {
    let mut f = Fixture::new()?;
    for n in 0..8 {
        f.add(
            "convention",
            &format!("Convention number {n}"),
            json!({"strength": "should"}),
            None,
        )?;
    }
    for n in 0..6 {
        f.add(
            "task",
            &format!("Working on {n}"),
            json!({"status": "in_progress"}),
            None,
        )?;
    }
    f.add("fact", "A confirmed fact", json!({}), None)?;
    f.sql("UPDATE notes SET confirmed_at=1 WHERE title='A confirmed fact'")?;
    f.sql("UPDATE notes SET state='unverified' WHERE title='Working on 5'")?;
    let brief = brief::build(&f.notes, &options(None, 16_384))?.context("brief")?;
    // Should rules cap at 4 (newest first) and count the rest; tasks cap at 4 silently.
    assert_eq!(items(&brief.text, "Conventions").len(), 4, "{}", brief.text);
    assert!(items(&brief.text, "Conventions")[0].contains("Convention number 7"));
    assert!(
        brief.text.contains(
            "(+4 more: memory_note_list(category=convention) or \
             `agent-memory notes list --category convention`)"
        ),
        "{}",
        brief.text
    );
    assert_eq!(items(&brief.text, "Tasks in progress").len(), 4);
    assert_eq!(
        section(&brief.text, "Facts"),
        ["- A confirmed fact [note-15]"]
    );
    assert!(brief.text.matches(" more").count() == 1 && !brief.text.contains("Review:"));
    // Tighter and tighter: the text always fits, ends in the pointer, and entries go
    // without a heading being left empty.
    for budget in (256..brief.bytes).step_by(37) {
        let trimmed = brief::build(&f.notes, &options(None, budget))?.context("brief")?;
        assert!(trimmed.bytes <= budget, "{} > {budget}", trimmed.bytes);
        assert_eq!(trimmed.bytes, trimmed.text.len());
        assert_ne!(trimmed.digest, brief.digest);
        assert!(
            !trimmed.text.contains("Tasks in progress:\n(+"),
            "{}",
            trimmed.text
        );
        if budget >= 500 {
            assert!(trimmed.text.ends_with(&format!("{}\n", brief::MORE)));
        }
        for name in ["Conventions", "Tasks in progress"] {
            if name != "Conventions" && trimmed.text.contains(&format!("{name}:\n")) {
                assert!(!items(&trimmed.text, name).is_empty(), "{}", trimmed.text);
            }
        }
    }
    let tight = brief::build(&f.notes, &options(None, 640))?.context("brief")?;
    for name in ["Conventions", "Tasks in progress"] {
        assert!(
            !items(&tight.text, name).is_empty(),
            "{name} keeps an entry: {}",
            tight.text
        );
    }
    let tiny = brief::build(&f.notes, &options(None, 256))?.context("brief")?;
    assert!(
        tiny.text
            .starts_with("Project memory brief — ws (all repos)")
    );
    Ok(())
}

/// The preview that prompted the tuning: twelve long convention titles used to eat the whole
/// budget and leave tasks and decisions as `(+9 more)`.
#[test]
fn a_dense_workspace_keeps_every_section_visible_at_the_default_budget() -> Result<()> {
    let mut f = Fixture::new()?;
    let long = |what: &str, n: usize| {
        format!("{what} {n}: keep long agent-facing rule wording so titles use their full width")
    };
    for n in 0..12 {
        let strength = if n % 2 == 0 { "must" } else { "should" };
        f.add(
            "convention",
            &long("Convention", n),
            json!({"strength": strength}),
            None,
        )?;
    }
    for n in 0..5 {
        f.add(
            "gotcha",
            &long("Gotcha", n),
            json!({"severity": "high", "workaround": "a workaround sentence that runs on for quite a while longer than it should"}),
            None,
        )?;
    }
    for n in 0..10 {
        f.add(
            "task",
            &long("Task", n),
            json!({"status": "in_progress", "assignee": "ag-worker"}),
            None,
        )?;
    }
    for n in 0..7 {
        f.add(
            "task",
            &long("Urgent", n),
            json!({"status": "open", "priority": "p1"}),
            None,
        )?;
    }
    for n in 0..14 {
        f.add(
            "decision",
            &long("Decision", n),
            json!({"status": "accepted"}),
            None,
        )?;
    }
    for n in 0..6 {
        f.add("fact", &long("Fact", n), json!({}), None)?;
    }
    f.sql("UPDATE notes SET confirmed_at=1 WHERE category='fact'")?;
    for n in 0..4 {
        f.add("fact", &long("Unsure", n), json!({}), None)?;
    }
    f.sql("UPDATE notes SET state='unverified' WHERE title LIKE 'Unsure%'")?;
    let brief = brief::build(&f.notes, &options(None, 1800))?.context("brief")?;
    let text = &brief.text;
    assert!(brief.bytes <= 1800, "{} bytes:\n{text}", brief.bytes);
    for name in [
        "Conventions",
        "Gotchas",
        "Tasks in progress",
        "Urgent open tasks",
    ] {
        let shown = items(text, name).len();
        assert!((1..=6).contains(&shown), "{name} shows {shown}:\n{text}");
    }
    let rules = items(text, "Conventions").len();
    assert!(
        text.contains(&format!(
            "(+{} more: memory_note_list(category=convention)",
            12 - rules
        )),
        "{text}"
    );
    // Rules are newest first with must before should; tasks keep their assignee.
    assert!(
        items(text, "Conventions")[0].contains("Convention 10"),
        "{text}"
    );
    assert!(items(text, "Tasks in progress")[0].contains("(in_progress, ag-worker)"));
    // Entries went before any title was cut.
    for line in items(text, "Conventions") {
        assert!(line.contains("use their full width ["), "{line}");
    }
    assert!(text.ends_with(&format!("{}\n", brief::MORE)));
    Ok(())
}

#[test]
fn the_callers_repo_comes_first_among_conventions_and_gotchas() -> Result<()> {
    let mut f = Fixture::new()?;
    f.add(
        "convention",
        "Elsewhere must",
        json!({"strength": "must"}),
        Some("lib"),
    )?;
    f.add(
        "convention",
        "Workspace should",
        json!({"strength": "should"}),
        None,
    )?;
    f.add(
        "convention",
        "App should",
        json!({"strength": "should"}),
        Some("app"),
    )?;
    f.add(
        "convention",
        "Labelled should",
        json!({"strength": "should"}),
        None,
    )?;
    f.add(
        "convention",
        "Workspace must",
        json!({"strength": "must"}),
        None,
    )?;
    f.add(
        "convention",
        "App must",
        json!({"strength": "must"}),
        Some("app"),
    )?;
    f.sql("INSERT INTO note_labels(note_id,label) SELECT id,'app' FROM notes WHERE title='Labelled should'")?;
    f.add("gotcha", "Plain trap", json!({"severity": "high"}), None)?;
    f.add(
        "gotcha",
        "App trap",
        json!({"severity": "low"}),
        Some("app"),
    )?;
    let app = brief::build(&f.notes, &options(Some("app"), 4000))?.context("brief")?;
    let titles: Vec<&str> = items(&app.text, "Conventions")
        .into_iter()
        .map(|line| {
            line.trim_start_matches("- ")
                .split(" [")
                .next()
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        titles,
        [
            "App must",
            "Workspace must",
            "Labelled should",
            "App should",
        ]
    );
    assert!(
        items(&app.text, "Gotchas")[0].contains("App trap"),
        "{}",
        app.text
    );
    let all = brief::build(&f.notes, &options(None, 4000))?.context("brief")?;
    assert!(
        items(&all.text, "Conventions")[0].contains("App must"),
        "newest must first"
    );
    Ok(())
}

#[test]
fn digest_is_stable_and_changes_with_content_or_revision() -> Result<()> {
    let mut f = populated()?;
    let first = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    let again = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    assert_eq!(first.digest, again.digest);
    assert_eq!(first.text, again.text);
    // A note the brief does not include does not move the digest, apart from the note count.
    let tx = write::begin(&mut f.notes)?;
    tx.execute(
        "UPDATE notes SET revision=revision+1 WHERE title='Not in the brief'",
        [],
    )?;
    tx.commit()?;
    let ignored = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    assert_eq!(first.digest, ignored.digest);
    // A new revision of an included note does.
    f.sql("UPDATE notes SET revision=revision+1 WHERE title='Must rule'")?;
    let bumped = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    assert_ne!(first.digest, bumped.digest);
    // And so does adding an included note.
    f.add(
        "convention",
        "Another rule",
        json!({"strength": "should"}),
        None,
    )?;
    let added = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    assert_ne!(bumped.digest, added.digest);
    assert_eq!(first.digest.len(), 16);
    assert!(first.digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(first.text.contains(&format!("digest {}", first.digest)));
    Ok(())
}

#[test]
fn counts_line_omits_zero_segments_except_tasks() -> Result<()> {
    let mut f = Fixture::new()?;
    f.add("fact", "Only a fact", json!({}), None)?;
    let quiet = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert_eq!(
        quiet.text,
        format!(
            "Memory · ws: tasks 0 open / 0 in progress / 0 blocked · digest {}\n",
            quiet.digest
        )
    );
    f.add("task", "One", json!({"status": "open"}), None)?;
    f.add("task", "Two", json!({"status": "open"}), None)?;
    f.add("task", "Three", json!({"status": "in_progress"}), None)?;
    f.add("task", "Four", json!({"status": "blocked"}), None)?;
    f.add("task", "Done", json!({"status": "done"}), None)?;
    f.add("todo", "Later", json!({}), None)?;
    let doubt = f.add("fact", "Doubtful", json!({}), None)?;
    f.sql(&format!(
        "UPDATE notes SET state='unverified' WHERE id={doubt}"
    ))?;
    f.sql("UPDATE notes SET stale_since=1 WHERE title='Only a fact'")?;
    let busy = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert_eq!(
        busy.text,
        format!(
            "Memory · ws: tasks 2 open / 1 in progress / 1 blocked · todo 1 open · digest {}\n",
            busy.digest
        )
    );
    assert_eq!(
        (busy.open, busy.in_progress, busy.blocked, busy.todo),
        (2, 1, 1, 1)
    );
    // Nobody's writes change the digest, so the line is shown once per context.
    assert_eq!(quiet.digest, busy.digest);
    f.add("task", "Five", json!({"status": "open"}), None)?;
    let more = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert_eq!((more.open, more.digest.as_str()), (3, busy.digest.as_str()));
    assert_ne!(
        brief::counts(&f.notes, "other")?.context("counts")?.digest,
        busy.digest
    );
    Ok(())
}

#[test]
fn counts_line_shows_backlog_separately() -> Result<()> {
    let mut f = Fixture::new()?;
    f.add("task", "One", json!({"status": "open"}), None)?;
    f.add("task", "Two", json!({"status": "in_progress"}), None)?;
    f.add("task", "Wish A", json!({"status": "backlog"}), None)?;
    f.add("task", "Wish B", json!({"status": "backlog"}), None)?;
    let before = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert_eq!(
        before.text,
        format!(
            "Memory · ws: tasks 1 open / 1 in progress / 0 blocked / 2 backlog · digest {}\n",
            before.digest
        )
    );
    assert_eq!(
        (
            before.open,
            before.in_progress,
            before.blocked,
            before.backlog
        ),
        (1, 1, 0, 2)
    );
    // Promoting a wish to open moves the counts and the digest.
    f.sql("UPDATE note_task SET status='open' WHERE note_id=(SELECT id FROM notes WHERE title='Wish A')")?;
    let after = brief::counts(&f.notes, "ws")?.context("counts")?;
    assert_eq!((after.open, after.backlog), (2, 1));
    assert_eq!(before.digest, after.digest);
    Ok(())
}

#[test]
fn brief_never_lists_backlog_tasks() -> Result<()> {
    let mut f = Fixture::new()?;
    f.add(
        "task",
        "Urgent wish",
        json!({"status": "backlog", "priority": "p0"}),
        None,
    )?;
    f.add(
        "task",
        "Urgent real work",
        json!({"status": "open", "priority": "p0"}),
        None,
    )?;
    f.add("task", "Another wish", json!({"status": "backlog"}), None)?;
    let brief = brief::build(&f.notes, &options(None, 1800))?.context("brief")?;
    assert!(brief.text.contains("Urgent real work"), "{}", brief.text);
    assert!(!brief.text.contains("Urgent wish"), "{}", brief.text);
    assert!(!brief.text.contains("Another wish"), "{}", brief.text);
    assert!(!brief.text.contains("Backlog"), "{}", brief.text);
    Ok(())
}

/// Both task briefs share owner requirements and use the same byte budget in a noisy store.
#[test]
fn different_explicit_tasks_select_different_evidence() -> Result<()> {
    let mut f = Fixture::new()?;
    let task_fields = json!({"status":"in_progress"});
    let backtest = f.add(
        "task",
        "Review backtest",
        task_fields.clone(),
        Some("research"),
    )?;
    let ui = f.add("task", "Review interface", task_fields, Some("app"))?;
    let blocker = f.add(
        "gotcha",
        "Stops execute at the wrong price",
        json!({
            "severity":"high", "workaround":"Recheck affected runs"
        }),
        Some("research"),
    )?;
    let check = f.add(
        "task",
        "Verify keyboard navigation",
        json!({
            "status":"open", "parent": format!("note-{ui}")
        }),
        Some("app"),
    )?;
    let plan = f.add(
        "document",
        "Planned order fill changes",
        json!({
            "doc_kind":"plan", "status":"current", "summary":"Future work"
        }),
        Some("research"),
    )?;
    let verified = f.add(
        "howto",
        "Fill report check",
        json!({
            "verified_at":"2026-12-11"
        }),
        Some("research"),
    )?;
    f.add(
        "convention",
        "Use synthetic data",
        json!({"strength":"must"}),
        None,
    )?;
    let owner = f.add(
        "decision",
        "Keep audit history",
        json!({"status":"accepted"}),
        None,
    )?;
    f.add(
        "gotcha",
        "Never share private results",
        json!({"severity":"high"}),
        None,
    )?;
    let lookalike = f.add(
        "todo",
        "Review similarly named folder",
        json!({}),
        Some("research"),
    )?;
    f.sql(&format!(
        "UPDATE notes SET created_at=1 WHERE id={owner};
         INSERT INTO note_links(note_id,kind,target_type,target,repo,rev,path,checked_gen) VALUES
          ({backtest},'touches','code','research@abcdef123456:sim/stops.rs:4-8','research','abcdef123456','sim/stops.rs','generation'),
          ({blocker},'triggered_by','code','research@abcdef123456:sim/stops.rs:4-8','research','abcdef123456','sim/stops.rs','generation'),
          ({plan},'about','file','research@abcdef123456:sim/plan.md:1-5','research','abcdef123456','sim/plan.md',NULL),
          ({verified},'uses','file','research@abcdef123456:sim/stops.rs:4-8','research','abcdef123456','sim/stops.rs',NULL),
          ({lookalike},'touches','file','research@abcdef123456:sim-old/stops.rs:4-8','research','abcdef123456','sim-old/stops.rs',NULL),
          ({ui},'touches','file','app@abcdef123456:ui/nav.rs:1-8','app','abcdef123456','ui/nav.rs',NULL);
         INSERT INTO note_links(note_id,kind,target_type,target) VALUES
          ({backtest},'blocked_by','note','note-{blocker}'),
          ({verified},'verified_by','report','run-report-42'),
          ({ui},'see','note','note-{blocker}');
         INSERT INTO notes(category,title,body,repo,text_digest,created_at,updated_at,author_kind,author_uid,workspace,seq)
         SELECT 'task','Irrelevant job ' || i,'irrelevant','research','noise-' || i,1,1,'owner',0,'ws',100+i
         FROM (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<573)
         SELECT i FROM n);
         INSERT INTO note_task(note_id,status,priority)
         SELECT id,'in_progress','p0' FROM notes WHERE title LIKE 'Irrelevant job %';"
    ))?;
    let build = |task, repo, path, budget| {
        brief::build(
            &f.notes,
            &Options {
                focus: brief::Focus {
                    task,
                    repo,
                    path,
                    ..brief::Focus::default()
                },
                ..options(None, budget)
            },
        )?
        .context("brief")
    };
    let backtest_ref = format!("note-{backtest}");
    let ui_ref = format!("note-{ui}");
    let research = build(Some(&backtest_ref), Some("research"), Some("sim"), 1800)?;
    let interface = build(Some(&ui_ref), Some("app"), Some("ui"), 1800)?;

    for result in [&research, &interface] {
        assert_eq!(result.notes, 583);
        assert!(result.bytes <= 1800);
        assert_eq!(result.bytes, result.text.len());
        assert!(result.text.contains("Use synthetic data"));
        assert!(result.text.contains("Keep audit history"));
        assert!(result.text.contains("Never share private results"));
        assert!(!result.text.contains("Irrelevant job"));
    }
    assert!(research.text.contains("Stops execute at the wrong price"));
    assert!(research.text.contains("explicit prerequisite"));
    assert!(research.text.contains("abcdef123456"));
    assert!(research.text.contains("matched index"));
    assert!(research.text.contains("· plan"));
    assert!(research.text.contains("recorded verification 2026-12-11"));
    assert!(research.text.contains("run-report-42"));
    assert!(!research.text.contains("similarly named folder"));
    assert!(!research.text.contains("keyboard navigation"));
    assert!(!interface.text.contains("Stops execute"));
    assert!(!interface.text.contains("Planned order fill changes"));
    assert!(
        interface
            .text
            .contains(&format!("note-{check} Verify keyboard navigation"))
    );
    assert!(interface.text.contains("subtask"));
    assert_ne!(research.digest, interface.digest);

    let neutral = build(None, None, None, 1800)?;
    assert_eq!(
        build(Some("note-999999"), None, None, 1800)?.text,
        neutral.text
    );
    assert_eq!(
        build(None, Some("research"), Some("../sim"), 1800)?.text,
        neutral.text
    );
    assert!(neutral.text.contains("Irrelevant job"));
    for budget in [0, 17, 256, 420, 800] {
        let fit = build(Some(&backtest_ref), Some("research"), Some("sim"), budget)?;
        assert!(fit.bytes <= budget);
        assert_eq!(fit.bytes, fit.text.len());
        if budget >= 420 {
            assert!(fit.text.contains("Keep audit history"));
            assert!(fit.text.contains("Use synthetic data"));
        }
    }
    Ok(())
}

/// Trimming a warned entry retains a visible, bounded warning count.
#[test]
fn focused_brief_reports_warnings_even_when_their_entry_does_not_fit() -> Result<()> {
    use super::dependencies::{Kind, NoteVersion, Target, register_issue, set_link};

    let mut fixture = Fixture::new()?;
    let source_id = fixture.add("fact", "Baseline arithmetic", json!({}), None)?;
    let dependent_id = fixture.add(
        "task",
        "Recalculate backtest from the recorded baseline",
        json!({"status":"in_progress"}),
        None,
    )?;
    fixture.add(
        "decision",
        "Keep an immutable record of all measured results",
        json!({"status":"accepted"}),
        None,
    )?;
    fixture.add(
        "convention",
        "Validate synthetic data before running the baseline",
        json!({"strength":"must"}),
        None,
    )?;
    let target = Target::Note(NoteVersion {
        id: source_id,
        revision: 1,
    });
    let tx = fixture.notes.transaction()?;
    set_link(
        &tx,
        "ws",
        &fixture.redactor,
        NoteVersion {
            id: dependent_id,
            revision: 1,
        },
        Kind::BasedOn,
        &target,
        true,
    )?;
    register_issue(
        &tx,
        "ws",
        &fixture.redactor,
        &target,
        "Incorrect baseline calculation",
        NOW,
    )?;
    tx.commit()?;

    let task = format!("note-{dependent_id}");
    let build = |budget| {
        brief::build(
            &fixture.notes,
            &Options {
                focus: brief::Focus {
                    task: Some(&task),
                    ..brief::Focus::default()
                },
                ..options(None, budget)
            },
        )?
        .context("brief")
    };
    let roomy = build(1800)?;
    assert!(roomy.text.contains("Recalculate backtest"));
    assert!(
        roomy.text.contains("Incorrect baseline calculation"),
        "{}",
        roomy.text
    );
    assert!(!roomy.text.contains("Warnings omitted"));
    let small = build(256)?;
    assert!(small.bytes <= 256);
    assert!(!small.text.contains("Recalculate backtest"));
    assert!(small.text.contains("Warnings omitted: 1"), "{}", small.text);
    Ok(())
}

/// The general brief of the selection fixture, byte for byte.
#[test]
fn general_brief_of_the_selection_fixture() -> Result<()> {
    let f = populated()?;
    f.sql("UPDATE notes SET stale_since=1 WHERE title='Must rule'")?;
    let brief = brief::build(&f.notes, &options(Some("app"), 1800))?.context("brief")?;
    assert_eq!(brief.text, NEUTRAL_GOLDEN);
    let json = serde_json::to_value(&brief)?;
    assert!(json.get("focus").is_none(), "{json}");
    Ok(())
}

const NEUTRAL_GOLDEN: &str = "Project memory brief — ws (app) · 17 notes · digest bcdbf60c186939f7\n\
Conventions:\n\
- Second must [note-3]\n\
- Must rule [note-2]\n\
- Should rule [note-1]\n\
Gotchas:\n\
- High severity trap [note-5] → Run it twice\n\
- Low severity trap [note-4]\n\
Tasks in progress:\n\
- note-7 Wire the hook (in_progress, ag-1)\n\
- note-8 Unassigned work (in_progress)\n\
Urgent open tasks:\n\
- note-9 Fix prod (open)\n\
Recent decisions:\n\
- Use sockets [note-12]\n\
Facts:\n\
- Confirmed fact [note-16]\n\
- App fact [note-15]\n\
For your task: memory_brief(query=\"…\", files=[…]) or `agent-memory brief \"…\" --file <path>`.\n";

/// A workspace of `noise` unrelated notes plus the few a task about the stale counter needs.
struct Large {
    fixture: Fixture,
    decision: i64,
    gotcha: i64,
    task: i64,
    scoped: i64,
}

fn large(noise: usize) -> Result<Large> {
    let mut f = Fixture::new()?;
    let decision = f.add(
        "decision",
        "The stale counter repeats only when the reader's own notes change",
        json!({
            "status": "accepted", "decided_by": "owner",
            "rationale": "A workspace-wide number names nothing and is repeated after every write.",
        }),
        Some("app"),
    )?;
    let gotcha = f.add(
        "gotcha",
        "Stale counter digest includes counts of other agents",
        json!({
            "severity": "high",
            "symptom": "The counts line reappears after any write",
            "workaround": "Hash only what the reader sees",
        }),
        Some("app"),
    )?;
    let task = f.add(
        "task",
        "Rework the stale counter of the brief",
        json!({"status": "in_progress", "priority": "p1"}),
        Some("app"),
    )?;
    let scoped = f.add(
        "convention",
        "Render shared text in one place",
        json!({"strength": "must"}),
        Some("app"),
    )?;
    f.add(
        "convention",
        "Sign release tags with the team key",
        json!({"strength": "must"}),
        None,
    )?;
    f.add(
        "decision",
        "Deploy on Tuesdays",
        json!({"status": "accepted", "decided_by": "owner"}),
        None,
    )?;
    f.sql(&format!(
        "INSERT INTO note_links(note_id,kind,target_type,target,repo,path) VALUES
           ({gotcha},'triggered_by','code','app@abc:src/counter.rs:1-9','app','src/counter.rs'),
           ({scoped},'applies_to','path_glob','app:src/render/**','app','src/render/**');
         INSERT INTO notes(category,title,body,repo,text_digest,created_at,updated_at,
                           author_kind,author_uid,workspace,seq)
         SELECT CASE i%4 WHEN 0 THEN 'task' WHEN 1 THEN 'fact' WHEN 2 THEN 'gotcha' ELSE 'decision' END,
                'Parser module ' || i || ' handles nested brackets',
                'Long notes about tokenizing, caching and release packaging number ' || i
                  || CASE WHEN i%50=0 THEN ' with a counter' WHEN i%37=0 THEN ' once stale' ELSE '' END,
                'other', 'noise-' || i, {NOW}, {NOW}, 'session', 0, 'ws', 1000+i
         FROM (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{noise})
               SELECT i FROM n);
         INSERT INTO notes_fts(rowid,title,body) SELECT id,title,body FROM notes WHERE text_digest LIKE 'noise-%';
         INSERT INTO note_task(note_id,status) SELECT id,'in_progress' FROM notes
           WHERE category='task' AND text_digest LIKE 'noise-%';"
    ))?;
    Ok(Large {
        fixture: f,
        decision,
        gotcha,
        task,
        scoped,
    })
}

fn about<'a>(
    query: Option<&'a str>,
    files: &'a [brief::FileFocus<'a>],
    budget: usize,
) -> Options<'a> {
    Options {
        focus: brief::Focus {
            query,
            files,
            ..brief::Focus::default()
        },
        ..options(Some("app"), budget)
    }
}

fn shown(brief: &brief::Brief) -> Vec<String> {
    brief.sections.get("Notes").map_or_else(Vec::new, |notes| {
        notes
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|note| note["id"].as_str().map(str::to_owned))
            .collect()
    })
}

fn note(id: i64) -> String {
    format!("note-{id}")
}

#[test]
fn a_phrase_gets_the_relevant_notes_with_their_text_in_a_large_workspace() -> Result<()> {
    let l = large(1500)?;
    let phrase = "Fix the stale counter that keeps repeating in the brief";
    let brief = brief::build(
        &l.fixture.notes,
        &about(Some(phrase), &[], brief::TOPIC_BUDGET),
    )?
    .context("brief")?;
    let text = &brief.text;
    assert!(brief.bytes <= brief::TOPIC_BUDGET);
    let ids = shown(&brief);
    for id in [l.decision, l.gotcha, l.task] {
        assert!(ids.contains(&note(id)), "{id} missing:\n{text}");
    }
    assert!(ids.len() <= 5, "{text}");
    // The owner decision leads, and its rationale and date are on the page.
    assert_eq!(ids.first(), Some(&note(l.decision)), "{text}");
    assert!(
        text.contains("A workspace-wide number names nothing"),
        "{text}"
    );
    assert!(text.contains("[decision, accepted, owner] 2026-"), "{text}");
    assert!(
        text.contains("Symptom: The counts line reappears after any write"),
        "{text}"
    );
    assert!(
        text.contains("Workaround: Hash only what the reader sees"),
        "{text}"
    );
    assert!(text.contains("file: app:src/counter.rs"), "{text}");
    // Unrelated mandatory rules and owner decisions stay out.
    assert!(!text.contains("Sign release tags"), "{text}");
    assert!(!text.contains("Deploy on Tuesdays"), "{text}");
    assert!(!text.contains("Parser module"), "{text}");
    assert!(
        !text.contains("Review:") && !text.contains(" more)"),
        "{text}"
    );
    assert_eq!(brief.focus.as_ref().context("focus")?["query"], phrase);
    // The same request reads the same.
    let again = brief::build(
        &l.fixture.notes,
        &about(Some(phrase), &[], brief::TOPIC_BUDGET),
    )?
    .context("brief")?;
    assert_eq!(again.text, *text);
    Ok(())
}

#[test]
fn an_irrelevant_phrase_says_that_nothing_is_recorded() -> Result<()> {
    let l = large(300)?;
    for phrase in [
        "Kubernetes ingress certificate rotation for the payment gateway",
        "Настроить ротацию сертификатов платежного шлюза",
    ] {
        let brief =
            brief::build(&l.fixture.notes, &about(Some(phrase), &[], 4000))?.context("brief")?;
        assert!(shown(&brief).is_empty(), "{}", brief.text);
        assert!(
            brief.text.contains("No recorded note matched these words"),
            "{}",
            brief.text
        );
        assert!(!brief.text.contains("[note-"), "{}", brief.text);
    }
    let filler = brief::build(&l.fixture.notes, &about(Some("fix it please"), &[], 4000))?
        .context("brief")?;
    assert!(
        filler.text.contains("no searchable words"),
        "{}",
        filler.text
    );
    Ok(())
}

#[test]
fn files_find_anchored_and_scoped_notes() -> Result<()> {
    let l = large(200)?;
    let files = [brief::FileFocus {
        repo: Some("app"),
        path: "src/render/line.rs",
    }];
    let scoped = brief::build(&l.fixture.notes, &about(None, &files, 4000))?.context("brief")?;
    assert_eq!(shown(&scoped), [note(l.scoped)], "{}", scoped.text);
    let files = [brief::FileFocus {
        repo: None,
        path: "src/counter.rs",
    }];
    let anchored = brief::build(&l.fixture.notes, &about(None, &files, 4000))?.context("brief")?;
    assert_eq!(shown(&anchored), [note(l.gotcha)], "{}", anchored.text);
    // Another repository's file of the same name is not this one.
    let files = [brief::FileFocus {
        repo: Some("lib"),
        path: "src/counter.rs",
    }];
    let other = brief::build(&l.fixture.notes, &about(None, &files, 4000))?.context("brief")?;
    assert!(shown(&other).is_empty(), "{}", other.text);
    let bad = [brief::FileFocus {
        repo: None,
        path: "../etc/passwd",
    }];
    let refused = brief::build(&l.fixture.notes, &about(None, &bad, 4000))?.context("brief")?;
    assert!(refused.text.contains("Ignored 1 file"), "{}", refused.text);
    Ok(())
}

#[test]
fn russian_notes_match_a_russian_phrase_with_other_endings() -> Result<()> {
    let mut l = large(300)?;
    let russian = l.fixture.add(
        "gotcha",
        "Счётчик устаревших заметок повторяется после каждой записи",
        json!({"severity": "med", "workaround": "Считать только заметки читателя"}),
        Some("app"),
    )?;
    let brief = brief::build(
        &l.fixture.notes,
        &about(
            Some("почему повторяются счётчики устаревшей заметки"),
            &[],
            4000,
        ),
    )?
    .context("brief")?;
    assert_eq!(shown(&brief), [note(russian)], "{}", brief.text);
    assert!(
        brief
            .text
            .contains("Workaround: Считать только заметки читателя"),
        "{}",
        brief.text
    );
    Ok(())
}

#[test]
fn stale_notes_relevant_to_the_focus_are_named_with_their_reason() -> Result<()> {
    let mut l = large(100)?;
    let mut extra = Vec::new();
    for n in 0..7 {
        extra.push(l.fixture.add(
            "fact",
            &format!("Stale counter measurement number {n}"),
            json!({}),
            Some("app"),
        )?);
    }
    for n in 0..3 {
        l.fixture.add(
            "gotcha",
            &format!("Trap for the stale counter measurement {n}"),
            json!({"severity": "med"}),
            Some("app"),
        )?;
    }
    l.fixture.sql(&format!(
        "UPDATE notes SET stale_since={NOW}, stale_reason='anchor-changed'
         WHERE title LIKE 'Stale counter measurement%' OR id={}",
        l.gotcha
    ))?;
    let brief = brief::build(
        &l.fixture.notes,
        &about(Some("stale counter measurement"), &[], 4000),
    )?
    .context("brief")?;
    let text = &brief.text;
    assert!(
        text.contains("stale: anchor-changed, since 2026-"),
        "{text}"
    );
    let inline = text.matches("\n  stale: ").count();
    let listed = text
        .lines()
        .filter(|line| line.contains("measurement number") && line.contains(" — anchor-changed"))
        .count();
    assert_eq!(inline + listed, 5, "{text}");
    assert!(text.contains("Also relevant but stale"), "{text}");
    assert!(!text.contains("Review:"), "{text}");
    Ok(())
}

#[test]
fn a_named_note_and_a_task_lead_the_task_brief() -> Result<()> {
    let l = large(100)?;
    let named = format!("continue note-{}", l.scoped);
    let brief =
        brief::build(&l.fixture.notes, &about(Some(&named), &[], 4000))?.context("brief")?;
    assert_eq!(
        shown(&brief).first(),
        Some(&note(l.scoped)),
        "{}",
        brief.text
    );
    let task = note(l.task);
    let mut options = about(Some("counts line"), &[], 4000);
    options.focus.task = Some(&task);
    let brief = brief::build(&l.fixture.notes, &options)?.context("brief")?;
    assert_eq!(shown(&brief).first(), Some(&task), "{}", brief.text);
    assert!(shown(&brief).contains(&note(l.gotcha)), "{}", brief.text);
    Ok(())
}

#[test]
fn a_task_brief_fits_every_budget() -> Result<()> {
    let mut l = large(100)?;
    for n in 0..6 {
        let id = l.fixture.add(
            "fact",
            &format!("Stale counter detail {n} {}", "длинное название ".repeat(4)),
            json!({}),
            Some("app"),
        )?;
        l.fixture.sql(&format!(
            "UPDATE notes SET body='{}' WHERE id={id}",
            "Строка про счётчик stale counter. ".repeat(200)
        ))?;
    }
    for budget in (256..6000).step_by(131) {
        let brief = brief::build(&l.fixture.notes, &about(Some("stale counter"), &[], budget))?
            .context("brief")?;
        assert!(brief.bytes <= budget, "{} > {budget}", brief.bytes);
        assert_eq!(brief.bytes, brief.text.len());
        if budget >= 1800 {
            assert!(shown(&brief).len() >= 3, "{budget}:\n{}", brief.text);
        }
    }
    Ok(())
}

/// Words scattered over a long record do not make it relevant; the same words in one passage
/// do, and the passage is what the page shows.
#[test]
fn a_long_body_qualifies_by_a_passage_not_by_scattered_words() -> Result<()> {
    let mut l = large(100)?;
    let filler = "Unrelated history of the project.\n".repeat(80);
    let scattered = l
        .fixture
        .add("fact", "Quarterly history", json!({}), Some("app"))?;
    let focused = l
        .fixture
        .add("fact", "Yearly history", json!({}), Some("app"))?;
    l.fixture.sql(&format!(
        "UPDATE notes SET body='webhook {filler} retry {filler} backoff' WHERE id={scattered};
         UPDATE notes SET body='{filler}The webhook retry uses a capped backoff of 30 seconds.'
           WHERE id={focused};
         DELETE FROM notes_fts WHERE rowid IN ({scattered},{focused});
         INSERT INTO notes_fts(rowid,title,body) SELECT id,title,body FROM notes
           WHERE id IN ({scattered},{focused});"
    ))?;
    let brief = brief::build(
        &l.fixture.notes,
        &about(Some("webhook retry backoff"), &[], 2000),
    )?
    .context("brief")?;
    assert_eq!(shown(&brief), [note(focused)], "{}", brief.text);
    assert!(
        brief.text.contains("capped backoff of 30 seconds"),
        "{}",
        brief.text
    );
    Ok(())
}

/// The rules of a repository apply when the task's files are in it, wherever the caller
/// stands; a rule of an unrelated repository does not.
#[test]
fn rules_of_a_named_files_repository_apply() -> Result<()> {
    let mut f = Fixture::new()?;
    let rule = f.add(
        "convention",
        "Migrations are append only",
        json!({"strength": "must"}),
        Some("lib"),
    )?;
    f.sql(&format!(
        "INSERT INTO note_links(note_id,kind,target_type,target,repo,path)
         VALUES({rule},'applies_to','path_glob','lib:db/**','lib','db/**')"
    ))?;
    let files = [brief::FileFocus {
        repo: Some("lib"),
        path: "db/002.sql",
    }];
    let brief = brief::build(&f.notes, &about(None, &files, 4000))?.context("brief")?;
    assert_eq!(shown(&brief), [note(rule)], "{}", brief.text);
    let elsewhere = brief::build(&f.notes, &about(Some("append only migrations"), &[], 4000))?
        .context("brief")?;
    assert!(shown(&elsewhere).is_empty(), "{}", elsewhere.text);
    Ok(())
}

/// A task or path focus names its stale notes with their reason and drops the workspace
/// counts, so unrelated writes leave its text alone apart from the note count.
#[test]
fn a_focused_brief_lists_its_stale_notes_instead_of_counts() -> Result<()> {
    let mut l = large(50)?;
    l.fixture.sql(&format!(
        "UPDATE notes SET stale_since={NOW}, stale_reason='anchor-gone' WHERE id={};
         UPDATE notes SET stale_since={NOW}, stale_reason='anchor-changed'
           WHERE text_digest LIKE 'noise-%';
         UPDATE note_links SET status='gone' WHERE note_id={};",
        l.task, l.gotcha
    ))?;
    let task = note(l.task);
    let build = |f: &Fixture| -> Result<brief::Brief> {
        let mut options = options(None, 1800);
        options.focus.task = Some(&task);
        brief::build(&f.notes, &options)?.context("brief")
    };
    let brief = build(&l.fixture)?;
    let text = &brief.text;
    assert!(
        text.contains("Stale notes for this focus (check before relying):"),
        "{text}"
    );
    assert!(
        text.contains("Rework the stale counter of the brief — anchor-gone, since 2026-"),
        "{text}"
    );
    assert!(
        !text.contains("Review:") && !text.contains("Stale: live"),
        "{text}"
    );
    assert!(
        !text.contains("anchor-changed"),
        "unrelated stale notes: {text}"
    );
    assert_eq!(brief.sections["Stale"][0]["id"], task.as_str());
    // Another unverified note changes no line of the focus but the header.
    let doubt = l.fixture.add("fact", "Unrelated doubt", json!({}), None)?;
    l.fixture.sql(&format!(
        "UPDATE notes SET state='unverified' WHERE id={doubt}"
    ))?;
    let after = build(&l.fixture)?;
    let body = |text: &str| text.lines().skip(1).collect::<Vec<_>>().join("\n");
    assert_eq!(body(&after.text), body(text));
    Ok(())
}

/// Work in progress of the caller's branch, then of its repository, leads the general brief.
#[test]
fn tasks_of_the_callers_branch_and_repository_come_first() -> Result<()> {
    let mut f = populated()?;
    f.add(
        "task",
        "Elsewhere urgent",
        json!({"status": "in_progress", "priority": "p0"}),
        Some("lib"),
    )?;
    let mine = f.add(
        "task",
        "Repository work",
        json!({"status": "in_progress", "priority": "p3"}),
        Some("app"),
    )?;
    let branch = f.add(
        "task",
        "Branch work on feat/survey-brief",
        json!({"status": "in_progress"}),
        None,
    )?;
    let plain = brief::build(&f.notes, &options(None, 1800))?.context("brief")?;
    assert!(
        lines(&plain.text)[1] == "Conventions:",
        "nothing is linked: {}",
        plain.text
    );
    let mut linked = options(Some("app"), 1800);
    linked.branch = Some("feat/survey-brief");
    let brief = brief::build(&f.notes, &linked)?.context("brief")?;
    let rows = lines(&brief.text);
    assert_eq!(rows[1], "Tasks in progress:", "{}", brief.text);
    assert!(
        rows[2].starts_with(&format!("- note-{branch} ")),
        "{}",
        brief.text
    );
    assert!(
        rows[3].starts_with(&format!("- note-{mine} ")),
        "{}",
        brief.text
    );
    Ok(())
}

/// The page of one task, as an explicit request asks for it.
fn task_page(f: &Fixture, task: &str, budget: usize) -> Result<brief::Brief> {
    let mut options = options(Some("app"), budget);
    options.focus.task = Some(task);
    options.focus.task_page = true;
    brief::build(&f.notes, &options)?.context("brief")
}

#[test]
fn a_task_page_shows_the_task_and_what_is_tied_to_it() -> Result<()> {
    let mut l = large(200)?;
    let task = l.task;
    let ruled = l.scoped;
    let blocker = l
        .fixture
        .add("fact", "Vendor key rotation window", json!({}), Some("app"))?;
    let child = l.fixture.add(
        "task",
        "Write the migration",
        json!({"status": "open", "parent": format!("note-{task}")}),
        Some("app"),
    )?;
    let back = l
        .fixture
        .add("howto", "Replay the queue locally", json!({}), Some("app"))?;
    l.fixture.sql(&format!(
        "UPDATE notes SET body='Rework how the number is shown.

2026-12-01: started on the digest.

2026-12-21: the digest is done, the text is not.', external_id='memory-counter-1'
           WHERE id={task};
         INSERT INTO note_links(note_id,kind,target_type,target) VALUES
           ({task},'blocked_by','note','note-{blocker}'),
           ({back},'see','note','note-{task}');
         INSERT INTO note_links(note_id,kind,target_type,target,repo,path) VALUES
           ({task},'touches','file','app@abc:src/render/line.rs','app','src/render/line.rs');"
    ))?;
    let brief = task_page(&l.fixture, &note(task), brief::TOPIC_BUDGET)?;
    let text = &brief.text;
    let rows = lines(text);
    assert!(
        rows[0].starts_with("Task brief — ws (app) · 209 notes"),
        "{text}"
    );
    assert!(
        rows[1].starts_with(&format!("note-{task} [task, in_progress, p1, owner] 2026-"))
            || rows[1].starts_with(&format!(
                "- note-{task} [task, in_progress, p1, owner] 2026-"
            )),
        "{text}"
    );
    assert!(
        rows[1].ends_with("Rework the stale counter of the brief"),
        "{text}"
    );
    assert_eq!(rows[2], "  Rework how the number is shown.", "{text}");
    assert_eq!(
        rows[3], "  Latest: 2026-12-21: the digest is done, the text is not.",
        "{text}"
    );
    assert!(!text.contains("started on the digest"), "{text}");
    // Linked both ways, the subtask, the rule scoped to the touched file and the title.
    let shown = shown(&brief);
    assert_eq!(shown.len(), 5, "{text}");
    for id in [blocker, child, back, ruled] {
        assert!(shown.contains(&note(id)), "note-{id} missing:\n{text}");
    }
    assert!(!shown.contains(&note(task)), "{text}");
    assert!(
        !text.contains("Sign release tags"),
        "unrelated rule: {text}"
    );
    assert!(!text.contains("Required context"), "{text}");
    assert_eq!(brief.sections["Task"][0]["id"], note(task).as_str());
    assert_eq!(
        brief.focus.as_ref().context("focus")?["task"],
        note(task).as_str()
    );
    // The tracker id names the same task, whatever its case.
    let named = task_page(&l.fixture, "Memory-Counter-1", brief::TOPIC_BUDGET)?;
    assert_eq!(named.text, *text);
    for budget in (256..5000).step_by(211) {
        let fit = task_page(&l.fixture, &note(task), budget)?;
        assert!(fit.bytes <= budget, "{} > {budget}", fit.bytes);
        assert_eq!(fit.bytes, fit.text.len());
    }
    // Without the explicit request the focused sections stay.
    let mut hook = options(Some("app"), 1800);
    let reference = note(task);
    hook.focus.task = Some(&reference);
    let hook = brief::build(&l.fixture.notes, &hook)?.context("brief")?;
    assert!(hook.text.contains("Required context:"), "{}", hook.text);
    assert!(!hook.text.contains("Task brief"), "{}", hook.text);
    Ok(())
}

#[test]
fn a_task_page_of_a_lone_or_closed_task_says_what_it_knows() -> Result<()> {
    let mut l = large(100)?;
    let lone = l
        .fixture
        .add("task", "Renew the parking permit", json!({}), Some("app"))?;
    let page = task_page(&l.fixture, &note(lone), 4000)?;
    assert!(page.text.contains("[task, open, owner]"), "{}", page.text);
    assert!(
        page.text.contains("No other note matched this task"),
        "{}",
        page.text
    );
    assert!(!page.text.contains("Related:"), "{}", page.text);
    assert!(shown(&page).is_empty(), "{}", page.text);
    let closed = l.fixture.add(
        "task",
        "Rework the stale counter once",
        json!({"status": "done"}),
        Some("app"),
    )?;
    let page = task_page(&l.fixture, &note(closed), 4000)?;
    assert!(page.text.contains("[task, done, owner]"), "{}", page.text);
    // Its title still finds what is known about the subject.
    assert!(shown(&page).contains(&note(l.decision)), "{}", page.text);
    Ok(())
}

#[test]
fn a_task_page_of_no_task_says_so_without_general_notes() -> Result<()> {
    let l = large(100)?;
    for reference in ["note-999999", "no-such-tracker-id", "nonsense words here"] {
        let page = task_page(&l.fixture, reference, 4000)?;
        assert!(
            page.text.contains("No live task or experiment"),
            "{}",
            page.text
        );
        assert!(page.sections.is_empty(), "{}", page.text);
        assert!(!page.text.contains("Conventions:"), "{}", page.text);
        assert_eq!(lines(&page.text).len(), 2, "{}", page.text);
    }
    let page = task_page(&l.fixture, &note(l.decision), 4000)?;
    assert!(
        page.text
            .contains(&format!("note-{} is a decision, not a task", l.decision)),
        "{}",
        page.text
    );
    Ok(())
}

/// The decision itself, with its prohibitions and figures, comes before the reason for it.
#[test]
fn a_decision_card_keeps_the_decision_before_its_rationale() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = f.add(
        "decision",
        "Export size",
        json!({"status": "accepted", "rationale": "Keeps the export small."}),
        Some("app"),
    )?;
    let filler = "Background of the exporter. ".repeat(10);
    f.sql(&format!(
        "UPDATE notes SET body='Exports are limited to 4000 rows. Never export raw keys.
{filler}' WHERE id={id}"
    ))?;
    for budget in [700, 4000] {
        let brief =
            brief::build(&f.notes, &about(Some("export size"), &[], budget))?.context("brief")?;
        let text = &brief.text;
        assert!(
            text.contains("\n  Exports are limited to 4000 rows. Never export raw keys."),
            "{budget}: {text}"
        );
    }
    let brief = brief::build(&f.notes, &about(Some("export size background"), &[], 4000))?
        .context("brief")?;
    let text = &brief.text;
    let (decided, why) = (
        text.find("limited to 4000 rows").context("decision")?,
        text.find("Why: Keeps the export small.")
            .context("reason")?,
    );
    assert!(decided < why, "{text}");
    Ok(())
}

/// A long phrase must still find the owner decision whose title names its subject.
#[test]
fn a_title_with_two_telling_words_is_found_by_a_long_phrase() -> Result<()> {
    let mut l = large(200)?;
    let stopped = l.fixture.add(
        "decision",
        "The test stand is stopped",
        json!({"status": "accepted", "decided_by": "owner"}),
        Some("app"),
    )?;
    let phrase = "Add browser checks for the new settings panel and run them against the test \
                  stand before the release on the staging host";
    let brief =
        brief::build(&l.fixture.notes, &about(Some(phrase), &[], 4000))?.context("brief")?;
    assert_eq!(
        shown(&brief).first(),
        Some(&note(stopped)),
        "{}",
        brief.text
    );
    Ok(())
}

/// At a budget too small for any card the header must not claim notes it does not show.
#[test]
fn the_header_counts_only_the_notes_on_the_page() -> Result<()> {
    let mut f = Fixture::new()?;
    for n in 0..6 {
        f.add(
            "fact",
            &format!("Stale counter detail number {n} with a title long enough to need room"),
            json!({}),
            Some("app"),
        )?;
    }
    for budget in (256..2000).step_by(97) {
        let brief = brief::build(&f.notes, &about(Some("stale counter detail"), &[], budget))?
            .context("brief")?;
        let on_page = brief.text.matches("\n- note-").count();
        assert!(
            brief.text.contains(&format!("· {on_page} of 6 notes")) || budget < 300,
            "{budget}: {}",
            brief.text
        );
        assert_eq!(shown(&brief).len(), on_page, "{budget}: {}", brief.text);
    }
    Ok(())
}

/// A newer accepted decision that affects a note is stated on its card.
#[test]
fn a_task_brief_warns_of_a_newer_decision() -> Result<()> {
    let mut f = Fixture::new()?;
    let old = f.add("howto", "Start the staging stand", json!({}), Some("app"))?;
    let newer = f.add(
        "decision",
        "Staging stays off",
        json!({"status": "accepted", "decided_by": "owner"}),
        Some("app"),
    )?;
    f.sql(&format!(
        "UPDATE notes SET updated_at={}, created_at={} WHERE id={old};
         INSERT INTO note_links(note_id,kind,target_type,target)
         VALUES({newer},'affects','note','note-{old}')",
        NOW - 9 * DAY,
        NOW - 9 * DAY
    ))?;
    let brief = brief::build(&f.notes, &about(Some("start the staging stand"), &[], 4000))?
        .context("brief")?;
    assert!(
        brief.text.contains(&format!(
            "! newer decision note-{newer} (2026-11-30) affects this; it may be outdated"
        )),
        "{}",
        brief.text
    );
    let task = f.add(
        "task",
        "Start the staging stand again",
        json!({}),
        Some("app"),
    )?;
    let page = task_page(&f, &note(task), 4000)?;
    assert!(page.text.contains("! newer decision"), "{}", page.text);
    Ok(())
}

/// Old mandatory rules stay on the page while it has room, newer advice gives way to them,
/// and what does not fit is counted with the way to list it.
#[test]
fn the_general_brief_keeps_mandatory_rules_and_counts_what_it_omits() -> Result<()> {
    let mut f = Fixture::new()?;
    for n in 0..8 {
        f.add(
            "convention",
            &format!("Mandatory rule {n}"),
            json!({"strength": "must"}),
            None,
        )?;
    }
    f.sql("UPDATE notes SET updated_at=1,created_at=1")?;
    for n in 0..5 {
        f.add(
            "convention",
            &format!("Fresh advice {n}"),
            json!({"strength": "should"}),
            None,
        )?;
        f.add(
            "decision",
            &format!("Recent call {n}"),
            json!({"status": "accepted"}),
            None,
        )?;
        f.add("fact", &format!("Confirmed detail {n}"), json!({}), None)?;
    }
    f.sql("UPDATE notes SET confirmed_at=1 WHERE category='fact'")?;
    let brief = brief::build(&f.notes, &options(None, brief::DEFAULT_BUDGET))?.context("brief")?;
    let text = &brief.text;
    assert!(brief.bytes <= brief::DEFAULT_BUDGET, "{text}");
    for n in 0..8 {
        assert!(
            text.contains(&format!("- Mandatory rule {n} [")),
            "{n}: {text}"
        );
    }
    assert!(!text.contains("Fresh advice"), "{text}");
    assert!(
        text.contains(
            "(+5 more: memory_note_list(category=convention) or \
             `agent-memory notes list --category convention`)"
        ),
        "{text}"
    );
    assert!(
        text.contains("more: memory_note_list(category=decision) or"),
        "{text}"
    );
    // A short budget trims the other sections first and still counts the rules it drops.
    let short = brief::build(&f.notes, &options(None, 700))?.context("brief")?;
    let text = &short.text;
    assert!(short.bytes <= 700, "{text}");
    let rules = items(text, "Conventions").len();
    assert!(rules >= 2, "{text}");
    assert!(
        text.contains(&format!(
            "(+{} more: memory_note_list(category=convention)",
            13 - rules
        )),
        "{text}"
    );
    Ok(())
}

/// The focused brief's last line works with or without MCP tools.
#[test]
fn a_focused_brief_points_to_the_shell_command_too() -> Result<()> {
    let l = large(20)?;
    let task = note(l.task);
    let mut options = options(None, 1800);
    options.focus.task = Some(&task);
    let brief = brief::build(&l.fixture.notes, &options)?.context("brief")?;
    assert!(
        brief
            .text
            .ends_with("More: memory_show(note-N) or `agent-memory show note-N`.\n"),
        "{}",
        brief.text
    );
    Ok(())
}
