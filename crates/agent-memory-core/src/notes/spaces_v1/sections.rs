//! Sectioned reads in one authorized notes-store snapshot.

mod item;
mod query;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::{Failure, cursor};
use crate::notes::{self, write::Context};

const LIST: &str = "memory_v1_note_list";
const SEARCH: &str = "memory_v1_search";
const BRIEF: &str = "memory_v1_brief";
const MAX_SECTIONS: usize = 8;
const MIN_SECTION_BYTES: usize = 1024;
const MAX_ITEMS_BYTES: usize = 131_072;
const DEFAULT_BRIEF_BYTES: usize = 32_768;

/// Distinguish an omitted option from a JSON null.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Do not let serde accept options belonging to a different section method.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    workspace: String,
    store_id: String,
    spaces: Vec<String>,
    #[serde(default)]
    include_closed: bool,
    #[serde(default, deserialize_with = "present")]
    limit_per_space: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    cursor: Option<String>,
    #[serde(default, deserialize_with = "present")]
    space_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    category: Option<String>,
    #[serde(default, deserialize_with = "present")]
    status: Option<String>,
    #[serde(default, deserialize_with = "present")]
    label: Option<String>,
    #[serde(default, deserialize_with = "present")]
    query: Option<String>,
    #[serde(default, deserialize_with = "present")]
    mode: Option<String>,
    #[serde(default, deserialize_with = "present")]
    budget_bytes: Option<usize>,
}

impl Request {
    /// Validate every public option before consulting the store.
    fn parse(method: &str, args: &Value) -> Result<Self, Failure> {
        let req: Self = serde_json::from_value(args.clone()).map_err(|_| Failure::invalid())?;
        if req.spaces.len() > MAX_SECTIONS {
            return Err(Failure::invalid());
        }
        if req.spaces.is_empty()
            || req.spaces.iter().any(|id| id.trim().is_empty())
            || req.spaces.iter().collect::<BTreeSet<_>>().len() != req.spaces.len()
        {
            return Err(Failure::new("invalid_selection"));
        }
        if req.workspace.trim().is_empty()
            || req.store_id.trim().is_empty()
            || !(1..=50).contains(&req.limit())
            || req.cursor.is_some() != req.space_id.is_some()
            || req
                .space_id
                .as_ref()
                .is_some_and(|id| !req.spaces.contains(id))
            || req.cursor.as_ref().is_some_and(|token| {
                token.is_empty()
                    || token.len() > 2048
                    || !token.bytes().all(|byte| byte.is_ascii_graphic())
            })
        {
            return Err(Failure::invalid());
        }
        let has_list_filters =
            req.category.is_some() || req.status.is_some() || req.label.is_some();
        let has_search_filters = req.query.is_some() || req.mode.is_some();
        match method {
            LIST if !has_search_filters && req.budget_bytes.is_none() => {
                if req
                    .category
                    .as_deref()
                    .is_some_and(|name| notes::category(name).is_none())
                    || [req.status.as_deref(), req.label.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|value| !bounded(value, 64))
                {
                    return Err(Failure::invalid());
                }
            }
            SEARCH if !has_list_filters && req.budget_bytes.is_none() => {
                if !req
                    .query
                    .as_deref()
                    .is_some_and(|value| bounded(value, 1024))
                    || req.mode.as_deref().is_some_and(|mode| mode != "lexical")
                {
                    return Err(Failure::invalid());
                }
            }
            BRIEF if !has_list_filters && !has_search_filters => {
                if !(MIN_SECTION_BYTES * req.spaces.len()..=MAX_ITEMS_BYTES)
                    .contains(&req.total_bytes(method))
                {
                    return Err(Failure::invalid());
                }
            }
            _ => return Err(Failure::invalid()),
        }
        Ok(req)
    }

    /// Apply the public per-section item default.
    fn limit(&self) -> usize {
        self.limit_per_space.unwrap_or(10)
    }

    /// Bound summary items across the original selection, even on continuation.
    fn total_bytes(&self, method: &str) -> usize {
        if method == BRIEF {
            self.budget_bytes.unwrap_or(DEFAULT_BRIEF_BYTES)
        } else {
            MAX_ITEMS_BYTES
        }
    }

    /// Bind each cursor to the full ordered selection, normalized defaults and section.
    fn filters(&self, method: &str, space_id: &str) -> Value {
        json!({
            "workspace": self.workspace,
            "store_id": self.store_id,
            "spaces": self.spaces,
            "space_id": space_id,
            "include_closed": self.include_closed,
            "limit_per_space": self.limit(),
            "category": self.category,
            "status": self.status,
            "label": self.label,
            "query": self.query,
            "mode": self.mode.as_deref().unwrap_or("lexical"),
            "budget_bytes": self.total_bytes(method),
        })
    }
}

/// Check a nonblank input against its Unicode scalar bound.
fn bounded(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().take(max + 1).count() <= max
}

/// Validate request shape without opening a notes store.
pub(super) fn validate(method: &str, args: &Value) -> Result<(), Failure> {
    Request::parse(method, args).map(|_| ())
}

/// Read a complete selection after the parent verifies the project and generation.
pub(super) fn read(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    uid: u32,
    method: &str,
    args: &Value,
) -> Result<Value, Failure> {
    let request = Request::parse(method, args)?;
    let slots = resolve(tx, &request)?;
    let expression = request
        .query
        .as_deref()
        .map(|question| crate::search::lexical_expression(ctx.redactor, question));
    let reader = Reader {
        tx,
        uid,
        method,
        now: ctx.now,
        request: &request,
        slots: &slots,
        expression,
    };
    let sections = request
        .spaces
        .iter()
        .zip(slots.iter().copied())
        .filter(|(id, _)| {
            request
                .space_id
                .as_ref()
                .is_none_or(|selected| selected == *id)
        })
        .map(|(id, slot)| reader.section(id, slot))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "sections": sections }))
}

/// Resolve all space IDs before returning items or ranking any section.
fn resolve(tx: &Transaction<'_>, request: &Request) -> Result<Vec<i64>, Failure> {
    let mut statement = tx.prepare_cached("SELECT slot,state FROM note_spaces WHERE space_id=?")?;
    let mut slots = Vec::with_capacity(request.spaces.len());
    let mut closed = false;
    for id in &request.spaces {
        let (slot, state): (i64, String) = statement
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
            .ok_or_else(|| Failure::new("invalid_selection"))?;
        closed |= state == "closed";
        slots.push(slot);
    }
    if closed && !request.include_closed {
        return Err(Failure::new("space_closed"));
    }
    Ok(slots)
}

/// Per-request inputs shared by each independently limited section.
struct Reader<'a, 'conn> {
    tx: &'a Transaction<'conn>,
    uid: u32,
    method: &'a str,
    now: i64,
    request: &'a Request,
    slots: &'a [i64],
    expression: Option<String>,
}

/// Only an incomplete section has a continuation. The item flag describes content clipping.
#[derive(Serialize)]
struct Section<'a> {
    space_id: &'a str,
    items: Vec<item::Item<'a>>,
    next_cursor: Option<String>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lag: Option<&'static str>,
}

impl Reader<'_, '_> {
    /// Pack a section up to its item and encoded byte bounds without losing the next key.
    fn section<'a>(&self, space_id: &'a str, slot: i64) -> Result<Section<'a>, Failure> {
        let filters = self.request.filters(self.method, space_id);
        let previous = self
            .request
            .cursor
            .as_deref()
            .map(|token| {
                let payload =
                    cursor::decode(self.tx, self.uid, self.method, &filters, self.now, token)?;
                serde_json::from_value(payload).map_err(|_| Failure::invalid())
            })
            .transpose()?;
        let page = query::page(
            self.tx,
            self.method,
            self.request,
            self.expression.as_deref(),
            slot,
            previous,
        )?;
        let limit = self.request.limit();
        let byte_limit = self.request.total_bytes(self.method) / self.slots.len();
        let mut items = Vec::new();
        let mut bytes = 2;
        let mut last = None;
        for &id in page.ids.iter().take(limit) {
            let value = item::load(self.tx, self.slots, space_id, slot, id)?;
            let cost = item::encoded_len(&value)? + usize::from(!items.is_empty());
            if bytes + cost > byte_limit {
                break;
            }
            bytes += cost;
            last = Some(id);
            items.push(value);
        }
        let truncated = items.len() < page.ids.len();
        let next_cursor = if truncated {
            let last = last.ok_or_else(|| Failure::new("unavailable"))?;
            let payload = json!(query::Position {
                last,
                boundary: page.boundary,
            });
            Some(cursor::encode(
                self.tx,
                self.uid,
                self.method,
                &filters,
                self.now,
                &payload,
            )?)
        } else {
            None
        };
        Ok(Section {
            space_id,
            items,
            truncated,
            next_cursor,
            mode: (self.method == SEARCH).then_some("lexical"),
            lag: (self.method == SEARCH).then_some("current"),
        })
    }
}
