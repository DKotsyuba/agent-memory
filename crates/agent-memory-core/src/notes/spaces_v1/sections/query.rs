//! Bounded ID queries with selection inside the ranked or ordered SQL statement.

use rusqlite::{Connection, OptionalExtension, Params, params, params_from_iter, types::Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{BRIEF, Failure, LIST, Request, SEARCH};
use crate::notes::{CATEGORIES, read};

const LIVE: &str = "n.state IN ('active','unverified')";
const SEARCH_MATCH: &str = "FROM notes_fts f JOIN notes n ON n.id=f.rowid
    WHERE notes_fts MATCH ?1 AND n.space_slot=?2";

/// First ranked page and the statement inspected by the bundled-engine fixture.
pub(super) fn first_search_sql() -> String {
    format!("SELECT n.id {SEARCH_MATCH} AND {LIVE} ORDER BY bm25(notes_fts),n.id LIMIT ?3")
}

/// The immutable creation ceiling or the generation of a ranked ordering.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Boundary {
    Creation(i64),
    Ranked(String),
}

/// Resume after the last returned item, independently of length or byte limits.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Position {
    pub(super) last: i64,
    pub(super) boundary: Boundary,
}

/// Candidate IDs up to the limit plus one row to distinguish an exhausted section.
pub(super) struct Page {
    pub(super) ids: Vec<i64>,
    pub(super) boundary: Boundary,
}

/// Check the cursor against this snapshot before reading the next ordered page.
pub(super) fn page(
    conn: &Connection,
    method: &str,
    request: &Request,
    expression: Option<&str>,
    slot: i64,
    previous: Option<Position>,
) -> Result<Page, Failure> {
    let after = previous.as_ref().map(|pos| pos.last);
    if after.is_some_and(|id| id <= 0) {
        return Err(Failure::invalid());
    }
    let count = i64::try_from(request.limit() + 1).map_err(|_| Failure::invalid())?;
    if method == LIST {
        let upper = match previous {
            Some(Position {
                last,
                boundary: Boundary::Creation(upper),
            }) if last <= upper => upper,
            Some(_) => return Err(Failure::invalid()),
            None => conn.query_row(
                "SELECT coalesce(max(id),0) FROM notes WHERE space_slot=?",
                [slot],
                |row| row.get(0),
            )?,
        };
        return Ok(Page {
            ids: list(conn, request, slot, after.unwrap_or(0), upper, count)?,
            boundary: Boundary::Creation(upper),
        });
    }

    let boundary = Boundary::Ranked(rank_stamp(conn, method, slot, expression)?);
    if let Some(position) = previous {
        if !matches!(position.boundary, Boundary::Ranked(_)) {
            return Err(Failure::invalid());
        }
        if position.boundary != boundary {
            return Err(Failure::new("stale_cursor"));
        }
    }
    let ids = match method {
        SEARCH => search(
            conn,
            expression.ok_or_else(Failure::invalid)?,
            slot,
            after,
            count,
        )?,
        BRIEF => brief(conn, slot, after, count)?,
        _ => return Err(Failure::invalid()),
    };
    Ok(Page { ids, boundary })
}

/// Bind ranked search to the global FTS corpus and the effective redacted
/// expression. Brief depends on this section's notes only. Keep the inputs
/// out of the cursor payload.
fn rank_stamp(
    conn: &Connection,
    method: &str,
    slot: i64,
    expression: Option<&str>,
) -> Result<String, Failure> {
    let (seq, count): (i64, i64) = if method == SEARCH {
        (read::stamp(conn)?, 0)
    } else {
        conn.query_row(
            "SELECT coalesce(max(seq),0),count(*) FROM notes WHERE space_slot=?",
            [slot],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    };
    let key: String = conn.query_row(
        "SELECT value FROM note_meta WHERE key='spaces_cursor_key'",
        [],
        |row| row.get(0),
    )?;
    let mut digest = Sha256::new();
    digest.update(b"agent-memory/section-rank/v1\0");
    digest.update(key.as_bytes());
    digest.update(method.as_bytes());
    digest.update(slot.to_be_bytes());
    digest.update(seq.to_be_bytes());
    digest.update(count.to_be_bytes());
    if let Some(expression) = expression {
        digest.update(b"fts\0");
        digest.update(expression.as_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Seek by creation ID. Filter changes behind this cursor appear on a new walk.
fn list(
    conn: &Connection,
    request: &Request,
    slot: i64,
    after: i64,
    upper: i64,
    count: i64,
) -> Result<Vec<i64>, Failure> {
    let mut sql =
        format!("SELECT n.id FROM notes n WHERE n.space_slot=? AND n.id>? AND n.id<=? AND {LIVE}");
    let mut bind: Vec<Value> = vec![slot.into(), after.into(), upper.into()];
    if let Some(category) = &request.category {
        sql.push_str(" AND n.category=?");
        bind.push(category.clone().into());
    }
    if let Some(label) = &request.label {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label=?)",
        );
        bind.push(label.trim().to_ascii_lowercase().into());
    }
    if let Some(status) = &request.status {
        let parameter = bind.len() + 1;
        let clauses: Vec<_> = CATEGORIES
            .iter()
            .filter(|cat| cat.field("status").is_some())
            .filter(|cat| {
                request
                    .category
                    .as_deref()
                    .is_none_or(|name| name == cat.name)
            })
            .map(|cat| {
                format!(
                    "EXISTS (SELECT 1 FROM {} f WHERE f.note_id=n.id AND f.status=?{parameter})",
                    cat.table(),
                )
            })
            .collect();
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        sql.push_str(" AND (");
        sql.push_str(&clauses.join(" OR "));
        sql.push(')');
        bind.push(status.trim().to_owned().into());
    }
    sql.push_str(" ORDER BY n.id LIMIT ?");
    bind.push(count.into());
    ids(conn, &sql, params_from_iter(bind))
}

/// Rank only selected live rows, using corpus-wide FTS5 statistics and ID ties.
/// Recompute the anchor in the same corpus to keep scores out of cursor payloads.
fn search(
    conn: &Connection,
    expression: &str,
    slot: i64,
    after: Option<i64>,
    count: i64,
) -> Result<Vec<i64>, Failure> {
    if expression.is_empty() {
        return Ok(Vec::new());
    }
    let from = format!("{SEARCH_MATCH} AND {LIVE}");
    match after {
        None => ids(conn, &first_search_sql(), params![expression, slot, count]),
        Some(id) => {
            let score: f64 = conn
                .query_row(
                    &format!("SELECT bm25(notes_fts) {from} AND n.id=?3"),
                    params![expression, slot, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| Failure::new("stale_cursor"))?;
            ids(
                conn,
                &format!(
                    "SELECT n.id {from} AND (bm25(notes_fts),n.id)>(?3,?4)
                     ORDER BY bm25(notes_fts),n.id LIMIT ?5"
                ),
                params![expression, slot, score, id, count],
            )
        }
    }
}

/// Return recently updated live notes with a deterministic ID tie-break.
fn brief(
    conn: &Connection,
    slot: i64,
    after: Option<i64>,
    count: i64,
) -> Result<Vec<i64>, Failure> {
    let from = format!("FROM notes n WHERE n.space_slot=?1 AND {LIVE}");
    let order = "ORDER BY n.updated_at DESC,n.id DESC";
    match after {
        None => ids(
            conn,
            &format!("SELECT n.id {from} {order} LIMIT ?2"),
            params![slot, count],
        ),
        Some(id) => {
            let updated_at: i64 = conn
                .query_row(
                    &format!("SELECT n.updated_at {from} AND n.id=?2"),
                    params![slot, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| Failure::new("stale_cursor"))?;
            ids(
                conn,
                &format!("SELECT n.id {from} AND (n.updated_at,n.id)<(?2,?3) {order} LIMIT ?4"),
                params![slot, updated_at, id, count],
            )
        }
    }
}

/// Collect a bounded ID page. All callers supply an explicit SQL LIMIT.
fn ids(conn: &Connection, sql: &str, bind: impl Params) -> Result<Vec<i64>, Failure> {
    Ok(conn
        .prepare_cached(sql)?
        .query_map(bind, |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
