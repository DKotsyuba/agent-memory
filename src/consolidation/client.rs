//! Coordinate native transcript capture with the scoped consolidation service.

use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use agent_memory_core::redact::Redactor;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Event, collector, hooks, valid};

const MAX_REQUEST_BYTES: usize = 3 * 1024 * 1024;
const MAX_BATCHES_PER_CAPTURE: usize = 4;
const BOUNDARY_BYTES: usize = 4096;
const GENERATION_DOMAIN: &str = "agent-memory:consolidation:native-generation:v1\0";

/// Capture up to four batches of complete observations and return optional restore context.
///
/// Equivalent to [`capture_with`] with restore requested.
pub(crate) fn capture<F>(
    root: &Path,
    transcript_root: &Path,
    host: &str,
    payload: &Value,
    send: F,
) -> Result<Option<Value>>
where
    F: FnMut(Value) -> Result<Value>,
{
    capture_with(root, transcript_root, host, payload, true, send)
}

/// Capture up to four batches and, when `restore` is set and the hook can deliver it, read
/// committed restore evidence.
///
/// A rewrite detected against a committed fingerprint starts a new generation
/// and records an omission with its first batch. A concurrent file change
/// aborts the current batch. Another capture can continue from any committed batch.
///
/// The hint, approved root and transcript open must succeed before anything is sent. With a
/// restore to read, the batches are best effort: after a failed one, such as a capture that
/// lost a race with another, the transcript's native identity is verified and the evidence is
/// still read. A transcript that fails that verification is refused without a read.
/// Without a restore to read no `memory_restore` request is sent and a failed batch is an
/// error.
pub(crate) fn capture_with<F>(
    root: &Path,
    transcript_root: &Path,
    host: &str,
    payload: &Value,
    restore: bool,
    mut send: F,
) -> Result<Option<Value>>
where
    F: FnMut(Value) -> Result<Value>,
{
    let hints = hooks::resolve(payload, host, root)?;
    if hints.is_empty() {
        return Ok(None);
    }
    let redactor = Redactor::with_key(None)?;
    for hint in hints {
        ensure!(
            valid(&redactor, &hint.session),
            "invalid transcript session"
        );
        let relative = hint
            .file
            .strip_prefix(transcript_root)
            .context("transcript outside approved root")?;
        let file = collector::open_transcript(transcript_root, relative)?;
        let captured = capture_batches(
            root,
            transcript_root,
            host,
            &hint,
            &file,
            &redactor,
            &mut send,
        );
        if !(restore && hint.restore) {
            captured?;
            continue;
        }
        if captured.is_err() {
            // The batch may have failed before the collector checked whose transcript this is.
            collector::collect(
                root,
                transcript_root,
                &hint.file,
                host,
                &hint.session,
                &hint.origin,
                0,
            )?;
        }
        let reply = send(json!({
            "op": "read",
            "tool": "memory_restore",
            "args": {"limit": 4, "session": hint.session},
        }))?;
        return restore_context(host, payload, &redactor, &reply);
    }
    Ok(None)
}

/// Ingest the uncommitted complete records of one opened transcript.
fn capture_batches(
    root: &Path,
    transcript_root: &Path,
    host: &str,
    hint: &hooks::Hint,
    file: &File,
    redactor: &Redactor,
    send: &mut impl FnMut(Value) -> Result<Value>,
) -> Result<()> {
    let relative = hint
        .file
        .strip_prefix(transcript_root)
        .context("transcript outside approved root")?;
    let initial = file.metadata()?;
    let base = stream_id(host, &hint.session, &initial);
    let (mut ordinal, checkpoint) = latest_checkpoint(&base, send)?;
    unchanged(
        &initial,
        &collector::open_transcript(transcript_root, relative)?.metadata()?,
    )?;

    let mut expected = checkpoint.offset;
    let mut fingerprint = PrefixFingerprint::default();
    let mut gap =
        expected > 0 && !fingerprint.matches(file, initial.len(), &checkpoint, ordinal == 0)?;
    if gap {
        ordinal = ordinal
            .checked_add(1)
            .context("transcript generation limit")?;
        expected = 0;
        fingerprint = PrefixFingerprint::default();
    }
    let stream = Stream::new(&base, ordinal);
    for _ in 0..MAX_BATCHES_PER_CAPTURE {
        unchanged(
            &initial,
            &collector::open_transcript(transcript_root, relative)?.metadata()?,
        )?;
        let (events, next, skipped) = collector::collect(
            root,
            transcript_root,
            &hint.file,
            host,
            &hint.session,
            &hint.origin,
            expected,
        )?;
        let end = u64::try_from(next).context("negative transcript batch offset")?;
        ensure!(
            next >= expected && end <= initial.len(),
            "transcript batch exceeds the captured snapshot"
        );
        let request = if next > expected {
            let digest = fingerprint.advance(file, end)?;
            Some(ingest_request(
                &stream,
                expected,
                next,
                digest,
                events,
                skipped + gap as usize,
                redactor,
            )?)
        } else {
            None
        };
        unchanged(
            &initial,
            &collector::open_transcript(transcript_root, relative)?.metadata()?,
        )?;
        let Some(request) = request else {
            break;
        };
        let response = send(request)?;
        ensure!(
            response["inserted"].as_u64().is_some(),
            "invalid transcript ingest response"
        );
        expected = next;
        gap = false;
        if end == initial.len() {
            break;
        }
    }
    Ok(())
}

/// Read committed restore evidence for a primary context hook without capturing.
///
/// The hint, session and approved-root checks match [`capture`], but no checkpoint or ingest
/// request is sent. The single `restore_read` request is answered from a read-only archive
/// snapshot, which the service refuses while a recovery is pending. A refusal is an error and
/// never falls back to the legacy read. Only send it to a daemon known to support it: an older
/// daemon runs its writer guard and cleanup before denying the unknown operation.
pub(crate) fn restore_read<F>(
    root: &Path,
    transcript_root: &Path,
    host: &str,
    payload: &Value,
    send: F,
) -> Result<Option<Value>>
where
    F: FnOnce(Value) -> Result<Value>,
{
    let Some(hint) = hooks::resolve(payload, host, root)?
        .into_iter()
        .find(|hint| hint.restore && hint.origin == "primary")
    else {
        return Ok(None);
    };
    let redactor = Redactor::with_key(None)?;
    ensure!(
        valid(&redactor, &hint.session),
        "invalid transcript session"
    );
    let relative = hint
        .file
        .strip_prefix(transcript_root)
        .context("transcript outside approved root")?;
    collector::open_transcript(transcript_root, relative)?;
    let reply = send(json!({"op": "restore_read", "session": hint.session}))?;
    restore_context(host, payload, &redactor, &reply)
}

/// Quote one restore page as bounded, untrusted hook evidence.
fn restore_context(
    host: &str,
    payload: &Value,
    redactor: &Redactor,
    reply: &Value,
) -> Result<Option<Value>> {
    let text = reply.as_str().context("invalid restore response")?;
    hooks::context(host, payload, &redactor.text(text))
}

/// Hash the host, native session, and opened inode into an opaque stream namespace.
fn stream_id(host: &str, session: &str, file: &Metadata) -> String {
    let identity = format!("{host}\0{session}\0{}\0{}", file.dev(), file.ino());
    format!("{:x}", Sha256::digest(identity.as_bytes()))
}

/// Bind every replacement stream to the original admitted inode's stream.
struct Stream<'a> {
    id: String,
    generation: Option<(&'a str, String)>,
}

impl<'a> Stream<'a> {
    /// Derive a stable witness from the ordinal, independent of subsequent file growth.
    fn new(base: &'a str, ordinal: u64) -> Self {
        if ordinal == 0 {
            return Self {
                id: base.to_owned(),
                generation: None,
            };
        }
        let witness = format!("{:x}", Sha256::digest(ordinal.to_be_bytes()));
        let input = format!("{GENERATION_DOMAIN}{base}{witness}");
        Self {
            id: format!("{:x}", Sha256::digest(input.as_bytes())),
            generation: Some((base, witness)),
        }
    }

    /// Add the same authorization coordinates to lookup and ingest.
    fn bind(&self, mut request: Value) -> Value {
        request["stream"] = json!(self.id);
        if let Some((base, witness)) = &self.generation {
            request["generation"] = json!({"base_stream": base, "boundary": witness});
        }
        request
    }

    /// Accept only a well-formed committed checkpoint or the empty-stream sentinel.
    fn checkpoint(&self, send: &mut impl FnMut(Value) -> Result<Value>) -> Result<Checkpoint> {
        let result = send(self.bind(json!({"op": "checkpoint"})))?;
        let offset = result["offset"]
            .as_i64()
            .context("invalid transcript checkpoint offset")?;
        let boundary = result["boundary"]
            .as_str()
            .context("invalid transcript checkpoint boundary")?;
        ensure!(
            (offset == 0 && boundary.is_empty())
                || (offset > 0
                    && boundary.len() == 64
                    && boundary.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid transcript checkpoint"
        );
        Ok(Checkpoint {
            offset,
            boundary: boundary.to_owned(),
        })
    }
}

/// The service persists each stream's committed offset and prefix fingerprint.
struct Checkpoint {
    offset: i64,
    boundary: String,
}

/// Find the newest committed generation even if the file matches an older one.
///
/// The sequence is dense because a replacement can only follow a committed
/// generation. Exponential then binary search bounds lookups for old inodes.
fn latest_checkpoint(
    base: &str,
    send: &mut impl FnMut(Value) -> Result<Value>,
) -> Result<(u64, Checkpoint)> {
    let mut latest = Stream::new(base, 0).checkpoint(send)?;
    if latest.offset == 0 {
        return Ok((0, latest));
    }
    let mut low = 0;
    let mut high: u64 = 1;
    loop {
        let candidate = Stream::new(base, high).checkpoint(send)?;
        if candidate.offset == 0 {
            break;
        }
        low = high;
        latest = candidate;
        high = high.checked_mul(2).context("transcript generation limit")?;
    }
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        let candidate = Stream::new(base, mid).checkpoint(send)?;
        if candidate.offset == 0 {
            high = mid;
        } else {
            low = mid;
            latest = candidate;
        }
    }
    Ok((low, latest))
}

/// Hash every committed byte and extend the same hash across consecutive batches.
#[derive(Default)]
struct PrefixFingerprint {
    offset: u64,
    hash: Sha256,
}

impl PrefixFingerprint {
    /// Distinguish truncation and rewritten bytes from I/O failure.
    fn matches(
        &mut self,
        file: &File,
        length: u64,
        checkpoint: &Checkpoint,
        allow_legacy: bool,
    ) -> Result<bool> {
        let end = u64::try_from(checkpoint.offset).context("negative transcript checkpoint")?;
        let mut final_byte = [0];
        if end > length {
            return Ok(false);
        }
        file.read_exact_at(&mut final_byte, end - 1)?;
        if final_byte[0] != b'\n' {
            return Ok(false);
        }
        if self.advance(file, end)? == checkpoint.boundary {
            return Ok(true);
        }
        // Older base checkpoints hashed only the final 4 KiB.
        if allow_legacy && end > BOUNDARY_BYTES as u64 {
            let mut suffix = [0; BOUNDARY_BYTES];
            file.read_exact_at(&mut suffix, end - BOUNDARY_BYTES as u64)?;
            return Ok(format!("{:x}", Sha256::digest(suffix)) == checkpoint.boundary);
        }
        Ok(false)
    }

    /// Read only the newly committed range and require a complete-record boundary.
    fn advance(&mut self, file: &File, end: u64) -> Result<String> {
        let mut buffer = [0; 64 * 1024];
        while self.offset < end {
            let count = (end - self.offset).min(buffer.len() as u64) as usize;
            let bytes = &mut buffer[..count];
            file.read_exact_at(bytes, self.offset)
                .context("read transcript checkpoint fingerprint")?;
            self.hash.update(&*bytes);
            self.offset += count as u64;
            ensure!(
                self.offset != end || bytes.last() == Some(&b'\n'),
                "checkpoint is inside a record"
            );
        }
        Ok(format!("{:x}", self.hash.clone().finalize()))
    }
}

/// Fence the collector's independent open against replacements and concurrent writes.
fn unchanged(before: &Metadata, after: &Metadata) -> Result<()> {
    ensure!(
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "transcript changed during capture"
    );
    Ok(())
}

/// Encode the whole sanitized batch or reject it without advancing the cursor.
fn ingest_request(
    stream: &Stream<'_>,
    expected: i64,
    next: i64,
    boundary: String,
    mut events: Vec<Event>,
    mut skipped: usize,
    redactor: &Redactor,
) -> Result<Value> {
    let count = events.len();
    events.retain(|event| event.at >= 0);
    skipped += count - events.len();
    for event in &mut events {
        event.id = format!("{}:{}", stream.id, event.id);
        event.text = redactor.text(&event.text);
    }
    let request = stream.bind(json!({
        "op": "ingest",
        "expected": expected,
        "next": next,
        "boundary": boundary,
        "events": events,
        "skipped": skipped,
    }));
    ensure!(
        serde_json::to_vec(&request)?.len() <= MAX_REQUEST_BYTES,
        "transcript ingest request exceeds the byte limit"
    );
    Ok(request)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::*;

    /// Set up a private synthetic Codex rollout and hook.
    fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf, Value)> {
        let temp = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = root.join("rollout.jsonl");
        let header = json!({
            "type": "session_meta",
            "payload": {"id": "session", "cwd": root},
        });
        fs::write(&path, format!("{header}\n"))?;
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let payload = json!({
            "cwd": root,
            "hook_event_name": "Stop",
            "session_id": "session",
            "transcript_path": path,
        });
        Ok((temp, root, path, payload))
    }

    /// Build one synthetic native message without its record terminator.
    fn message(text: &str) -> Value {
        json!({
            "type": "response_item",
            "timestamp": "2026-01-02T03:04:05Z",
            "fixture_owner_kind": "decision",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": text}],
            },
        })
    }

    /// Simulate committed checkpoints, idempotent batch replay, compare-and-swap and unique IDs.
    #[derive(Default)]
    struct Archive {
        checkpoints: BTreeMap<String, Value>,
        batches: Vec<Value>,
        ids: BTreeSet<String>,
    }

    impl Archive {
        fn send(&mut self, request: Value) -> Result<Value> {
            let stream = request["stream"].as_str().context("missing stream")?;
            if let Some(generation) = request.get("generation") {
                let base = generation["base_stream"]
                    .as_str()
                    .context("missing base stream")?;
                let boundary = generation["boundary"].as_str().context("missing witness")?;
                assert!(self.checkpoints.contains_key(base));
                assert_eq!(boundary.len(), 64);
                assert!(
                    boundary
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
                let hash = Sha256::new()
                    .chain_update(b"agent-memory:consolidation:native-generation:v1\0")
                    .chain_update(base.as_bytes())
                    .chain_update(boundary.as_bytes());
                assert_eq!(stream, format!("{:x}", hash.finalize()));
            }
            let previous = self
                .checkpoints
                .get(stream)
                .map_or_else(|| json!({"offset": 0, "boundary": ""}), Value::clone);
            match request["op"].as_str() {
                Some("checkpoint") => Ok(previous),
                Some("ingest") => {
                    // The service accepts an identical batch again and stores nothing.
                    if self.batches.contains(&request) {
                        return Ok(json!({"inserted": 0}));
                    }
                    ensure!(
                        request["expected"] == previous["offset"],
                        "stale archive checkpoint"
                    );
                    let events = request["events"].as_array().context("missing events")?;
                    for event in events {
                        let id = event["id"].as_str().context("missing event ID")?;
                        assert!(self.ids.insert(id.to_owned()));
                    }
                    let inserted = events.len();
                    self.checkpoints.insert(
                        stream.to_owned(),
                        json!({"offset": request["next"], "boundary": request["boundary"]}),
                    );
                    self.batches.push(request);
                    Ok(json!({"inserted": inserted}))
                }
                _ => anyhow::bail!("unexpected operation"),
            }
        }
    }

    /// Preserve the incomplete tail and restore only committed, quoted evidence.
    #[test]
    fn captures_complete_records_and_primary_restore() -> Result<()> {
        let (_temp, root, path, mut payload) = fixture()?;
        let mut file = OpenOptions::new().append(true).open(&path)?;
        writeln!(file, "{}", message("Authorization: Bearer synthetic-token"))?;
        let end = file.metadata()?.len();
        write!(file, "{}", message("tail"))?;

        let mut ingest = Value::Null;
        let mut stream = Value::Null;
        assert!(
            capture(&root, &root, "codex", &payload, |request| {
                match request["op"].as_str() {
                    Some("checkpoint") => {
                        stream = request["stream"].clone();
                        Ok(json!({"offset": 0, "boundary": ""}))
                    }
                    Some("ingest") => {
                        ingest = request;
                        Ok(json!({"inserted": 1}))
                    }
                    _ => anyhow::bail!("unexpected operation"),
                }
            })?
            .is_none()
        );
        assert_eq!(ingest["stream"], stream);
        assert_eq!(ingest["next"], end);
        assert_eq!(ingest["skipped"], 1);
        let events = ingest["events"].as_array().context("missing events")?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["text"], "Authorization: [REDACTED]");
        assert_eq!(events[0]["actor"], "unknown");
        assert_eq!(events[0]["kind"], "message");
        let stream = stream.as_str().context("missing stream")?;
        let prefix = format!("{stream}:");
        assert!(
            events[0]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with(&prefix))
        );

        writeln!(file)?;
        payload["hook_event_name"] = json!("UserPromptSubmit");
        let mut calls = Vec::new();
        let context = capture(&root, &root, "codex", &payload, |request| {
            let op = request["op"].as_str().context("missing operation")?;
            calls.push(op.to_owned());
            match op {
                "checkpoint" if request.get("generation").is_none() => {
                    Ok(json!({"offset": end, "boundary": ingest["boundary"]}))
                }
                "checkpoint" => Ok(json!({"offset": 0, "boundary": ""})),
                "ingest" => {
                    assert_eq!(request["expected"], end);
                    assert_eq!(request["events"][0]["text"], "tail");
                    Ok(json!({"inserted": 1}))
                }
                "read" => {
                    assert_eq!(request["tool"], "memory_restore");
                    assert_eq!(request["args"], json!({"limit": 4, "session": "session"}));
                    Ok(json!("Committed evidence"))
                }
                _ => anyhow::bail!("unexpected operation"),
            }
        })?
        .context("missing restore context")?;
        assert_eq!(calls, ["checkpoint", "checkpoint", "ingest", "read"]);
        assert!(
            context["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .is_some_and(|text| text.contains("\n> Committed evidence"))
        );
        Ok(())
    }

    /// The write-free restore sends one `restore_read` and nothing else, frames its reply
    /// exactly like the capturing read, and sends nothing for a child or unscoped hint.
    #[test]
    fn restore_read_sends_only_the_read_only_request() -> Result<()> {
        let (_temp, root, _path, mut payload) = fixture()?;
        payload["hook_event_name"] = json!("SessionStart");
        let reply = json!("## Restore evidence\n\nAuthorization: Bearer synthetic-token\n");
        let mut requests = Vec::new();
        let context = restore_read(&root, &root, "codex", &payload, |request| {
            requests.push(request);
            Ok(reply.clone())
        })?
        .context("missing restore context")?;
        assert_eq!(
            requests,
            [json!({"op": "restore_read", "session": "session"})]
        );
        let redactor = Redactor::with_key(None)?;
        assert_eq!(
            Some(context),
            restore_context("codex", &payload, &redactor, &reply)?
        );
        assert!(
            restore_context("codex", &payload, &redactor, &reply)?
                .is_some_and(|value| !value.to_string().contains("synthetic-token"))
        );
        assert!(restore_read(&root, &root, "codex", &payload, |_| Ok(json!(1))).is_err());
        assert!(
            restore_read(&root, &root, "codex", &payload, |_| anyhow::bail!(
                "refused"
            ))
            .is_err()
        );

        let outside = root.join("missing-root");
        let mut child = payload.clone();
        child["agent_id"] = json!("child");
        child["agent_transcript_path"] = json!(root.join("child.jsonl"));
        let mut transcript_only = payload.clone();
        transcript_only["agent_transcript_path"] = json!(root.join("child.jsonl"));
        let mut stop = payload.clone();
        stop["hook_event_name"] = json!("Stop");
        for (hook, transcripts) in [
            (&child, root.as_path()),
            (&transcript_only, root.as_path()),
            (&stop, root.as_path()),
            (&payload, outside.as_path()),
        ] {
            let mut sent = 0;
            let result = restore_read(&root, transcripts, "codex", hook, |_| {
                sent += 1;
                Ok(reply.clone())
            });
            assert_eq!(sent, 0);
            assert!(result.is_err() || result.is_ok_and(|context| context.is_none()));
        }
        Ok(())
    }

    /// Append one complete message record to the rollout.
    fn append(path: &Path, text: &str) -> Result<()> {
        let mut file = OpenOptions::new().append(true).open(path)?;
        writeln!(file, "{}", message(text))?;
        Ok(())
    }

    /// The quoted evidence of a restore context.
    fn evidence(context: Option<Value>) -> Result<String> {
        context
            .and_then(|value| {
                value["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .map(str::to_owned)
            })
            .context("missing restore context")
    }

    /// A capture that loses the ingest race still reads the committed evidence.
    #[test]
    fn a_stale_ingest_still_restores() -> Result<()> {
        let (_temp, root, path, mut payload) = fixture()?;
        payload["hook_event_name"] = json!("SessionStart");
        append(&path, "first")?;
        let mut ops = Vec::new();
        let context = capture(&root, &root, "codex", &payload, |request| {
            let op = request["op"].as_str().context("missing operation")?;
            ops.push(op.to_owned());
            match op {
                "checkpoint" => Ok(json!({"offset": 0, "boundary": ""})),
                "ingest" => anyhow::bail!("stale archive checkpoint"),
                _ => Ok(json!("Committed evidence")),
            }
        })?;
        assert!(evidence(context)?.contains("> Committed evidence"));
        assert_eq!(ops, ["checkpoint", "ingest", "read"]);
        Ok(())
    }

    /// A transcript that grows during the checkpoint lookup aborts the batch, not the read.
    #[test]
    fn a_changed_transcript_still_restores() -> Result<()> {
        let (_temp, root, path, mut payload) = fixture()?;
        payload["hook_event_name"] = json!("SessionStart");
        let mut ops = Vec::new();
        let context = capture(&root, &root, "codex", &payload, |request| {
            let op = request["op"].as_str().context("missing operation")?;
            ops.push(op.to_owned());
            if op == "checkpoint" {
                append(&path, "concurrent")?;
                Ok(json!({"offset": 0, "boundary": ""}))
            } else {
                Ok(json!("Committed evidence"))
            }
        })?;
        assert!(evidence(context)?.contains("> Committed evidence"));
        assert_eq!(ops, ["checkpoint", "read"]);
        Ok(())
    }

    /// No restore read starts from an invalid hint, a foreign workspace, an unopenable
    /// transcript or a transcript of another session, even when the batch fails first.
    #[test]
    fn refused_identity_or_transcript_sends_no_restore() -> Result<()> {
        let (_temp, root, path, mut payload) = fixture()?;
        payload["hook_event_name"] = json!("SessionStart");
        let other = tempfile::tempdir()?;
        let mut unnamed = payload.clone();
        unnamed["session_id"] = json!("../escape");
        let mut foreign = payload.clone();
        foreign["cwd"] = json!(other.path());
        let mut missing = payload.clone();
        missing["transcript_path"] = json!(root.join("missing.jsonl"));
        let outside = root.join("approved");
        for (hook, transcripts) in [
            (&unnamed, &root),
            (&foreign, &root),
            (&missing, &root),
            (&payload, &outside),
        ] {
            let mut sent = 0;
            let result = capture(&root, transcripts, "codex", hook, |_| {
                sent += 1;
                anyhow::bail!("unexpected operation")
            });
            assert_eq!(sent, 0);
            assert!(result.is_err() || result.is_ok_and(|context| context.is_none()));
        }

        let mut wrong = payload.clone();
        wrong["session_id"] = json!("other-session");
        for grow in [false, true] {
            let mut ops = Vec::new();
            let result = capture(&root, &root, "codex", &wrong, |request| {
                ops.push(request["op"].clone());
                if grow {
                    append(&path, "concurrent")?;
                }
                Ok(json!({"offset": 0, "boundary": ""}))
            });
            assert!(result.is_err());
            assert_eq!(ops, ["checkpoint"]);
        }
        Ok(())
    }

    /// A passive capture ingests and never sends `memory_restore`, and reports a failed batch.
    #[test]
    fn a_passive_capture_sends_no_restore() -> Result<()> {
        for event in ["SessionStart", "UserPromptSubmit"] {
            let (_temp, root, path, mut payload) = fixture()?;
            payload["hook_event_name"] = json!(event);
            append(&path, "first")?;
            let mut archive = Archive::default();
            let context = capture_with(&root, &root, "codex", &payload, false, |request| {
                assert_ne!(request["op"], "read");
                archive.send(request)
            })?;
            assert_eq!(context, None);
            assert_eq!(archive.ids.len(), 1);
            assert!(
                capture_with(&root, &root, "codex", &payload, false, |request| {
                    assert_ne!(request["op"], "read");
                    anyhow::bail!("unavailable")
                })
                .is_err()
            );
        }
        Ok(())
    }

    /// Two captures of the same bytes that interleave at the ingest store each event once,
    /// and a loser whose peer saw a longer file is refused as stale but still restores.
    #[test]
    fn interleaved_captures_store_each_event_once() -> Result<()> {
        for grow in [false, true] {
            let (_temp, root, path, mut payload) = fixture()?;
            payload["hook_event_name"] = json!("SessionStart");
            append(&path, "first")?;
            let archive = std::cell::RefCell::new(Archive::default());
            let context = capture(&root, &root, "codex", &payload, |request| {
                if request["op"] == "read" {
                    return Ok(json!("Committed evidence"));
                }
                if request["op"] == "ingest" {
                    if grow {
                        append(&path, "second")?;
                    }
                    capture_with(&root, &root, "codex", &payload, false, |request| {
                        archive.borrow_mut().send(request)
                    })?;
                }
                archive.borrow_mut().send(request)
            })?;
            assert!(evidence(context)?.contains("> Committed evidence"));
            let archive = archive.into_inner();
            assert_eq!(archive.batches.len(), 1);
            assert_eq!(archive.ids.len(), if grow { 2 } else { 1 });
        }
        Ok(())
    }

    /// Drain several batches, resume after the cap, and recover a lost acknowledgement.
    #[test]
    fn replays_backlog_across_captures() -> Result<()> {
        let (_temp, root, path, payload) = fixture()?;
        let mut file = OpenOptions::new().append(true).open(&path)?;
        let padding = "word ".repeat(105_000);
        let messages: Vec<_> = (0..(MAX_BATCHES_PER_CAPTURE * 2 + 3))
            .map(|index| format!("{index} {padding}"))
            .collect();
        for text in &messages {
            writeln!(file, "{}", message(text))?;
        }
        let end = file.metadata()?.len();

        let mut archive = Archive::default();
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), MAX_BATCHES_PER_CAPTURE);
        assert!(archive.ids.len() < messages.len());
        assert!(
            capture(&root, &root, "codex", &payload, |request| {
                let ingest = request["op"] == "ingest";
                let response = archive.send(request)?;
                ensure!(!ingest, "synthetic lost acknowledgement");
                Ok(response)
            })
            .is_err()
        );
        assert_eq!(archive.batches.len(), MAX_BATCHES_PER_CAPTURE + 1);
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), MAX_BATCHES_PER_CAPTURE + 2);
        assert_eq!(archive.ids.len(), messages.len());
        let mut events = Vec::new();
        for batch in &archive.batches {
            for event in batch["events"].as_array().context("missing events")? {
                events.push(event["text"].as_str().context("missing text")?);
            }
        }
        assert!(events.into_iter().eq(messages.iter().map(String::as_str)));
        assert_eq!(
            archive.batches.last().context("missing final batch")?["next"],
            end
        );
        assert_eq!(archive.checkpoints.len(), 1);
        Ok(())
    }

    /// Retain the newest generation through rewrites, truncation, and regrowth.
    #[test]
    fn rolls_over_same_inode_and_resumes_replacement() -> Result<()> {
        let (_temp, root, path, payload) = fixture()?;
        let header = fs::read_to_string(&path)?;
        let suffix = message(&"word ".repeat(1000));
        let original = format!("{header}{}\n{suffix}\n", message("first"));
        let rewritten = format!("{header}{}\n{suffix}\n", message("other"));
        assert_eq!(original.len(), rewritten.len());
        fs::write(&path, &original)?;
        let inode = fs::metadata(&path)?.ino();
        let mut archive = Archive::default();
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        let base = archive.batches[0]["stream"].clone();

        fs::write(&path, &rewritten)?;
        assert_eq!(fs::metadata(&path)?.ino(), inode);
        assert!(
            capture(&root, &root, "codex", &payload, |request| {
                let ingest = request["op"] == "ingest";
                let response = archive.send(request)?;
                ensure!(!ingest, "synthetic lost acknowledgement");
                Ok(response)
            })
            .is_err()
        );
        assert_eq!(archive.batches.len(), 2);
        let replacement = &archive.batches[1];
        assert_ne!(replacement["stream"], base);
        assert_eq!(replacement["generation"]["base_stream"], base);
        assert_eq!(replacement["expected"], 0);
        assert_eq!(replacement["events"][0]["text"], "other");
        assert_eq!(replacement["skipped"], 2);
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), 2);

        fs::write(&path, &header)?;
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        let truncated = archive.batches[2]["stream"].clone();
        assert_ne!(truncated, base);
        assert_ne!(truncated, archive.batches[1]["stream"]);
        assert_eq!(archive.batches[2]["skipped"], 2);
        assert_eq!(archive.batches[2]["expected"], 0);
        assert_eq!(archive.batches[2]["next"], header.len());

        fs::write(&path, &original)?;
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), 4);
        assert_eq!(archive.batches[3]["stream"], truncated);
        assert_eq!(archive.batches[3]["expected"], header.len());
        assert_eq!(archive.batches[3]["events"][0]["text"], "first");
        assert_eq!(archive.batches[3]["skipped"], 0);

        fs::write(&path, &rewritten)?;
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        let latest = &archive.batches[4];
        assert_ne!(latest["stream"], archive.batches[1]["stream"]);
        assert_ne!(latest["stream"], truncated);
        assert_eq!(latest["skipped"], 2);
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), 5);
        assert_eq!(archive.checkpoints.len(), 4);
        Ok(())
    }

    /// Upgrade an existing suffix checkpoint while appending to the same generation.
    #[test]
    fn resumes_legacy_suffix_checkpoint() -> Result<()> {
        let (_temp, root, path, payload) = fixture()?;
        let mut file = OpenOptions::new().append(true).open(&path)?;
        writeln!(file, "{}", message(&"word ".repeat(1000)))?;
        let prefix = fs::read(&path)?;
        let offset = prefix.len();
        let suffix = &prefix[offset - BOUNDARY_BYTES..];
        let boundary = format!("{:x}", Sha256::digest(suffix));
        let base = stream_id("codex", "session", &file.metadata()?);
        let mut archive = Archive::default();
        archive.checkpoints.insert(
            base.clone(),
            json!({"offset": offset, "boundary": boundary}),
        );
        writeln!(file, "{}", message("new"))?;
        capture(&root, &root, "codex", &payload, |request| {
            archive.send(request)
        })?;
        assert_eq!(archive.batches.len(), 1);
        let batch = &archive.batches[0];
        assert_eq!(batch["stream"], base);
        assert_eq!(batch["expected"], offset);
        assert_eq!(batch["events"][0]["text"], "new");
        assert_eq!(batch["skipped"], 0);
        let digest = format!("{:x}", Sha256::digest(fs::read(path)?));
        assert_eq!(batch["boundary"], digest);
        Ok(())
    }

    /// Reject changes during checkpoint lookup and deny symlinks before transport.
    #[test]
    fn refuses_mutation_and_symlink_paths() -> Result<()> {
        let (_temp, root, path, mut payload) = fixture()?;
        let mut bytes = fs::read(&path)?;
        let end = i64::try_from(bytes.len())?;
        let saved = format!("{:x}", Sha256::digest(&bytes));
        let mut calls = 0;
        assert!(
            capture(&root, &root, "codex", &payload, |request| {
                calls += 1;
                assert_eq!(request["op"], "checkpoint");
                if request.get("generation").is_some() {
                    return Ok(json!({"offset": 0, "boundary": ""}));
                }
                bytes[0] = b'[';
                fs::write(&path, &bytes)?;
                fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
                Ok(json!({"offset": end, "boundary": saved}))
            })
            .is_err()
        );
        assert_eq!(calls, 2);

        let link = root.join("link.jsonl");
        symlink(path, &link)?;
        payload["transcript_path"] = json!(link);
        assert!(
            capture(&root, &root, "codex", &payload, |_| {
                calls += 1;
                anyhow::bail!("unexpected operation")
            })
            .is_err()
        );
        assert_eq!(calls, 2);
        Ok(())
    }

    /// Reject a batch whose JSON encoding exceeds the cap before submission.
    #[test]
    fn refuses_oversized_wire_encoding() -> Result<()> {
        let event = Event {
            id: "event".into(),
            session: "session".into(),
            origin: "primary".into(),
            actor: "unknown".into(),
            kind: "message".into(),
            at: 1,
            text: "\n".repeat(MAX_REQUEST_BYTES / 2),
        };
        let redactor = Redactor::with_key(None)?;
        assert!(
            ingest_request(
                &Stream::new("stream", 0),
                0,
                1,
                "boundary".into(),
                vec![event],
                0,
                &redactor
            )
            .is_err()
        );
        Ok(())
    }
}
