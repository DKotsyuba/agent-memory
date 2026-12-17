//! Authenticated pagination positions. A cursor carries no authorization and
//! contains only the expiry and the caller's bounded position, never filters.

use std::fmt::Write;

use ring::hmac;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{Failure, write};

const TTL_MS: i64 = 3_600_000;
const MAX_BYTES: usize = 2048;

/// Validate the public transport bounds before consulting a store.
pub(super) fn valid(token: &str) -> bool {
    (1..=MAX_BYTES).contains(&token.len()) && token.is_ascii()
}

/// Bind the authenticated bytes to the current store generation and subject.
/// Sorting normalizes object order while preserving ordered selection arrays.
fn binding(
    tx: &Connection,
    uid: u32,
    method: &str,
    filters: &Value,
    body: &str,
) -> Result<(hmac::Key, Vec<u8>), Failure> {
    let (secret, store, workspace): (String, String, String) = tx.query_row(
        "SELECT k.value,s.value,w.value FROM note_meta k,note_meta s,note_meta w
         WHERE k.key='spaces_cursor_key' AND s.key='store_id' AND w.key='spaces_workspace'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let key = write::hex_bytes(&secret)
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| Failure::new("unavailable"))?;
    let mut bound = json!([1, store, workspace, uid, method, filters, body]);
    bound.sort_all_objects();
    Ok((
        hmac::Key::new(hmac::HMAC_SHA256, &key),
        bound.to_string().into_bytes(),
    ))
}

/// Encode bytes without separators or alternative spellings.
fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

/// Create a one-hour continuation in the same read snapshot as the page.
pub(super) fn encode(
    tx: &Connection,
    uid: u32,
    method: &str,
    filters: &Value,
    now: i64,
    payload: &Value,
) -> Result<String, Failure> {
    let body = hex(json!([now.saturating_add(TTL_MS), payload])
        .to_string()
        .as_bytes());
    let (key, message) = binding(tx, uid, method, filters, &body)?;
    let token = format!("{body}.{}", hex(hmac::sign(&key, &message).as_ref()));
    if !valid(&token) {
        return Err(Failure::new("unavailable"));
    }
    Ok(token)
}

/// Authenticate before parsing a position or distinguishing expired tokens.
pub(super) fn decode(
    tx: &Connection,
    uid: u32,
    method: &str,
    filters: &Value,
    now: i64,
    token: &str,
) -> Result<Value, Failure> {
    if !valid(token) || token.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(Failure::invalid());
    }
    let (body, tag) = token.split_once('.').ok_or_else(Failure::invalid)?;
    let tag = write::hex_bytes(tag).ok_or_else(Failure::invalid)?;
    let (key, message) = binding(tx, uid, method, filters, body)?;
    hmac::verify(&key, &message, &tag).map_err(|_| Failure::invalid())?;
    let bytes = write::hex_bytes(body).ok_or_else(Failure::invalid)?;
    let (expiry, payload): (i64, Value) =
        serde_json::from_slice(&bytes).map_err(|_| Failure::invalid())?;
    if now >= expiry {
        return Err(Failure::new("stale_cursor"));
    }
    Ok(payload)
}
