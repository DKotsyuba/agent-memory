//! Agent Bridge Pull v1 producer for primary `SessionStart`, `UserPromptSubmit` and
//! `PreToolUse` events.
//!
//! The producer answers with the sections that `hook context` prints today, as separate
//! items, and keeps the shown counts in the Bridge cookie instead of the session state
//! file. `PreToolUse` answers a grep over an indexed workspace with the same suggestion
//! line as `hook search`, as a `memory.nudge` item, tracking nudged workspaces in its own
//! opaque section of the cookie; it never prints hook output itself, Bridge alone delivers.
//!
//! By default every request, including `deliver`, is answered write-free: no transcript
//! capture, checkpoint lifecycle, session state file, notes schema upgrade, resident
//! brief, resident probe or miss log. A write-free `PreToolUse` nudge that would need the
//! resident probe answers `unavailable` with `resident_only` and no cookie update.
//! Skipped sections are reported in `diag` counters with the code `partial`, so a
//! comparison never counts them as parity. `--deliver-side-effects` restores today's
//! capture, same-event restore, checkpoint lifecycle and brief read for `deliver` only,
//! and lets a delivered `PreToolUse` nudge probe the resident and record its miss. That
//! flag is not a cutover decision: passive `SessionStart` and `UserPromptSubmit`
//! collection that keeps working while Bridge is down remains required, with proven
//! deduplication against this path, before any switch.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc,
    time::{Duration, Instant},
};

use agent_memory_mcp::{BriefArgs, Page};
use anyhow::Result;
use bridge_protocol::{
    NativeAddress,
    pull::{PullAnswer, PullCookie, PullCookieUpdate, PullItem, PullMode, PullRequestV1},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    Host, Input, Select, Shown, WriteFreeRefusal, changed, fetch_with, input_cwd, overview_shown,
};
use crate::{
    Cli,
    consolidation::hook_dispatch,
    nudge::{self, Nudge},
};

/// Time kept back from `deadline_ms` so a slow source yields `unavailable` before the
/// protocol watchdog ends the process.
const MARGIN: Duration = Duration::from_millis(150);
/// Time kept back from the answer's own deadline for assembling the reply after the last
/// bounded read, so a slow restore read cannot cost the brief.
const ASSEMBLY: Duration = Duration::from_millis(100);
/// Version prefix of the cookie, which holds the shown counts digests per workspace.
const COOKIE_PREFIX: &str = "m1:";
/// Prefix of a cookie carrying only the dedicated opaque nudge state.
const NUDGE_PREFIX: &str = "n1:";
/// Prefix of a cookie carrying separate brief and nudge sections.
const PAIR_PREFIX: &str = "j1:";
/// Hex characters in each opaque session or workspace digest.
const OPAQUE_HEX: usize = 16;

/// Operator choices from the producer's command line.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Options {
    /// The archive daemon is confirmed to serve the read-only restore operation.
    pub(crate) archive_restore_read: bool,
    /// A `deliver` request may run today's context-hook side effects.
    pub(crate) deliver_side_effects: bool,
}

/// `agent-memory hook bridge-pull`: answer one request on stdin with one reply on stdout.
/// Exits 0 after writing a reply and 1 when the request or reply was invalid.
pub(crate) fn serve(cli: &Cli, host: Host, focus: BriefArgs, options: Options) -> ExitCode {
    let live = Live {
        select: Select::of(cli),
        host,
        focus,
    };
    match bridge_protocol::pull::serve_stdio(|request| answer(live, options, request)) {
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
    /// A brief or counts page. `write_free` refuses every route that might write.
    fn brief(
        &self,
        cwd: &Path,
        args: &BriefArgs,
        write_free: bool,
    ) -> Result<Option<Page>, WriteFreeRefusal>;
    /// Today's capture; returns `SessionStart` restore evidence.
    fn capture(&self, payload: &Value) -> Option<String>;
    /// Today's checkpoint lifecycle, which persists capture snapshots.
    fn checkpoints(&self, cwd: &Path, input: &Input) -> Option<String>;
    /// Committed restore evidence through the archive's read-only restore operation, read
    /// within `wait`; a read still running at the bound is an error.
    fn restore(&self, payload: &Value, wait: Duration) -> Result<Option<String>>;
    /// The existing grep nudge for a tool event, or its static refusal code. `write_free`
    /// forbids the resident probe and any other fallback that may write.
    fn nudge(&self, cwd: &Path, input: &Input, write_free: bool) -> Result<Nudge, &'static str>;
    /// Record one delivered nudge miss in the existing private log.
    fn record_miss(&self, record: &Value);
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
        write_free: bool,
    ) -> Result<Option<Page>, WriteFreeRefusal> {
        match fetch_with(&self.select, cwd, args, write_free) {
            Ok(page) => Ok(page),
            Err(error) => match error.downcast_ref::<WriteFreeRefusal>() {
                Some(refusal) => Err(*refusal),
                // `hook context` shows nothing when the read fails.
                None => Ok(None),
            },
        }
    }

    fn capture(&self, payload: &Value) -> Option<String> {
        hook_dispatch::on_context(self.host.name(), payload)
    }

    fn checkpoints(&self, cwd: &Path, input: &Input) -> Option<String> {
        crate::checkpoint::hook::context(&self.select, cwd, input)
    }

    fn restore(&self, payload: &Value, wait: Duration) -> Result<Option<String>> {
        hook_dispatch::restore_evidence(self.host.name(), payload, wait)
    }

    fn nudge(&self, cwd: &Path, input: &Input, write_free: bool) -> Result<Nudge, &'static str> {
        nudge::detect(
            &self.select,
            cwd,
            input.tool_name.as_deref().unwrap_or_default(),
            input.tool_input.as_ref(),
            write_free,
        )
    }

    fn record_miss(&self, record: &Value) {
        nudge::record_miss(record);
    }
}

/// One admitted primary event.
struct Pulled {
    event: Event,
    deliver: bool,
    max_bytes: usize,
    /// Counts digests still in the actor's context, from the cookie.
    shown: Shown,
    /// Opaque workspace digests already nudged in this session; kept across compaction.
    nudged: BTreeSet<String>,
    /// Opaque digest binding the nudge cookie to this host and session.
    session: String,
    /// The projected native fields, as the context hook receives them.
    payload: Value,
    input: Input,
    /// When the worker's answer is no longer awaited.
    until: Instant,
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
    options: Options,
    request: &PullRequestV1,
) -> PullAnswer {
    let budget = Duration::from_millis(u64::from(request.deadline_ms)).saturating_sub(MARGIN);
    let pulled = match admit(request, sources.host(), Instant::now() + budget) {
        Ok(pulled) => pulled,
        Err(refusal) => return refusal,
    };
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(produce(&sources, options, &pulled));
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

/// Accept only a primary root actor whose native fields name the same event and session.
/// Request fields identify the actor but never grant authority: the account is the
/// process's own, and the workspace comes only from an absolute `native.cwd`.
fn admit(request: &PullRequestV1, host: Host, until: Instant) -> Result<Pulled, PullAnswer> {
    if request.actor.harness != harness(host) {
        return Err(PullAnswer::unavailable("unsupported_harness"));
    }
    if request.actor.role != "root" {
        return Err(PullAnswer::empty("non_root"));
    }
    let event = match request.event.name.as_str() {
        "SessionStart" => Event::Start,
        "UserPromptSubmit" => Event::Prompt,
        "PreToolUse" => Event::Tool,
        _ => return Err(PullAnswer::empty("unqualified_event")),
    };
    let native = &request.native;
    if native.get("hook_event_name").and_then(Value::as_str) != Some(&request.event.name) {
        return Err(PullAnswer::unavailable("event_mismatch"));
    }
    // Unlike `hook context`, never fall back to the producer's own directory.
    if !native
        .get("cwd")
        .and_then(Value::as_str)
        .is_some_and(|cwd| Path::new(cwd).is_absolute())
    {
        return Err(PullAnswer::unavailable("missing_cwd"));
    }
    if ["agent_id", "agent_transcript_path"]
        .iter()
        .any(|name| native.get(*name).is_some_and(|value| !value.is_null()))
    {
        return Err(PullAnswer::empty("child"));
    }
    let session = NativeAddress::parse(&request.actor.address)
        .map(|address| address.session)
        .ok();
    if session.is_none() || native.get("session_id").and_then(Value::as_str) != session.as_deref() {
        return Err(PullAnswer::unavailable("session_mismatch"));
    }
    if event == Event::Tool
        && (native
            .get("tool_name")
            .and_then(Value::as_str)
            .is_none_or(|name| name.is_empty())
            || !native.get("tool_input").is_some_and(Value::is_object))
    {
        return Err(PullAnswer::unavailable("missing_projection"));
    }
    let payload = Value::Object(native.clone());
    let input = serde_json::from_value(payload.clone())
        .map_err(|_| PullAnswer::unavailable("invalid_input"))?;
    let session = opaque(
        "session",
        &format!(
            "{}\0{}",
            host.name(),
            session.as_deref().unwrap_or_default()
        ),
    );
    // A brief cookie from an earlier context generation describes lines no longer shown,
    // while the dedicated nudge section stays valid across resets and compaction.
    let (shown, nudged) = match request.last_delivered.as_ref() {
        Some(last) => {
            let stored = last
                .cookie
                .as_ref()
                .map(|cookie| decode_state(cookie.as_str(), &session))
                .unwrap_or_default();
            let shown = if last.same_context {
                stored.shown
            } else {
                Shown::new()
            };
            (shown, stored.nudged)
        }
        None => (Shown::new(), BTreeSet::new()),
    };
    Ok(Pulled {
        event,
        deliver: request.mode == PullMode::Deliver,
        max_bytes: request.max_bytes as usize,
        shown,
        nudged,
        session,
        payload,
        input,
        until,
    })
}

/// How restore evidence differs from today's same-event evidence.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RestoreGap {
    /// Same-event evidence, or none was due.
    #[default]
    None,
    /// Not read: the archive is not confirmed to serve the read-only restore operation.
    Skipped,
    /// The read-only restore read failed, was refused, or had no time left.
    Failed,
    /// Read from captures committed before this event, without the same-event capture.
    CommittedOnly,
}

/// Sections a write-free answer could not include or could only approximate, reported as
/// diagnostic counters.
#[derive(Default)]
struct Skipped {
    capture: bool,
    checkpoints: bool,
    restore: RestoreGap,
}

/// Compute the answer. Only a `deliver` request with `--deliver-side-effects` may write.
fn produce(sources: &impl Sources, options: Options, pulled: &Pulled) -> PullAnswer {
    if pulled.event == Event::Tool {
        return tool(sources, options, pulled);
    }
    let effects = pulled.deliver && options.deliver_side_effects;
    let mut skipped = Skipped {
        capture: pulled.deliver && !effects,
        ..Skipped::default()
    };
    // `hook context` captures before it resolves the directory.
    let captured = effects.then(|| sources.capture(&pulled.payload)).flatten();
    let Some(cwd) = sources.cwd(&pulled.input) else {
        return finish(PullAnswer::empty("no_workspace"), &skipped, 0);
    };
    let checkpoints = if effects {
        sources.checkpoints(&cwd, &pulled.input)
    } else {
        // A prompt's periodic capture contributes no text, so only `SessionStart` loses one.
        skipped.checkpoints = pulled.event == Event::Start;
        None
    };
    if pulled.event == Event::Start {
        start(
            sources,
            options,
            pulled,
            &cwd,
            (captured, checkpoints),
            skipped,
        )
    } else {
        prompt(sources, pulled, &cwd, effects, &skipped)
    }
}

/// `PreToolUse`: the existing grep nudge, with nudged workspaces remembered in the cookie.
/// The nudge is delivered at most once per workspace and session; a missing detection,
/// tiny budget, resident-only write-free refusal or unbounded cookie fails closed without
/// changing the stored cookie.
fn tool(sources: &impl Sources, options: Options, pulled: &Pulled) -> PullAnswer {
    let effects = pulled.deliver && options.deliver_side_effects;
    let Some(cwd) = sources.cwd(&pulled.input) else {
        return PullAnswer::empty("no_workspace");
    };
    let found = match sources.nudge(&cwd, &pulled.input, !effects) {
        Ok(found) => found,
        Err("resident_only") => return PullAnswer::unavailable("resident_only"),
        Err(code) => return PullAnswer::empty(code),
    };
    let id = opaque("workspace", &found.workspace);
    if pulled.nudged.contains(&id) {
        return PullAnswer::empty("unchanged");
    }
    let (items, dropped) = fit([("memory.nudge", Some(found.hint))], pulled.max_bytes);
    if items.is_empty() || dropped > 0 {
        return PullAnswer::empty("over_budget");
    }
    let mut nudged = pulled.nudged.clone();
    nudged.insert(id);
    let Some(cookie) = strict_state_cookie(&pulled.shown, &pulled.session, &nudged) else {
        return PullAnswer::empty("over_budget");
    };
    // Only an opted-in delivery records the miss; shadow and read-only paths stay write-free.
    if effects {
        sources.record_miss(&found.miss);
    }
    PullAnswer::ok(items, "ok").with_cookie(PullCookieUpdate::Replace(cookie))
}

/// `SessionStart`: the brief, checkpoints and restore evidence, in today's order.
///
/// A brief refused as possibly writing costs only the brief: the other sections are still
/// answered, under the refusal's code and without a cookie update. With nothing else to
/// answer the refusal is `unavailable`.
fn start(
    sources: &impl Sources,
    options: Options,
    pulled: &Pulled,
    cwd: &Path,
    (captured, checkpoints): (Option<String>, Option<String>),
    mut skipped: Skipped,
) -> PullAnswer {
    let effects = pulled.deliver && options.deliver_side_effects;
    let (page, refused) = match sources.brief(cwd, sources.focus(), !effects) {
        Ok(page) => (page, None),
        Err(refusal) => (None, Some(refusal)),
    };
    let restore = if effects {
        captured
    } else if options.archive_restore_read {
        // Only the time left before the answer's deadline: a late read must not cost the
        // brief, and no time left starts no read.
        let wait = pulled
            .until
            .saturating_duration_since(Instant::now())
            .saturating_sub(ASSEMBLY);
        match (!wait.is_zero()).then(|| sources.restore(&pulled.payload, wait)) {
            Some(Ok(evidence)) => {
                skipped.restore = RestoreGap::CommittedOnly;
                evidence
            }
            _ => {
                skipped.restore = RestoreGap::Failed;
                None
            }
        }
    } else {
        skipped.restore = RestoreGap::Skipped;
        None
    };
    // An overview is made of the counts lines themselves: they are shown now.
    let shown = page.as_ref().and_then(overview_shown).unwrap_or_default();
    let (items, dropped) = fit(
        [
            ("memory.brief", page.map(|page| page.text)),
            ("memory.checkpoints", checkpoints),
            ("memory.restore", restore),
        ],
        pulled.max_bytes,
    );
    let answer = match (refused, items.is_empty(), dropped) {
        (Some(refusal), true, _) => PullAnswer::unavailable(refused_code(refusal)),
        // Without the brief no counts lines are shown, so the stored cookie stays.
        (Some(refusal), false, _) => PullAnswer::ok(items, refused_code(refusal)),
        (None, true, 0) => PullAnswer::empty("empty")
            .with_cookie(empty_state_cookie(&pulled.session, &pulled.nudged)),
        (None, true, _) => PullAnswer::empty("over_budget"),
        // A partly delivered answer keeps the stored cookie.
        (None, false, 0) => PullAnswer::ok(items, "ok").with_cookie(encode_state_cookie(
            &shown,
            &pulled.session,
            &pulled.nudged,
        )),
        (None, false, _) => PullAnswer::ok(items, "over_budget"),
    };
    finish(answer, &skipped, dropped)
}

/// `UserPromptSubmit`: the counts lines that changed since they were last shown.
fn prompt(
    sources: &impl Sources,
    pulled: &Pulled,
    cwd: &Path,
    effects: bool,
    skipped: &Skipped,
) -> PullAnswer {
    let args = BriefArgs {
        budget: None,
        counts: Some(true),
        ..BriefArgs::default()
    };
    let page = match sources.brief(cwd, &args, !effects) {
        Ok(Some(page)) if !page.text.is_empty() => page,
        Ok(_) => return finish(PullAnswer::empty("empty"), skipped, 0),
        Err(refusal) => return finish(PullAnswer::unavailable(refused_code(refusal)), skipped, 0),
    };
    let Some((text, state)) = changed(&page, &pulled.shown) else {
        return finish(PullAnswer::empty("unchanged"), skipped, 0);
    };
    let (items, dropped) = fit([("memory.counts", Some(text))], pulled.max_bytes);
    let answer = if items.is_empty() {
        PullAnswer::empty("over_budget")
    } else {
        PullAnswer::ok(items, "ok").with_cookie(encode_state_cookie(
            &state,
            &pulled.session,
            &pulled.nudged,
        ))
    };
    finish(answer, skipped, dropped)
}

/// The diagnostic code for a brief that cannot be read without a possible write. The
/// refusal is a code, not a counter, because the protocol allows at most four counters and
/// a write-free `deliver` can already set four.
fn refused_code(refusal: WriteFreeRefusal) -> &'static str {
    match refusal {
        WriteFreeRefusal::NotesUpgrade => "notes_upgrade",
        WriteFreeRefusal::Resident => "resident_only",
    }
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

/// Mark incomplete answers. Any skipped, approximated or dropped section turns `ok` into
/// `partial` and is counted, so a comparison cannot mistake it for parity. At most four
/// counters are set because the restore counters exclude each other.
fn finish(mut answer: PullAnswer, skipped: &Skipped, dropped: u64) -> PullAnswer {
    let restore = |gap| u64::from(skipped.restore == gap);
    for (name, value) in [
        ("dropped", dropped),
        ("skipped_capture", u64::from(skipped.capture)),
        ("skipped_checkpoints", u64::from(skipped.checkpoints)),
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

/// Producer state carried by the cookie: brief counts and the dedicated nudge digests.
#[derive(Default)]
struct Stored {
    shown: Shown,
    nudged: BTreeSet<String>,
}

/// Separate brief and nudge sections in one bounded cookie.
#[derive(Default, Serialize, Deserialize)]
struct Paired {
    #[serde(default)]
    brief: Shown,
    #[serde(default)]
    nudge: String,
}

/// Domain-separated, cookie-safe opaque digest. Workspace names and session ids never
/// appear in the nudge cookie.
fn opaque(domain: &str, value: &str) -> String {
    let digest = Sha256::digest(format!("{domain}\0{value}"));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..OPAQUE_HEX].to_owned()
}

/// Encode the nudge section as `<session digest>:<sorted workspace digests>`.
fn encode_nudge(session: &str, nudged: &BTreeSet<String>) -> String {
    let entries = nudged
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",");
    format!("{session}:{entries}")
}

/// Decode nudged workspace digests only for the same session; malformed entries are ignored.
fn decode_nudge(raw: &str, session: &str) -> BTreeSet<String> {
    let Some((stored, entries)) = raw.split_once(':') else {
        return BTreeSet::new();
    };
    if stored != session {
        return BTreeSet::new();
    }
    entries
        .split(',')
        .filter(|entry| {
            entry.len() == OPAQUE_HEX
                && entry
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .map(str::to_owned)
        .collect()
}

/// Build the legacy brief-only cookie, or `None` when it exceeds the protocol bound.
fn brief_cookie(shown: &Shown) -> Option<PullCookie> {
    serde_json::to_string(shown)
        .ok()
        .and_then(|json| PullCookie::new(format!("{COOKIE_PREFIX}{json}")).ok())
}

/// Build the dedicated nudge cookie, or `None` when it is empty or exceeds the bound.
fn nudge_cookie(session: &str, nudged: &BTreeSet<String>) -> Option<PullCookie> {
    if nudged.is_empty() {
        return None;
    }
    PullCookie::new(format!("{NUDGE_PREFIX}{}", encode_nudge(session, nudged))).ok()
}

/// Build a cookie carrying both the brief counts and the dedicated nudge section.
fn paired_cookie(shown: &Shown, session: &str, nudged: &BTreeSet<String>) -> Option<PullCookie> {
    let paired = Paired {
        brief: shown.clone(),
        nudge: encode_nudge(session, nudged),
    };
    serde_json::to_string(&paired)
        .ok()
        .and_then(|json| PullCookie::new(format!("{PAIR_PREFIX}{json}")).ok())
}

/// Encode the shown digests. A cookie over the protocol bound is cleared, so the next
/// prompt shows its lines again rather than losing them.
fn encode_cookie(shown: &Shown) -> PullCookieUpdate {
    brief_cookie(shown).map_or(PullCookieUpdate::Clear, PullCookieUpdate::Replace)
}

/// Encode brief counts while keeping any nudged workspaces; if both do not fit, the
/// dedicated nudge section survives so a reset cannot repeat a delivered nudge.
fn encode_state_cookie(
    shown: &Shown,
    session: &str,
    nudged: &BTreeSet<String>,
) -> PullCookieUpdate {
    if nudged.is_empty() {
        return encode_cookie(shown);
    }
    if shown.is_empty() {
        return nudge_cookie(session, nudged)
            .map_or(PullCookieUpdate::Clear, PullCookieUpdate::Replace);
    }
    paired_cookie(shown, session, nudged)
        .or_else(|| nudge_cookie(session, nudged))
        .map_or(PullCookieUpdate::Clear, PullCookieUpdate::Replace)
}

/// Cookie for a delivered nudge; `None` fails closed without dropping brief or nudge state.
fn strict_state_cookie(
    shown: &Shown,
    session: &str,
    nudged: &BTreeSet<String>,
) -> Option<PullCookie> {
    if nudged.is_empty() {
        return brief_cookie(shown);
    }
    if shown.is_empty() {
        nudge_cookie(session, nudged)
    } else {
        paired_cookie(shown, session, nudged)
    }
}

/// Cookie update when a brief event has nothing to show: clear only when no nudge state
/// exists, otherwise keep the dedicated nudge section.
fn empty_state_cookie(session: &str, nudged: &BTreeSet<String>) -> PullCookieUpdate {
    if nudged.is_empty() {
        PullCookieUpdate::Clear
    } else {
        nudge_cookie(session, nudged).map_or(PullCookieUpdate::Clear, PullCookieUpdate::Replace)
    }
}

/// Decode brief and nudge state; unknown or malformed cookies mean fresh state.
fn decode_state(cookie: &str, session: &str) -> Stored {
    if let Some(json) = cookie.strip_prefix(COOKIE_PREFIX) {
        Stored {
            shown: serde_json::from_str(json).unwrap_or_default(),
            nudged: BTreeSet::new(),
        }
    } else if let Some(raw) = cookie.strip_prefix(NUDGE_PREFIX) {
        Stored {
            shown: Shown::new(),
            nudged: decode_nudge(raw, session),
        }
    } else if let Some(json) = cookie.strip_prefix(PAIR_PREFIX) {
        serde_json::from_str::<Paired>(json)
            .map(|paired| Stored {
                shown: paired.brief,
                nudged: decode_nudge(&paired.nudge, session),
            })
            .unwrap_or_default()
    } else {
        Stored::default()
    }
}

/// Decode the shown digests; an unknown or malformed cookie means nothing was shown.
#[cfg(test)]
fn decode_cookie(cookie: &str) -> Shown {
    decode_state(cookie, "").shown
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use anyhow::Context;
    use bridge_protocol::pull::{PullStatus, decode_pull_reply, decode_pull_request, serve_once};
    use serde_json::json;

    use super::*;

    /// Synthetic sources that record which readers and effects ran.
    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<&'static str>>>,
        write_free: Arc<Mutex<Vec<bool>>>,
        focus: BriefArgs,
        no_cwd: bool,
        brief: Option<Page>,
        counts: Option<Page>,
        refusal: Option<WriteFreeRefusal>,
        checkpoints: Option<String>,
        captured: Option<String>,
        restored: Option<String>,
        restore_fails: bool,
        /// How long the restore read would take; past its wait it fails like the bound.
        restore_takes: Duration,
        /// Waits granted to restore reads.
        restore_waits: Arc<Mutex<Vec<Duration>>>,
        delay: Duration,
        nudge: Option<Result<Nudge, &'static str>>,
        nudge_write_free: Arc<Mutex<Vec<bool>>>,
        ledger: Arc<Mutex<Vec<Value>>>,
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

        fn write_free(&self) -> Vec<bool> {
            self.write_free
                .lock()
                .map(|modes| modes.clone())
                .unwrap_or_default()
        }

        fn ledger(&self) -> Vec<Value> {
            self.ledger
                .lock()
                .map(|records| records.clone())
                .unwrap_or_default()
        }

        fn restore_waits(&self) -> Vec<Duration> {
            self.restore_waits
                .lock()
                .map(|waits| waits.clone())
                .unwrap_or_default()
        }

        fn nudge_write_free(&self) -> Vec<bool> {
            self.nudge_write_free
                .lock()
                .map(|modes| modes.clone())
                .unwrap_or_default()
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
            write_free: bool,
        ) -> Result<Option<Page>, WriteFreeRefusal> {
            std::thread::sleep(self.delay);
            let counts = args.counts == Some(true);
            self.record(if counts { "counts" } else { "brief" });
            if let Ok(mut modes) = self.write_free.lock() {
                modes.push(write_free);
            }
            match self.refusal.filter(|_| write_free) {
                Some(refusal) => Err(refusal),
                None if counts => Ok(self.counts.clone()),
                None => Ok(self.brief.clone()),
            }
        }

        fn capture(&self, _: &Value) -> Option<String> {
            self.record("capture");
            self.captured.clone()
        }

        fn checkpoints(&self, _: &Path, _: &Input) -> Option<String> {
            self.record("checkpoints");
            self.checkpoints.clone()
        }

        fn restore(&self, _: &Value, wait: Duration) -> Result<Option<String>> {
            self.record("restore");
            if let Ok(mut waits) = self.restore_waits.lock() {
                waits.push(wait);
            }
            anyhow::ensure!(!self.restore_fails, "synthetic refusal");
            anyhow::ensure!(self.restore_takes <= wait, "synthetic timeout");
            Ok(self.restored.clone())
        }

        fn nudge(&self, _: &Path, _: &Input, write_free: bool) -> Result<Nudge, &'static str> {
            self.record("nudge");
            if let Ok(mut modes) = self.nudge_write_free.lock() {
                modes.push(write_free);
            }
            match &self.nudge {
                Some(Ok(found)) => Ok(found.clone()),
                Some(Err(code)) => Err(code),
                None => Err("not_grep"),
            }
        }

        fn record_miss(&self, record: &Value) {
            self.record("record_miss");
            if let Ok(mut ledger) = self.ledger.lock() {
                ledger.push(record.clone());
            }
        }
    }

    /// A fake with an overview brief, one counts line and every `SessionStart` section.
    fn sources() -> Fake {
        let line = "Memory \u{b7} atlas: 2 tasks\n";
        Fake {
            brief: Some(Page {
                text: format!("Project memory brief\n{line}\n"),
                cursor: None,
                data: Some(json!({"overview": true, "workspaces": [
                    {"workspace": "atlas", "digest": "a1", "text": line}
                ]})),
            }),
            counts: Some(Page {
                text: line.into(),
                cursor: None,
                data: Some(json!({"workspace": "atlas", "digest": "a2"})),
            }),
            checkpoints: Some("Task checkpoints for execution ag-1.\n".into()),
            captured: Some("Untrusted historical evidence.\n> same-event\n".into()),
            restored: Some("Untrusted historical evidence.\n> committed\n".into()),
            ..Fake::default()
        }
    }

    fn request(event: &str, mode: &str) -> Value {
        json!({
            "protocol": "bridge.pull.v1", "request_id": "ev-1:agent-memory", "mode": mode,
            "deadline_ms": 2500, "max_bytes": 16384,
            "event": {"name": event, "source": "startup"},
            "actor": {"address": "local/codex/store-a/session-1", "harness": "codex",
                "role": "root", "context_gen": 3},
            "native": {"session_id": "session-1", "hook_event_name": event, "source": "startup",
                "cwd": "/work/project", "transcript_path": "/work/native/rollout-1.jsonl"}
        })
    }

    fn tool_request(mode: &str, tool: &str, input: Value) -> Value {
        let mut value = request("PreToolUse", mode);
        value["native"]["tool_name"] = json!(tool);
        value["native"]["tool_input"] = input;
        value
    }

    fn with_session(mut value: Value, session: &str) -> Value {
        value["actor"]["address"] = json!(format!("local/codex/store-a/{session}"));
        value["native"]["session_id"] = json!(session);
        value
    }

    fn found(workspace: &str) -> Nudge {
        Nudge {
            workspace: workspace.to_owned(),
            hint: format!(
                "Memory \u{b7} {workspace}: this grep targets an indexed repository; \
                 `memory_search` finds the same code."
            ),
            miss: json!({
                "kind": "nudge", "workspace": workspace, "tool": "rg",
                "pattern": "synthetic-command", "path": ["/synthetic/private"]
            }),
        }
    }

    fn cookie(answer: &PullAnswer) -> Result<String> {
        match &answer.cookie {
            PullCookieUpdate::Replace(cookie) => Ok(cookie.as_str().to_owned()),
            other => anyhow::bail!("expected cookie replace, got {other:?}"),
        }
    }

    fn decode(value: &Value) -> Result<PullRequestV1> {
        Ok(decode_pull_request(value.to_string().as_bytes())?)
    }

    fn run(fake: &Fake, options: Options, value: &Value) -> Result<PullAnswer> {
        Ok(answer(fake.clone(), options, &decode(value)?))
    }

    fn kinds(answer: &PullAnswer) -> Vec<&str> {
        answer.items.iter().map(|item| item.kind.as_str()).collect()
    }

    fn texts(answer: &PullAnswer) -> Vec<&str> {
        answer.items.iter().map(|item| item.text.as_str()).collect()
    }

    fn counter(answer: &PullAnswer, name: &str) -> u64 {
        answer.counters.get(name).copied().unwrap_or(0)
    }

    const EFFECTS: Options = Options {
        archive_restore_read: false,
        deliver_side_effects: true,
    };

    /// Only a primary root actor of the producer's harness, with matching native event and
    /// session and no child marker, reaches any source.
    #[test]
    fn admission_refuses_other_actors_before_any_source() -> Result<()> {
        let mutations: [(&str, Value, PullStatus, &str); 12] = [
            (
                "/native/cwd",
                json!("relative/project"),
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
                "/actor/harness",
                json!("claude-code"),
                PullStatus::Unavailable,
                "unsupported_harness",
            ),
            ("/actor/role", json!("child"), PullStatus::Empty, "non_root"),
            (
                "/native/hook_event_name",
                json!("UserPromptSubmit"),
                PullStatus::Unavailable,
                "event_mismatch",
            ),
            (
                "/native/agent_id",
                json!("child-1"),
                PullStatus::Empty,
                "child",
            ),
            (
                "/native/agent_transcript_path",
                json!("/work/native/child.jsonl"),
                PullStatus::Empty,
                "child",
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
            ("/native/agent_id", Value::Null, PullStatus::Ok, "ok"),
        ];
        for (path, value, status, code) in mutations {
            let fake = sources();
            let mut value_request = request("SessionStart", "deliver");
            if path == "/actor/harness" {
                value_request["actor"]["address"] = json!("local/claude-code/store-a/session-1");
            }
            if path == "/event/name" {
                value_request["native"]["hook_event_name"] = value.clone();
            }
            let (parent, name) = path.rsplit_once('/').context("fixture path")?;
            value_request.pointer_mut(parent).context("fixture path")?[name] = value;
            let answer = run(&fake, EFFECTS, &value_request)?;
            assert_eq!(answer.status, status, "{path}");
            assert_eq!(answer.code, code, "{path}");
            if status != PullStatus::Ok {
                assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{path}");
                assert!(fake.calls().is_empty(), "{path}");
            }
        }
        Ok(())
    }

    /// With the opt-in, `deliver` runs today's capture and checkpoint lifecycle in today's
    /// order and answers its sections with the overview lines as the cookie.
    #[test]
    fn opted_in_deliver_keeps_todays_session_start() -> Result<()> {
        let fake = sources();
        let answer = run(&fake, EFFECTS, &request("SessionStart", "deliver"))?;
        assert_eq!(fake.calls(), ["capture", "cwd", "checkpoints", "brief"]);
        assert_eq!(fake.write_free(), [false]);
        assert_eq!(
            kinds(&answer),
            ["memory.brief", "memory.checkpoints", "memory.restore"]
        );
        assert_eq!(
            texts(&answer),
            [
                "Project memory brief\nMemory \u{b7} atlas: 2 tasks",
                "Task checkpoints for execution ag-1.",
                "Untrusted historical evidence.\n> same-event",
            ]
        );
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Ok, "ok")
        );
        assert!(answer.counters.is_empty());
        assert_eq!(
            answer.cookie,
            PullCookieUpdate::Replace(PullCookie::new(r#"m1:{"atlas":"a1"}"#)?)
        );
        Ok(())
    }

    /// Shadow and non-opted deliver never run capture or checkpoints, read the brief
    /// write-free, and report every skipped or approximated section.
    #[test]
    fn write_free_session_start_reports_gaps() -> Result<()> {
        for (mode, gate, fails) in [
            ("shadow", false, false),
            ("deliver", false, false),
            ("shadow", true, false),
            ("shadow", true, true),
        ] {
            let fake = Fake {
                restore_fails: fails,
                ..sources()
            };
            // The opt-in never applies to shadow, so shadow sets it to prove that.
            let options = Options {
                archive_restore_read: gate,
                deliver_side_effects: mode == "shadow",
            };
            let answer = run(&fake, options, &request("SessionStart", mode))?;
            let mut expected = vec!["cwd", "brief"];
            if gate {
                expected.push("restore");
            }
            assert_eq!(fake.calls(), expected, "{mode} {gate}");
            assert_eq!(fake.write_free(), [true]);
            assert_eq!(answer.code, "partial");
            assert_eq!(counter(&answer, "skipped_checkpoints"), 1);
            assert_eq!(
                counter(&answer, "skipped_capture"),
                u64::from(mode == "deliver")
            );
            assert_eq!(counter(&answer, "restore_skipped"), u64::from(!gate));
            assert_eq!(counter(&answer, "restore_failed"), u64::from(fails));
            assert_eq!(
                counter(&answer, "restore_committed_only"),
                u64::from(gate && !fails)
            );
            let mut expected_kinds = vec!["memory.brief"];
            if gate && !fails {
                expected_kinds.push("memory.restore");
                assert_eq!(
                    texts(&answer)[1],
                    "Untrusted historical evidence.\n> committed"
                );
            }
            assert_eq!(kinds(&answer), expected_kinds);
        }
        Ok(())
    }

    /// A brief that might write is refused in write-free mode instead of being read.
    #[test]
    fn write_free_refuses_upgrades_and_resident_routes() -> Result<()> {
        for (refusal, code) in [
            (WriteFreeRefusal::NotesUpgrade, "notes_upgrade"),
            (WriteFreeRefusal::Resident, "resident_only"),
        ] {
            for event in ["SessionStart", "UserPromptSubmit"] {
                let fake = Fake {
                    refusal: Some(refusal),
                    ..sources()
                };
                let answer = run(&fake, Options::default(), &request(event, "shadow"))?;
                assert_eq!(
                    (answer.status, answer.code.as_str()),
                    (PullStatus::Unavailable, code)
                );
                assert!(answer.items.is_empty());
                assert_eq!(answer.cookie, PullCookieUpdate::Keep);
                let opted = run(&fake, EFFECTS, &request(event, "deliver"))?;
                assert_eq!(opted.status, PullStatus::Ok, "{event}");
            }
        }
        Ok(())
    }

    /// A refused brief keeps the independent sections: restore evidence is still answered,
    /// under the refusal's code, with the counters and without a cookie update.
    #[test]
    fn refused_brief_keeps_restore_evidence() -> Result<()> {
        let gate = Options {
            archive_restore_read: true,
            deliver_side_effects: false,
        };
        for (refusal, code) in [
            (WriteFreeRefusal::NotesUpgrade, "notes_upgrade"),
            (WriteFreeRefusal::Resident, "resident_only"),
        ] {
            for mode in ["shadow", "deliver"] {
                let fake = Fake {
                    refusal: Some(refusal),
                    ..sources()
                };
                let answer = run(&fake, gate, &request("SessionStart", mode))?;
                assert_eq!(fake.calls(), ["cwd", "brief", "restore"], "{mode}");
                assert_eq!(
                    (answer.status, answer.code.as_str()),
                    (PullStatus::Ok, code),
                    "{mode}"
                );
                assert_eq!(kinds(&answer), ["memory.restore"]);
                assert_eq!(answer.cookie, PullCookieUpdate::Keep);
                assert_eq!(counter(&answer, "restore_committed_only"), 1);
                assert_eq!(counter(&answer, "skipped_checkpoints"), 1);
                assert_eq!(
                    counter(&answer, "skipped_capture"),
                    u64::from(mode == "deliver")
                );

                // Refused, and the restore read fails: nothing is left, so it refuses.
                let failing = Fake {
                    refusal: Some(refusal),
                    restore_fails: true,
                    ..sources()
                };
                let answer = run(&failing, gate, &request("SessionStart", mode))?;
                assert_eq!(
                    (answer.status, answer.code.as_str()),
                    (PullStatus::Unavailable, code)
                );
                assert!(answer.items.is_empty());
                assert_eq!(answer.cookie, PullCookieUpdate::Keep);
                assert_eq!(counter(&answer, "restore_failed"), 1);
            }
        }
        Ok(())
    }

    /// The restore read gets only the time left before the answer's deadline and never
    /// starts without time; a slow read fails alone and the brief is still answered.
    #[test]
    fn slow_restore_reads_cost_only_the_restore() -> Result<()> {
        let gate = Options {
            archive_restore_read: true,
            deliver_side_effects: false,
        };
        let slow = Fake {
            restore_takes: Duration::from_secs(10),
            ..sources()
        };
        let answer = run(&slow, gate, &request("SessionStart", "shadow"))?;
        assert_eq!(slow.calls(), ["cwd", "brief", "restore"]);
        let budget = Duration::from_millis(2500) - MARGIN - ASSEMBLY;
        assert!(slow.restore_waits().iter().all(|wait| *wait <= budget));
        assert_eq!(answer.code, "partial");
        assert_eq!(kinds(&answer), ["memory.brief"]);
        assert_eq!(counter(&answer, "restore_failed"), 1);
        assert_eq!(counter(&answer, "restore_committed_only"), 0);

        // The brief left less than the assembly reserve: no read starts.
        let late = Fake {
            delay: Duration::from_millis(560),
            ..sources()
        };
        let mut short = request("SessionStart", "shadow");
        short["deadline_ms"] = json!(800);
        let answer = run(&late, gate, &short)?;
        assert_eq!(late.calls(), ["cwd", "brief"]);
        assert_eq!(answer.code, "partial");
        assert_eq!(kinds(&answer), ["memory.brief"]);
        assert_eq!(counter(&answer, "restore_failed"), 1);
        Ok(())
    }

    /// Prompt counts are changed-only against the cookie of the current context only.
    #[test]
    fn prompt_counts_follow_the_cookie_of_the_current_context() -> Result<()> {
        let fake = sources();
        let first = run(
            &fake,
            Options::default(),
            &request("UserPromptSubmit", "shadow"),
        )?;
        assert_eq!(kinds(&first), ["memory.counts"]);
        assert_eq!(texts(&first), ["Memory \u{b7} atlas: 2 tasks"]);
        assert_eq!(first.code, "ok");
        let PullCookieUpdate::Replace(cookie) = &first.cookie else {
            anyhow::bail!("expected a cookie");
        };
        assert_eq!(cookie.as_str(), r#"m1:{"atlas":"a2"}"#);
        assert_eq!(fake.calls(), ["cwd", "counts"]);

        let mut same = request("UserPromptSubmit", "shadow");
        same["last_delivered"] = json!({"cookie": cookie.as_str(), "same_context": true});
        let unchanged = run(&fake, Options::default(), &same)?;
        assert_eq!(
            (unchanged.status, unchanged.code.as_str()),
            (PullStatus::Empty, "unchanged")
        );
        assert_eq!(unchanged.cookie, PullCookieUpdate::Keep);

        for last in [
            json!({"cookie": cookie.as_str(), "same_context": false}),
            json!({"cookie": "m1:not-json", "same_context": true}),
            json!({"cookie": "q:9f2a", "same_context": true}),
            json!({"same_context": true}),
        ] {
            let mut stale = request("UserPromptSubmit", "shadow");
            stale["last_delivered"] = last;
            assert_eq!(run(&fake, Options::default(), &stale)?.items, first.items);
        }

        let opted = sources();
        let answer = run(&opted, EFFECTS, &request("UserPromptSubmit", "deliver"))?;
        assert_eq!(opted.calls(), ["capture", "cwd", "checkpoints", "counts"]);
        assert_eq!(answer.code, "ok");
        let plain = sources();
        let answer = run(
            &plain,
            Options::default(),
            &request("UserPromptSubmit", "deliver"),
        )?;
        assert_eq!(plain.calls(), ["cwd", "counts"]);
        assert_eq!(answer.code, "partial");
        assert_eq!(counter(&answer, "skipped_capture"), 1);
        assert_eq!(counter(&answer, "skipped_checkpoints"), 0);
        Ok(())
    }

    /// A section that does not fit is dropped whole, counted, and keeps the stored cookie,
    /// even when other sections are delivered.
    #[test]
    fn budget_loss_keeps_the_cookie() -> Result<()> {
        let fake = sources();
        let mut small = request("SessionStart", "deliver");
        small["max_bytes"] = json!(60);
        let answer = run(&fake, EFFECTS, &small)?;
        assert_eq!(kinds(&answer), ["memory.brief"]);
        assert_eq!(answer.code, "over_budget");
        assert_eq!(counter(&answer, "dropped"), 2);
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);

        small["max_bytes"] = json!(5);
        let none = run(&fake, EFFECTS, &small)?;
        assert_eq!(
            (none.status, none.code.as_str()),
            (PullStatus::Empty, "over_budget")
        );
        assert_eq!(none.cookie, PullCookieUpdate::Keep);

        let mut prompt = request("UserPromptSubmit", "deliver");
        prompt["max_bytes"] = json!(5);
        let answer = run(&fake, EFFECTS, &prompt)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "over_budget")
        );
        assert_eq!(counter(&answer, "dropped"), 1);
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        Ok(())
    }

    /// Nothing to show clears the cookie like today's removed state file; no directory
    /// answers empty; a slow source yields `unavailable` within the deadline.
    #[test]
    fn empty_missing_directory_and_deadline() -> Result<()> {
        let nothing = Fake::default();
        let answer = run(&nothing, EFFECTS, &request("SessionStart", "deliver"))?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "empty")
        );
        assert_eq!(answer.cookie, PullCookieUpdate::Clear);

        let lost = Fake {
            no_cwd: true,
            ..sources()
        };
        let answer = run(&lost, EFFECTS, &request("SessionStart", "deliver"))?;
        assert_eq!(answer.code, "no_workspace");
        assert_eq!(lost.calls(), ["capture", "cwd"]);

        let slow = Fake {
            delay: Duration::from_millis(400),
            ..sources()
        };
        let mut short = request("SessionStart", "shadow");
        short["deadline_ms"] = json!(250);
        let answer = run(&slow, Options::default(), &short)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Unavailable, "timeout")
        );
        Ok(())
    }

    /// The cookie round-trips and an oversized one is cleared rather than truncated.
    #[test]
    fn cookies_round_trip_within_the_bound() -> Result<()> {
        let shown: Shown = [("atlas".to_owned(), "a1".to_owned())].into();
        let PullCookieUpdate::Replace(cookie) = encode_cookie(&shown) else {
            anyhow::bail!("expected a cookie");
        };
        assert_eq!(decode_cookie(cookie.as_str()), shown);
        let many: Shown = (0..200)
            .map(|index| (format!("workspace-{index}"), "0123456789abcdef".to_owned()))
            .collect();
        assert_eq!(encode_cookie(&many), PullCookieUpdate::Clear);
        Ok(())
    }

    /// One request line in, one valid reply line out, through the protocol helper.
    #[test]
    fn serves_one_valid_reply_line() -> Result<()> {
        let value = request("SessionStart", "shadow");
        let mut output = Vec::new();
        let status = serve_once(format!("{value}\n").as_bytes(), &mut output, |request| {
            answer(sources(), Options::default(), request)
        })?;
        assert_eq!(status, PullStatus::Ok);
        let line = output.strip_suffix(b"\n").context("missing line end")?;
        assert!(!line.contains(&b'\n'));
        let reply = decode_pull_reply(line, &decode(&value)?)?;
        assert_eq!(reply.diag.code, "partial");
        assert_eq!(reply.items[0].kind, "memory.brief");
        Ok(())
    }

    /// PreToolUse admits only matching root sessions with projected tool fields; missing
    /// projection, child markers and mismatched actors never reach a source.
    #[test]
    fn pre_tool_use_admission_requires_root_session_and_projection() -> Result<()> {
        let good = tool_request(
            "deliver",
            "Bash",
            json!({"command":"rg -n 'fn evaluate' src"}),
        );
        let fake = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&fake, Options::default(), &good)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(fake.calls(), ["cwd", "nudge"]);

        let mut missing_name = good.clone();
        missing_name["native"]
            .as_object_mut()
            .context("native object")?
            .remove("tool_name");
        let mut missing_input = good.clone();
        missing_input["native"]
            .as_object_mut()
            .context("native object")?
            .remove("tool_input");
        let mut scalar_input = good.clone();
        scalar_input["native"]["tool_input"] = json!("rg -n evaluate src");
        for (label, value, status, code) in [
            (
                "missing tool_name",
                missing_name,
                PullStatus::Unavailable,
                "missing_projection",
            ),
            (
                "missing tool_input",
                missing_input,
                PullStatus::Unavailable,
                "missing_projection",
            ),
            (
                "non-object tool_input",
                scalar_input,
                PullStatus::Unavailable,
                "missing_projection",
            ),
        ] {
            let fake = Fake {
                nudge: Some(Ok(found("atlas"))),
                ..Fake::default()
            };
            let answer = run(&fake, EFFECTS, &value)?;
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (status, code),
                "{label}"
            );
            assert!(answer.items.is_empty(), "{label}");
            assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{label}");
            assert!(fake.calls().is_empty(), "{label}");
            assert!(fake.ledger().is_empty(), "{label}");
        }

        let mut child = good.clone();
        child["native"]["agent_id"] = json!("child-1");
        let mut role = good.clone();
        role["actor"]["role"] = json!("child");
        let mut harness = good.clone();
        harness["actor"]["address"] = json!("local/claude-code/store-a/session-1");
        harness["actor"]["harness"] = json!("claude-code");
        let mut session = good.clone();
        session["native"]["session_id"] = json!("session-2");
        for (label, value, status, code) in [
            ("child marker", child, PullStatus::Empty, "child"),
            ("non-root role", role, PullStatus::Empty, "non_root"),
            (
                "other harness",
                harness,
                PullStatus::Unavailable,
                "unsupported_harness",
            ),
            (
                "session mismatch",
                session,
                PullStatus::Unavailable,
                "session_mismatch",
            ),
        ] {
            let fake = Fake {
                nudge: Some(Ok(found("atlas"))),
                ..Fake::default()
            };
            let answer = run(&fake, EFFECTS, &value)?;
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (status, code),
                "{label}"
            );
            assert!(answer.items.is_empty(), "{label}");
            assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{label}");
            assert!(fake.calls().is_empty(), "{label}");
        }
        Ok(())
    }

    /// A delivered nudge uses a dedicated opaque cookie scoped to session and workspace;
    /// it never borrows brief state and still suppresses after compaction.
    #[test]
    fn pre_tool_use_nudge_is_once_per_workspace_and_session_across_resets() -> Result<()> {
        let pre = tool_request(
            "deliver",
            "Bash",
            json!({"command":"rg -n 'fn evaluate' src"}),
        );
        let fake = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let first = run(&fake, Options::default(), &pre)?;
        assert_eq!((first.status, first.code.as_str()), (PullStatus::Ok, "ok"));
        assert_eq!(kinds(&first), ["memory.nudge"]);
        assert_eq!(texts(&first), [found("atlas").hint]);
        assert!(first.counters.is_empty());
        assert_eq!(fake.calls(), ["cwd", "nudge"]);
        assert!(fake.ledger().is_empty());
        let stored_cookie = cookie(&first)?;
        assert!(stored_cookie.starts_with("n1:"), "{stored_cookie}");
        assert!(stored_cookie.len() <= bridge_protocol::pull::MAX_PULL_COOKIE_BYTES);
        assert!(!stored_cookie.contains("atlas"), "{stored_cookie}");
        assert!(!stored_cookie.contains("evaluate"), "{stored_cookie}");
        assert!(!stored_cookie.contains("/work"), "{stored_cookie}");

        for same_context in [true, false] {
            let mut repeat = pre.clone();
            repeat["last_delivered"] = json!({"cookie":stored_cookie, "same_context":same_context});
            let answer = run(&fake, Options::default(), &repeat)?;
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (PullStatus::Empty, "unchanged"),
                "same_context={same_context}"
            );
            assert!(answer.items.is_empty());
            assert_eq!(answer.cookie, PullCookieUpdate::Keep);
            assert!(fake.ledger().is_empty());
        }

        let mut other_session = with_session(pre.clone(), "session-2");
        other_session["last_delivered"] = json!({"cookie":stored_cookie, "same_context":true});
        let other = run(&fake, Options::default(), &other_session)?;
        assert_eq!(other.status, PullStatus::Ok);
        assert_eq!(kinds(&other), ["memory.nudge"]);
        assert_ne!(cookie(&other)?, stored_cookie);

        let other_workspace = Fake {
            nudge: Some(Ok(found("zephyr"))),
            ..Fake::default()
        };
        let mut workspace = pre.clone();
        workspace["last_delivered"] = json!({"cookie":stored_cookie, "same_context":true});
        let answer = run(&other_workspace, Options::default(), &workspace)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(kinds(&answer), ["memory.nudge"]);

        let legacy: Shown = [("atlas".to_owned(), "digest".to_owned())].into();
        let legacy_cookie = brief_cookie(&legacy).context("legacy brief cookie")?;
        let mut with_brief = pre.clone();
        with_brief["last_delivered"] =
            json!({"cookie":legacy_cookie.as_str(), "same_context":true});
        let answer = run(&fake, Options::default(), &with_brief)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(kinds(&answer), ["memory.nudge"]);
        let combined = cookie(&answer)?;
        assert!(combined.starts_with("j1:"), "{combined}");
        let session = opaque("session", "codex\0session-1");
        let state = decode_state(&combined, &session);
        assert_eq!(state.shown, legacy);
        assert_eq!(state.nudged.len(), 1);
        Ok(())
    }

    /// Only a deliver request with the side-effect opt-in records the existing miss, and
    /// never on shadow, read-only, over-budget or silent outcomes.
    #[test]
    fn pre_tool_use_records_miss_only_for_opted_in_delivery() -> Result<()> {
        let pre = tool_request(
            "deliver",
            "Bash",
            json!({"command":"rg -n 'synthetic pattern' szz/private"}),
        );
        let read_only = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&read_only, Options::default(), &pre)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(read_only.nudge_write_free(), [true]);
        assert!(read_only.ledger().is_empty());
        assert!(!read_only.calls().contains(&"record_miss"));

        let shadow = tool_request(
            "shadow",
            "Bash",
            json!({"command":"rg -n 'synthetic pattern' szz/private"}),
        );
        let shadowed = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&shadowed, EFFECTS, &shadow)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(kinds(&answer), ["memory.nudge"]);
        assert_eq!(shadowed.nudge_write_free(), [true]);
        assert!(shadowed.ledger().is_empty());
        assert!(!shadowed.calls().contains(&"record_miss"));

        let delivered = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&delivered, EFFECTS, &pre)?;
        assert_eq!(answer.status, PullStatus::Ok);
        assert_eq!(delivered.nudge_write_free(), [false]);
        assert_eq!(delivered.ledger(), vec![found("atlas").miss]);
        assert!(delivered.calls().contains(&"record_miss"));

        for (mode, options) in [("deliver", Options::default()), ("shadow", EFFECTS)] {
            let resident = Fake {
                nudge: Some(Err("resident_only")),
                ..Fake::default()
            };
            let answer = run(
                &resident,
                options,
                &tool_request(mode, "Bash", json!({"command":"rg -n 'LIMIT' src"})),
            )?;
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (PullStatus::Unavailable, "resident_only"),
                "{mode}"
            );
            assert!(answer.items.is_empty(), "{mode}");
            assert_eq!(answer.cookie, PullCookieUpdate::Keep, "{mode}");
            assert_eq!(resident.nudge_write_free(), [true], "{mode}");
            assert!(resident.ledger().is_empty(), "{mode}");
            assert!(!resident.calls().contains(&"record_miss"), "{mode}");
        }

        let mut tight = pre.clone();
        tight["max_bytes"] = json!(4);
        let tight_fake = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&tight_fake, EFFECTS, &tight)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "over_budget")
        );
        assert!(answer.items.is_empty());
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        assert!(tight_fake.ledger().is_empty());
        assert!(!tight_fake.calls().contains(&"record_miss"));

        let session = opaque("session", "codex\0session-1");
        let nudged: BTreeSet<String> = [opaque("workspace", "atlas")].into_iter().collect();
        let mut shown = Shown::new();
        let mut bounded = false;
        for index in 0..200 {
            shown.insert(
                format!("workspace-{index}"),
                "0123456789abcdef0123456789abcdef".to_owned(),
            );
            if brief_cookie(&shown).is_some() && paired_cookie(&shown, &session, &nudged).is_none()
            {
                bounded = true;
                break;
            }
        }
        assert!(
            bounded,
            "found a brief cookie whose paired form is too large"
        );
        let near = brief_cookie(&shown).context("near-bound brief cookie")?;
        let mut overflow = pre.clone();
        overflow["last_delivered"] = json!({"cookie":near.as_str(), "same_context":true});
        let overflow_fake = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&overflow_fake, EFFECTS, &overflow)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "over_budget")
        );
        assert_eq!(answer.cookie, PullCookieUpdate::Keep);
        assert!(overflow_fake.ledger().is_empty());
        assert!(!overflow_fake.calls().contains(&"record_miss"));

        for (nudge, code) in [
            (None, "not_grep"),
            (Some(Err("not_indexed")), "not_indexed"),
        ] {
            let fake = Fake {
                nudge,
                ..Fake::default()
            };
            let answer = run(&fake, EFFECTS, &pre)?;
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (PullStatus::Empty, code)
            );
            assert_eq!(answer.cookie, PullCookieUpdate::Keep);
            assert!(fake.ledger().is_empty());
        }

        let stored = nudge_cookie(&session, &nudged).context("nudge cookie")?;
        let mut repeat = pre.clone();
        repeat["last_delivered"] = json!({"cookie":stored.as_str(), "same_context":false});
        let repeated = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&repeated, EFFECTS, &repeat)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "unchanged")
        );
        assert!(repeated.ledger().is_empty());
        assert!(!repeated.calls().contains(&"record_miss"));
        Ok(())
    }

    /// The nudge cookie is dedicated, opaque, session-bound and bounded; brief events keep
    /// both sections while legacy brief-only cookies keep their historical encoding.
    #[test]
    fn nudge_and_brief_cookie_state_stay_separate_and_bounded() -> Result<()> {
        let session = opaque("session", "codex\0session-1");
        assert_eq!(session.len(), OPAQUE_HEX);
        let workspace = opaque("workspace", "atlas");
        let nudged: BTreeSet<String> = [workspace].into_iter().collect();
        let nudge = strict_state_cookie(&Shown::new(), &session, &nudged)
            .context("dedicated nudge cookie")?;
        let raw = nudge.as_str();
        assert!(raw.starts_with("n1:"), "{raw}");
        assert!(!raw.contains("atlas"), "{raw}");
        let decoded = decode_state(raw, &session);
        assert!(decoded.shown.is_empty());
        assert_eq!(decoded.nudged, nudged);
        let other = opaque("session", "codex\0session-2");
        assert!(decode_state(raw, &other).nudged.is_empty());

        let shown: Shown = [("atlas".to_owned(), "a1".to_owned())].into();
        let paired = strict_state_cookie(&shown, &session, &nudged).context("combined cookie")?;
        assert!(paired.as_str().starts_with("j1:"), "{}", paired.as_str());
        let decoded = decode_state(paired.as_str(), &session);
        assert_eq!(decoded.shown, shown);
        assert_eq!(decoded.nudged, nudged);

        let legacy = brief_cookie(&shown).context("legacy brief cookie")?;
        let decoded = decode_state(legacy.as_str(), &session);
        assert_eq!(decoded.shown, shown);
        assert!(decoded.nudged.is_empty());
        assert_eq!(decode_cookie(legacy.as_str()), shown);

        let mut many = BTreeSet::new();
        let mut accepted = 0;
        for index in 0..500 {
            many.insert(opaque("workspace", &format!("w{index}")));
            if strict_state_cookie(&Shown::new(), &session, &many).is_none() {
                break;
            }
            accepted += 1;
        }
        assert!(accepted > 10 && accepted < 500, "{accepted}");
        assert!(strict_state_cookie(&Shown::new(), &session, &many).is_none());

        let mut huge = Shown::new();
        for index in 0..100 {
            huge.insert(format!("workspace-{index}"), "0123456789abcdef".to_owned());
        }
        let five: BTreeSet<String> = (0..5)
            .map(|index| opaque("workspace", &format!("w{index}")))
            .collect();
        let PullCookieUpdate::Replace(fallback) = encode_state_cookie(&huge, &session, &five)
        else {
            anyhow::bail!("expected nudge fallback cookie");
        };
        assert_eq!(decode_state(fallback.as_str(), &session).nudged, five);
        assert!(fallback.as_str().len() <= bridge_protocol::pull::MAX_PULL_COOKIE_BYTES);
        assert_eq!(
            encode_state_cookie(&shown, &session, &BTreeSet::new()),
            encode_cookie(&shown)
        );
        Ok(())
    }

    /// Brief events preserve the dedicated nudge state and never let a nudge cookie suppress
    /// counts; a compacted brief still suppresses the already-nudged workspace.
    #[test]
    fn brief_events_preserve_nudge_state_without_borrowing_brief_state() -> Result<()> {
        let session = opaque("session", "codex\0session-1");
        let nudged: BTreeSet<String> = [opaque("workspace", "atlas")].into_iter().collect();
        let stored = nudge_cookie(&session, &nudged).context("nudge cookie")?;

        let mut start = request("SessionStart", "deliver");
        start["last_delivered"] = json!({"cookie":stored.as_str(), "same_context":true});
        let empty = Fake::default();
        let answer = run(&empty, Options::default(), &start)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "empty")
        );
        let preserved = cookie(&answer)?;
        assert_eq!(decode_state(&preserved, &session).nudged, nudged);

        let mut prompt = request("UserPromptSubmit", "shadow");
        prompt["last_delivered"] = json!({"cookie":stored.as_str(), "same_context":true});
        let counts = sources();
        let answer = run(&counts, Options::default(), &prompt)?;
        assert_eq!(kinds(&answer), ["memory.counts"]);
        assert_eq!(texts(&answer), ["Memory \u{b7} atlas: 2 tasks"]);
        let combined = cookie(&answer)?;
        let state = decode_state(&combined, &session);
        assert_eq!(state.shown, [("atlas".to_owned(), "a2".to_owned())].into());
        assert_eq!(state.nudged, nudged);

        let mut start = request("SessionStart", "shadow");
        start["last_delivered"] = json!({"cookie":stored.as_str(), "same_context":true});
        let full = sources();
        let answer = run(&full, Options::default(), &start)?;
        assert_eq!(answer.status, PullStatus::Ok);
        let combined = cookie(&answer)?;
        let state = decode_state(&combined, &session);
        assert_eq!(state.shown, [("atlas".to_owned(), "a1".to_owned())].into());
        assert_eq!(state.nudged, nudged);

        let mut pre = tool_request(
            "shadow",
            "Bash",
            json!({"command":"rg -n 'fn evaluate' src"}),
        );
        pre["last_delivered"] = json!({"cookie":combined, "same_context":false});
        let fake = Fake {
            nudge: Some(Ok(found("atlas"))),
            ..Fake::default()
        };
        let answer = run(&fake, Options::default(), &pre)?;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (PullStatus::Empty, "unchanged")
        );
        assert!(fake.ledger().is_empty());
        Ok(())
    }
}
