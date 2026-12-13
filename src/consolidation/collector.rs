//! Read a bounded batch of complete native JSONL records under an approved root.

use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, Mode, OFlags, openat};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Event, native};

/// Largest physical line retained for parsing. A user message with an inline
/// screenshot can exceed 1 MiB; this matches the 16 MiB archive read bound.
/// Longer lines are skipped without retaining bytes.
const MAX_LINE: usize = 16 * 1024 * 1024;
const BATCH_BYTES: u64 = 1024 * 1024;

/// Collect observations, the next complete-record offset, and the number of skipped rows.
///
/// The caller supplies an admitted stream and coordinates checkpoint persistence,
/// generation, and redaction. IDs are stable within a generation. For a Claude
/// child, `session` is the child ID and the path also identifies its parent.
pub(crate) fn collect(
    root: &Path,
    transcript_root: &Path,
    file: &Path,
    host: &str,
    session: &str,
    origin: &str,
    offset: i64,
) -> Result<(Vec<Event>, i64, usize)> {
    ensure!(
        matches!(host, "codex" | "claude")
            && matches!(origin, "primary" | "native_child" | "run")
            && native_id(session),
        "invalid native stream coordinates"
    );
    let root = root.canonicalize().context("project root unavailable")?;
    ensure!(root.is_dir(), "expected a project directory");
    let relative = file
        .strip_prefix(transcript_root)
        .context("transcript outside approved root")?;
    let claude = if host == "claude" {
        Some(ClaudeStream::from_path(relative, session, origin)?)
    } else {
        None
    };
    let historical = claude.is_some() && origin != "run" && project_directory(relative, &root);
    let mut handle = open_transcript(transcript_root, relative)?;
    let initial = handle.metadata()?;
    let offset = u64::try_from(offset).context("invalid transcript checkpoint")?;
    ensure!(
        offset <= initial.len(),
        "transcript truncated before checkpoint"
    );

    // Claude rows carry their own scope. Codex requires replay of scope markers
    // before the checkpoint to recover the active cwd without persisting it.
    let mut position = 0;
    if claude.is_some() && offset > 0 {
        handle.seek(SeekFrom::Start(offset - 1))?;
        let mut previous = [0];
        handle.read_exact(&mut previous)?;
        ensure!(previous[0] == b'\n', "checkpoint is inside a record");
        position = offset;
    }

    let mut reader = BufReader::new(handle.take(initial.len() - position));
    let mut line = Vec::new();
    let mut codex = CodexScope::default();
    let mut events = Vec::new();
    let mut skipped = 0;
    while position.saturating_sub(offset) < BATCH_BYTES {
        let start = position;
        let Some((bytes, oversized)) = complete_line(&mut reader, &mut line)? else {
            break;
        };
        position += bytes;
        ensure!(
            start >= offset || position <= offset,
            "checkpoint is inside a record"
        );
        let row: Option<RecordScope> = if oversized {
            None
        } else {
            serde_json::from_slice(&line).ok()
        };
        let approved = if let Some(stream) = &claude {
            row.as_ref()
                .is_some_and(|row| stream.admits(row, &root, historical))
        } else {
            codex.admits(row.as_ref(), &root, session, origin)?
        };
        if start < offset {
            continue;
        }
        let event = row
            .as_ref()
            .filter(|_| approved)
            .and_then(|row| {
                let at = chrono::DateTime::parse_from_rfc3339(row.timestamp.as_str()?)
                    .ok()?
                    .timestamp_millis();
                let payload = serde_json::from_slice(&line).ok()?;
                let id = event_id(host, session, start);
                native::parse(host, &payload, session, origin, &id, at)
            })
            .filter(|event| !injected(&event.text));
        if let Some(event) = event {
            events.push(event);
        } else {
            skipped += 1;
        }
    }
    ensure!(position >= offset, "checkpoint is beyond complete records");
    let current = open_transcript(transcript_root, relative)?.metadata()?;
    ensure!(
        same_file(&initial, &current) && current.len() >= initial.len(),
        "transcript replaced or truncated during collection"
    );
    Ok((events, i64::try_from(position)?, skipped))
}

/// Walk an absolute, approved directory tree with no-follow descriptor opens.
pub(super) fn open_transcript(root: &Path, relative: &Path) -> Result<File> {
    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let access = OFlags::RDONLY;
    let dir_flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    ensure!(root.is_absolute(), "transcript root must be absolute");
    let mut directory = openat(CWD, "/", dir_flags, Mode::empty())?;
    for component in root.components().skip(1) {
        let Component::Normal(name) = component else {
            anyhow::bail!("invalid transcript root");
        };
        directory = openat(&directory, name, dir_flags, Mode::empty())?;
    }
    let uid = rustix::process::geteuid().as_raw();
    check_directory(&directory, uid)?;

    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if components.peek().is_some() {
            directory = openat(&directory, name, dir_flags, Mode::empty())?;
            check_directory(&directory, uid)?;
            continue;
        }
        ensure!(
            relative
                .extension()
                .is_some_and(|extension| extension == "jsonl"),
            "expected a JSONL transcript"
        );
        let before = rustix::fs::statat(&directory, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            rustix::fs::FileType::from_raw_mode(before.st_mode)
                == rustix::fs::FileType::RegularFile
                && before.st_uid == uid
                && before.st_nlink == 1,
            "expected an owner-controlled regular transcript"
        );
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = openat(&directory, name, flags, Mode::empty())?;
        let after = rustix::fs::fstat(&file)?;
        ensure!(
            rustix::fs::FileType::from_raw_mode(after.st_mode) == rustix::fs::FileType::RegularFile
                && after.st_uid == uid
                && after.st_nlink == 1
                && after.st_mode & 0o022 == 0
                && after.st_dev == before.st_dev
                && after.st_ino == before.st_ino,
            "transcript identity changed while opening"
        );
        return Ok(File::from(file));
    }
    anyhow::bail!("invalid transcript path");
}

/// Reject ancestors within the grant that another user can replace.
fn check_directory(directory: &std::os::fd::OwnedFd, uid: u32) -> Result<()> {
    let dir = rustix::fs::fstat(directory)?;
    ensure!(
        dir.st_uid == uid && dir.st_mode & 0o022 == 0,
        "transcript directory must be owner-controlled"
    );
    Ok(())
}

/// Match the opened inode and reject a same-size modification during the read.
fn same_file(initial: &Metadata, current: &Metadata) -> bool {
    initial.dev() == current.dev()
        && initial.ino() == current.ino()
        && (current.len() > initial.len()
            || (
                initial.mtime(),
                initial.mtime_nsec(),
                initial.ctime(),
                initial.ctime_nsec(),
            ) == (
                current.mtime(),
                current.mtime_nsec(),
                current.ctime(),
                current.ctime_nsec(),
            ))
}

/// Drain one physical line. An oversized line retains no bytes and consumes
/// its offset only when the terminating newline is present.
fn complete_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<Option<(u64, bool)>> {
    line.clear();
    let mut total = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(None);
        }
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let consumed = newline.map_or(buffer.len(), |index| index + 1);
        total += consumed as u64;
        if total <= MAX_LINE as u64 {
            line.extend_from_slice(&buffer[..consumed]);
        }
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(Some((total, total > MAX_LINE as u64)));
        }
    }
}

/// A native identifier can be used as exactly one transcript path component.
fn native_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Canonicalize the historical cwd before applying the project boundary.
fn inside_project(cwd: &Value, root: &Path) -> bool {
    cwd.as_str().is_some_and(|cwd| {
        let path = Path::new(cwd);
        path.is_absolute()
            && path
                .canonicalize()
                .is_ok_and(|resolved| resolved.is_dir() && resolved.starts_with(root))
    })
}

/// Require the project-specific Claude directory in addition to the verified
/// stream, row identity and absolute workspace prefix for historical records.
fn project_directory(relative: &Path, root: &Path) -> bool {
    let Some(name) = root.to_str() else {
        return false;
    };
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    matches!(relative.components().next(), Some(Component::Normal(first)) if first == slug.as_str())
}

/// Only recover messages under removed project-local scratch or worktree
/// paths. Never open content at the recorded cwd. Reject ambiguous paths,
/// symlinked ancestors and access failures even when a later part is absent.
fn removed_checkout(cwd: &Value, root: &Path) -> bool {
    let Some(name) = cwd.as_str() else {
        return false;
    };
    let Ok(relative) = Path::new(name).strip_prefix(root) else {
        return false;
    };
    if !matches!(relative.components().next(), Some(Component::Normal(first)) if first == "worktrees" || first == "tmp")
        || relative.components().count() < 2
        || name.chars().any(char::is_control)
        || name
            .split('/')
            .skip(1)
            .any(|s| matches!(s, "" | "." | ".."))
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let access = OFlags::RDONLY;
    let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(mut dir) = openat(CWD, root, flags, Mode::empty()) else {
        return false;
    };
    for part in relative {
        match openat(&dir, part, flags, Mode::empty()) {
            Ok(next) => dir = next,
            Err(rustix::io::Errno::NOENT) => return true,
            Err(_) => return false,
        }
    }
    false
}

/// Deserialize only routing metadata until project membership is established.
#[derive(Deserialize)]
struct RecordScope {
    #[serde(rename = "type", default)]
    kind: Value,
    #[serde(default)]
    timestamp: Value,
    #[serde(default)]
    payload: PayloadScope,
    #[serde(rename = "sessionId", default)]
    session: Value,
    #[serde(rename = "agentId", default)]
    agent: Value,
    #[serde(rename = "isSidechain", default)]
    sidechain: Value,
    #[serde(default)]
    cwd: Value,
}

/// Routing fields present on Codex headers, turn contexts, and lifecycle rows.
#[derive(Default, Deserialize)]
struct PayloadScope {
    #[serde(rename = "type", default)]
    kind: Value,
    #[serde(default)]
    id: Value,
    #[serde(default)]
    source: Value,
    #[serde(default)]
    cwd: Value,
}

/// State recovered from the rollout header and successive scope transitions.
#[derive(Default)]
struct CodexScope {
    anchored: bool,
    in_project: bool,
}

impl CodexScope {
    /// Apply scope metadata before admitting a response item.
    fn admits(
        &mut self,
        row: Option<&RecordScope>,
        root: &Path,
        session: &str,
        origin: &str,
    ) -> Result<bool> {
        if !self.anchored || row.is_some_and(|row| row.kind == "session_meta") {
            let header = row.context("missing Codex transcript identity")?;
            let payload = &header.payload;
            let parent = payload
                .source
                .pointer("/subagent/thread_spawn/parent_thread_id");
            ensure!(
                header.kind == "session_meta"
                    && payload.id == session
                    && match origin {
                        "primary" => payload.source.get("subagent").is_none(),
                        "native_child" =>
                            parent.and_then(Value::as_str).is_some_and(native_id)
                                && parent.and_then(Value::as_str) != Some(session),
                        _ => true,
                    },
                "Codex transcript identity mismatch"
            );
            self.anchored = true;
            self.in_project = inside_project(&payload.cwd, root);
            return Ok(false);
        }

        let Some(row) = row.filter(|row| row.kind.is_string()) else {
            self.in_project = false;
            return Ok(false);
        };
        let payload = &row.payload;
        if row.kind == "turn_context" {
            self.in_project = inside_project(&payload.cwd, root);
            return Ok(false);
        }
        if row.kind == "event_msg"
            && matches!(
                payload.kind.as_str(),
                Some("task_started" | "task_complete" | "turn_aborted")
            )
        {
            self.in_project = false;
            return Ok(false);
        }
        Ok(self.in_project
            && row.kind == "response_item"
            && (payload.cwd.is_null() || inside_project(&payload.cwd, root)))
    }
}

/// Bind Claude sidechains to the canonical native path and its parent session.
struct ClaudeStream<'a> {
    session: &'a str,
    child: Option<&'a str>,
}

impl<'a> ClaudeStream<'a> {
    /// Validate the native filename before reading any row.
    fn from_path(relative: &'a Path, session: &'a str, origin: &str) -> Result<Self> {
        let stem = relative.file_stem().and_then(|name| name.to_str());
        let Some(child) = stem.and_then(|name| name.strip_prefix("agent-")) else {
            ensure!(
                origin != "native_child"
                    && stem == Some(session)
                    && !relative
                        .components()
                        .any(|part| part.as_os_str() == "subagents"),
                "Claude transcript identity mismatch"
            );
            return Ok(Self {
                session,
                child: None,
            });
        };
        let parent = relative
            .parent()
            .context("missing Claude child directory")?;
        ensure!(
            origin != "primary"
                && child == session
                && parent.file_name().is_some_and(|name| name == "subagents"),
            "Claude child transcript identity mismatch"
        );
        let session = parent
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .filter(|id| native_id(id))
            .context("invalid Claude parent identity")?;
        Ok(Self {
            session,
            child: Some(child),
        })
    }

    /// Check explicit row identity and cwd before calling the native parser.
    fn admits(&self, row: &RecordScope, root: &Path, historical: bool) -> bool {
        row.session == self.session
            && match self.child {
                Some(child) => row.sidechain == true && (row.agent.is_null() || row.agent == child),
                None => (row.sidechain.is_null() || row.sidechain == false) && row.agent.is_null(),
            }
            && (inside_project(&row.cwd, root) || (historical && removed_checkout(&row.cwd, root)))
    }
}

/// Hash only source coordinates so a raw message never contributes to its ID.
fn event_id(host: &str, session: &str, offset: u64) -> String {
    let digest = Sha256::digest(format!("native:{host}:{session}:{offset}").as_bytes());
    format!("{digest:x}")
}

/// Omit additional control envelopes and Bridge deliveries rendered as user prose.
fn injected(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "<bridge",
        "</bridge",
        "[bridge]",
        "[bridge notice:",
        "[agent-written, not the owner:",
        "project memory brief",
        "<system-reminder",
        "<environment_context",
        "<user_instructions",
        "<developer_instructions",
        "## sandbox facts",
    ]
    .iter()
    .any(|marker| text.contains(marker))
        || text.split('<').skip(1).any(|tag| {
            tag.split_once('>').is_some_and(|(header, _)| {
                header.contains(" event=\"")
                    && header.contains(" kind=\"")
                    && header.contains(" source=\"")
            })
        })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::symlink;

    use serde_json::json;

    use super::*;

    #[test]
    fn deleted_claude_checkout_requires_project_local_unambiguous_history() -> Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path().canonicalize()?;
        let work = root.join("worktrees");
        fs::create_dir(&work)?;
        let slug = root
            .to_string_lossy()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        assert!(project_directory(
            &Path::new(&slug).join("session.jsonl"),
            &root
        ));
        assert!(!project_directory(Path::new("other/session.jsonl"), &root));
        assert!(removed_checkout(&json!(work.join("gone/subdir")), &root));
        assert!(removed_checkout(&json!(root.join("tmp/gone")), &root));
        symlink("/", work.join("link"))?;
        for path in [
            "worktrees/link/missing",
            "worktrees/gone/../../outside",
            "worktrees/./gone",
            "other/gone",
            "worktrees",
            "tmp//bad",
        ] {
            assert!(!removed_checkout(&json!(root.join(path)), &root), "{path}");
        }
        assert!(!removed_checkout(&json!("/foreign/tmp/gone"), &root));
        Ok(())
    }

    /// Use synthetic sibling project roots and a private transcript directory.
    fn paths() -> Result<(tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)> {
        let temp = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()?;
        let base = temp.path().canonicalize()?;
        let project = base.join("project");
        let archive = base.join("archive");
        fs::create_dir(&project)?;
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&archive)?;
        Ok((temp, project, archive))
    }

    /// Build a physical line from a synthetic native record.
    fn line(row: Value) -> String {
        format!("{row}\n")
    }

    /// Replay scope changes before the cursor and retry an incomplete tail.
    #[test]
    fn codex_collects_complete_rows_in_the_active_project() -> Result<()> {
        let (temp, project, archive) = paths()?;
        let file = archive.join("rollout.jsonl");
        let context = |cwd: &Path| line(json!({"type":"turn_context","payload":{"cwd":cwd}}));
        let message = |text| {
            line(json!({
                "type":"response_item","timestamp":"1970-01-01T01:00:00.123+01:00",
                "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}
            }))
        };
        let committed = [
            line(json!({"type":"session_meta","payload":{"id":"session","cwd":project}})),
            message("first"),
            message("prefix\n<bridge-batch count=\"1\">foreign bridge</bridge-batch>"),
            context(&temp.path().join("archive")),
        ]
        .concat();
        let outside = message("foreign project");
        let back = context(&project);
        let tail = message("second");
        let complete = [&committed, &outside, &back]
            .into_iter()
            .map(String::as_str)
            .collect::<String>();
        fs::write(&file, format!("{complete}{}", tail.trim_end()))?;
        fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;

        let (first, next, skipped) =
            collect(&project, &archive, &file, "codex", "session", "primary", 0)?;
        assert_eq!(next, i64::try_from(complete.len())?);
        assert_eq!(skipped, 5);
        assert_eq!(first.len(), 1);
        assert_eq!(
            (&*first[0].text, &*first[0].actor, first[0].at),
            ("first", "unknown", 123)
        );
        assert!(collect(&project, &archive, &file, "codex", "wrong", "primary", 0).is_err());
        assert!(collect(&project, &archive, &file, "codex", "session", "primary", 1).is_err());

        OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b"\n")?;
        let (second, end, skipped) = collect(
            &project,
            &archive,
            &file,
            "codex",
            "session",
            "primary",
            i64::try_from(committed.len())?,
        )?;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].text, "second");
        assert_eq!(end, next + i64::try_from(tail.len())?);
        assert_eq!(skipped, 2);
        let (replay, _, _) = collect(
            &project, &archive, &file, "codex", "session", "primary", next,
        )?;
        assert_eq!(replay, second);
        assert_ne!(first[0].id, second[0].id);
        fs::write(&file, &committed)?;
        fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        assert!(
            collect(
                &project, &archive, &file, "codex", "session", "primary", end
            )
            .is_err()
        );
        Ok(())
    }

    /// Require Claude identity on each row and refuse symlinked child paths.
    #[test]
    fn claude_binds_native_children_and_skips_unusable_records() -> Result<()> {
        let (_temp, project, archive) = paths()?;
        let subagents = archive.join("parent/subagents");
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&subagents)?;
        let file = subagents.join("agent-child.jsonl");
        let message = |session, agent, cwd: &Path, text| {
            line(json!({
                "type":"user","sessionId":session,"agentId":agent,"isSidechain":true,
                "cwd":cwd,"timestamp":"1970-01-01T00:00:00Z",
                "message":{"role":"user","content":text}
            }))
        };
        let valid = message("parent", "child", &project, "visible");
        let body = [
            message("other", "child", &project, "foreign session"),
            message("parent", "other", &project, "foreign child"),
            message("parent", "child", &archive, "foreign cwd"),
            message(
                "parent",
                "child",
                &project,
                "[Agent-written, not the owner: not an approval]\nforeign",
            ),
            "x".repeat(MAX_LINE + 1) + "\n",
            "{malformed}\n".to_owned(),
            valid.clone(),
        ]
        .concat();
        fs::write(&file, &body)?;
        fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let (first, checkpoint, omitted) = collect(
            &project,
            &archive,
            &file,
            "claude",
            "child",
            "native_child",
            0,
        )?;
        assert!(first.is_empty());
        assert_eq!(omitted, 5);
        let (events, end, skipped) = collect(
            &project,
            &archive,
            &file,
            "claude",
            "child",
            "native_child",
            checkpoint,
        )?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "visible");
        assert_eq!(events[0].actor, "unknown");
        assert_eq!(events[0].session, "child");
        assert_eq!(end, i64::try_from(body.len())?);
        assert_eq!(skipped + omitted, 6);
        let resumed = collect(
            &project,
            &archive,
            &file,
            "claude",
            "child",
            "native_child",
            end - i64::try_from(valid.len())?,
        )?;
        assert_eq!(resumed, (events, end, 0));
        assert!(collect(&project, &archive, &file, "claude", "child", "primary", 0).is_err());

        let outside = archive.join("linked");
        symlink(archive.join("parent"), &outside)?;
        let linked = outside.join("subagents/agent-child.jsonl");
        assert!(
            collect(
                &project,
                &archive,
                &linked,
                "claude",
                "child",
                "native_child",
                0
            )
            .is_err()
        );
        Ok(())
    }

    /// A user row with an inline image beyond 1 MiB keeps its text but not the bytes;
    /// a line past the 16 MiB bound is skipped and still advances the checkpoint.
    #[test]
    fn large_screenshot_rows_keep_only_authored_text() -> Result<()> {
        let (_temp, project, archive) = paths()?;
        let marker = "IMAGEBYTES";
        let image = marker.repeat(MAX_LINE / 4 / marker.len());
        let codex = |content: Value| {
            line(json!({
                "type":"response_item","timestamp":"1970-01-01T00:00:00Z",
                "payload":{"type":"message","role":"user","content":content}
            }))
        };
        let claude = line(json!({
            "type":"user","sessionId":"s","cwd":project,"timestamp":"1970-01-01T00:00:00Z",
            "message":{"role":"user","content":[
                {"type":"image","source":{"type":"base64","data":image}},
                {"type":"text","text":"claude request"}]}
        }));
        let big = codex(json!([
            {"type":"input_image","image_url":format!("data:image/png;base64,{image}")},
            {"type":"input_text","text":"codex request"}
        ]));
        assert!(big.len() > 1024 * 1024 && claude.len() > 1024 * 1024);
        let too_large = codex(json!([{"type":"input_image","image_url":"x".repeat(MAX_LINE)}]));
        assert!(too_large.len() > MAX_LINE);
        let meta = line(json!({"type":"session_meta","payload":{"id":"s","cwd":project}}));

        let file = archive.join("rollout.jsonl");
        let body = [meta, big, too_large].concat();
        fs::write(&file, &body)?;
        fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        // Each batch stops once it has consumed 1 MiB, so resume until the end.
        let (mut events, mut end, mut skipped) = (Vec::new(), 0, 0);
        while end < i64::try_from(body.len())? {
            let (found, next, omitted) =
                collect(&project, &archive, &file, "codex", "s", "primary", end)?;
            events.extend(found);
            (end, skipped) = (next, skipped + omitted);
        }
        assert_eq!(end, i64::try_from(body.len())?);
        assert_eq!((events.len(), skipped), (1, 2));
        assert_eq!(events[0].text, "codex request");

        let child = archive.join("s.jsonl");
        fs::write(&child, &claude)?;
        fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let (events, end, skipped) =
            collect(&project, &archive, &child, "claude", "s", "primary", 0)?;
        assert_eq!((end, skipped), (i64::try_from(claude.len())?, 0));
        assert_eq!(events[0].text, "claude request");
        assert!(!events[0].text.contains(marker));
        Ok(())
    }
}
