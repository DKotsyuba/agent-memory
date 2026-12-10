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
    assert_eq!(
        *rows.last().context("last")?,
        "More: memory_note_list(category=…) / memory_search."
    );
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
         - Must rule [note-2]\n\
         - Second must [note-3]\n\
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
fn old_decisions_and_non_active_notes_are_left_out_and_review_counts_show() -> Result<()> {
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
        brief.text.contains("Review: 1 unverified, 1 stale\nMore:"),
        "{}",
        brief.text
    );
    assert_eq!(brief.sections["Review"][0]["unverified"], 1);
    Ok(())
}

#[test]
fn long_titles_and_workarounds_are_cut_to_one_line() -> Result<()> {
    let mut f = Fixture::new()?;
    f.add(
        "gotcha",
        &"word ".repeat(24),
        json!({"workaround": format!("first\nsecond {}", "x".repeat(300))}),
        None,
    )?;
    let brief = brief::build(&f.notes, &options(None, 4000))?.context("brief")?;
    let line = lines(&brief.text)
        .into_iter()
        .find(|l| l.starts_with("- word"))
        .context("gotcha line")?;
    assert!(line.contains("…"), "{line}");
    let (title, fix) = line.split_once(" → ").context("workaround")?;
    assert!(
        title.chars().count() <= 2 + 100 + " [note-1]".len(),
        "{title}"
    );
    assert!(fix.starts_with("first second") && fix.chars().count() <= 100);
    Ok(())
}

#[test]
fn budget_trims_from_the_bottom_and_marks_each_trimmed_section() -> Result<()> {
    let mut f = Fixture::new()?;
    for n in 0..6 {
        f.add(
            "convention",
            &format!("Convention number {n}"),
            json!({"strength": "must"}),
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
    let full = brief::build(&f.notes, &options(None, 16_384))?.context("brief")?;
    assert!(full.text.contains("Facts:") && full.text.contains("Review:"));
    for budget in [full.bytes - 1, 400, 330, 300, 256] {
        let trimmed = brief::build(&f.notes, &options(None, budget))?.context("brief")?;
        assert!(trimmed.bytes <= budget, "{} > {budget}", trimmed.bytes);
        assert_eq!(trimmed.bytes, trimmed.text.len());
        assert!(trimmed.text.ends_with("memory_search.\n"));
        assert_ne!(trimmed.digest, full.digest);
    }
    // Just under the full size only the bottom goes: Review first, then Facts.
    let slim = brief::build(&f.notes, &options(None, full.bytes - 1))?.context("brief")?;
    assert!(!slim.text.contains("Review:"), "{}", slim.text);
    assert!(slim.text.contains("Conventions:") && slim.text.contains("Convention number 5"));
    let tighter = brief::build(&f.notes, &options(None, 330))?.context("brief")?;
    assert!(
        tighter.text.contains("Convention number 0"),
        "top section survives: {}",
        tighter.text
    );
    assert!(!tighter.text.contains("Facts:\n- A confirmed fact"));
    // A section cut in the middle says how much is missing.
    let mid = (full.bytes - 120..full.bytes)
        .rev()
        .map(|budget| brief::build(&f.notes, &options(None, budget)))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .find(|b| b.text.contains("(+"))
        .context("a trimmed brief")?;
    assert!(
        mid.text
            .lines()
            .any(|l| l.starts_with("(+") && l.ends_with(" more)")),
        "{}",
        mid.text
    );
    // The smallest budget keeps header and pointer.
    let tiny = brief::build(&f.notes, &options(None, 256))?.context("brief")?;
    assert!(
        tiny.text
            .starts_with("Project memory brief — ws (all repos)")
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
            "Memory · ws: tasks 2 open / 1 in progress / 1 blocked · todo 1 open · unverified 1 · stale 1 · digest {}\n",
            busy.digest
        )
    );
    assert_eq!(
        (busy.open, busy.in_progress, busy.blocked, busy.todo),
        (2, 1, 1, 1)
    );
    assert_ne!(quiet.digest, busy.digest);
    // The digest covers only the counts: a new convention does not move it.
    f.add("convention", "A rule", json!({}), None)?;
    assert_eq!(
        brief::counts(&f.notes, "ws")?.context("counts")?.digest,
        busy.digest
    );
    f.add("task", "Five", json!({"status": "open"}), None)?;
    assert_ne!(
        brief::counts(&f.notes, "ws")?.context("counts")?.digest,
        busy.digest
    );
    Ok(())
}
