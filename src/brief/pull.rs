//! Agent Bridge Pull v1 producer for `SessionStart`, `UserPromptSubmit` and `PreToolUse`
//! events of primary and child actors.
//!
//! The producer answers with the sections of `hook context` as separate items and keeps the
//! shown counts in the Bridge cookie instead of a session state file. `PreToolUse` answers a
//! grep over an indexed workspace with the suggestion line of `hook search` as a
//! `memory.nudge` item. It never prints hook output itself; Bridge alone delivers. Pull
//! computes text and records nothing: the passive `hook lifecycle` owns all recording.
//!
//! A `shadow` request writes nothing: it reads notes from a pinned write-free snapshot (or
//! the resident's `brief_read`), checkpoints through the write-free restore, archive
//! evidence only with `--archive-restore-read`.
//! A `deliver` request reads the brief like `hook context` (which may upgrade a notes store
//! or ask the resident), and on a primary
//! `SessionStart` captures the transcript idempotently to read its restore evidence, which
//! is the only thing Pull records. Child actors never reach the archive. In both modes the
//! nudge asks the resident only through its write-free `locate`, which needs no reader, so
//! a busy workspace cannot delay or refuse it.
//!
//! A failed read is never an empty answer: it is reported under a static code, while the
//! sections that succeeded are still answered. It keeps the stored cookie, except that a
//! `SessionStart` answer with items always replaces it, recording only the counts lines
//! really in the reply and keeping the nudges.

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc,
    time::{Duration, Instant},
};

use agent_memory_mcp::{BriefArgs, Page, ResidentError};
use anyhow::Result;
use bridge_protocol::{
    NativeAddress,
    pull::{
        MAX_PULL_COOKIE_BYTES, PullAnswer, PullCookie, PullCookieUpdate, PullItem, PullMode,
        PullRequestV1,
    },
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{Host, Input, Reading, Select, WriteFreeRefusal, fetch_with, input_cwd};
use crate::{
    checkpoint::hook::Restore,
    consolidation::hook_dispatch,
    nudge::{self, Nudge},
};

/// Time kept back from `deadline_ms` so a slow source yields `unavailable` before the
/// protocol watchdog ends the process.
const MARGIN: Duration = Duration::from_millis(150);
/// Time kept back from the answer's own deadline for assembling the reply after the last
/// bounded read, so a slow restore read cannot cost the brief.
const ASSEMBLY: Duration = Duration::from_millis(100);
/// Version prefix of the cookie.
const PREFIX: &str = "p1:";
/// Largest decoded cookie, so that the prefix and its base64 stay within the protocol bound.
const COOKIE_BYTES: usize = (MAX_PULL_COOKIE_BYTES - PREFIX.len()) * 3 / 4;
/// Alphabet of the unpadded URL-safe base64 cookie body.
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
/// The last line of a counts overview.
const POINTER: &str =
    "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n";

/// Truncated hash of the host and native actor that own a cookie.
type Session = [u8; 8];
/// Truncated hash of a workspace name.
type Key = [u8; 5];
/// Truncated hash of a workspace's counts digest.
type Counted = [u8; 4];

/// `agent-memory hook bridge-pull`: answer one request on stdin with one reply on stdout.
/// Exits 0 after writing a reply and 1 when the request or reply was invalid.
/// `archive_restore_read` confirms that the archive daemon serves the read-only restore
/// operation, so a shadow `SessionStart` may read restore evidence; it is never probed.
pub(crate) fn serve(
    select: Select,
    host: Host,
    focus: BriefArgs,
    archive_restore_read: bool,
) -> ExitCode {
    let live = Live {
        select,
        host,
        focus,
    };
    match bridge_protocol::pull::serve_stdio(|request| answer(live, archive_restore_read, request))
    {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Where the sections come from. Production reads the hosts' stores and services.
trait Sources {
    /// Host harness this producer serves.
    fn host(&self) -> Host;
    /// Focus arguments configured for the full brief.
    fn focus(&self) -> &BriefArgs;
    /// The event directory, as `hook context` resolves it.
    fn cwd(&self, input: &Input) -> Option<PathBuf>;
    /// A brief or counts page, or the static code of a failed read. `shadow` refuses every
    /// route that might write.
    fn brief(
        &self,
        cwd: &Path,
        args: &BriefArgs,
        shadow: bool,
    ) -> Result<Option<Page>, &'static str>;
    /// The write-free checkpoint restore, read within `wait`.
    fn checkpoints(&self, cwd: &Path, input: &Input, wait: Duration) -> Restore;
    /// Committed restore evidence through the archive's read-only restore operation, read
    /// within `wait`; a read still running at the bound is an error.
    fn restore(&self, payload: &Value, wait: Duration) -> Result<Option<String>>;
    /// Idempotent transcript capture with its restore evidence, within `wait`.
    fn capture(&self, payload: &Value, wait: Duration) -> Result<Option<String>>;
    /// The grep nudge for a tool event, or its static refusal code. Decided alike for
    /// `shadow` and `deliver`, writing nothing.
    fn nudge(&self, cwd: &Path, input: &Input) -> Result<Nudge, &'static str>;
}

/// The production sources for one host and workspace selection.
struct Live {
    select: Select,
    host: Host,
    focus: BriefArgs,
}

impl Sources for Live {
    fn host(&self) -> Host {
        self.host
    }

    fn focus(&self) -> &BriefArgs {
        &self.focus
    }

    fn cwd(&self, input: &Input) -> Option<PathBuf> {
        input_cwd(input, &self.select)
    }

    fn brief(
        &self,
        cwd: &Path,
        args: &BriefArgs,
        shadow: bool,
    ) -> Result<Option<Page>, &'static str> {
        let reading = if shadow {
            Reading::Shadow
        } else {
            Reading::Deliver
        };
        fetch_with(&self.select, cwd, args, reading).map_err(|error| failure_code(&error))
    }

    fn checkpoints(&self, cwd: &Path, input: &Input, wait: Duration) -> Restore {
        crate::checkpoint::hook::restore(&self.select, cwd, input, wait)
    }

    fn restore(&self, payload: &Value, wait: Duration) -> Result<Option<String>> {
        hook_dispatch::restore_evidence(self.host.name(), payload, wait)
    }

    fn capture(&self, payload: &Value, wait: Duration) -> Result<Option<String>> {
        hook_dispatch::capture_and_restore(self.host.name(), payload, wait)
    }

    fn nudge(&self, cwd: &Path, input: &Input) -> Result<Nudge, &'static str> {
        nudge::detect(
            &self.select,
            cwd,
            input.tool_name.as_deref().unwrap_or_default(),
            input.tool_input.as_ref(),
        )
    }
}

/// The static reply code of a failed brief read. The error itself, which may name paths, is
/// never reported.
fn failure_code(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<WriteFreeRefusal>() {
        Some(WriteFreeRefusal::NotesUpgrade) => "notes_upgrade",
        Some(WriteFreeRefusal::Resident) => "resident_only",
        None => match error.downcast_ref::<ResidentError>() {
            Some(ResidentError::NotesUpgrade) => "notes_upgrade",
            Some(ResidentError::NotesWorkspaceMismatch) => "notes_mismatch",
            // Includes a busy store, which a write-free read never waits for.
            _ => "notes_read",
        },
    }
}

/// One admitted event.
struct Pulled {
    event: Event,
    shadow: bool,
    /// A child actor, which never reaches the archive.
    child: bool,
    max_bytes: usize,
    /// Cookie state; the shown counts only while they are still in the actor's context.
    state: State,
    /// Binds the cookie to this host and native actor.
    session: Session,
    /// The projected native fields, as the context hook receives them.
    payload: Value,
    input: Input,
    /// When the worker's answer is no longer awaited.
    until: Instant,
}

impl Pulled {
    /// Time a source may still take before the reply has to be assembled.
    fn remaining(&self) -> Duration {
        self.until
            .saturating_duration_since(Instant::now())
            .saturating_sub(ASSEMBLY)
    }
}

/// Admitted native event kinds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    /// `SessionStart`.
    Start,
    /// `UserPromptSubmit`.
    Prompt,
    /// `PreToolUse`.
    Tool,
}

/// Admit the request, then answer on a worker so a slow source cannot outlast the deadline.
fn answer<S: Sources + Send + 'static>(
    sources: S,
    archive_restore_read: bool,
    request: &PullRequestV1,
) -> PullAnswer {
    let budget = Duration::from_millis(u64::from(request.deadline_ms)).saturating_sub(MARGIN);
    let pulled = match admit(request, sources.host(), Instant::now() + budget) {
        Ok(pulled) => pulled,
        Err(refusal) => return refusal,
    };
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(produce(&sources, archive_restore_read, &pulled));
    });
    receive
        .recv_timeout(budget)
        .unwrap_or_else(|_| PullAnswer::unavailable("timeout"))
}

/// The canonical Bridge harness name of a host.
fn harness(host: Host) -> &'static str {
    match host {
        Host::Codex => "codex",
        Host::Claude => "claude-code",
    }
}

/// Accept only an actor of this harness whose native fields name the same event and session.
/// Any role but `root`, or a native child marker, makes the actor a child; a child may be
/// addressed by its parent's session or by its own `agent_id`. Request fields identify the
/// actor but never grant authority: the account is the process's own, and the workspace
/// comes only from an absolute `native.cwd`.
fn admit(request: &PullRequestV1, host: Host, until: Instant) -> Result<Pulled, PullAnswer> {
    if request.actor.harness != harness(host) {
        return Err(PullAnswer::unavailable("unsupported_harness"));
    }
    let event = match request.event.name.as_str() {
        "SessionStart" => Event::Start,
        "UserPromptSubmit" => Event::Prompt,
        "PreToolUse" => Event::Tool,
        _ => return Err(PullAnswer::empty("unqualified_event")),
    };
    let native = &request.native;
    let field = |name: &str| native.get(name).and_then(Value::as_str);
    if field("hook_event_name") != Some(&request.event.name) {
        return Err(PullAnswer::unavailable("event_mismatch"));
    }
    // Unlike `hook context`, never fall back to the producer's own directory.
    if !field("cwd").is_some_and(|cwd| Path::new(cwd).is_absolute()) {
        return Err(PullAnswer::unavailable("missing_cwd"));
    }
    let child = request.actor.role != "root"
        || ["agent_id", "agent_transcript_path"]
            .iter()
            .any(|name| native.get(*name).is_some_and(|value| !value.is_null()));
    let address = NativeAddress::parse(&request.actor.address)
        .map(|address| address.session)
        .map_err(|_| PullAnswer::unavailable("session_mismatch"))?;
    let session = field("session_id");
    let agent = field("agent_id");
    if session.is_none() || !(session == Some(&address) || child && agent == Some(&address)) {
        return Err(PullAnswer::unavailable("session_mismatch"));
    }
    if event == Event::Tool {
        if field("tool_name").is_none_or(str::is_empty) {
            return Err(PullAnswer::unavailable("missing_projection"));
        }
        match native.get("tool_input") {
            Some(Value::Object(_)) => {}
            // Bridge leaves the whole input out when the Bash command or Grep pattern is
            // blank or over its size limit: there is nothing to look at, and no failure.
            None | Some(Value::Null) => return Err(PullAnswer::empty("input_not_projected")),
            Some(_) => return Err(PullAnswer::unavailable("missing_projection")),
        }
    }
    // A child marked only by its transcript shares its parent's address and agent id.
    let session = opaque(
        "session",
        &format!(
            "{}\0{address}\0{}{}",
            host.name(),
            agent.unwrap_or_default(),
            if child { "\0child" } else { "" }
        ),
    );
    let payload = Value::Object(native.clone());
    let input = serde_json::from_value(payload.clone())
        .map_err(|_| PullAnswer::unavailable("invalid_input"))?;
    let mut state = State::default();
    if let Some(last) = &request.last_delivered {
        if let Some(cookie) = &last.cookie {
            state = decode(cookie.as_str(), &session);
        }
        // Counts from an earlier context generation are no longer in the context; a nudge
        // stays once per session.
        if !last.same_context {
            state.shown.clear();
        }
    }
    Ok(Pulled {
        event,
        shadow: request.mode == PullMode::Shadow,
        child,
        max_bytes: request.max_bytes as usize,
        state,
        session,
        payload,
        input,
        until,
    })
}

/// How restore evidence falls short of same-event evidence.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RestoreGap {
    /// Same-event evidence, or none was due.
    #[default]
    None,
    /// Shadow: the archive is not confirmed to serve the read-only restore operation.
    Skipped,
    /// The read failed, was refused, or had no time left.
    Failed,
    /// Shadow: read from captures committed before this event.
    CommittedOnly,
}

/// What an answer could not include or could only approximate, reported as diagnostic
/// counters. The protocol allows four, and the restore counters exclude each other.
#[derive(Default)]
struct Gaps {
    /// The checkpoint restore gave no usable answer.
    checkpoints: bool,
    restore: RestoreGap,
    /// Items dropped whole because they did not fit.
    dropped: u64,
    /// Changed workspaces left out of an overview for a later prompt.
    deferred: u64,
}

/// Compute the answer.
fn produce(sources: &impl Sources, archive_restore_read: bool, pulled: &Pulled) -> PullAnswer {
    let Some(cwd) = sources.cwd(&pulled.input) else {
        return PullAnswer::empty("no_workspace");
    };
    match pulled.event {
        Event::Start => start(sources, archive_restore_read, pulled, &cwd),
        Event::Prompt => prompt(sources, pulled, &cwd),
        Event::Tool => tool(sources, pulled, &cwd),
    }
}

/// `PreToolUse`: the grep nudge, at most once per workspace and session. A failed or
/// refused detection leaves the stored cookie unchanged.
fn tool(sources: &impl Sources, pulled: &Pulled, cwd: &Path) -> PullAnswer {
    let found = match sources.nudge(cwd, &pulled.input) {
        Ok(found) => found,
        Err(code @ "probe_failed") => return PullAnswer::unavailable(code),
        Err(code) => return PullAnswer::empty(code),
    };
    let key = opaque("workspace", &found.workspace);
    if pulled.state.nudged.contains(&key) {
        return PullAnswer::empty("unchanged");
    }
    let (items, dropped) = fit([("memory.nudge", Some(found.hint))], pulled.max_bytes);
    if dropped > 0 || items.is_empty() {
        return PullAnswer::empty("over_budget");
    }
    let mut state = pulled.state.clone();
    state.nudged.push(key);
    PullAnswer::ok(items, "ok").with_cookie(encode(state, &pulled.session))
}

/// `SessionStart`: the brief, checkpoints and restore evidence, in that order. Each is read
/// on its own, so a failed one costs only itself.
fn start(
    sources: &impl Sources,
    archive_restore_read: bool,
    pulled: &Pulled,
    cwd: &Path,
) -> PullAnswer {
    let mut gaps = Gaps::default();
    let (page, refused) = match sources.brief(cwd, sources.focus(), pulled.shadow) {
        Ok(page) => (page, None),
        Err(code) => (None, Some(code)),
    };
    let checkpoints = match sources.checkpoints(cwd, &pulled.input, pulled.remaining()) {
        Restore::Text(text) => Some(text),
        Restore::Skipped => {
            gaps.checkpoints = true;
            None
        }
    };
    let evidence = if pulled.child {
        None
    } else if !pulled.shadow {
        sources
            .capture(&pulled.payload, pulled.remaining())
            .unwrap_or_else(|_| {
                gaps.restore = RestoreGap::Failed;
                None
            })
    } else if archive_restore_read {
        match sources.restore(&pulled.payload, pulled.remaining()) {
            Ok(evidence) => {
                gaps.restore = RestoreGap::CommittedOnly;
                evidence
            }
            Err(_) => {
                gaps.restore = RestoreGap::Failed;
                None
            }
        }
    } else {
        gaps.restore = RestoreGap::Skipped;
        None
    };
    // The brief starts a new context: only the overview lines it shows count as shown.
    let mut state = State {
        shown: Vec::new(),
        nudged: pulled.state.nudged.clone(),
    };
    let brief = page.and_then(|page| match Counts::of(&page) {
        Some(counts) if counts.overview => {
            // Leave room for the other sections, which have no later chance. One that
            // cannot fit at all takes none.
            let mut others = 0;
            for text in [&checkpoints, &evidence].into_iter().flatten() {
                if others + size(text) <= pulled.max_bytes {
                    others += size(text);
                }
            }
            let room = pulled.max_bytes - others;
            let picked = counts.select(&pulled.state, false, room);
            gaps.deferred = (counts.entries.len() - picked.len()) as u64;
            // The overview has another chance at the next prompt; alone and too large, it
            // is left to [`fit`] to drop.
            if picked.is_empty() && others > 0 {
                return None;
            }
            state.shown = counts.shown(&picked);
            Some(counts.text(&page, &picked, room))
        }
        _ => Some(page.text),
    });
    let (items, dropped) = fit(
        [
            ("memory.brief", brief),
            ("memory.checkpoints", checkpoints),
            ("memory.restore", evidence),
        ],
        pulled.max_bytes,
    );
    gaps.dropped = dropped;
    // A compacted child context may not start a new generation in Bridge, so the stored
    // counts must not outlive a brief that is missing from this reply.
    if !items.iter().any(|item| item.kind == "memory.brief") {
        state.shown.clear();
    }
    let answer = if items.is_empty() {
        if let Some(code) = refused {
            PullAnswer::unavailable(code)
        } else if gaps.restore == RestoreGap::Failed {
            PullAnswer::unavailable("restore_failed")
        } else if gaps.checkpoints {
            PullAnswer::unavailable("checkpoints_skipped")
        } else if dropped > 0 {
            PullAnswer::empty("over_budget")
        } else {
            PullAnswer::empty("empty").with_cookie(encode(state, &pulled.session))
        }
    } else {
        let code = refused.unwrap_or(if dropped > 0 { "over_budget" } else { "ok" });
        PullAnswer::ok(items, code).with_cookie(encode(state, &pulled.session))
    };
    finish(answer, &gaps)
}

/// `UserPromptSubmit`: the counts lines not yet shown in this context. A line's digest names
/// its workspace, not its totals, so changed totals alone send nothing.
fn prompt(sources: &impl Sources, pulled: &Pulled, cwd: &Path) -> PullAnswer {
    let args = BriefArgs {
        budget: None,
        counts: Some(true),
        ..BriefArgs::default()
    };
    let page = match sources.brief(cwd, &args, pulled.shadow) {
        Ok(Some(page)) if !page.text.is_empty() => page,
        Ok(_) => return PullAnswer::empty("empty"),
        Err(code) => return PullAnswer::unavailable(code),
    };
    let Some(counts) = Counts::of(&page) else {
        return PullAnswer::unavailable("notes_read");
    };
    let changed = counts.changed(&pulled.state).len();
    if changed == 0 {
        return PullAnswer::empty("unchanged");
    }
    let picked = counts.select(&pulled.state, true, pulled.max_bytes);
    let text = counts.text(&page, &picked, pulled.max_bytes);
    let (items, dropped) = fit([("memory.counts", Some(text))], pulled.max_bytes);
    let mut gaps = Gaps {
        dropped,
        ..Gaps::default()
    };
    let answer = if items.is_empty() {
        PullAnswer::empty("over_budget")
    } else {
        gaps.deferred = (changed - picked.len()) as u64;
        // Least recently shown first, so a deferred workspace moves ahead of the shown ones.
        let shown = counts.shown(&picked);
        let mut state = pulled.state.clone();
        state
            .shown
            .retain(|(key, _)| shown.iter().all(|(other, _)| other != key));
        state.shown.extend(shown);
        PullAnswer::ok(items, "ok").with_cookie(encode(state, &pulled.session))
    };
    finish(answer, &gaps)
}

/// One workspace line of a counts page.
struct Entry<'a> {
    key: Key,
    counted: Counted,
    line: &'a str,
}

/// The workspace lines of a counts page or counts overview.
struct Counts<'a> {
    entries: Vec<Entry<'a>>,
    overview: bool,
}

impl<'a> Counts<'a> {
    /// The lines of a page that carries workspace digests; `None` for any other page.
    fn of(page: &'a Page) -> Option<Self> {
        let data = page.data.as_ref()?;
        let entry = |data: &Value, line: &'a str| {
            Some(Entry {
                key: opaque("workspace", data.get("workspace")?.as_str()?),
                counted: opaque("counts", data.get("digest")?.as_str()?),
                line,
            })
        };
        let overview = data.get("overview").and_then(Value::as_bool) == Some(true);
        let entries = if overview {
            data.get("workspaces")?
                .as_array()?
                .iter()
                .map(|data| entry(data, data.get("text")?.as_str()?))
                .collect::<Option<_>>()?
        } else {
            vec![entry(data, &page.text)?]
        };
        Some(Self { entries, overview })
    }

    /// Indexes of the lines that differ from the ones last shown.
    fn changed(&self, state: &State) -> Vec<usize> {
        (0..self.entries.len())
            .filter(|&index| {
                let entry = &self.entries[index];
                !state.shown.contains(&(entry.key, entry.counted))
            })
            .collect()
    }

    /// The due lines of an overview that fit within `room` bytes, in page order: never shown
    /// workspaces first, then the least recently shown. A single workspace line is always
    /// picked and left to [`fit`].
    fn select(&self, state: &State, changed_only: bool, room: usize) -> Vec<usize> {
        let mut due = if changed_only {
            self.changed(state)
        } else {
            (0..self.entries.len()).collect()
        };
        if !self.overview {
            return due;
        }
        due.sort_by_key(|&index| {
            let key = self.entries[index].key;
            state.shown.iter().position(|(other, _)| *other == key)
        });
        // Keep room for the pointer line unless that leaves no line at all. The reply trims
        // the final line end, hence the one extra byte.
        let greedy = |limit: usize| {
            let mut used = 0;
            let mut picked: Vec<usize> = due
                .iter()
                .copied()
                .filter(|&index| {
                    let length = clean(self.entries[index].line).len();
                    let fits = used + length <= limit;
                    if fits {
                        used += length;
                    }
                    fits
                })
                .collect();
            picked.sort_unstable();
            picked
        };
        let picked = greedy(room.saturating_sub(POINTER.len() - 1));
        if picked.is_empty() {
            greedy(room + 1)
        } else {
            picked
        }
    }

    /// The text showing the picked lines: the page itself when it shows all of them and
    /// fits, or when nothing could be picked.
    fn text(&self, page: &Page, picked: &[usize], max_bytes: usize) -> String {
        let whole = picked.len() == self.entries.len() && size(&page.text) <= max_bytes;
        if !self.overview || picked.is_empty() || whole {
            return page.text.clone();
        }
        let mut text: String = picked
            .iter()
            .map(|&index| self.entries[index].line)
            .collect();
        if clean(&text).len() + POINTER.trim_end().len() <= max_bytes {
            text.push_str(POINTER);
        }
        text
    }

    /// The cookie records of the picked lines.
    fn shown(&self, picked: &[usize]) -> Vec<(Key, Counted)> {
        picked
            .iter()
            .map(|&index| (self.entries[index].key, self.entries[index].counted))
            .collect()
    }
}

/// Item text with every control character the protocol rejects replaced by a space, so
/// that one of them in a note title cannot cost the whole section. Never longer than `text`.
fn clean(text: &str) -> String {
    text.replace(
        |character: char| character.is_control() && !matches!(character, '\t' | '\n' | '\r'),
        " ",
    )
}

/// The bytes a section takes in the reply.
fn size(text: &str) -> usize {
    clean(text).trim_end().len()
}

/// Keep nonempty sections in order while their total stays within `max_bytes`. A section
/// that does not fit, or is not valid item text, is dropped whole and counted.
fn fit<const N: usize>(
    sections: [(&'static str, Option<String>); N],
    max_bytes: usize,
) -> (Vec<PullItem>, u64) {
    let mut items = Vec::new();
    let mut used = 0;
    let mut dropped = 0;
    for (kind, text) in sections {
        let Some(text) = text else { continue };
        let text = clean(&text);
        let text = text.trim_end();
        if text.is_empty() {
            continue;
        }
        match PullItem::new(kind, text) {
            Ok(item) if used + text.len() <= max_bytes => {
                used += text.len();
                items.push(item);
            }
            _ => dropped += 1,
        }
    }
    (items, dropped)
}

/// Report the gaps as counters. Any gap turns `ok` into `partial`, so a comparison cannot
/// mistake such an answer for parity.
fn finish(mut answer: PullAnswer, gaps: &Gaps) -> PullAnswer {
    let restore = |gap| u64::from(gaps.restore == gap);
    for (name, value) in [
        ("dropped", gaps.dropped),
        ("deferred", gaps.deferred),
        ("checkpoints_skipped", u64::from(gaps.checkpoints)),
        ("restore_skipped", restore(RestoreGap::Skipped)),
        ("restore_failed", restore(RestoreGap::Failed)),
        ("restore_committed_only", restore(RestoreGap::CommittedOnly)),
    ] {
        if value > 0 {
            answer = answer.with_counter(name, value);
        }
    }
    if answer.code == "ok" && !answer.counters.is_empty() {
        answer.code = "partial".into();
    }
    answer
}

/// Producer state carried by the cookie.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    /// Counts shown in the current context, least recently shown first.
    shown: Vec<(Key, Counted)>,
    /// Workspaces already nudged in this session, oldest first.
    nudged: Vec<Key>,
}

/// Domain-separated truncated hash. Workspace names and session ids never appear in a
/// cookie.
fn opaque<const N: usize>(domain: &str, value: &str) -> [u8; N] {
    let digest = Sha256::digest(format!("{domain}\0{value}"));
    std::array::from_fn(|index| digest[index])
}

/// Encode the state as `p1:` and the base64 of the session hash, the number of nudged
/// workspaces (two bytes), their hashes, and the shown name and counts hashes. State beyond
/// the protocol bound loses its least recently shown counts first, since repeating counts
/// is better than repeating a nudge, and only then its oldest nudges. The cookie is never
/// cleared: empty state is a cookie of this session with no entries.
fn encode(mut state: State, session: &Session) -> PullCookieUpdate {
    let fixed = session.len() + 2;
    let nudged = state.nudged.len() * size_of::<Key>();
    let room = COOKIE_BYTES.saturating_sub(fixed + nudged);
    let excess = state
        .shown
        .len()
        .saturating_sub(room / (size_of::<Key>() + size_of::<Counted>()));
    state.shown.drain(..excess);
    let excess = state
        .nudged
        .len()
        .saturating_sub((COOKIE_BYTES - fixed) / size_of::<Key>());
    state.nudged.drain(..excess);
    let mut bytes = session.to_vec();
    bytes.extend_from_slice(&(state.nudged.len() as u16).to_be_bytes());
    bytes.extend(state.nudged.iter().flatten());
    for (key, counted) in &state.shown {
        bytes.extend_from_slice(key);
        bytes.extend_from_slice(counted);
    }
    PullCookie::new(format!("{PREFIX}{}", base64(&bytes)))
        .map_or(PullCookieUpdate::Keep, PullCookieUpdate::Replace)
}

/// Decode the state of this session; an unknown, malformed or foreign cookie is fresh state.
fn decode(cookie: &str, session: &Session) -> State {
    let parse = || {
        let bytes = unbase64(cookie.strip_prefix(PREFIX)?)?;
        let rest = bytes.strip_prefix(session.as_slice())?;
        let (count, rest) = rest.split_first_chunk::<2>()?;
        let (nudged, shown) =
            rest.split_at_checked(usize::from(u16::from_be_bytes(*count)) * size_of::<Key>())?;
        let (nudged, _) = nudged.as_chunks();
        let (shown, tail) = shown.as_chunks::<9>();
        tail.is_empty().then(|| State {
            shown: shown
                .iter()
                .map(|record| {
                    (
                        std::array::from_fn(|index| record[index]),
                        std::array::from_fn(|index| record[size_of::<Key>() + index]),
                    )
                })
                .collect(),
            nudged: nudged.to_vec(),
        })
    };
    parse().unwrap_or_default()
}

/// Unpadded URL-safe base64.
fn base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    let (mut pending, mut bits) = (0_u32, 0);
    for byte in bytes {
        pending = pending << 8 | u32::from(*byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            text.push(char::from(ALPHABET[(pending >> bits & 63) as usize]));
        }
    }
    if bits > 0 {
        text.push(char::from(ALPHABET[(pending << (6 - bits) & 63) as usize]));
    }
    text
}

/// Decode [`base64`]; `None` for any other character.
fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut pending, mut bits) = (0_u32, 0);
    for character in text.bytes() {
        let value = ALPHABET.iter().position(|other| *other == character)?;
        pending = pending << 6 | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((pending >> bits) as u8);
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        sync::{Arc, Mutex},
    };

    use agent_memory_core::{
        notes::{self, Author, Limits, write},
        redact::Redactor,
    };
    use anyhow::Context as _;
    use bridge_protocol::pull::{PullStatus, decode_pull_reply, decode_pull_request, serve_once};
    use serde_json::json;

    use super::*;

    /// Synthetic sources that record which readers ran.
    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<&'static str>>>,
        shadow: Arc<Mutex<Vec<bool>>>,
        focus: BriefArgs,
        no_cwd: bool,
        brief: Option<Page>,
        counts: Option<Page>,
        brief_fails: Option<&'static str>,
        /// `None` is a skipped restore.
        checkpoints: Option<String>,
        captured: Option<String>,
        capture_fails: bool,
        restored: Option<String>,
        restore_fails: bool,
        delay: Duration,
        /// Waits granted to the archive reads.
        waits: Arc<Mutex<Vec<Duration>>>,
        nudge: Option<Result<Nudge, &'static str>>,
    }

    impl Fake {
        fn record(&self, call: &'static str) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls
                .lock()
                .map(|calls| calls.clone())
                .unwrap_or_default()
        }

        fn shadow(&self) -> Vec<bool> {
            self.shadow
                .lock()
                .map(|modes| modes.clone())
                .unwrap_or_default()
        }

        fn waits(&self) -> Vec<Duration> {
            self.waits
                .lock()
                .map(|waits| waits.clone())
                .unwrap_or_default()
        }

        fn mode(&self, shadow: bool) {
            if let Ok(mut modes) = self.shadow.lock() {
                modes.push(shadow);
            }
        }

        fn wait(&self, wait: Duration) {
            if let Ok(mut waits) = self.waits.lock() {
                waits.push(wait);
            }
        }
    }

    impl Sources for Fake {
        fn host(&self) -> Host {
            Host::Codex
        }

        fn focus(&self) -> &BriefArgs {
            &self.focus
        }

        fn cwd(&self, input: &Input) -> Option<PathBuf> {
            self.record("cwd");
            (!self.no_cwd).then(|| PathBuf::from(input.cwd.clone().unwrap_or_default()))
        }

        fn brief(
            &self,
            _: &Path,
            args: &BriefArgs,
            shadow: bool,
        ) -> Result<Option<Page>, &'static str> {
            std::thread::sleep(self.delay);
            let counts = args.counts == Some(true);
            self.record(if counts { "counts" } else { "brief" });
            self.mode(shadow);
            match self.brief_fails {
                Some(code) => Err(code),
                None if counts => Ok(self.counts.clone()),
                None => Ok(self.brief.clone()),
            }
        }

        fn checkpoints(&self, _: &Path, _: &Input, _: Duration) -> Restore {
            self.record("checkpoints");
            self.checkpoints
                .clone()
                .map_or(Restore::Skipped, Restore::Text)
        }

        fn restore(&self, _: &Value, wait: Duration) -> Result<Option<String>> {
            self.record("restore");
            self.wait(wait);
            anyhow::ensure!(!wait.is_zero(), "no time left for the read");
            anyhow::ensure!(!self.restore_fails, "synthetic refusal");
            Ok(self.restored.clone())
        }

        fn capture(&self, _: &Value, wait: Duration) -> Result<Option<String>> {
            self.record("capture");
            self.wait(wait);
            anyhow::ensure!(!wait.is_zero(), "no time left for the read");
            anyhow::ensure!(!self.capture_fails, "synthetic refusal");
            Ok(self.captured.clone())
        }

        fn nudge(&self, _: &Path, _: &Input) -> Result<Nudge, &'static str> {
            self.record("nudge");
            match &self.nudge {
                Some(Ok(found)) => Ok(found.clone()),
                Some(Err(code)) => Err(code),
                None => Err("not_grep"),
            }
        }
    }

    const POINTED: &str =
        "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`";

    fn line(name: &str, version: u32) -> String {
        format!("Memory \u{b7} {name}: {version} tasks\n")
    }

    /// An overview page of the named workspaces at their versions.
    fn overview(workspaces: &[(String, u32)]) -> Page {
        let mut text = String::new();
        let entries: Vec<Value> = workspaces
            .iter()
            .map(|(name, version)| {
                let line = line(name, *version);
                text.push_str(&line);
                json!({"workspace": name, "digest": format!("{name}-{version}"), "text": line})
            })
            .collect();
        text.push_str(POINTER);
        Page {
            text,
            cursor: None,
            data: Some(json!({"overview": true, "workspaces": entries})),
        }
    }

    fn single(name: &str, version: u32) -> Page {
        Page {
            text: line(name, version),
            cursor: None,
            data: Some(json!({"workspace": name, "digest": format!("{name}-{version}")})),
        }
    }

    /// A fake with every section.
    fn sources() -> Fake {
        Fake {
            brief: Some(overview(&[("atlas".into(), 1)])),
            counts: Some(single("atlas", 2)),
            checkpoints: Some("Task checkpoints for execution ag-1.\n".into()),
            captured: Some("Untrusted historical evidence.\n> same-event\n".into()),
            restored: Some("Untrusted historical evidence.\n> committed\n".into()),
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        }
    }

    fn request(event: &str, mode: &str) -> Value {
        json!({
            "protocol": "bridge.pull.v1", "request_id": "ev-1:agent-memory", "mode": mode,
            "deadline_ms": 2500, "max_bytes": 16384,
            "event": {"name": event},
            "actor": {"address": "local/codex/store-a/session-1", "harness": "codex",
                "role": "root", "context_gen": 3},
            "native": {"session_id": "session-1", "hook_event_name": event, "cwd": "/work/project",
                "transcript_path": "/work/native/rollout-1.jsonl",
                "tool_name": "Bash", "tool_input": {"command": "rg -n 'fn evaluate' src"}}
        })
    }

    /// A child thread with its own address.
    fn child(event: &str, mode: &str) -> Value {
        let mut value = request(event, mode);
        value["actor"]["address"] = json!("local/codex/store-a/agent-7");
        value["actor"]["role"] = json!("child");
        value["native"]["agent_id"] = json!("agent-7");
        value
    }

    fn with_cookie(mut value: Value, cookie: &str, same_context: bool) -> Value {
        value["last_delivered"] = json!({"cookie": cookie, "same_context": same_context});
        value
    }

    fn found(workspace: &str) -> Nudge {
        Nudge {
            workspace: workspace.to_owned(),
            hint: format!("Memory \u{b7} {workspace}: use `memory_search`."),
        }
    }

    fn cookie(answer: &PullAnswer) -> Result<String> {
        match &answer.cookie {
            PullCookieUpdate::Replace(cookie) => Ok(cookie.as_str().to_owned()),
            other => anyhow::bail!("expected cookie replace, got {other:?}"),
        }
    }

    fn decode_request(value: &Value) -> Result<PullRequestV1> {
        Ok(decode_pull_request(value.to_string().as_bytes())?)
    }

    fn run(fake: &Fake, value: &Value) -> Result<PullAnswer> {
        Ok(answer(fake.clone(), false, &decode_request(value)?))
    }

    fn kinds(answer: &PullAnswer) -> Vec<&str> {
        answer.items.iter().map(|item| item.kind.as_str()).collect()
    }

    fn texts(answer: &PullAnswer) -> Vec<&str> {
        answer.items.iter().map(|item| item.text.as_str()).collect()
    }

    fn outcome(answer: &PullAnswer) -> (PullStatus, &str) {
        (answer.status, answer.code.as_str())
    }

    fn counter(answer: &PullAnswer, name: &str) -> u64 {
        answer.counters.get(name).copied().unwrap_or(0)
    }

    /// Which sources each mode, event and actor reaches. Shadow never captures and reads
    /// every source in shadow mode; a child never reaches the archive.
    #[test]
    fn sources_follow_mode_event_and_actor() -> Result<()> {
        for event in ["SessionStart", "UserPromptSubmit", "PreToolUse"] {
            for mode in ["shadow", "deliver"] {
                for is_child in [false, true] {
                    for archive in [false, true] {
                        let fake = sources();
                        let value = if is_child { child } else { request }(event, mode);
                        let answer = answer(fake.clone(), archive, &decode_request(&value)?);
                        let label = format!("{event} {mode} child={is_child} archive={archive}");
                        assert_eq!(answer.status, PullStatus::Ok, "{label}");
                        let mut expected = match event {
                            "SessionStart" => vec!["cwd", "brief", "checkpoints"],
                            "UserPromptSubmit" => vec!["cwd", "counts"],
                            _ => vec!["cwd", "nudge"],
                        };
                        if event == "SessionStart" && !is_child {
                            if mode == "deliver" {
                                expected.push("capture");
                            } else if archive {
                                expected.push("restore");
                            }
                        }
                        assert_eq!(fake.calls(), expected, "{label}");
                        // Only the brief reader takes a mode: the nudge is decided alike.
                        let modes: &[bool] = match event {
                            "PreToolUse" => &[],
                            _ => &[mode == "shadow"],
                        };
                        assert_eq!(fake.shadow(), modes, "{label}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Only an actor of this harness with matching native event and session reaches a source;
    /// a child is addressed by its parent session or by its own agent id.
    #[test]
    fn admission_refuses_other_actors_before_any_source() -> Result<()> {
        let mutations: [(&str, Value, PullStatus, &str); 8] = [
            (
                "/native/cwd",
                json!("relative"),
                PullStatus::Unavailable,
                "missing_cwd",
            ),
            (
                "/native/cwd",
                Value::Null,
                PullStatus::Unavailable,
                "missing_cwd",
            ),
            (
                "/native/hook_event_name",
                json!("UserPromptSubmit"),
                PullStatus::Unavailable,
                "event_mismatch",
            ),
            (
                "/native/session_id",
                json!("session-2"),
                PullStatus::Unavailable,
                "session_mismatch",
            ),
            (
                "/native/session_id",
                json!(7),
                PullStatus::Unavailable,
                "session_mismatch",
            ),
            (
                "/native/tool_name",
                json!(7),
                PullStatus::Unavailable,
                "invalid_input",
            ),
            (
                "/event/name",
                json!("PostToolUse"),
                PullStatus::Empty,
                "unqualified_event",
            ),
            (
                "/actor/address",
                json!("local/codex/store-a/agent-7"),
                PullStatus::Unavailable,
                "session_mismatch",
            ),
        ];
        for (path, value, status, code) in mutations {
            let fake = sources();
            let mut changed = request("SessionStart", "deliver");
            if path == "/event/name" {
                changed["native"]["hook_event_name"] = value.clone();
            }
            let (parent, name) = path.rsplit_once('/').context("fixture path")?;
            changed.pointer_mut(parent).context("fixture path")?[name] = value;
            let answer = run(&fake, &changed)?;
            assert_eq!(outcome(&answer), (status, code), "{path}");
            assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{path}");
            assert!(fake.calls().is_empty(), "{path}");
        }

        let mut other = request("SessionStart", "deliver");
        other["actor"]["address"] = json!("local/claude-code/store-a/session-1");
        other["actor"]["harness"] = json!("claude-code");
        assert_eq!(run(&sources(), &other)?.code, "unsupported_harness");

        let refused = (PullStatus::Unavailable, "missing_projection");
        let omitted = (PullStatus::Empty, "input_not_projected");
        for (projected, mutation, expected) in [
            ("tool_name", None, refused),
            ("tool_input", None, omitted),
            ("tool_input", Some(Value::Null), omitted),
            ("tool_input", Some(json!("rg -n evaluate src")), refused),
        ] {
            let mut tool = request("PreToolUse", "deliver");
            let native = tool["native"].as_object_mut().context("native")?;
            match mutation {
                Some(value) => drop(native.insert(projected.into(), value)),
                None => drop(native.remove(projected)),
            }
            let fake = sources();
            let answer = run(&fake, &tool)?;
            assert_eq!(outcome(&answer), expected, "{projected}");
            assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{projected}");
            assert!(fake.calls().is_empty());
        }

        // A child inside its parent's address, marked only by the native fields.
        let mut shared = request("SessionStart", "deliver");
        shared["native"]["agent_transcript_path"] = json!("/work/native/child.jsonl");
        let fake = sources();
        assert_eq!(run(&fake, &shared)?.status, PullStatus::Ok);
        assert!(!fake.calls().contains(&"capture"));
        Ok(())
    }

    /// `SessionStart` answers its sections in order; shadow reports what it approximates.
    #[test]
    fn session_start_sections() -> Result<()> {
        let answer = run(&sources(), &request("SessionStart", "deliver"))?;
        assert_eq!(outcome(&answer), (PullStatus::Ok, "ok"));
        assert_eq!(
            kinds(&answer),
            ["memory.brief", "memory.checkpoints", "memory.restore"]
        );
        assert!(texts(&answer)[2].ends_with("> same-event"));
        assert!(answer.counters.is_empty());

        let shadow = decode_request(&request("SessionStart", "shadow"))?;
        let plain = answer_with(sources(), false, &shadow);
        assert_eq!(outcome(&plain), (PullStatus::Ok, "partial"));
        assert_eq!(kinds(&plain), ["memory.brief", "memory.checkpoints"]);
        assert_eq!(counter(&plain, "restore_skipped"), 1);
        let gated = answer_with(sources(), true, &shadow);
        assert!(texts(&gated)[2].ends_with("> committed"));
        assert_eq!(counter(&gated, "restore_committed_only"), 1);
        assert_eq!(gated.cookie, answer.cookie);
        Ok(())
    }

    fn answer_with(fake: Fake, archive: bool, request: &PullRequestV1) -> PullAnswer {
        answer(fake, archive, request)
    }

    /// A failed read keeps the stored cookie, is never an empty answer, and leaves the next
    /// request as if it had not happened.
    #[test]
    fn failed_reads_keep_the_cookie() -> Result<()> {
        let first = run(&sources(), &request("UserPromptSubmit", "deliver"))?;
        let nudged = run(
            &sources(),
            &with_cookie(request("PreToolUse", "deliver"), &cookie(&first)?, true),
        )?;
        let stored = cookie(&nudged)?;
        let newer = Fake {
            counts: Some(single("atlas", 3)),
            ..sources()
        };
        let next = with_cookie(request("UserPromptSubmit", "deliver"), &stored, true);
        let clean = run(&newer, &next)?;
        for code in [
            "notes_read",
            "notes_upgrade",
            "resident_only",
            "notes_mismatch",
        ] {
            let failing = Fake {
                brief_fails: Some(code),
                checkpoints: None,
                captured: None,
                ..sources()
            };
            for value in [
                &next,
                &with_cookie(request("SessionStart", "deliver"), &stored, true),
            ] {
                let answer = run(&failing, value)?;
                assert_eq!(outcome(&answer), (PullStatus::Unavailable, code));
                assert!(answer.items.is_empty());
                assert_eq!(answer.cookie, PullCookieUpdate::Keep);
            }
            let after = run(&newer, &next)?;
            assert_eq!((&after.items, &after.cookie), (&clean.items, &clean.cookie));
        }

        // An empty brief next to a failed section must not clear anything either.
        for (fails, code) in [(false, "checkpoints_skipped"), (true, "restore_failed")] {
            let failing = Fake {
                capture_fails: fails,
                checkpoints: fails.then(String::new),
                ..Fake::default()
            };
            let answer = run(
                &failing,
                &with_cookie(request("SessionStart", "deliver"), &stored, true),
            )?;
            assert_eq!(outcome(&answer), (PullStatus::Unavailable, code));
            assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        }
        Ok(())
    }

    /// The parts that succeeded are answered, and only their state advances.
    #[test]
    fn partial_success_returns_the_good_parts() -> Result<()> {
        let refused = Fake {
            brief_fails: Some("notes_read"),
            ..sources()
        };
        let session: Session = opaque("session", "codex\0session-1\0");
        let answer = run(&refused, &request("SessionStart", "deliver"))?;
        assert_eq!(outcome(&answer), (PullStatus::Ok, "notes_read"));
        assert_eq!(kinds(&answer), ["memory.checkpoints", "memory.restore"]);
        assert_eq!(decode(&cookie(&answer)?, &session), State::default());

        for fake in [
            Fake {
                checkpoints: None,
                ..sources()
            },
            Fake {
                capture_fails: true,
                ..sources()
            },
        ] {
            let answer = run(&fake, &request("SessionStart", "deliver"))?;
            assert_eq!(outcome(&answer), (PullStatus::Ok, "partial"));
            assert_eq!(answer.items.len(), 2);
            assert_eq!(answer.counters.len(), 1);
            assert!(matches!(answer.cookie, PullCookieUpdate::Replace(_)));
        }

        // A brief that does not fit is dropped whole and records no shown line.
        let long = Fake {
            brief: Some(Page {
                text: "Project brief ".repeat(20),
                cursor: None,
                data: None,
            }),
            ..sources()
        };
        let mut small = request("SessionStart", "deliver");
        small["max_bytes"] = json!(100);
        let answer = run(&long, &small)?;
        assert_eq!(outcome(&answer), (PullStatus::Ok, "over_budget"));
        assert_eq!(kinds(&answer), ["memory.checkpoints", "memory.restore"]);
        assert_eq!(counter(&answer, "dropped"), 1);
        assert_eq!(decode(&cookie(&answer)?, &session), State::default());

        small["max_bytes"] = json!(5);
        let none = run(&long, &small)?;
        assert_eq!(outcome(&none), (PullStatus::Empty, "over_budget"));
        assert_eq!(none.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    /// The names whose whole line the answer shows.
    fn seen(answer: &PullAnswer, workspaces: &[(String, u32)]) -> Result<BTreeSet<String>> {
        let Some(text) = texts(answer).first().copied() else {
            anyhow::bail!("nothing shown: {}", answer.code);
        };
        let lines: Vec<&str> = text.lines().filter(|line| *line != POINTED).collect();
        lines
            .iter()
            .map(|shown| {
                workspaces
                    .iter()
                    .find(|(name, version)| line(name, *version).trim_end() == *shown)
                    .map(|(name, _)| name.clone())
                    .with_context(|| format!("partial line {shown:?}"))
            })
            .collect()
    }

    /// An overview over budget shows whole lines, advances only their digests, and reaches
    /// every workspace within a bounded number of prompts, also while all of them change.
    #[test]
    fn overview_over_budget_reaches_every_workspace() -> Result<()> {
        let mut workspaces: Vec<(String, u32)> =
            (0..9).map(|index| (format!("space-{index}"), 1)).collect();
        // Two lines and the pointer fit.
        let budget = 2 * line("space-0", 100).len() + POINTER.len();
        for churn in [false, true] {
            let mut stored: Option<String> = None;
            let mut reached = BTreeSet::new();
            for turn in 0..5_u32 {
                if churn {
                    workspaces.iter_mut().for_each(|entry| entry.1 = turn + 2);
                }
                let fake = Fake {
                    counts: Some(overview(&workspaces)),
                    ..Fake::default()
                };
                let mut value = request("UserPromptSubmit", "deliver");
                value["max_bytes"] = json!(budget);
                if let Some(stored) = &stored {
                    value = with_cookie(value, stored, true);
                }
                let answer = run(&fake, &value)?;
                let shown = seen(&answer, &workspaces)?;
                assert!(texts(&answer)[0].ends_with(POINTED));
                if !churn {
                    assert!(shown.is_disjoint(&reached), "only shown digests advance");
                }
                assert_eq!(
                    answer.code,
                    if turn < 4 || churn { "partial" } else { "ok" }
                );
                reached.extend(shown);
                stored = Some(cookie(&answer)?);
            }
            assert_eq!(reached.len(), workspaces.len(), "churn={churn}");
        }

        // `SessionStart` trims the same way, keeps room for the other sections and leaves
        // the rest for the prompts.
        let fake = Fake {
            brief: Some(overview(&workspaces)),
            counts: Some(overview(&workspaces)),
            captured: None,
            ..sources()
        };
        let checkpoints = fake.checkpoints.clone().context("checkpoints")?;
        let mut value = request("SessionStart", "deliver");
        value["max_bytes"] = json!(budget + checkpoints.len());
        let start = run(&fake, &value)?;
        assert_eq!(kinds(&start), ["memory.brief", "memory.checkpoints"]);
        let first = seen(&start, &workspaces)?;
        assert_eq!(first.len(), 2);
        assert_eq!(counter(&start, "deferred"), 7);
        let mut prompt = with_cookie(
            request("UserPromptSubmit", "deliver"),
            &cookie(&start)?,
            true,
        );
        prompt["max_bytes"] = json!(16384);
        let rest = seen(&run(&fake, &prompt)?, &workspaces)?;
        assert_eq!(rest.len(), 7);
        assert!(rest.is_disjoint(&first));

        // Not even one line fits: nothing advances.
        value = request("UserPromptSubmit", "deliver");
        value["max_bytes"] = json!(5);
        let none = run(&fake, &value)?;
        assert_eq!(outcome(&none), (PullStatus::Empty, "over_budget"));
        assert_eq!(none.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    #[test]
    fn cookies_are_bounded_opaque_and_session_bound() -> Result<()> {
        let session: Session = opaque("session", "codex\0session-1\0");
        let workspaces: Vec<(String, u32)> = (0..100)
            .map(|index| (format!("{}-{index}", "long-workspace-name".repeat(8)), 1))
            .collect();
        let state = State {
            shown: workspaces
                .iter()
                .map(|(name, _)| (opaque("workspace", name), opaque("counts", name)))
                .collect(),
            nudged: workspaces
                .iter()
                .map(|(name, _)| opaque("workspace", name))
                .collect(),
        };
        let PullCookieUpdate::Replace(full) = encode(state.clone(), &session) else {
            anyhow::bail!("expected a cookie");
        };
        let full = full.as_str();
        assert_eq!(full.len(), 1883);
        assert_eq!(decode(full, &session), state);
        assert!(!full.contains("long") && !full.contains("session"));
        assert_eq!(decode(full, &opaque("session", "other")), State::default());
        for bad in [
            "",
            "p1:",
            "p1:!!!!",
            "p1:AAAA",
            "m1:{}",
            "q:9f2a",
            &full[..full.len() - 2],
        ] {
            assert_eq!(decode(bad, &session), State::default(), "{bad}");
        }

        // Beyond the bound the counts are dropped before any nudge, oldest first.
        let mut over = state.clone();
        over.shown
            .extend(state.shown.iter().cycle().take(200).copied());
        let PullCookieUpdate::Replace(trimmed) = encode(over.clone(), &session) else {
            anyhow::bail!("expected a cookie");
        };
        assert!(trimmed.as_str().len() <= MAX_PULL_COOKIE_BYTES);
        let kept = decode(trimmed.as_str(), &session);
        assert_eq!(kept.nudged, over.nudged);
        assert!(!kept.shown.is_empty() && over.shown.ends_with(&kept.shown));
        over.nudged = state.nudged.iter().cycle().take(400).copied().collect();
        let PullCookieUpdate::Replace(trimmed) = encode(over.clone(), &session) else {
            anyhow::bail!("expected a cookie");
        };
        assert!(trimmed.as_str().len() <= MAX_PULL_COOKIE_BYTES);
        let kept = decode(trimmed.as_str(), &session);
        assert!(kept.shown.is_empty() && over.nudged.ends_with(&kept.nudged));
        assert!(!kept.nudged.is_empty());
        Ok(())
    }

    /// Counts follow the current context; a nudge stays once per session and workspace.
    #[test]
    fn context_resets_counts_but_not_nudges() -> Result<()> {
        let fake = sources();
        let first = run(&fake, &request("UserPromptSubmit", "deliver"))?;
        let stored = cookie(&run(
            &fake,
            &with_cookie(request("PreToolUse", "deliver"), &cookie(&first)?, true),
        )?)?;
        let unchanged = run(
            &fake,
            &with_cookie(request("UserPromptSubmit", "deliver"), &stored, true),
        )?;
        assert_eq!(outcome(&unchanged), (PullStatus::Empty, "unchanged"));
        let reset = run(
            &fake,
            &with_cookie(request("UserPromptSubmit", "deliver"), &stored, false),
        )?;
        assert_eq!(reset.items, first.items);
        for same_context in [true, false] {
            let again = run(
                &fake,
                &with_cookie(request("PreToolUse", "deliver"), &stored, same_context),
            )?;
            assert_eq!(outcome(&again), (PullStatus::Empty, "unchanged"));
            assert_eq!(again.cookie, PullCookieUpdate::Keep);
        }

        // A nudge in a new context does not carry the old counts into it.
        let other = Fake {
            nudge: Some(Ok(found("zephyr"))),
            ..sources()
        };
        let nudge = run(
            &other,
            &with_cookie(request("PreToolUse", "deliver"), &stored, false),
        )?;
        let after = run(
            &fake,
            &with_cookie(
                request("UserPromptSubmit", "deliver"),
                &cookie(&nudge)?,
                true,
            ),
        )?;
        assert_eq!(after.items, first.items);

        // A child's cookie state is its own.
        let foreign = run(
            &fake,
            &with_cookie(child("PreToolUse", "deliver"), &stored, true),
        )?;
        assert_eq!(foreign.status, PullStatus::Ok);

        // Failed or silent detection changes nothing.
        for (nudge, status, code) in [
            (Err("not_indexed"), PullStatus::Empty, "not_indexed"),
            (Err("probe_failed"), PullStatus::Unavailable, "probe_failed"),
            (Err("not_grep"), PullStatus::Empty, "not_grep"),
        ] {
            let fake = Fake {
                nudge: Some(nudge),
                ..sources()
            };
            let answer = run(&fake, &request("PreToolUse", "shadow"))?;
            assert_eq!(outcome(&answer), (status, code));
            assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        }
        let mut tight = request("PreToolUse", "deliver");
        tight["max_bytes"] = json!(4);
        let answer = run(&fake, &tight)?;
        assert_eq!(outcome(&answer), (PullStatus::Empty, "over_budget"));
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    /// Nothing to show clears the counts; no directory answers empty; the archive read gets
    /// only the remaining time; a slow source yields `unavailable` within the deadline.
    #[test]
    fn empty_missing_directory_and_deadline() -> Result<()> {
        let nothing = Fake {
            checkpoints: Some(String::new()),
            ..Fake::default()
        };
        let answer = run(&nothing, &request("SessionStart", "deliver"))?;
        assert_eq!(outcome(&answer), (PullStatus::Empty, "empty"));
        assert_eq!(
            decode(&cookie(&answer)?, &opaque("session", "codex\0session-1\0")),
            State::default()
        );
        let budget = Duration::from_millis(2500) - MARGIN - ASSEMBLY;
        assert!(nothing.waits().iter().all(|wait| *wait <= budget));

        let late = Fake {
            delay: Duration::from_millis(560),
            ..sources()
        };
        let mut short = request("SessionStart", "deliver");
        short["deadline_ms"] = json!(800);
        let answer = run(&late, &short)?;
        assert_eq!(late.waits(), [Duration::ZERO]);
        assert_eq!(outcome(&answer), (PullStatus::Ok, "partial"));
        assert_eq!(kinds(&answer), ["memory.brief", "memory.checkpoints"]);
        assert_eq!(counter(&answer, "restore_failed"), 1);

        let lost = Fake {
            no_cwd: true,
            ..sources()
        };
        let answer = run(&lost, &request("SessionStart", "deliver"))?;
        assert_eq!(answer.code, "no_workspace");
        assert_eq!(lost.calls(), ["cwd"]);

        let slow = Fake {
            delay: Duration::from_millis(400),
            ..sources()
        };
        let mut short = request("SessionStart", "shadow");
        short["deadline_ms"] = json!(250);
        let answer = run(&slow, &short)?;
        assert_eq!(outcome(&answer), (PullStatus::Unavailable, "timeout"));
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    /// A rejected control character costs only itself, in every section, and budgets count
    /// the text as replied.
    #[test]
    fn control_characters_become_spaces() -> Result<()> {
        let title = "Memory \u{b7} atlas: a\u{1}b\u{7f}c\u{9f}d\te\u{1b}\n";
        let replied = "Memory \u{b7} atlas: a b c d\te";
        let fake = Fake {
            brief: Some(Page {
                text: title.into(),
                cursor: None,
                data: None,
            }),
            checkpoints: Some("task\u{0}one\n".into()),
            captured: Some("evidence\u{c}two\n".into()),
            ..sources()
        };
        let answer = run(&fake, &request("SessionStart", "deliver"))?;
        assert_eq!(outcome(&answer), (PullStatus::Ok, "ok"));
        assert_eq!(texts(&answer), [replied, "task one", "evidence two"]);

        let mut exact = request("SessionStart", "deliver");
        exact["max_bytes"] = json!(replied.len());
        assert_eq!(texts(&run(&fake, &exact)?), [replied]);

        // An overview line with a two-byte control fits by its replied length.
        let name = "a\u{9f}".to_owned();
        let fake = Fake {
            counts: Some(overview(&[(name.clone(), 1), ("zz".into(), 1)])),
            ..Fake::default()
        };
        let mut value = request("UserPromptSubmit", "deliver");
        value["max_bytes"] = json!(line(&name, 1).len() - 2);
        let answer = run(&fake, &value)?;
        assert_eq!(
            texts(&answer),
            [line(&name, 1).replace('\u{9f}', " ").trim_end()]
        );
        Ok(())
    }

    /// An overview never pushes out the sections that have no later chance: it shows only
    /// what fits beside them, or waits for the next prompt.
    #[test]
    fn overview_yields_to_the_other_sections() -> Result<()> {
        let workspaces: Vec<(String, u32)> =
            (0..3).map(|index| (format!("space-{index}"), 1)).collect();
        let session: Session = opaque("session", "codex\0session-1\0");
        let fake = Fake {
            brief: Some(overview(&workspaces)),
            counts: Some(overview(&workspaces)),
            ..sources()
        };
        let sized = |text: &Option<String>| text.as_deref().map_or(0, size);
        let others = sized(&fake.checkpoints) + sized(&fake.captured);

        let mut full = request("SessionStart", "deliver");
        full["max_bytes"] = json!(others);
        let answer = run(&fake, &full)?;
        assert_eq!(kinds(&answer), ["memory.checkpoints", "memory.restore"]);
        assert_eq!(outcome(&answer), (PullStatus::Ok, "partial"));
        assert_eq!(counter(&answer, "deferred"), 3);
        assert_eq!(counter(&answer, "dropped"), 0);
        let stored = cookie(&answer)?;
        assert_eq!(decode(&stored, &session), State::default());
        let next = run(
            &fake,
            &with_cookie(request("UserPromptSubmit", "deliver"), &stored, true),
        )?;
        assert_eq!(seen(&next, &workspaces)?.len(), 3);

        // Room for one line but not for its pointer.
        let mut tight = request("SessionStart", "deliver");
        tight["max_bytes"] = json!(others + line("space-0", 1).len());
        let answer = run(&fake, &tight)?;
        assert_eq!(
            kinds(&answer),
            ["memory.brief", "memory.checkpoints", "memory.restore"]
        );
        assert_eq!(
            texts(&answer)[0],
            line("space-0", 1).trim_end(),
            "no pointer"
        );
        assert_eq!(counter(&answer, "dropped"), 0);

        // A section that can never fit reserves nothing.
        let huge = Fake {
            checkpoints: Some("x".repeat(400)),
            captured: None,
            ..fake.clone()
        };
        let mut value = request("SessionStart", "deliver");
        value["max_bytes"] = json!(300);
        assert_eq!(kinds(&run(&huge, &value)?), ["memory.brief"]);

        // Alone and too large, the overview is dropped and nothing advances.
        let alone = Fake {
            checkpoints: Some(String::new()),
            captured: None,
            ..fake
        };
        let mut small = request("SessionStart", "deliver");
        small["max_bytes"] = json!(5);
        let answer = run(&alone, &small)?;
        assert_eq!(outcome(&answer), (PullStatus::Empty, "over_budget"));
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    /// A `SessionStart` reply without its brief forgets the shown counts, so a compacted
    /// child gets them at its next prompt; the nudges stay.
    #[test]
    fn a_start_without_its_brief_repeats_the_counts() -> Result<()> {
        let shown = Fake {
            brief: Some(overview(&[("atlas".into(), 1)])),
            counts: Some(overview(&[("atlas".into(), 1)])),
            ..sources()
        };
        let first = run(&shown, &child("SessionStart", "deliver"))?;
        let nudged = run(
            &shown,
            &with_cookie(child("PreToolUse", "deliver"), &cookie(&first)?, true),
        )?;
        let stored = cookie(&nudged)?;
        let prompt = |stored: &str| with_cookie(child("UserPromptSubmit", "deliver"), stored, true);
        assert_eq!(run(&shown, &prompt(&stored))?.code, "unchanged");

        let refused = Fake {
            brief_fails: Some("notes_read"),
            ..shown.clone()
        };
        let long = Fake {
            brief: Some(Page {
                text: "Project brief ".repeat(20),
                cursor: None,
                data: None,
            }),
            ..shown.clone()
        };
        for (fake, max_bytes) in [(refused, 16384), (long, 100)] {
            let mut start = with_cookie(child("SessionStart", "deliver"), &stored, true);
            start["max_bytes"] = json!(max_bytes);
            let answer = run(&fake, &start)?;
            assert_eq!(kinds(&answer), ["memory.checkpoints"]);
            let kept = cookie(&answer)?;
            let next = run(&shown, &prompt(&kept))?;
            assert_eq!(kinds(&next), ["memory.counts"]);
            let tool = with_cookie(child("PreToolUse", "deliver"), &kept, true);
            assert_eq!(run(&shown, &tool)?.code, "unchanged");
        }
        Ok(())
    }

    /// A child marked only by its transcript, at its parent's address, keeps its own state.
    #[test]
    fn a_marker_only_child_does_not_read_the_root_state() -> Result<()> {
        let fake = sources();
        let first = run(&fake, &request("UserPromptSubmit", "deliver"))?;
        let mut shared = with_cookie(
            request("UserPromptSubmit", "deliver"),
            &cookie(&first)?,
            true,
        );
        shared["native"]["agent_transcript_path"] = json!("/work/native/child.jsonl");
        assert_eq!(run(&fake, &shared)?.items, first.items);
        Ok(())
    }

    /// One request line in, one valid reply line out, through the protocol helper.
    #[test]
    fn serves_one_valid_reply_line() -> Result<()> {
        let value = request("SessionStart", "shadow");
        let mut output = Vec::new();
        let status = serve_once(format!("{value}\n").as_bytes(), &mut output, |request| {
            answer(sources(), false, request)
        })?;
        assert_eq!(status, PullStatus::Ok);
        let line = output.strip_suffix(b"\n").context("missing line end")?;
        assert!(!line.contains(&b'\n'));
        let reply = decode_pull_reply(line, &decode_request(&value)?)?;
        assert_eq!(reply.diag.code, "partial");
        assert_eq!(reply.items[0].kind, "memory.brief");
        Ok(())
    }

    /// Every file of the workspace state directory with its bytes.
    fn files(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                files.insert(name, fs::read(entry.path())?);
            }
        }
        Ok(files)
    }

    /// Shadow over real stores changes no byte of them: only empty-WAL coordination files
    /// may appear, disabled notes open nothing, and an old or busy store is refused.
    #[test]
    fn shadow_leaves_real_stores_unchanged() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("demo");
        fs::create_dir_all(&root)?;
        crate::config::init(
            Some(&root),
            None,
            crate::config::InitOptions {
                name: Some("demo"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(&root), None, None)?;
        let path = notes::path_for(&workspace.db);
        let state = path.parent().context("state directory")?.to_path_buf();
        let mut conn = notes::open_writable(&path)?;
        let tx = write::begin(&mut conn)?;
        let redactor = Redactor::with_key(None)?;
        write::add(
            &tx,
            &write::Context {
                redactor: &redactor,
                index: None,
                limits: &Limits::default(),
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            },
            &Author::cli(0),
            &write::Draft {
                category: "fact".into(),
                title: "Shadow read".into(),
                body: "Counted without a write".into(),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        drop(conn);
        // No resident answers: nothing may reach an installed service.
        let service = base.path().join("service.toml");
        let socket = base.path().join("absent");
        let configure = |notes_table: &str| {
            fs::write(
                &service,
                format!("[service]\nsocket = {socket:?}\n{notes_table}"),
            )
        };
        configure("")?;
        let ask = |event: &str, stored: Option<&str>| -> Result<PullAnswer> {
            let live = Live {
                select: Select {
                    root: None,
                    index_dir: None,
                    workspace: None,
                    service_config: Some(service.clone()),
                },
                host: Host::Codex,
                focus: BriefArgs::default(),
            };
            let mut value = request(event, "shadow");
            value["native"]["cwd"] = json!(root);
            value["native"]["tool_input"] = json!({"command": "rg -n evaluate ."});
            if let Some(stored) = stored {
                value = with_cookie(value, stored, true);
            }
            Ok(answer(live, false, &decode_request(&value)?))
        };
        let events = ["SessionStart", "UserPromptSubmit", "PreToolUse"];

        configure("[notes]\nenabled = false\n")?;
        let before = files(&state)?;
        for event in events {
            ask(event, None)?;
        }
        assert_eq!(files(&state)?, before, "disabled notes opened a store");

        configure("")?;
        let start = ask("SessionStart", None)?;
        assert_eq!(kinds(&start), ["memory.brief"]);
        assert_eq!(kinds(&ask("UserPromptSubmit", None)?), ["memory.counts"]);
        ask("PreToolUse", None)?;
        for (name, bytes) in files(&state)? {
            match before.get(&name) {
                Some(old) => assert!(*old == bytes, "{name} changed"),
                None => assert!(
                    name == "notes.sqlite-shm" && bytes.len() == 32 * 1024
                        || name == "notes.sqlite-wal" && bytes.is_empty(),
                    "new file {name}"
                ),
            }
        }

        let stored = cookie(&ask("UserPromptSubmit", None)?)?;
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")?;
        let before = files(&state)?;
        let busy = ask("UserPromptSubmit", None)?;
        assert_eq!(outcome(&busy), (PullStatus::Unavailable, "notes_read"));
        assert_eq!(busy.cookie, PullCookieUpdate::Keep);
        assert_eq!(files(&state)?, before);
        conn.execute_batch("COMMIT")?;
        let next = ask("UserPromptSubmit", Some(&stored))?;
        assert_eq!(outcome(&next), (PullStatus::Empty, "unchanged"));

        conn.execute_batch("PRAGMA user_version=5;")?;
        drop(conn);
        let before = files(&state)?;
        for event in ["SessionStart", "UserPromptSubmit"] {
            let old = ask(event, Some(&stored))?;
            assert_eq!(outcome(&old), (PullStatus::Unavailable, "notes_upgrade"));
            assert_eq!(old.cookie, PullCookieUpdate::Keep);
        }
        assert_eq!(files(&state)?, before);
        Ok(())
    }
}
