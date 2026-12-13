//! Bounded traversal of one archive partition.

use anyhow::{Context, Result, anyhow, ensure};
use rusqlite::{
    Connection, Rows, Statement, Transaction, TransactionBehavior, params, types::ValueRef,
};

use super::{Event, Scope, archive, storage};

type Key = (i64, String);

/// Traversal direction for the composite timestamp and ID key.
#[derive(Clone, Copy)]
pub(super) enum Direction {
    Ascending,
    #[allow(dead_code, reason = "Available for newest-first archive consumers")]
    Descending,
}

/// Maximum event count and total serialized body bytes per page.
#[derive(Clone, Copy)]
pub(super) struct PageLimits {
    pub(super) events: usize,
    pub(super) bytes: usize,
}

/// Visits a partition in one SQLite snapshot, giving the visitor the decoded
/// event and its decoded byte length. An existing transaction is left open.
///
/// The visitor must leave the archive connection and its transaction alone.
/// A scan error can occur after earlier events have already been visited.
pub(super) fn visit(
    db: &Connection,
    scope: &Scope,
    direction: Direction,
    limits: PageLimits,
    visitor: impl FnMut(Event, usize) -> Result<()>,
) -> Result<()> {
    visit_window(db, scope, direction, limits, None, visitor)
}

/// Restrict a traversal to a decoded session and an inclusive timestamp in milliseconds.
#[derive(Clone, Copy)]
pub(super) struct SessionWindow<'a> {
    pub(super) session: &'a str,
    pub(super) as_of: i64,
}

/// Visit one exact session window in the same bounded snapshot as a partition scan.
pub(super) fn visit_window(
    db: &Connection,
    scope: &Scope,
    direction: Direction,
    limits: PageLimits,
    window: Option<SessionWindow<'_>>,
    mut visitor: impl FnMut(Event, usize) -> Result<()>,
) -> Result<()> {
    visit_until(db, scope, direction, limits, window, |event, bytes| {
        visitor(event, bytes)?;
        Ok(true)
    })
}

/// Visit a bounded snapshot until the callback returns false or the source is exhausted.
/// The callback may issue read-only queries on the same connection.
pub(super) fn visit_until(
    db: &Connection,
    scope: &Scope,
    direction: Direction,
    limits: PageLimits,
    window: Option<SessionWindow<'_>>,
    mut visitor: impl FnMut(Event, usize) -> Result<bool>,
) -> Result<()> {
    ensure!(
        limits.events > 0 && limits.bytes > 0,
        "archive page limits must be positive"
    );
    let event_limit =
        i64::try_from(limits.events).context("archive page event limit is too large")?;
    let transaction = db
        .is_autocommit()
        .then(|| Transaction::new_unchecked(db, TransactionBehavior::Deferred))
        .transpose()?;

    {
        let tiered = storage::has_tiers(db)?;
        let mut first = db.prepare(&ordered_query(direction, false, tiered, window.is_some()))?;
        let mut next = db.prepare(&ordered_query(direction, true, tiered, window.is_some()))?;
        let mut body = db.prepare(&body_query(tiered))?;
        let mut cursor = None;
        loop {
            let rows = match (&cursor, window) {
                (None, None) => {
                    first.query(params![scope.workspace, scope.principal, event_limit])?
                }
                (None, Some(window)) => first.query(params![
                    scope.workspace,
                    scope.principal,
                    event_limit,
                    window.session,
                    window.as_of,
                ])?,
                (Some((at, id)), None) => next.query(params![
                    scope.workspace,
                    scope.principal,
                    event_limit,
                    at,
                    id,
                ])?,
                (Some((at, id)), Some(window)) => next.query(params![
                    scope.workspace,
                    scope.principal,
                    event_limit,
                    at,
                    id,
                    window.session,
                    window.as_of,
                ])?,
            };
            cursor = visit_page(
                rows,
                &mut body,
                scope,
                tiered,
                limits.bytes,
                &mut |event: Event, bytes| {
                    ensure!(
                        window
                            .is_none_or(|window| event.session == window.session
                                && event.at <= window.as_of),
                        "archive session window mismatch"
                    );
                    visitor(event, bytes)
                },
            )?;
            if cursor.is_none() {
                break;
            }
        }
    }

    if let Some(transaction) = transaction {
        transaction.commit()?;
    }
    Ok(())
}

/// Select ordered row keys and candidate decoded lengths without loading BLOBs.
fn ordered_query(direction: Direction, has_cursor: bool, tiered: bool, scoped: bool) -> String {
    let (comparison, order) = match direction {
        Direction::Ascending => (">", "ASC"),
        Direction::Descending => ("<", "DESC"),
    };
    let continuation = if has_cursor {
        format!("AND (at, id) {comparison} (?4, ?5)")
    } else {
        String::new()
    };
    let length = if tiered {
        "CASE WHEN length(body) BETWEEN 1 AND original_len AND original_len <= 33554432 THEN original_len END"
    } else {
        "length(body)"
    };
    let session_filter = if scoped {
        let session = if tiered {
            "session"
        } else {
            "json_extract(CAST(body AS TEXT), '$.session')"
        };
        let (session_parameter, time_parameter) = if has_cursor { (6, 7) } else { (4, 5) };
        format!("AND {session} = ?{session_parameter} AND at <= ?{time_parameter}")
    } else {
        String::new()
    };
    format!(
        "SELECT at, id, CASE WHEN typeof(body) = 'blob' THEN {length} END
         FROM main.consolidation_events
         WHERE workspace = ?1 AND principal = ?2 {continuation} {session_filter}
         ORDER BY at {order}, id {order} LIMIT ?3"
    )
}

/// Fetch the stored representation and its integrity metadata for an admitted key.
fn body_query(tiered: bool) -> String {
    format!(
        "SELECT {} FROM main.consolidation_events e
         WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
        archive::body_columns(tiered)
    )
}

/// Visit one page using decoded byte counts, returning the last visited key.
fn visit_page(
    mut rows: Rows<'_>,
    body: &mut Statement<'_>,
    scope: &Scope,
    tiered: bool,
    byte_limit: usize,
    visitor: &mut impl FnMut(Event, usize) -> Result<bool>,
) -> Result<Option<Key>> {
    let mut remaining = byte_limit;
    let mut last = None;
    while let Some(row) = rows.next()? {
        let length = row
            .get::<_, i64>(2)
            .context("invalid stored event body length")?;
        let bytes = usize::try_from(length).context("invalid stored event body length")?;
        ensure!(bytes <= byte_limit, "archive event exceeds page byte limit");
        if bytes > remaining {
            // Resume after the last visited key so this row starts the next page.
            break;
        }

        let at = row
            .get::<_, i64>(0)
            .context("invalid stored event timestamp")?;
        let ValueRef::Text(id) = row.get_ref(1)? else {
            return Err(anyhow!("invalid stored event ID"));
        };
        // The serialized event contains the ID, so a valid ID fits inside its body.
        ensure!(id.len() <= bytes, "invalid stored event ID length");
        let id = std::str::from_utf8(id).context("invalid stored event ID encoding")?;

        // Check the decoded length against the candidate size before delivering the event.
        let mut payload = body.query(params![scope.workspace, scope.principal, id])?;
        let row = payload
            .next()?
            .context("archive event body missing from snapshot")?;
        let data = if tiered {
            archive::read_body(row, true)?
        } else {
            archive::read_body(row, false).context("invalid stored event JSON")?
        };
        ensure!(
            data.len() == bytes,
            "archive event body length changed during scan"
        );
        let event: Event =
            serde_json::from_slice(&data).map_err(|_| anyhow!("invalid stored event JSON"))?;
        ensure!(
            event.at == at && event.id == id,
            "archive event identity mismatch"
        );

        if !visitor(event, bytes)? {
            return Ok(None);
        }
        last = Some((at, id.to_owned()));
        remaining -= bytes;
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: PageLimits = PageLimits {
        events: 1,
        bytes: 4096,
    };

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    fn event(id: impl Into<String>, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: "session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at,
            text: text.into(),
        }
    }

    fn collect(db: &Connection, scope: &Scope, limits: PageLimits) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        visit(db, scope, Direction::Ascending, limits, |event, _| {
            events.push(event);
            Ok(())
        })?;
        Ok(events)
    }

    #[test]
    fn scans_over_twenty_thousand_events_in_both_directions_with_scope_isolation() -> Result<()> {
        const COUNT: i64 = 20_017;
        let make_event = |i| {
            let at = match i {
                0..=149 => i64::MIN,
                19_950.. => i64::MAX,
                _ => i / 150,
            };
            event(format!("{i:05}"), at, "main partition")
        };
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let main = scope("workspace", "principal");
        let tx = db.transaction()?;
        {
            let mut insert =
                tx.prepare("INSERT INTO consolidation_events VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for i in (0..COUNT).rev() {
                let event = make_event(i);
                let body = serde_json::to_vec(&event)?;
                insert.execute(params![
                    main.workspace,
                    main.principal,
                    event.id,
                    event.at,
                    body
                ])?;
            }
        }
        tx.commit()?;
        for other in [scope("workspace", "other"), scope("other", "principal")] {
            let overlapping = event("00000", i64::MIN, "other partition");
            archive::ingest(
                &mut db,
                &other,
                "stream",
                0,
                1,
                std::slice::from_ref(&overlapping),
            )?;
            assert_eq!(collect(&db, &other, LIMITS)?, [overlapping]);
        }
        assert!(collect(&db, &scope("other", "other"), LIMITS)?.is_empty());

        db.pragma_update(None, "query_only", true)?;
        let changes = db.total_changes();
        let limits = PageLimits {
            events: 127,
            bytes: 128 * 1024,
        };
        for direction in [Direction::Ascending, Direction::Descending] {
            let mut count = 0;
            visit(&db, &main, direction, limits, |event, bytes| {
                let index = match direction {
                    Direction::Ascending => count,
                    Direction::Descending => COUNT - count - 1,
                };
                assert_eq!(event, make_event(index));
                assert_eq!(bytes, serde_json::to_vec(&event)?.len());
                count += 1;
                Ok(())
            })?;
            assert_eq!(count, COUNT);
        }
        assert_eq!(db.total_changes(), changes);
        assert!(db.is_autocommit());
        Ok(())
    }

    /// A session selector keeps keyset ordering and scope in both archive codecs.
    #[test]
    fn session_window_spans_keyset_pages_in_both_archive_versions() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        db.pragma_update(None, "user_version", 1)?;
        let main = scope("workspace", "principal");
        let body = "Fixture content. ".repeat(120);
        let events = [
            event("c", 1, &body),
            event("a", 1, &body),
            event("future", 2, &body),
        ];
        archive::ingest(&mut db, &main, "stream", 0, 1, &events)?;
        let mut other_session = event("b", 1, &body);
        other_session.session = "different".into();
        archive::ingest(&mut db, &main, "stream", 1, 2, &[other_session])?;
        let other_scope = scope("workspace", "different");
        archive::ingest(
            &mut db,
            &other_scope,
            "stream",
            0,
            1,
            &[event("b", 1, &body)],
        )?;
        let check = |db: &Connection| -> Result<()> {
            let mut selected = Vec::new();
            visit_window(
                db,
                &main,
                Direction::Ascending,
                LIMITS,
                Some(SessionWindow {
                    session: "session",
                    as_of: 1,
                }),
                |event, _| {
                    selected.push(event.id);
                    Ok(())
                },
            )?;
            assert_eq!(selected, ["a", "c"]);
            Ok(())
        };
        check(&db)?;
        super::super::archive_tiers::migrate(&mut db, 100 * 86_400_000)?;
        check(&db)?;
        Ok(())
    }

    #[test]
    fn bounds_pages_by_count_and_bytes_and_resumes_after_the_last_visited_key() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let scope = scope("workspace", "principal");
        let events = [
            event("a", 1, "short"),
            event("b", 1, "longer than a"),
            event("c", 1, "short"),
        ];
        archive::ingest(&mut db, &scope, "stream", 0, 1, &events)?;
        let pair_bytes =
            serde_json::to_vec(&events[0])?.len() + serde_json::to_vec(&events[1])?.len();

        let mut first = db.prepare(&ordered_query(Direction::Ascending, false, false, false))?;
        let mut body = db.prepare(&body_query(false))?;
        for (event_limit, byte_limit, ids) in [
            (1, pair_bytes, &["a"][..]),
            (3, pair_bytes - 1, &["a"][..]),
            (3, pair_bytes, &["a", "b"][..]),
        ] {
            let rows = first.query(params![scope.workspace, scope.principal, event_limit])?;
            let mut visited = Vec::new();
            let last = visit_page(
                rows,
                &mut body,
                &scope,
                false,
                byte_limit,
                &mut |event, _| {
                    visited.push(event.id);
                    Ok(true)
                },
            )?;
            assert_eq!(visited, ids);
            assert_eq!(last, visited.last().map(|id| (1, id.clone())));
        }
        for bytes in [pair_bytes - 1, pair_bytes] {
            let limits = PageLimits { events: 3, bytes };
            assert_eq!(collect(&db, &scope, limits)?, events);
            let mut reversed = Vec::new();
            visit(&db, &scope, Direction::Descending, limits, |event, _| {
                reversed.push(event);
                Ok(())
            })?;
            assert!(reversed.iter().eq(events.iter().rev()));
        }
        Ok(())
    }

    #[test]
    fn rejects_corruption_and_oversized_rows_after_a_valid_page() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let scope = scope("workspace", "principal");
        let original = [
            event("a", 0, "valid"),
            event("b", 1, "valid before corruption"),
        ];
        archive::ingest(&mut db, &scope, "stream", 0, 1, &original)?;
        for (assignment, expected) in [
            ("at = 1.5", "invalid stored event timestamp"),
            ("at = 'bad'", "invalid stored event timestamp"),
            ("id = x'62'", "invalid stored event ID"),
            (
                "id = CAST(x'ff' AS TEXT)",
                "invalid stored event ID encoding",
            ),
            ("at = 2", "archive event identity mismatch"),
            ("id = 'c'", "archive event identity mismatch"),
            ("body = 'bad'", "invalid stored event body length"),
            ("body = x'ff00'", "invalid stored event JSON"),
            (
                "body = zeroblob(4097)",
                "archive event exceeds page byte limit",
            ),
        ] {
            let tx = db.transaction()?;
            tx.execute(
                &format!("UPDATE consolidation_events SET {assignment} WHERE id = 'b'"),
                [],
            )?;
            let mut visited = Vec::new();
            let error = visit(&tx, &scope, Direction::Ascending, LIMITS, |event, _| {
                visited.push(event);
                Ok(())
            })
            .err()
            .context("expected corrupt row rejection")?;
            assert_eq!(error.to_string(), expected);
            assert_eq!(visited, original[..1]);
            assert!(!tx.is_autocommit());
            tx.rollback()?;
        }
        Ok(())
    }

    #[test]
    fn stays_in_one_snapshot_across_wal_commits_between_pages() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("archive.sqlite");
        let mut writer = Connection::open(&path)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        archive::init(&writer)?;
        let scope = scope("workspace", "principal");
        let original = [
            event("a", 1, "first"),
            event("b", 2, "second"),
            event("c", 3, "third"),
        ];
        archive::ingest(&mut writer, &scope, "stream", 0, 1, &original)?;
        let db = Connection::open(&path)?;
        db.pragma_update(None, "query_only", true)?;
        let moved = event("b", 4, "updated");
        let added = event("d", 2, "inserted");

        let mut visited = Vec::new();
        visit(&db, &scope, Direction::Ascending, LIMITS, |event, _| {
            if visited.is_empty() {
                let tx = writer.transaction()?;
                tx.execute(
                    "UPDATE consolidation_events SET at = ?1, body = ?2 WHERE id = 'b'",
                    params![moved.at, serde_json::to_vec(&moved)?],
                )?;
                tx.execute("DELETE FROM consolidation_events WHERE id = 'c'", [])?;
                tx.execute(
                    "INSERT INTO consolidation_events VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        scope.workspace,
                        scope.principal,
                        added.id,
                        added.at,
                        serde_json::to_vec(&added)?
                    ],
                )?;
                tx.commit()?;
            }
            visited.push(event);
            Ok(())
        })?;
        assert_eq!(visited, original);
        assert!(db.is_autocommit());
        assert_eq!(
            collect(&db, &scope, LIMITS)?,
            [original[0].clone(), added, moved]
        );
        Ok(())
    }

    #[test]
    fn preserves_an_existing_transaction_on_success_and_propagates_visitor_errors() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let scope = scope("workspace", "principal");
        let event = event("id", 1, "uncommitted");
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO consolidation_events VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                scope.workspace,
                scope.principal,
                event.id,
                event.at,
                serde_json::to_vec(&event)?
            ],
        )?;
        assert_eq!(collect(&tx, &scope, LIMITS)?, [event]);
        assert!(!tx.is_autocommit());
        let error = visit(&tx, &scope, Direction::Ascending, LIMITS, |_, _| {
            Err(anyhow!("visitor error"))
        })
        .err()
        .context("expected visitor error")?;
        assert_eq!(error.to_string(), "visitor error");
        assert!(!tx.is_autocommit());
        tx.rollback()?;
        assert!(collect(&db, &scope, LIMITS)?.is_empty());
        Ok(())
    }
}
