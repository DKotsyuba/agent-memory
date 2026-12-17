//! Bounded section summaries with scoped reference fields.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{Failure, MIN_SECTION_BYTES};
use crate::notes::{self, FieldKind, spaces_v1::published_from, write};

// Keep space for the JSON array even at the smallest allowed section budget.
const ITEM_BYTES: usize = MIN_SECTION_BYTES - 2;
const TITLE_BYTES: usize = 224;
const EXCERPT_BYTES: usize = 320;
const MAX_SOURCES: usize = 2;

/// Compact current note data. Full content is available by scoped point read.
#[derive(Serialize)]
pub(super) struct Item<'a> {
    space_id: &'a str,
    note_id: String,
    revision: i64,
    current_state: String,
    category: String,
    title: String,
    fields: Map<String, Value>,
    excerpt: String,
    truncated: bool,
    published_from: Vec<Value>,
    published_from_truncated: bool,
}

/// Read a candidate and reserve room for its scoped provenance before packing text and fields.
pub(super) fn load<'a>(
    conn: &Connection,
    selected: &[i64],
    space_id: &'a str,
    slot: i64,
    id: i64,
) -> Result<Item<'a>, Failure> {
    let title_chars = i64::try_from(TITLE_BYTES + 1).map_err(|_| Failure::new("unavailable"))?;
    let excerpt_chars =
        i64::try_from(EXCERPT_BYTES + 1).map_err(|_| Failure::new("unavailable"))?;
    let (mut item, mut title, mut excerpt) = conn
        .prepare_cached(
            "SELECT revision,state,category,substr(title,1,?3),substr(body,1,?4)
             FROM notes WHERE space_slot=?1 AND id=?2",
        )?
        .query_row(params![slot, id, title_chars, excerpt_chars], |row| {
            Ok((
                Item {
                    space_id,
                    note_id: format!("note-{id}"),
                    revision: row.get(0)?,
                    current_state: row.get(1)?,
                    category: row.get(2)?,
                    title: String::new(),
                    fields: Map::new(),
                    excerpt: String::new(),
                    truncated: false,
                    published_from: Vec::new(),
                    published_from_truncated: false,
                },
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
    (item.published_from, item.published_from_truncated) =
        published_from(conn, id, item.revision, selected, MAX_SOURCES)?;

    // Measure with false, the longer of the two encoded boolean values.
    let mut remaining = ITEM_BYTES
        .checked_sub(encoded_len(&item)?)
        .ok_or_else(|| Failure::new("unavailable"))?;
    let (title_len, excerpt_len) = (title.len(), excerpt.len());
    remaining -= clip(&mut title, TITLE_BYTES.min(remaining));
    remaining -= clip(&mut excerpt, EXCERPT_BYTES.min(remaining));
    item.truncated = title.len() != title_len || excerpt.len() != excerpt_len;
    item.title = title;
    item.excerpt = excerpt;

    let mut fields = write::read_fields(conn, &item.category, id)?;
    scoped_fields(conn, selected, &item.category, &mut fields)?;
    for (name, value) in fields {
        let cost =
            encoded_len(&name)? + encoded_len(&value)? + 1 + usize::from(!item.fields.is_empty());
        if cost <= remaining {
            remaining -= cost;
            item.fields.insert(name, value);
        } else {
            item.truncated = true;
        }
    }
    Ok(item)
}

/// Clip at a UTF-8 boundary and return the retained JSON string length without quotes.
fn clip(text: &mut String, max_bytes: usize) -> usize {
    let mut bytes = 0;
    for (at, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if cost > max_bytes - bytes {
            text.truncate(at);
            break;
        }
        bytes += cost;
    }
    bytes
}

/// Resolve typed note refs only in selected slots. Free text remains user content.
fn scoped_fields(
    conn: &Connection,
    selected: &[i64],
    category: &str,
    fields: &mut Map<String, Value>,
) -> Result<(), Failure> {
    if let Some(spec) = notes::category(category) {
        for field in spec.fields {
            if matches!(field.kind, FieldKind::NoteRef(_))
                && let Some(value) = fields.get_mut(field.name)
            {
                let id = value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(notes::parse_ref));
                *value = reference(conn, selected, id)?;
            }
        }
    }
    if let Some(metrics) = fields.get_mut("metrics").and_then(Value::as_object_mut) {
        for metric in metrics.values_mut() {
            if let Some(source) = metric.get_mut("source")
                && let Some(id) = source
                    .as_str()
                    .filter(|text| text.starts_with("note-"))
                    .and_then(notes::parse_ref)
            {
                *source = reference(conn, selected, Some(id))?;
            }
        }
    }
    Ok(())
}

/// A missing or unselected target receives the same stub without its ID or content.
fn reference(conn: &Connection, selected: &[i64], id: Option<i64>) -> Result<Value, Failure> {
    if let Some(id) = id {
        let slot: Option<i64> = conn
            .prepare_cached("SELECT space_slot FROM notes WHERE id=?")?
            .query_row([id], |row| row.get(0))
            .optional()?;
        if slot.is_some_and(|slot| selected.contains(&slot)) {
            return Ok(Value::String(format!("note-{id}")));
        }
    }
    Ok(json!({ "outside_selection": true }))
}

/// Actual compact JSON size, including field names and UTF-8 escaping.
pub(super) fn encoded_len(value: &impl Serialize) -> Result<usize, Failure> {
    serde_json::to_vec(value)
        .map(|encoded| encoded.len())
        .map_err(|_| Failure::new("unavailable"))
}
