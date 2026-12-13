//! Behavior of the reviewed migration transaction alongside ordinary writes.

use agent_memory_core::{
    notes::{Limits, NoteError},
    redact::Redactor,
};

use super::{
    tests::{context, fixture},
    *,
};

/// Stage and commit an ordinary add at the supplied clock and limits.
fn ordinary_add(
    conn: &mut Connection,
    ctx: &write::Context<'_>,
    author: &Author,
    title: &str,
) -> Result<write::Outcome> {
    let tx = write::begin(conn)?;
    let outcome = write::add(
        &tx,
        ctx,
        author,
        &Draft {
            category: "fact".into(),
            title: title.into(),
            body: format!("{title} is independent of the reviewed Markdown."),
            ..Draft::default()
        },
    )?;
    tx.commit()?;
    Ok(outcome)
}

/// A multi-chunk preview and apply can exceed the configured limits. Only live
/// storage grows; the ordinary author and workspace still have their prior rates.
/// The real journal batch can be undone and the plan then fails verification.
#[test]
fn migration_restores_normal_rate_limits_and_reports_real_live_count() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let mut conn = agent_memory_core::notes::open_writable(&path)?;
    let redactor = Redactor::with_key(None)?;
    let limits = Limits {
        adds_per_hour: 2,
        mutations_per_hour: 2,
        adds_per_day: 2,
        max_live: 3,
        max_unverified: 0,
        ..Limits::default()
    };
    let ctx = context(&redactor, &limits);
    let author = Author {
        exempt: false,
        ..Author::cli(123)
    };
    let initial = ordinary_add(&mut conn, &ctx, &author, "Existing regular note")?;
    let (source, entries) = fixture(batch::MAX_ITEMS + 1);
    let sources = [source];
    let plan = "reviewed-migration";
    let counts = |conn: &Connection| -> Result<(i64, i64, i64)> {
        Ok(conn.query_row(
            "SELECT (SELECT count(*) FROM notes),
                    (SELECT count(*) FROM note_journal),
                    (SELECT count(*) FROM note_write_receipts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    };

    let preview = commit(&mut conn, &ctx, &author, plan, &sources, &entries, true)?;
    assert!(preview.iter().all(|entry| entry.matched.action == "add"));
    assert_eq!(counts(&conn)?, (1, 1, 0));
    assert!(verify(&conn, &ctx, plan, &sources, &entries).is_err());

    let applied = commit(&mut conn, &ctx, &author, plan, &sources, &entries, false)?;
    assert!(applied.iter().all(|entry| entry.matched.action == "added"));
    let added = applied[0].matched.note.context("missing migrated note")?;
    let saved = write::snapshot(&conn, added)?.context("missing migrated snapshot")?;
    assert_eq!(saved.author, author);
    let (batch_id, actor_kind, actor_id): (String, String, String) = conn.query_row(
        "SELECT b.id, b.actor_kind, b.actor_id
           FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
          WHERE j.note_id=? AND j.op='add'",
        [added],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!((actor_kind, actor_id), (author.kind.clone(), author.key()));

    let committed = counts(&conn)?;
    assert_eq!(committed.0, i64::try_from(entries.len())? + 1);
    assert_eq!(committed.1, committed.0);
    let replay = commit(&mut conn, &ctx, &author, plan, &sources, &entries, false)?;
    assert_eq!(replay[0].matched.note, Some(added));
    assert_eq!(counts(&conn)?, committed);

    let capacity = ordinary_add(&mut conn, &ctx, &author, "Blocked by live storage")
        .err()
        .context("normal additions should still respect live storage")?;
    assert!(capacity.to_string().contains("3 live notes"), "{capacity}");

    let more_storage = Limits {
        max_live: 100,
        ..limits.clone()
    };
    let ordinary_ctx = context(&redactor, &more_storage);
    let next = ordinary_add(&mut conn, &ordinary_ctx, &author, "Second regular note")?;
    assert_eq!(
        next.quota.map(|quota| (quota.used, quota.limit)),
        Some((2, 2))
    );
    let hour = ordinary_add(&mut conn, &ordinary_ctx, &author, "Blocked by author rate")
        .err()
        .context("normal author should have exhausted its rate budget")?;
    assert!(hour.to_string().contains("note changes per hour"), "{hour}");
    let other = Author { uid: 456, ..author };
    let day = ordinary_add(
        &mut conn,
        &ordinary_ctx,
        &other,
        "Blocked by workspace rate",
    )
    .err()
    .context("another author should still respect the workspace budget")?;
    assert!(day.to_string().contains("new notes per day"), "{day}");
    assert!(write::snapshot(&conn, initial.id)?.is_some());

    let tx = write::begin(&mut conn)?;
    let undone = write::undo(
        &tx,
        &Author::cli(other.uid),
        &write::UndoTarget::Batch(batch_id),
        ctx.now,
    )?;
    tx.commit()?;
    assert!(undone.restored.contains(&added) && undone.conflicts.is_empty());
    assert!(verify(&conn, &ctx, plan, &sources, &entries).is_err());
    Ok(())
}

/// A second chunk rejected by the ordinary writer never leaves quota receipts or
/// notes from the first chunk, even though its journal rows were already staged.
#[test]
fn failed_migration_cannot_leave_unbilled_journal_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut conn = agent_memory_core::notes::open_writable(&dir.path().join("notes.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let limits = Limits {
        adds_per_hour: 1,
        mutations_per_hour: 1,
        adds_per_day: 1,
        max_live: 1,
        ..Limits::default()
    };
    let ctx = context(&redactor, &limits);
    let author = Author {
        exempt: false,
        ..Author::cli(123)
    };
    let (source, entries) = fixture(batch::MAX_ITEMS + 1);
    let last = &entries[batch::MAX_ITEMS].proposal;
    let tx = write::begin(&mut conn)?;
    let duplicate = write::add(
        &tx,
        &ctx,
        &author,
        &Draft {
            category: last.category.clone(),
            title: last.title.clone(),
            body: last.body.clone(),
            ..Draft::default()
        },
    )?;
    tx.commit()?;

    let sources = [source];
    let plan = "plan-with-an-existing-note";
    let denied = commit(&mut conn, &ctx, &author, plan, &sources, &entries, false)
        .err()
        .context("the last approved add should conflict with the existing note")?;
    assert!(
        denied.to_string().contains("no longer a new note"),
        "{denied}"
    );
    assert!(verify(&conn, &ctx, plan, &sources, &entries).is_err());
    let counts: (i64, i64, i64, i64) = conn.query_row(
        "SELECT (SELECT count(*) FROM notes),
                (SELECT count(*) FROM note_journal),
                (SELECT count(*) FROM note_batches),
                (SELECT count(*) FROM note_write_receipts)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(counts, (1, 1, 1, 0));
    assert_eq!(
        write::snapshot(&conn, duplicate.id)?
            .context("missing original note")?
            .revision,
        duplicate.revision
    );
    let refusal = ordinary_add(&mut conn, &ctx, &author, "Another ordinary addition")
        .err()
        .context("existing ordinary charge should remain in force")?;
    assert_eq!(
        refusal.downcast_ref::<NoteError>().map(|error| error.code),
        Some("note_quota")
    );
    Ok(())
}

/// Reusing a real migration batch ID as an ordinary idempotency key creates
/// a UID-scoped receipt and leaves the new ordinary journal entry chargeable.
#[test]
fn ordinary_batch_cannot_claim_migration_receipt_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut conn = agent_memory_core::notes::open_writable(&dir.path().join("notes.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let limits = Limits {
        adds_per_hour: 1,
        mutations_per_hour: 1,
        adds_per_day: 1,
        ..Limits::default()
    };
    let ctx = context(&redactor, &limits);
    let author = Author {
        exempt: false,
        ..Author::cli(123)
    };
    let (source, entries) = fixture(1);
    let applied = commit(&mut conn, &ctx, &author, "plan", &[source], &entries, false)?;
    let migrated_note = applied[0].matched.note.context("missing migrated note")?;
    let migrated_batch: String = conn.query_row(
        "SELECT batch_id FROM note_journal WHERE note_id=? AND op='add'",
        [migrated_note],
        |row| row.get(0),
    )?;

    let tx = write::begin(&mut conn)?;
    let regular_receipt = batch::apply(
        &tx,
        &ctx,
        &author,
        &migrated_batch,
        false,
        vec![batch::Item {
            key: "ordinary".into(),
            mutation: batch::Mutation::Add(Draft {
                category: "fact".into(),
                title: "Ordinary note with a borrowed request key".into(),
                body: "The normal request occupies its own receipt namespace.".into(),
                ..Draft::default()
            }),
        }],
    )?;
    tx.commit()?;
    assert_ne!(
        regular_receipt.batch.as_deref(),
        Some(migrated_batch.as_str())
    );
    let receipt_actors: Vec<String> = conn
        .prepare("SELECT actor FROM note_write_receipts WHERE request_key=? ORDER BY actor")?
        .query_map([&migrated_batch], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    assert_eq!(
        receipt_actors,
        [
            author.uid.to_string(),
            batch::MARKDOWN_MIGRATION_BATCH_ACTOR.to_owned(),
        ]
    );
    let refused = ordinary_add(&mut conn, &ctx, &author, "Further ordinary note")
        .err()
        .context("the ordinary write must count toward quota")?;
    assert_eq!(
        refused.downcast_ref::<NoteError>().map(|error| error.code),
        Some("note_quota")
    );
    Ok(())
}
