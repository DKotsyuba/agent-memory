//! Authenticated storage for cold archive events.
//!
//! Version 1 stores a magic and version prefix, a 12-byte random nonce,
//! and ChaCha20-Poly1305 ciphertext followed by its 16-byte tag. The caller
//! supplies the row identity as associated data. The encrypted payload
//! contains two big-endian u32 lengths (raw and encoded event), a big-endian
//! u16 proof length (u16::MAX denotes absence), the UTF-8 proof if present,
//! and the level-5 archive codec output.

use anyhow::{Result, anyhow, ensure};
use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

use super::archive_codec;

const PREFIX: &[u8] = b"\x89AMCOLD\n\x01";
const HEADER_LEN: usize = PREFIX.len() + aead::NONCE_LEN;
const TAG_LEN: usize = 16;
const PAYLOAD_HEADER_LEN: usize = 10;
const MAX_PROOF_LEN: u16 = 4096;
const NO_PROOF: u16 = u16::MAX;
const MAX_SEALED_LEN: usize = 40 * 1024 * 1024;
const INVALID_ENVELOPE: &str = "invalid cold archive envelope";
const INVALID_PAYLOAD: &str = "invalid cold archive payload";

/// Generate a fresh session key for the caller to store in the ledger.
pub(super) fn key() -> Result<[u8; 32]> {
    let mut key = [0; 32];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("failed to generate cold archive key"))?;
    Ok(key)
}

/// Seal the exact event bytes and optional opaque UTF-8 proof for this AAD.
pub(super) fn seal(key: &[u8; 32], aad: &[u8], raw: &[u8], proof: Option<&str>) -> Result<Vec<u8>> {
    ensure!(
        proof.is_none_or(|value| value.len() <= usize::from(MAX_PROOF_LEN)),
        "cold archive proof exceeds byte limit"
    );
    let proof_len = match proof {
        Some(value) => {
            u16::try_from(value.len()).map_err(|_| anyhow!("invalid cold archive proof length"))?
        }
        None => NO_PROOF,
    };
    let proof = proof.unwrap_or_default().as_bytes();
    let encoded =
        archive_codec::encode(raw, 5).map_err(|_| anyhow!("invalid cold archive event"))?;
    let sealed_len = HEADER_LEN + PAYLOAD_HEADER_LEN + proof.len() + encoded.len() + TAG_LEN;
    ensure!(
        sealed_len <= MAX_SEALED_LEN,
        "cold archive envelope exceeds byte limit"
    );
    let raw_len =
        u32::try_from(raw.len()).map_err(|_| anyhow!("invalid cold archive event length"))?;
    let encoded_len =
        u32::try_from(encoded.len()).map_err(|_| anyhow!("invalid cold archive event length"))?;
    let mut nonce = [0; aead::NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("failed to generate cold archive nonce"))?;

    let mut sealed = Vec::with_capacity(sealed_len);
    sealed.extend_from_slice(PREFIX);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&raw_len.to_be_bytes());
    sealed.extend_from_slice(&encoded_len.to_be_bytes());
    sealed.extend_from_slice(&proof_len.to_be_bytes());
    sealed.extend_from_slice(proof);
    sealed.extend_from_slice(&encoded);
    let tag = cipher(key)?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut sealed[HEADER_LEN..],
        )
        .map_err(|_| anyhow!("failed to seal cold archive event"))?;
    sealed.extend_from_slice(tag.as_ref());
    Ok(sealed)
}

/// Authenticate the row before decoding its event bytes and optional proof.
pub(super) fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Result<(Vec<u8>, Option<String>)> {
    ensure!(
        (HEADER_LEN + PAYLOAD_HEADER_LEN + TAG_LEN..=MAX_SEALED_LEN).contains(&sealed.len())
            && sealed.starts_with(PREFIX),
        INVALID_ENVELOPE
    );
    let nonce = Nonce::try_assume_unique_for_key(&sealed[PREFIX.len()..HEADER_LEN])
        .map_err(|_| anyhow!(INVALID_ENVELOPE))?;
    let mut ciphertext = sealed[HEADER_LEN..].to_vec();
    let payload = cipher(key)?
        .open_in_place(nonce, Aad::from(aad), &mut ciphertext)
        .map_err(|_| anyhow!("cold archive authentication failed"))?;
    decode_payload(payload)
}

/// Construct the cipher for the caller's 256-bit session key.
fn cipher(key: &[u8; 32]) -> Result<LessSafeKey> {
    UnboundKey::new(&aead::CHACHA20_POLY1305, key)
        .map(LessSafeKey::new)
        .map_err(|_| anyhow!("failed to initialize cold archive cipher"))
}

/// Verify exact framing before passing an authenticated event to the codec.
fn decode_payload(payload: &[u8]) -> Result<(Vec<u8>, Option<String>)> {
    let (header, bytes) = payload
        .split_first_chunk::<PAYLOAD_HEADER_LEN>()
        .ok_or_else(|| anyhow!(INVALID_PAYLOAD))?;
    let &[r0, r1, r2, r3, e0, e1, e2, e3, p0, p1] = header;
    let raw_len = u32::from_be_bytes([r0, r1, r2, r3]);
    let encoded_len = u32::from_be_bytes([e0, e1, e2, e3]);
    ensure!((1..=raw_len).contains(&encoded_len), INVALID_PAYLOAD);

    let proof_len = u16::from_be_bytes([p0, p1]);
    ensure!(
        proof_len == NO_PROOF || proof_len <= MAX_PROOF_LEN,
        INVALID_PAYLOAD
    );
    let proof_bytes = if proof_len == NO_PROOF {
        0
    } else {
        usize::from(proof_len)
    };
    let (proof, encoded) = bytes
        .split_at_checked(proof_bytes)
        .ok_or_else(|| anyhow!(INVALID_PAYLOAD))?;
    ensure!(
        u32::try_from(encoded.len()) == Ok(encoded_len),
        INVALID_PAYLOAD
    );
    let proof = if proof_len == NO_PROOF {
        None
    } else {
        Some(
            std::str::from_utf8(proof)
                .map_err(|_| anyhow!(INVALID_PAYLOAD))?
                .to_owned(),
        )
    };
    let raw = archive_codec::decode_checked(encoded, Some(i64::from(raw_len)))
        .map_err(|_| anyhow!(INVALID_PAYLOAD))?;
    Ok((raw, proof))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [41; 32];
    const AAD: &[u8] = b"cold archive test row";
    const PROOF: &str = "opaque proof café";

    /// Round-trip both codec representations and exercise nonce generation.
    #[test]
    fn round_trips_exact_bytes_and_optional_proof() -> Result<()> {
        let raw = format!(r#"{{"text":"{}"}}"#, "é\\n".repeat(1024));
        for (raw, proof) in [
            (raw.as_bytes(), Some(PROOF)),
            (b"{}", None),
            (b"{}", Some("")),
        ] {
            let sealed = seal(&KEY, AAD, raw, proof)?;
            assert_eq!(
                open(&KEY, AAD, &sealed)?,
                (raw.to_vec(), proof.map(str::to_owned))
            );
            let second = seal(&KEY, AAD, raw, proof)?;
            assert_ne!(
                sealed[PREFIX.len()..HEADER_LEN],
                second[PREFIX.len()..HEADER_LEN]
            );
        }
        Ok(())
    }

    /// Reject changes to the version, nonce, ciphertext, tag, key and row binding.
    #[test]
    fn rejects_corruption_and_wrong_identity() -> Result<()> {
        let sealed = seal(&KEY, AAD, br#"{"text":"event"}"#, Some(PROOF))?;
        assert!(open(&[42; 32], AAD, &sealed).is_err());
        assert!(open(&KEY, b"different archive row", &sealed).is_err());
        for offset in [
            0,
            PREFIX.len() - 1,
            PREFIX.len(),
            HEADER_LEN,
            sealed.len() - 1,
        ] {
            let mut corrupted = sealed.clone();
            corrupted[offset] ^= 1;
            assert!(
                open(&KEY, AAD, &corrupted).is_err(),
                "accepted change at {offset}"
            );
        }
        for len in 0..sealed.len() {
            assert!(
                open(&KEY, AAD, &sealed[..len]).is_err(),
                "accepted length {len}"
            );
        }
        let mut trailing = sealed;
        trailing.push(0);
        assert!(open(&KEY, AAD, &trailing).is_err());
        Ok(())
    }

    /// Reject malformed length and proof fields even after authentication.
    #[test]
    fn rejects_invalid_payload_framing() -> Result<()> {
        let mut payload = vec![0, 0, 0, 2, 0, 0, 0, 2, 0, 1];
        payload.push(b'P');
        payload.extend_from_slice(b"{}");
        assert_eq!(
            decode_payload(&payload)?,
            (b"{}".to_vec(), Some("P".into()))
        );
        for (offset, value) in [(3, 3), (7, 1), (8, 17), (9, 0), (10, 0xff)] {
            let mut invalid = payload.clone();
            invalid[offset] = value;
            assert!(decode_payload(&invalid).is_err());
        }
        payload.push(b' ');
        assert!(decode_payload(&payload).is_err());
        Ok(())
    }

    /// Apply the proof limit to UTF-8 bytes.
    #[test]
    fn bounds_proof_length() -> Result<()> {
        let mut proof = "é".repeat(2048);
        let sealed = seal(&KEY, AAD, b"{}", Some(&proof))?;
        assert_eq!(open(&KEY, AAD, &sealed)?.1.as_deref(), Some(proof.as_str()));
        proof.push('a');
        assert!(seal(&KEY, AAD, b"{}", Some(&proof)).is_err());
        Ok(())
    }

    /// Each ledger session receives independent key material.
    #[test]
    fn generates_fresh_keys() -> Result<()> {
        assert!(key()? != key()?);
        Ok(())
    }
}
