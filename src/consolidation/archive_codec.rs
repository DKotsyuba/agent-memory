//! Lossless storage for serialized archive event bodies.
//!
//! Version 1 stores the magic, a one-byte version, a big-endian `u32` raw
//! length, the SHA-256 of the raw bytes, and one raw DEFLATE stream.

use anyhow::{Result, ensure};
use miniz_oxide::{
    deflate::compress_to_vec,
    inflate::{
        TINFLStatus,
        core::{
            DecompressorOxide, decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        },
    },
};
use serde::de::IgnoredAny;
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"\x89AMARC\r\n";
const VERSION: u8 = 1;
const VERSION_OFFSET: usize = MAGIC.len();
const RAW_LEN_OFFSET: usize = VERSION_OFFSET + 1;
const DIGEST_OFFSET: usize = RAW_LEN_OFFSET + 4;
const HEADER_LEN: usize = DIGEST_OFFSET + 32;

// Keep the raw limit compatible with the 32 MiB archive snapshot read limit.
const MAX_RAW_BYTES: usize = 32 * 1024 * 1024;
const MAX_COMPRESSED_BYTES: usize = MAX_RAW_BYTES - HEADER_LEN;

/// Encodes a serialized JSON object at level 1 through 5 if the envelope saves space.
pub(super) fn encode(raw: &[u8], level: u8) -> Result<Vec<u8>> {
    ensure!(
        (1..=5).contains(&level),
        "invalid archive compression level"
    );
    ensure!(
        raw.len() <= MAX_RAW_BYTES,
        "archive event exceeds raw byte limit"
    );
    validate_json_object(raw)?;
    if raw.len() <= HEADER_LEN {
        return Ok(raw.to_vec());
    }

    let compressed = compress_to_vec(raw, level);
    let envelope_len = HEADER_LEN + compressed.len();
    if envelope_len >= raw.len() {
        return Ok(raw.to_vec());
    }

    let mut body = Vec::with_capacity(envelope_len);
    body.extend_from_slice(MAGIC);
    body.push(VERSION);
    body.extend_from_slice(&u32::try_from(raw.len())?.to_be_bytes());
    body.extend_from_slice(&Sha256::digest(raw));
    body.extend_from_slice(&compressed);
    Ok(body)
}

/// Returns the original JSON bytes from a legacy body or a verified envelope.
pub(super) fn decode(body: &[u8]) -> Result<Vec<u8>> {
    decode_checked(body, None)
}

/// Reject a discrepant catalog size before allocating any output buffer.
pub(super) fn decode_checked(body: &[u8], expected: Option<i64>) -> Result<Vec<u8>> {
    if !body.starts_with(MAGIC) {
        ensure!(
            expected.is_none_or(|n| usize::try_from(n) == Ok(body.len())),
            "raw event length mismatch"
        );
        ensure!(
            body.len() <= MAX_RAW_BYTES,
            "archive event exceeds raw byte limit"
        );
        validate_json_object(body)?;
        return Ok(body.to_vec());
    }

    ensure!(body.len() >= HEADER_LEN, "truncated archive event header");
    ensure!(
        body[VERSION_OFFSET] == VERSION,
        "unsupported archive event version"
    );
    let compressed = &body[HEADER_LEN..];
    ensure!(
        (1..=MAX_COMPRESSED_BYTES).contains(&compressed.len()),
        "invalid archive event compressed length"
    );
    let raw_len = usize::try_from(u32::from_be_bytes(
        body[RAW_LEN_OFFSET..DIGEST_OFFSET].try_into()?,
    ))?;
    ensure!(
        (1..=MAX_RAW_BYTES).contains(&raw_len),
        "invalid archive event raw length"
    );

    // The inflater can write at most the checked length and reports exactly
    // where the first stream ended, including when another stream follows it.
    ensure!(
        expected.is_none_or(|n| usize::try_from(n) == Ok(raw_len)),
        "compressed event length mismatch"
    );
    let mut raw = vec![0; raw_len];
    let (status, consumed, written) = decompress(
        &mut DecompressorOxide::new(),
        compressed,
        &mut raw,
        0,
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    ensure!(
        status == TINFLStatus::Done,
        "invalid archive event DEFLATE stream"
    );
    ensure!(
        consumed == compressed.len(),
        "trailing archive event compressed data"
    );
    ensure!(written == raw_len, "archive event raw length mismatch");
    let digest: [u8; 32] = Sha256::digest(&raw).into();
    ensure!(
        body[DIGEST_OFFSET..HEADER_LEN] == digest,
        "archive event checksum mismatch"
    );
    validate_json_object(&raw)?;
    Ok(raw)
}

fn validate_json_object(bytes: &[u8]) -> Result<()> {
    // Check framing without deserializing Event fields or normalizing the bytes.
    let valid = std::str::from_utf8(bytes).is_ok_and(|json| {
        json.trim_start_matches([' ', '\t', '\r', '\n'])
            .starts_with('{')
            && serde_json::from_str::<IgnoredAny>(json).is_ok()
    });
    ensure!(valid, "invalid stored event JSON");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_legacy_bytes_and_counts_the_header_in_the_savings() -> Result<()> {
        let legacy = " \t{\"text\": \"café \\n\\u00e9\"}\r\n".as_bytes();
        assert_eq!(decode(legacy)?, legacy);

        let raw = br#"{"text":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        let compressed = compress_to_vec(raw, 5);
        assert!(compressed.len() < raw.len());
        assert!(HEADER_LEN + compressed.len() >= raw.len());
        assert_eq!(encode(raw, 5)?, raw);
        for invalid in [b"123".as_slice(), b"{}{}", b"{\xff}", b"{"] {
            assert!(encode(invalid, 5).is_err());
            assert!(decode(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn every_level_round_trips_exactly_and_is_deterministic() -> Result<()> {
        let raw = sample();
        for level in 1..=5 {
            let body = encode(&raw, level)?;
            assert!(body.starts_with(b"\x89AMARC\r\n\x01"));
            assert!(body.len() < raw.len());
            assert_eq!(encode(&raw, level)?, body);
            assert_eq!(decode(&body)?, raw);
        }
        for level in [0, 6, u8::MAX] {
            assert!(encode(&raw, level).is_err());
        }
        Ok(())
    }

    #[test]
    fn decodes_a_v1_fixture_written_with_zlib() -> Result<()> {
        let body = b"\x89AMARC\r\n\x01\x00\x00\x00\x53\
            \xf4\xc8\x78\x73\xff\x6f\x74\xd8\x20\x14\x33\xa9\xfc\x52\x2a\x91\
            \x6b\xd3\x12\xff\x2e\xf3\xba\xf0\x50\x57\x4e\x5d\xbe\xc3\xe9\xe6\
            \xab\x56\x2a\x49\xad\x28\x51\xb2\x52\x4a\x4c\x4a\xa6\x0a\x52\xaa\x05\x00";
        let raw = format!("{{\"text\":\"{}\"}}", "abc".repeat(24));
        assert_eq!(decode(body)?, raw.as_bytes());
        Ok(())
    }

    #[test]
    fn rejects_corruption_truncation_and_trailing_streams() -> Result<()> {
        let raw = sample();
        let body = encode(&raw, 3)?;
        for offset in [0, VERSION_OFFSET, DIGEST_OFFSET] {
            let mut corrupted = body.clone();
            corrupted[offset] ^= 0x80;
            assert!(decode(&corrupted).is_err(), "accepted mutation at {offset}");
        }
        let mut corrupted = body.clone();
        corrupted[HEADER_LEN] = 0xff; // Reserved DEFLATE block type.
        assert!(decode(&corrupted).is_err());

        for len in [MAGIC.len() - 1, MAGIC.len(), HEADER_LEN, body.len() - 1] {
            assert!(
                decode(&body[..len]).is_err(),
                "accepted truncation to {len}"
            );
        }
        for suffix in [b"\0".as_slice(), &body[HEADER_LEN..]] {
            let mut trailing = body.clone();
            trailing.extend_from_slice(suffix);
            assert!(decode(&trailing).is_err());
        }

        let mut wrong_len = body;
        wrong_len[RAW_LEN_OFFSET..DIGEST_OFFSET]
            .copy_from_slice(&u32::try_from(raw.len() + 1)?.to_be_bytes());
        assert!(decode(&wrong_len).is_err());
        Ok(())
    }

    #[test]
    fn bounds_both_lengths_and_stops_expansion_at_the_declared_size() -> Result<()> {
        let raw = sample();
        let body = encode(&raw, 3)?;
        for claimed in [0_u32, 2, u32::try_from(MAX_RAW_BYTES + 1)?] {
            let mut bad = body.clone();
            bad[RAW_LEN_OFFSET..DIGEST_OFFSET].copy_from_slice(&claimed.to_be_bytes());
            assert!(decode(&bad).is_err(), "accepted raw length {claimed}");
        }

        let mut oversized = body;
        oversized.resize(HEADER_LEN + MAX_COMPRESSED_BYTES + 1, b' ');
        let Err(err) = decode(&oversized) else {
            anyhow::bail!("accepted oversized envelope");
        };
        assert_eq!(err.to_string(), "invalid archive event compressed length");
        oversized[..HEADER_LEN].fill(b' ');
        oversized[..2].copy_from_slice(b"{}");
        assert!(decode(&oversized).is_err());
        assert!(encode(&oversized, 1).is_err());
        Ok(())
    }

    fn sample() -> Vec<u8> {
        format!(" \n{{\"text\":\"{}\",\"at\":-17}}\t", r"é\n\\".repeat(1024)).into_bytes()
    }
}
