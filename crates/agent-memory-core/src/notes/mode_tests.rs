//! Manual migration mode: suspended rate quotas, unmetered batches and restored accounting.

use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};

use super::{
    Author, Limits, NoteError,
    batch::{self, Item, Mutation},
    write::{self, Change, Context, Draft},
};
use crate::redact::Redactor;

const NOW: i64 = 1_796_000_000_000;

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
            limits: Limits {
                adds_per_hour: 2,
                mutations_per_hour: 3,
                adds_per_day: 4,
                ..Limits::default()
            },
        })
    }

    /// Run one write in its own transaction, committing only on success.
    fn write<T>(
        &mut self,
        now: i64,
        batch: Option<&str>,
        body: impl FnOnce(&rusqlite::Transaction<'_>, &Context<'_>) -> Result<T>,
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
        let result = body(&tx, &ctx)?;
        tx.commit()?;
        Ok(result)
    }

    fn add(&mut self, author: &Author, title: &str, now: i64) -> Result<write::Outcome> {
        let draft = fact(title);
        self.write(now, None, |tx, ctx| write::add(tx, ctx, author, &draft))
    }

    fn update(&mut self, author: &Author, id: i64, now: i64) -> Result<write::Outcome> {
        let change = Change {
            append: Some(format!("Checked at {now}.")),
            ..Change::default()
        };
        self.write(now, None, |tx, ctx| {
            write::update(tx, ctx, author, id, &change)
        })
    }

    /// Hourly adds and mutations of `author`, and the workspace's daily adds.
    fn usage(&self, author: &Author, now: i64) -> Result<(u32, u32, u32)> {
        let hourly = write::hourly_usage(&self.notes, author, now)?;
        Ok((
            hourly.adds,
            hourly.mutations,
            write::daily_add_count(&self.notes, now)?,
        ))
    }

    fn marks(&self) -> Result<i64> {
        Ok(self.notes.query_row(
            "SELECT count(*) FROM note_write_receipts WHERE actor=?",
            [batch::MIGRATION_MODE_BATCH_ACTOR],
            |row| row.get(0),
        )?)
    }
}

fn agent(id: &str) -> Author {
    Author {
        kind: "run".into(),
        id: Some(id.into()),
        launch: Some(format!("launch-{id}")),
        model: Some("claude-sonnet-5-5".into()),
        uid: 1000,
        verified: false,
        client: Some("test/1".into()),
        exempt: false,
    }
}

fn fact(title: &str) -> Draft {
    Draft {
        category: "fact".into(),
        title: title.into(),
        body: format!("{title} holds for the fixture."),
        ..Draft::default()
    }
}

fn code(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<NoteError>()
        .map_or("other", |error| error.code)
}

/// The mode lifts the hourly and daily rates but keeps storage, validation and attribution.
/// Restoring the default mode charges only the writes made before the switch.
#[test]
fn migration_mode_suspends_rates_and_restores_prior_accounting() -> Result<()> {
    let mut f = Fixture::new()?;
    let author = agent("ag-writer");
    let prior = f.add(&author, "Prior write", NOW)?;
    assert_eq!(prior.quota.map(|q| (q.used, q.limit)), Some((1, 2)));

    f.limits.migration_mode = true;
    f.limits.max_live = 7;
    let mut ids = Vec::new();
    for index in 0..5 {
        let outcome = f.add(&author, &format!("Bulk write {index}"), NOW + 10 + index)?;
        assert!(outcome.quota.is_none());
        ids.push(outcome.id);
    }
    for (offset, id) in ids.iter().enumerate() {
        f.update(&author, *id, NOW + 20 + offset as i64)?;
    }
    let stored = super::write::snapshot(&f.notes, ids[0])?.context("bulk note")?;
    assert_eq!(stored.author, author);
    let actor: String = f.notes.query_row(
        "SELECT b.actor_id FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE j.note_id=? AND j.op='add'",
        [ids[0]],
        |row| row.get(0),
    )?;
    assert_eq!(actor, author.key());
    assert_eq!(f.marks()?, 10);

    let invalid = f
        .write(NOW + 30, None, |tx, ctx| {
            write::add(tx, ctx, &author, &Draft::default())
        })
        .err()
        .context("an empty draft was accepted")?;
    assert_eq!(code(&invalid), "note_invalid");
    f.add(&author, "Last live slot", NOW + 31)?;
    let full = f
        .add(&author, "Over storage", NOW + 32)
        .err()
        .context("the live-note limit was suspended")?;
    assert_eq!(code(&full), "note_quota");
    assert!(full.to_string().contains("live notes"));

    f.limits.migration_mode = false;
    f.limits.max_live = 100;
    assert_eq!(f.usage(&author, NOW + 40)?, (1, 1, 1));
    let second = f.add(&author, "Second ordinary write", NOW + 41)?;
    assert_eq!(second.quota.map(|q| (q.used, q.limit)), Some((2, 2)));
    let refused = f
        .add(&author, "Third ordinary write", NOW + 42)
        .err()
        .context("the restored hourly quota was not enforced")?;
    assert_eq!(code(&refused), "note_quota");
    assert!(refused.to_string().contains("per hour"));
    Ok(())
}

/// The batch API marks only a committed, changed batch; previews and replays add nothing.
#[test]
fn migration_mode_batches_are_unmetered_once() -> Result<()> {
    let mut f = Fixture::new()?;
    let author = agent("ag-batch");
    f.limits.migration_mode = true;
    let items = || {
        (0..5)
            .map(|index| Item {
                key: format!("k{index}"),
                mutation: Mutation::Add(fact(&format!("Batch item {index}"))),
            })
            .collect::<Vec<_>>()
    };
    let preview = {
        // A preview is rolled back by its caller, as the resident does.
        let tx = write::begin(&mut f.notes)?;
        let ctx = Context {
            redactor: &f.redactor,
            index: None,
            limits: &f.limits,
            now: NOW,
            workspace: "ws",
            batch: None,
        };
        let preview = batch::apply(&tx, &ctx, &author, "import-1", true, items())?;
        tx.rollback()?;
        preview
    };
    assert!(preview.dry_run);
    assert_eq!(f.marks()?, 0);
    let receipt = f.write(NOW, None, |tx, ctx| {
        batch::apply(tx, ctx, &author, "import-1", false, items())
    })?;
    assert_eq!(receipt.items.len(), 5);
    assert_eq!(f.marks()?, 1);
    let replay = f.write(NOW + 1, None, |tx, ctx| {
        batch::apply(tx, ctx, &author, "import-1", false, items())
    })?;
    assert!(replay.replayed);
    assert_eq!(f.marks()?, 1);

    f.limits.migration_mode = false;
    assert_eq!(f.usage(&author, NOW + 2)?, (0, 0, 0));
    let first = f.add(&author, "After the import", NOW + 3)?;
    assert_eq!(first.quota.map(|q| (q.used, q.limit)), Some((1, 2)));
    Ok(())
}

/// Exempt authors and writes joining an existing batch leave no unmetered mark.
#[test]
fn migration_mode_marks_only_new_eligible_batches() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.migration_mode = true;
    let mut owner = agent("owner");
    owner.exempt = true;
    f.add(&owner, "Owner write", NOW)?;
    assert_eq!(f.marks()?, 0);

    let author = agent("ag-joined");
    let joined = f.write(NOW, None, |tx, _| {
        write::begin_batch(tx, &author, "review", NOW)
    })?;
    let draft = fact("Joined write");
    f.write(NOW + 1, Some(&joined), |tx, ctx| {
        write::add(tx, ctx, &author, &draft)
    })?;
    assert_eq!(f.marks()?, 0);
    let added: i64 = f.notes.query_row(
        "SELECT count(*) FROM note_journal WHERE batch_id=? AND op='add'",
        params![joined],
        |row| row.get(0),
    )?;
    assert_eq!(added, 1);
    Ok(())
}

/// Each migration period is unmetered; default periods between them are charged.
#[test]
fn migration_mode_re_entry_keeps_default_writes_charged() -> Result<()> {
    let mut f = Fixture::new()?;
    f.limits.adds_per_hour = 3;
    f.limits.mutations_per_hour = 5;
    let author = agent("ag-reentry");
    for (period, migration) in [false, true, false, true, false].into_iter().enumerate() {
        f.limits.migration_mode = migration;
        let at = NOW + period as i64 * 10;
        f.add(&author, &format!("Period {period}"), at)?;
        if migration {
            f.add(&author, &format!("Period {period} extra"), at + 1)?;
        }
    }
    assert_eq!(f.marks()?, 4);
    assert_eq!(f.usage(&author, NOW + 50)?, (3, 3, 3));
    let refused = f
        .add(&author, "Over the hourly cap", NOW + 51)
        .err()
        .context("the default-mode writes were not charged")?;
    assert_eq!(code(&refused), "note_quota");
    Ok(())
}
