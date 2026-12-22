//! Ingestion keysets for sessions and exact-session history. The caller
//! supplies the grant check and holds the SQLite snapshot for the whole page.

use super::{Event, PAGE_BYTES, Position, Request, Scope, part};
use crate::consolidation::archive;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

// Limit physical candidates independently of the requested number of matches.
// One extra key distinguishes a suspended scan from a completed walk.
const SCAN_LIMIT: i64 = 128;

const EVENTS: &str =
    "SELECT seq, original_len FROM main.consolidation_events INDEXED BY consolidation_session_seq
     WHERE workspace=?1 AND principal=?2 AND session=?3 AND seq>?4 AND seq<=?5
     ORDER BY seq LIMIT ?6";

// Do not put the first-row test in WHERE. A single busy session could then
// force an unbounded scan before LIMIT. Each probe is an indexed prefix seek.
const SESSIONS: &str = "SELECT e.seq, CASE WHEN NOT EXISTS (
         SELECT 1 FROM main.consolidation_events AS prior INDEXED BY consolidation_session_seq
         WHERE prior.workspace=e.workspace AND prior.principal=e.principal
           AND prior.session=e.session AND prior.seq<e.seq
     ) THEN e.session END
     FROM main.consolidation_events AS e INDEXED BY consolidation_scope_seq
     WHERE e.workspace=?1 AND e.principal=?2 AND e.seq>?3 AND e.seq<=?4
     ORDER BY e.seq LIMIT ?5";

/// Check the index names and columns without walking the archive. The
/// insert counter survives deletion of the most recently accepted event.
pub(super) fn watermark(db: &Connection) -> Result<i64> {
    db.prepare_cached(EVENTS)?;
    db.prepare_cached(SESSIONS)?;
    Ok(db.query_row(
        "SELECT last_seq FROM main.consolidation_event_sequence
         WHERE singleton=1 AND last_seq>=0
           AND NOT EXISTS(SELECT 1 FROM main.consolidation_events INDEXED BY consolidation_events_seq
                          WHERE seq <= 0)
           AND NOT EXISTS(SELECT 1 FROM main.consolidation_events INDEXED BY consolidation_events_seq
                          WHERE seq > last_seq)",
        [], |r| r.get(0),
    )?)
}

/// Walk one page. Empty items with a continuation mean that the physical
/// budget was reached before an authorized match was found.
pub(super) fn page(
    db: &Connection,
    scope: &Scope,
    request: &Request<'_>,
    pos: &mut Position,
    room: usize,
    visible: impl FnMut(&Event) -> Result<bool>,
) -> Result<(Vec<Value>, bool)> {
    let mut scan = Scan {
        db,
        scope,
        request,
        visible,
        room,
        high: pos.high,
        items: Vec::new(),
        rows: SCAN_LIMIT,
        bytes: archive::READ_BYTE_LIMIT,
    };
    let more = match request.session {
        Some(session) => scan.events(session, &mut pos.seq, &mut pos.offset)?,
        None => scan.sessions(pos)?,
    };
    Ok((scan.items, more))
}

/// One page's output and shared proof/decompression budgets. The outer
/// session scan separately caps its cheap metadata probes.
struct Scan<'a, F> {
    db: &'a Connection,
    scope: &'a Scope,
    request: &'a Request<'a>,
    visible: F,
    high: i64,
    items: Vec<Value>,
    room: usize,
    rows: i64,
    bytes: usize,
}

impl<F: FnMut(&Event) -> Result<bool>> Scan<'_, F> {
    /// Enumerate sessions by first ingestion. A hidden first row can neither
    /// authorize the session nor rule out a later visible observation.
    fn sessions(&mut self, pos: &mut Position) -> Result<bool> {
        let after = if pos.probe > 0 { pos.seq - 1 } else { pos.seq };
        let mut keys = self.db.prepare_cached(SESSIONS)?;
        let mut rows = keys.query(params![
            self.scope.workspace,
            self.scope.principal,
            after,
            self.high,
            SCAN_LIMIT + 1
        ])?;
        let mut scanned = 0;
        while let Some(row) = rows.next()? {
            if scanned == SCAN_LIMIT {
                return Ok(true);
            }
            scanned += 1;
            let seq: i64 = row.get(0)?;
            ensure!(pos.probe == 0 || seq == pos.seq, super::MissingPosition);
            if let Some(session) = row.get::<_, Option<String>>(1)? {
                ensure!(session.len() <= 512, "invalid archive session");
                if self.events(&session, &mut pos.probe, &mut pos.offset)? {
                    if pos.probe > 0 {
                        pos.seq = seq;
                    }
                    return Ok(true);
                }
                pos.probe = 0;
            }
            pos.seq = seq;
        }
        ensure!(pos.probe == 0, super::MissingPosition);
        Ok(false)
    }

    /// Check rows in one exact session. A listing needs only the first
    /// permitted row. Other methods may resume inside a previously shown row.
    /// Apply time bounds after accounting for the row so selective filters
    /// cannot bypass the scan cap or change the ingestion keyset.
    fn events(&mut self, session: &str, last: &mut i64, offset: &mut usize) -> Result<bool> {
        let after = if *offset > 0 { *last - 1 } else { *last };
        let mut keys = self.db.prepare_cached(EVENTS)?;
        let mut rows = keys.query(params![
            self.scope.workspace,
            self.scope.principal,
            session,
            after,
            self.high,
            self.rows + 1
        ])?;
        while let Some(row) = rows.next()? {
            if self.rows == 0 || self.items.len() == self.request.limit {
                return Ok(true);
            }
            let seq: i64 = row.get(0)?;
            ensure!(*offset == 0 || seq == *last, super::MissingPosition);
            let len = usize::try_from(row.get::<_, i64>(1)?)?;
            ensure!(
                (1..=archive::READ_BYTE_LIMIT).contains(&len),
                "invalid archive event size"
            );
            if self.bytes < len {
                return Ok(true);
            }
            self.rows -= 1;
            self.bytes -= len;
            let event = self.event(seq, session, len)?;
            if !(self.visible)(&event)? || !self.request.includes_time(Some(event.at)) {
                ensure!(*offset == 0, super::MissingPosition);
            } else if self.request.session.is_none() {
                if !self.push(json!({"session": session}))? {
                    return Ok(true);
                }
                return Ok(false);
            } else if self
                .request
                .query
                .is_none_or(|query| event.text.contains(query))
            {
                if !self.emit(&event, offset)? {
                    return Ok(true);
                }
                if *offset > 0 {
                    *last = seq;
                    return Ok(true);
                }
            }
            *last = seq;
        }
        ensure!(*offset == 0, super::MissingPosition);
        Ok(false)
    }

    /// Load only a budgeted body. Reuse the tier decoder and require every
    /// identity used for selection to agree with the verified JSON.
    fn event(&self, seq: i64, session: &str, len: usize) -> Result<Event> {
        let mut bodies = self.db.prepare_cached(&format!(
            "SELECT {}, e.id, e.at FROM main.consolidation_events AS e INDEXED BY consolidation_events_seq
             WHERE workspace=?1 AND principal=?2 AND session=?3 AND seq=?4",
            archive::body_columns(true)
        ))?;
        let mut rows = bodies.query(params![
            self.scope.workspace,
            self.scope.principal,
            session,
            seq
        ])?;
        let row = rows.next()?.context("archive event missing")?;
        let bytes = archive::read_body(row, true)?;
        ensure!(bytes.len() == len, "archive length mismatch");
        let event: Event = serde_json::from_slice(&bytes)?;
        ensure!(
            event.session == session
                && (1..=512).contains(&event.id.len())
                && event.id == row.get_ref(4)?.as_str()?
                && event.at == row.get::<_, i64>(5)?,
            "archive identity mismatch"
        );
        Ok(event)
    }

    /// Defer an item that would cross the page budget. Reserve one byte
    /// per item for JSON separators and account for actual escaping.
    fn push(&mut self, item: Value) -> Result<bool> {
        let cost = serde_json::to_vec(&item)?.len() + 1;
        if cost > self.room {
            return Ok(false);
        }
        self.items.push(item);
        self.room -= cost;
        Ok(true)
    }

    /// Fit a large event even when escaping expands every byte. Never advance
    /// the ingest position past a deferred item or an unfinished text part.
    fn emit(&mut self, event: &Event, offset: &mut usize) -> Result<bool> {
        let mut size = PAGE_BYTES - 4096;
        loop {
            let (item, end) = part(event, *offset, size)?;
            if self.push(item)? {
                *offset = if end == event.text.len() { 0 } else { end };
                return Ok(true);
            }
            if !self.items.is_empty() {
                return Ok(false);
            }
            size /= 2;
            ensure!(size >= 4, "archive metadata exceeds page limit");
        }
    }
}

/// Verify that both keysets and the correlated first-row probe seek into
/// their indexes. A table scan or temporary sort would defeat the row cap.
#[test]
fn bounded_query_plans() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    archive::init(&db)?;
    db.pragma_update(None, "user_version", 1)?;
    super::archive_tiers::migrate(&mut db, 0)?;
    for (query, searches) in [(EVENTS, 1), (SESSIONS, 2)] {
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {query}"))?;
        let details = plan
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(0, plan.parameter_count())),
                |row| row.get::<_, String>(3),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert_eq!(details.matches("SEARCH ").count(), searches, "{details}");
        assert!(
            !details.contains("SCAN ") && !details.contains("TEMP B-TREE"),
            "{details}"
        );
    }
    Ok(())
}
