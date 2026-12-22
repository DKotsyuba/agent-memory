//! Process-local continuations. Encrypt even the row positions so an exact
//! session reader cannot infer the archive's size or unrelated activity.

use std::{fmt::Write as _, sync::OnceLock};

use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

use super::{STALE, UNAVAILABLE};

const TTL_MS: i64 = 3_600_000;
const PAYLOAD_BYTES: usize = 96;

/// The outer sequence is the last scanned event or session's first row.
/// A partially checked session resumes its inner probe. A split event
/// resumes its own row at the next unescaped text byte.
pub(super) struct Position {
    expires: i64,
    pub high: i64,
    pub seq: i64,
    pub probe: i64,
    pub offset: usize,
}

impl Position {
    /// Freeze both the ingestion range and expiry for the entire walk.
    pub fn start(now: i64, high: i64) -> Self {
        Self {
            expires: now.saturating_add(TTL_MS),
            high,
            seq: 0,
            probe: 0,
            offset: 0,
        }
    }
}

/// A restart rotates the key. Neither the key nor any cursor is persisted.
fn key() -> Result<&'static LessSafeKey, &'static str> {
    static KEY: OnceLock<Option<LessSafeKey>> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut bytes = [0; 32];
        SystemRandom::new().fill(&mut bytes).ok()?;
        UnboundKey::new(&aead::CHACHA20_POLY1305, &bytes)
            .ok()
            .map(LessSafeKey::new)
    })
    .as_ref()
    .ok_or(UNAVAILABLE)
}

/// Authenticate the request and current grant as associated data. Only the
/// bounded position is encrypted, padded to conceal the number of digits.
pub(super) fn seal(position: &Position, binding: &[u8]) -> Result<String, &'static str> {
    let mut payload = serde_json::to_vec(&(
        position.expires,
        position.high,
        position.seq,
        position.probe,
        position.offset,
    ))
    .map_err(|_| UNAVAILABLE)?;
    if payload.len() > PAYLOAD_BYTES {
        return Err(UNAVAILABLE);
    }
    payload.resize(PAYLOAD_BYTES, b' ');
    let mut nonce = [0; aead::NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| UNAVAILABLE)?;
    key()?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(binding),
            &mut payload,
        )
        .map_err(|_| UNAVAILABLE)?;
    let mut token = String::new();
    for byte in nonce.into_iter().chain(payload) {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

/// Reject malformed, tampered, expired or out-of-generation positions
/// uniformly. An appended event does not invalidate the original ceiling.
pub(super) fn open(
    token: &str,
    binding: &[u8],
    now: i64,
    high: i64,
) -> Result<Position, &'static str> {
    decode(key()?, token, binding, now, high).ok_or(STALE)
}

/// Open exactly one canonical lowercase encoding with the current process key.
fn decode(key: &LessSafeKey, token: &str, binding: &[u8], now: i64, high: i64) -> Option<Position> {
    if token.len() != 2 * (aead::NONCE_LEN + PAYLOAD_BYTES + aead::CHACHA20_POLY1305.tag_len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let mut bytes = (0..token.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&token[i..i + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    let (nonce, payload) = bytes.split_at_mut(aead::NONCE_LEN);
    let data = key
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).ok()?,
            Aad::from(binding),
            payload,
        )
        .ok()?;
    let (expires, ceiling, seq, probe, offset) = serde_json::from_slice(data).ok()?;
    (now < expires && ceiling <= high).then_some(Position {
        expires,
        high: ceiling,
        seq,
        probe,
        offset,
    })
}

/// A lost continuation can be retried until the original deadline.
/// A rotated key, lower archive watermark or altered bytes invalidate it.
#[test]
fn expiry_tampering_and_rotated_process_key() -> anyhow::Result<()> {
    let start = Position::start(10, 5);
    let mut token = seal(&start, b"scope").map_err(anyhow::Error::msg)?;
    assert!(token.is_ascii() && token.len() <= super::MAX_CURSOR);
    let position = open(&token, b"scope", start.expires - 1, 8).map_err(anyhow::Error::msg)?;
    assert_eq!(position.high, 5);
    let next = seal(&position, b"scope").map_err(anyhow::Error::msg)?;
    assert!(matches!(open(&next, b"scope", 10 + TTL_MS, 8), Err(STALE)));
    assert!(matches!(open(&token, b"scope", 11, 4), Err(STALE)));
    let other = LessSafeKey::new(
        UnboundKey::new(&aead::CHACHA20_POLY1305, &[1; 32])
            .map_err(|_| anyhow::anyhow!("test key initialization"))?,
    );
    assert!(decode(&other, &token, b"scope", 11, 5).is_none());
    let changed = if token.ends_with('0') { "1" } else { "0" };
    token.replace_range(token.len() - 1.., changed);
    assert!(matches!(open(&token, b"scope", 11, 5), Err(STALE)));
    Ok(())
}
