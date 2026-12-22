//! Project memory briefs and native hook entry points for Claude Code and Codex.
//!
//! The brief reads notes. Enrolled sessions may restore scoped conversation evidence. A private index is read through the resident like search.
//! Callers run these blindly, so a missing workspace or disabled notes print nothing and the
//! hook never fails.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, SystemTime},
};

use agent_memory_core::notes::brief::DEFAULT_BUDGET;
use agent_memory_mcp::{BriefArgs, Page};
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    Cli,
    config::{self, NoWorkspace, PrivateState},
    consolidation::hook_dispatch,
    notes, resident,
};

pub(crate) mod pull;

/// Budget used when `--budget` is omitted.
pub(crate) const DEFAULT: u32 = DEFAULT_BUDGET as u32;

/// The hook, including a slow service, answers within this time, leaving headroom under the
/// two seconds hosts allow for process start and exit.
const HOOK_DEADLINE: Duration = Duration::from_millis(1800);
/// Largest host JSON read from stdin.
const INPUT_BYTES: u64 = 1024 * 1024;
/// Largest session state file read; it holds one digest per workspace.
const STATE_BYTES: u64 = 16 * 1024;
/// Session state older than this is deleted.
const STATE_DAYS: u64 = 7;
/// Most state files inspected per prune.
const PRUNE_ENTRIES: usize = 4096;

/// Host harness whose hook JSON and context envelope are used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Host {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
}

impl Host {
    /// The native host identifier used for conversation dispatch and hook state.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Host hook subcommands.
#[derive(clap::Subcommand)]
pub(crate) enum HookCommand {
    /// Print memory context for a host hook, reading its JSON from stdin. `SessionStart`
    /// (startup, resume, compact or clear) emits the full brief; `UserPromptSubmit` emits the
    /// one-line task counts once after that, however they change later. Never fails: any
    /// error prints nothing and exits 0, within two seconds.
    Context {
        /// Host harness; both consume the same `additionalContext` envelope.
        #[arg(long, value_enum, default_value = "claude")]
        host: Host,
        /// Task or experiment note reference configured for this hook.
        #[arg(long)]
        task: Option<String>,
        /// Member repository to focus.
        #[arg(long)]
        repo: Option<String>,
        /// Repository-relative file or directory to focus.
        #[arg(long)]
        path: Option<String>,
    },
    /// Record the state of one native hook event: `SessionStart`, `UserPromptSubmit`,
    /// `PreToolUse`, `PostToolUse`, `PreCompact`, `PostCompact`, `Stop`, `SubagentStart` or
    /// `SubagentStop`. Reads JSON from stdin, never prints and exits successfully.
    Lifecycle {
        /// Host harness that produced the event.
        #[arg(long, value_enum)]
        host: Host,
    },
    /// Suggest `memory_search` once per session and workspace when a tool event shows a grep
    /// of an indexed repository, and note such greps in the workspace's miss log. Reads the
    /// hook JSON from stdin; never blocks the tool and never fails.
    Search {
        /// Host harness; both consume the same `additionalContext` envelope.
        #[arg(long, value_enum, default_value = "claude")]
        host: Host,
    },
    /// Answer one Agent Bridge `bridge.pull.v1` request for a `SessionStart`,
    /// `UserPromptSubmit` or `PreToolUse` of a primary or child actor. Reads one request line
    /// from stdin and writes one reply line to stdout; Bridge alone delivers the items. Shadow
    /// requests write nothing; a delivered primary `SessionStart` captures the transcript.
    BridgePull {
        /// Host harness of the actor; must match the request's harness.
        #[arg(long, value_enum)]
        host: Host,
        /// Task or experiment note reference configured for this hook.
        #[arg(long)]
        task: Option<String>,
        /// Member repository to focus.
        #[arg(long)]
        repo: Option<String>,
        /// Repository-relative file or directory to focus.
        #[arg(long)]
        path: Option<String>,
        /// The archive daemon is confirmed to serve the read-only restore operation, so a
        /// shadow `SessionStart` may read restore evidence. Off by default; never probed.
        #[arg(long)]
        archive_restore_read: bool,
    },
}

/// The caller's workspace selection, owned so a hook worker thread can hold it.
#[derive(Clone)]
pub(crate) struct Select {
    pub(crate) root: Option<PathBuf>,
    pub(crate) index_dir: Option<PathBuf>,
    pub(crate) workspace: Option<String>,
    pub(crate) service_config: Option<PathBuf>,
}

impl Select {
    pub(crate) fn of(cli: &Cli) -> Self {
        Self {
            root: cli.root.clone(),
            index_dir: cli.index_dir.clone(),
            workspace: cli.workspace.clone(),
            service_config: cli.service_config.clone(),
        }
    }
}

/// Read the brief page for `cwd`, locally or through the resident when the index is private.
/// `None` means there is nothing to show: no workspace, or the resident does not serve it.
pub(crate) fn fetch(select: &Select, cwd: &Path, args: &BriefArgs) -> Result<Option<Page>> {
    fetch_with(select, cwd, args, Reading::Direct)
}

/// Who a brief is read for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// `hook context` and `brief`: above the served workspaces, a failed overview is nothing
    /// to show.
    Direct,
    /// A delivered Bridge pull: the same reads, but every failure is reported.
    Deliver,
    /// A shadow Bridge pull: every failure is reported and nothing may write.
    Shadow,
}

/// Why a write-free brief read was refused instead of risking a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteFreeRefusal {
    /// The local notes store has an older schema that a read would upgrade in place.
    NotesUpgrade,
    /// Only the resident can read this workspace, and it offers no write-free read.
    Resident,
}

impl std::fmt::Display for WriteFreeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotesUpgrade => "the notes store needs a schema upgrade",
            Self::Resident => "the resident offers no write-free brief",
        })
    }
}

impl std::error::Error for WriteFreeRefusal {}

/// [`fetch`] for one kind of reader. [`Reading::Shadow`] asks the resident through its
/// write-free `brief_read` method and reads the local store without a schema upgrade, so a
/// store that only a write would upgrade, or a resident without that method, fails with
/// [`WriteFreeRefusal`] instead.
fn fetch_with(
    select: &Select,
    cwd: &Path,
    args: &BriefArgs,
    reading: Reading,
) -> Result<Option<Page>> {
    let read_only = reading == Reading::Shadow;
    let Ok(cwd) = cwd.canonicalize() else {
        return Ok(None);
    };
    let start = select
        .index_dir
        .as_ref()
        .and(select.root.as_deref())
        .unwrap_or(&cwd);
    let through_resident = || {
        if read_only {
            return resident::brief_read(select, &cwd, args);
        }
        resident::brief(select, &cwd, args)
    };
    let workspace = match config::discover(
        Some(start),
        select.index_dir.as_deref(),
        select.workspace.as_deref(),
    ) {
        Ok(workspace) => workspace,
        // Above the served workspaces (an orchestrator's directory): the resident answers with
        // an overview of the workspaces below. Without one, there is nothing to show.
        Err(error) if error.downcast_ref::<NoWorkspace>().is_some() => {
            return match through_resident() {
                Err(_) if reading == Reading::Direct => Ok(None),
                page => page,
            };
        }
        Err(error)
            if select.index_dir.is_none() && error.downcast_ref::<PrivateState>().is_some() =>
        {
            return through_resident();
        }
        // `--workspace` names another workspace than the one around this directory.
        Err(error) if select.index_dir.is_none() && error.is::<config::NameMismatch>() => {
            return through_resident();
        }
        Err(error) => return Err(error),
    };
    let denied = |path: &Path| {
        fs::File::open(path).is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    };
    if select.index_dir.is_none()
        && (denied(&workspace.db) || denied(&agent_memory_core::notes::path_for(&workspace.db)))
    {
        return through_resident();
    }
    // The strict reader checks the binding in the same snapshot as the page. A separate
    // open here could initialize WAL files even with notes disabled.
    if !read_only {
        resident::verify_notes_workspace(&workspace)?;
    }
    // The read-only hook needs only the configured enable flag, never private write quotas.
    let (limits, _) = config::notes_limits_defaults(&workspace, select.service_config.as_deref())?;
    if read_only {
        return local_brief_read(args, &cwd, &workspace, limits.enabled).map(Some);
    }
    notes::brief_method(args, Some(&cwd), &workspace, limits.enabled).map(Some)
}

/// The local brief without any write: a store that only a write would upgrade fails with
/// [`WriteFreeRefusal::NotesUpgrade`].
fn local_brief_read(
    args: &BriefArgs,
    cwd: &Path,
    workspace: &config::Workspace,
    enabled: bool,
) -> Result<Page> {
    notes::brief_read_method(args, Some(cwd), workspace, enabled).map_err(|error| {
        if error
            .downcast_ref::<agent_memory_core::notes::UpgradeRequired>()
            .is_some()
        {
            WriteFreeRefusal::NotesUpgrade.into()
        } else {
            error
        }
    })
}

/// `agent-memory brief`: print the brief, or its JSON with `--json`; nothing when empty. A
/// requested focus that was not applied is stated instead.
pub(crate) fn cli(
    cli: &Cli,
    out: &mut impl Write,
    cwd: Option<&Path>,
    mut args: BriefArgs,
) -> Result<()> {
    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => cli.root.clone().map_or_else(std::env::current_dir, Ok)?,
    };
    args.ask_task_page();
    // A phrase, files or a task get the larger default of the task brief.
    if !(args.by_topic() || args.task_page) {
        args.budget.get_or_insert(u64::from(DEFAULT));
    }
    let Some(mut page) = fetch(&Select::of(cli), &cwd, &args)? else {
        return Ok(());
    };
    agent_memory_mcp::state_focus(&args, &mut page);
    if page.text.is_empty() {
        return Ok(());
    }
    match page.data.filter(|_| cli.json) {
        Some(data) => {
            serde_json::to_writer_pretty(&mut *out, &data)?;
            writeln!(out)?;
        }
        None => out.write_all(page.text.as_bytes())?,
    }
    Ok(())
}

/// Fields used by brief delivery and search nudges after reading the native input.
#[derive(Default, Deserialize)]
pub(crate) struct Input {
    pub(crate) cwd: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) hook_event_name: Option<String>,
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_input: Option<serde_json::Value>,
}

/// Read bounded native JSON from stdin when it is piped.
fn hook_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let _ = stdin.lock().take(INPUT_BYTES).read_to_end(&mut bytes);
    }
    bytes
}

/// Pass native JSON through intact, then keep only the fields needed by brief delivery.
fn context_input(
    bytes: Vec<u8>,
    host: Host,
    dispatch: impl FnOnce(&str, &Value) -> Option<String>,
) -> (Input, Option<String>) {
    let Ok(payload) = serde_json::from_slice(&bytes) else {
        return (Input::default(), None);
    };
    drop(bytes);
    let evidence = dispatch(host.name(), &payload);
    (
        serde_json::from_value(payload).unwrap_or_default(),
        evidence,
    )
}

/// Read only the fields needed by the search hook, with empty input on parse failure.
pub(crate) fn read_input() -> Input {
    serde_json::from_slice(&hook_bytes()).unwrap_or_default()
}

/// The directory of the event, or `None` when it cannot be determined.
pub(crate) fn input_cwd(input: &Input, select: &Select) -> Option<PathBuf> {
    let cwd = match input.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => PathBuf::from(cwd),
        None => select
            .root
            .clone()
            .map_or_else(std::env::current_dir, Ok)
            .ok()?,
    };
    cwd.canonicalize().ok()
}

/// The state file of a session that carries a usable id.
pub(crate) fn input_session(host: Host, input: &Input) -> Option<PathBuf> {
    input
        .session_id
        .as_deref()
        .and_then(|id| session_file(host, id))
}

/// Counts digests last printed in one session, keyed by workspace name.
type Shown = BTreeMap<String, String>;

/// One context block ready for the host, and the state to record once it is printed.
struct Delivery {
    event: &'static str,
    text: String,
    record: Option<(PathBuf, Shown)>,
}

/// `agent-memory hook context`: always exits successfully, printing at most one envelope.
pub(crate) fn hook(cli: &Cli, host: Host, focus: BriefArgs) {
    let select = Select::of(cli);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(deliver(&select, host, &focus));
    });
    let Ok(Some(delivery)) = receiver.recv_timeout(HOOK_DEADLINE) else {
        return;
    };
    // The envelope shape of agent-quota's UserPromptSubmit hook, for both hosts.
    let envelope = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": delivery.event,
            "additionalContext": delivery.text.trim_end()
        }
    });
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{envelope}")
        .and_then(|()| stdout.flush())
        .is_ok()
        && let Some((path, shown)) = delivery.record
    {
        let _ = remember(&path, &shown);
    }
}

/// Decide what the hook event needs, on the worker thread.
fn deliver(select: &Select, host: Host, focus: &BriefArgs) -> Option<Delivery> {
    let (input, evidence) = context_input(hook_bytes(), host, hook_dispatch::on_context);
    let cwd = input_cwd(&input, select)?;
    let session = input_session(host, &input);
    let checkpoints = crate::checkpoint::hook::context(select, &cwd, &input);
    match input.hook_event_name.as_deref() {
        Some("SessionStart") => {
            // The context was just reset, so the counts line is due again at the next prompt.
            if let Some(path) = &session {
                let _ = fs::remove_file(path);
            }
            let page = fetch(select, &cwd, focus).ok().flatten();
            // An overview is made of the counts lines themselves: they were just shown.
            let shown = page.as_ref().and_then(overview_shown).unwrap_or_default();
            let text = [page.map(|page| page.text), checkpoints, evidence]
                .into_iter()
                .flatten()
                .filter(|section| !section.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(Delivery {
                event: "SessionStart",
                text,
                record: session.map(|path| (path, shown)),
            })
        }
        None | Some("UserPromptSubmit") => {
            let args = BriefArgs {
                budget: None,
                counts: Some(true),
                ..BriefArgs::default()
            };
            let page = fetch(select, &cwd, &args).ok()??;
            if page.text.is_empty() {
                return None;
            }
            let shown = session.as_deref().map(last_shown).unwrap_or_default();
            let (text, state) = changed(&page, &shown)?;
            Some(Delivery {
                event: "UserPromptSubmit",
                text,
                record: session.map(|path| (path, state)),
            })
        }
        Some(_) => None,
    }
}

/// The per-workspace digests of an overview page; `None` for any other page.
pub(crate) fn overview_shown(page: &Page) -> Option<Shown> {
    let data = page.data.as_ref()?;
    if !data
        .get("overview")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    data.get("workspaces")?
        .as_array()?
        .iter()
        .map(|entry| {
            Some((
                entry.get("workspace")?.as_str()?.to_owned(),
                entry.get("digest")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// `$XDG_STATE_HOME` or `~/.local/state`, then `agent-memory/hooks`.
pub(crate) fn state_dir() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))?;
    Some(base.join("agent-memory/hooks"))
}

/// The state file of a session.
pub(crate) fn session_file(host: Host, id: &str) -> Option<PathBuf> {
    Some(state_dir()?.join(session_name(host, id)?))
}

/// The state file name of a session. A plain identifier is the name itself; anything else is
/// hashed so a host-supplied id can never leave the directory.
pub(crate) fn session_name(host: Host, id: &str) -> Option<String> {
    if id.trim().is_empty() || id.len() > 1024 {
        return None;
    }
    let plain = id.len() <= 128
        && id != crate::nudge::MISSES
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if plain {
        return Some(id.to_owned());
    }
    let digest = Sha256::digest(format!("{}\0{id}", host.name()));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("h-{}", &hex[..32]))
}

/// The counts text to print for this prompt, and the state to remember. A workspace line is
/// included only when its digest differs from the last line printed for that workspace in
/// the session, so a move between an overview and one of its workspaces does not repeat an
/// unchanged line. `None` when every line is unchanged.
fn changed(page: &Page, shown: &Shown) -> Option<(String, Shown)> {
    let data = page.data.as_ref()?;
    let mut state = shown.clone();
    if overview_shown(page).is_some() {
        let mut text = String::new();
        for entry in data["workspaces"].as_array()? {
            let workspace = entry["workspace"].as_str()?;
            let digest = entry["digest"].as_str()?;
            if shown.get(workspace).map(String::as_str) != Some(digest) {
                text.push_str(entry["text"].as_str()?);
            }
            state.insert(workspace.to_owned(), digest.to_owned());
        }
        if text.is_empty() {
            return None;
        }
        text.push_str(
            "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n",
        );
        Some((text, state))
    } else {
        let workspace = data.get("workspace")?.as_str()?;
        let digest = data.get("digest")?.as_str()?;
        if shown.get(workspace).map(String::as_str) == Some(digest) {
            return None;
        }
        state.insert(workspace.to_owned(), digest.to_owned());
        Some((page.text.clone(), state))
    }
}

/// The counts digests last shown in the session.
fn last_shown(path: &Path) -> Shown {
    let Some(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .ok()
    else {
        return Shown::new();
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Shown::new();
    }
    let mut text = String::new();
    if (&mut file)
        .take(STATE_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return Shown::new();
    }
    serde_json::from_str(&text).unwrap_or_default()
}

/// Record the shown digests in a private file and prune sessions older than a week.
fn remember(path: &Path, shown: &Shown) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    prune(dir);
    let mut file = private_file(path)?;
    file.write_all(&serde_json::to_vec(shown)?)
}

/// Create (or truncate) a private state file for writing, refusing a shared or foreign state
/// directory and a symlink in place of the file.
pub(crate) fn private_file(path: &Path) -> io::Result<fs::File> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    private_dir(dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

/// Make sure the private state directory exists and belongs to this user alone, and prune it.
/// A shared or foreign directory is refused.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    prune(dir);
    Ok(())
}

/// Delete regular state files not changed for [`STATE_DAYS`] days, except the miss log,
/// which a pruning hook never rewrites and which keeps its own bound.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let limit = Duration::from_secs(STATE_DAYS * 86_400);
    for entry in entries.flatten().take(PRUNE_ENTRIES) {
        if entry.file_name() == crate::nudge::MISSES {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lifecycle_requires_a_supported_native_host() -> anyhow::Result<()> {
        use clap::Parser;

        for name in ["codex", "claude"] {
            let cli = Cli::try_parse_from(["agent-memory", "hook", "lifecycle", "--host", name])?;
            let crate::Operation::Hook {
                command: HookCommand::Lifecycle { host },
            } = cli.command
            else {
                panic!("expected lifecycle hook");
            };
            assert_eq!(host.name(), name);
        }
        assert!(Cli::try_parse_from(["agent-memory", "hook", "lifecycle"]).is_err());
        assert!(
            Cli::try_parse_from(["agent-memory", "hook", "lifecycle", "--host", "unsupported"])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn bridge_pull_requires_a_host_and_has_no_effect_switch() -> anyhow::Result<()> {
        use clap::Parser;

        let parse = |args: &[&str]| -> anyhow::Result<(Host, bool)> {
            let cli = Cli::try_parse_from(
                ["agent-memory", "hook", "bridge-pull"]
                    .iter()
                    .chain(args)
                    .copied(),
            )?;
            let crate::Operation::Hook {
                command:
                    HookCommand::BridgePull {
                        host,
                        archive_restore_read,
                        ..
                    },
            } = cli.command
            else {
                anyhow::bail!("expected the bridge-pull hook");
            };
            Ok((host, archive_restore_read))
        };
        assert_eq!(parse(&["--host", "codex"])?, (Host::Codex, false));
        assert_eq!(
            parse(&["--host", "claude", "--archive-restore-read"])?,
            (Host::Claude, true)
        );
        assert!(parse(&["--host", "codex", "--deliver-side-effects"]).is_err());
        assert!(parse(&[]).is_err());
        Ok(())
    }

    /// A write-free local brief refuses a store the read would upgrade and never changes its
    /// directory; a missing store stays missing; a current store reads like the brief.
    #[test]
    fn write_free_reads_refuse_notes_upgrades() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("demo");
        fs::create_dir_all(&root)?;
        config::init(
            Some(&root),
            None,
            config::InitOptions {
                name: Some("demo"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = config::discover(Some(&root), None, None)?;
        let path = agent_memory_core::notes::path_for(&workspace.db);
        let state = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let files = || -> anyhow::Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
            let mut files = Vec::new();
            for entry in fs::read_dir(&state)? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    files.push((entry.file_name(), fs::read(entry.path())?));
                }
            }
            files.sort();
            Ok(files)
        };
        for args in [
            BriefArgs::default(),
            BriefArgs {
                counts: Some(true),
                ..BriefArgs::default()
            },
        ] {
            let read = local_brief_read(&args, &root, &workspace, true)?;
            assert!(read.text.is_empty() && read.data.is_none());
            assert!(!path.exists());
        }

        drop(agent_memory_core::notes::open_writable(&path)?);
        let args = BriefArgs::default();
        let read = local_brief_read(&args, &root, &workspace, true)?;
        let brief = notes::brief_method(&args, Some(&root), &workspace, true)?;
        assert_eq!(
            (read.text, read.data, read.cursor),
            (brief.text, brief.data, brief.cursor)
        );

        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=5;")?;
        drop(conn);
        let before = files()?;
        for counts in [None, Some(true)] {
            let args = BriefArgs {
                counts,
                ..BriefArgs::default()
            };
            let refused = local_brief_read(&args, &root, &workspace, true)
                .err()
                .ok_or_else(|| anyhow::anyhow!("an older store was read"))?;
            assert_eq!(
                refused.downcast_ref::<WriteFreeRefusal>(),
                Some(&WriteFreeRefusal::NotesUpgrade)
            );
            assert_eq!(files()?, before);
        }
        Ok(())
    }

    #[test]
    fn context_dispatch_receives_native_prompt_payload() {
        let payload = serde_json::json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "synthetic-session",
            "cwd": "/synthetic/workspace",
            "transcript_path": "/synthetic/transcript.jsonl",
            "prompt": "synthetic prompt",
            "native_extension": {"sequence": 3}
        });
        let (input, evidence) = context_input(
            payload.to_string().into_bytes(),
            Host::Codex,
            |host, value| {
                assert_eq!(host, "codex");
                assert_eq!(value, &payload);
                None
            },
        );
        assert_eq!(input.cwd.as_deref(), Some("/synthetic/workspace"));
        assert_eq!(input.session_id.as_deref(), Some("synthetic-session"));
        assert_eq!(input.hook_event_name.as_deref(), Some("UserPromptSubmit"));
        assert!(evidence.is_none());
    }

    #[test]
    fn malformed_context_input_keeps_the_empty_input_fallback() {
        let (input, evidence) = context_input(b"{".to_vec(), Host::Claude, |_, _| {
            panic!("malformed JSON reached conversation dispatch")
        });
        assert!(input.cwd.is_none());
        assert!(input.session_id.is_none());
        assert!(input.hook_event_name.is_none());
        assert!(evidence.is_none());
    }

    #[test]
    fn session_names_stay_inside_the_state_directory() {
        assert_eq!(
            session_name(Host::Claude, "abc-1_2.x").as_deref(),
            Some("abc-1_2.x")
        );
        assert!(
            session_name(Host::Claude, "../../etc/passwd")
                .is_some_and(|name| name.starts_with("h-") && !name.contains('/'))
        );
        assert!(session_name(Host::Claude, ".hidden").is_some_and(|n| n.starts_with("h-")));
        assert!(session_name(Host::Codex, &"x".repeat(200)).is_some_and(|n| n.starts_with("h-")));
        assert_ne!(
            session_name(Host::Claude, "a b"),
            session_name(Host::Codex, "a b"),
            "hashed names are namespaced by host"
        );
        assert_eq!(session_name(Host::Claude, "  "), None);
        assert_eq!(session_name(Host::Claude, &"x".repeat(2000)), None);
    }

    fn shown(pairs: &[(&str, &str)]) -> Shown {
        pairs
            .iter()
            .map(|(workspace, digest)| ((*workspace).to_owned(), (*digest).to_owned()))
            .collect()
    }

    #[test]
    fn remembered_digests_are_private_and_old_sessions_are_pruned() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let dir = base.path().join("agent-memory/hooks");
        let current = dir.join("current");
        remember(&current, &shown(&[("atlas", "0123456789abcdef")]))?;
        assert_eq!(
            last_shown(&current),
            shown(&[("atlas", "0123456789abcdef")])
        );
        assert_eq!(fs::metadata(&current)?.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir)?.mode() & 0o777, 0o700);
        // An old session goes at the next write; a recent one stays.
        let old = dir.join("old");
        remember(&old, &shown(&[("atlas", "aaaaaaaaaaaaaaaa")]))?;
        let aged = SystemTime::now() - Duration::from_secs(8 * 86_400);
        fs::File::options()
            .write(true)
            .open(&old)?
            .set_modified(aged)?;
        remember(&current, &shown(&[("atlas", "bbbbbbbbbbbbbbbb")]))?;
        assert!(!old.exists() && current.exists());
        assert_eq!(
            last_shown(&current),
            shown(&[("atlas", "bbbbbbbbbbbbbbbb")])
        );
        // A shared directory is refused.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        assert!(remember(&current, &shown(&[("atlas", "cccccccccccccccc")])).is_err());
        Ok(())
    }

    #[test]
    fn a_symlinked_state_file_is_not_followed() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let dir = base.path().join("agent-memory/hooks");
        let target = base.path().join("target");
        fs::write(&target, "keep")?;
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        std::os::unix::fs::symlink(&target, dir.join("s"))?;
        assert!(remember(&dir.join("s"), &shown(&[("atlas", "dddddddddddddddd")])).is_err());
        assert_eq!(fs::read_to_string(&target)?, "keep");
        assert!(last_shown(&dir.join("s")).is_empty());
        Ok(())
    }

    #[test]
    fn a_legacy_plain_digest_state_file_reads_as_unshown() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let dir = base.path().join("agent-memory/hooks");
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        fs::write(dir.join("s"), "0123456789abcdef")?;
        assert!(last_shown(&dir.join("s")).is_empty());
        Ok(())
    }

    #[test]
    fn changed_lines_track_each_workspace_of_an_overview() -> io::Result<()> {
        let entry = |workspace: &str, digest: &str, text: &str| serde_json::json!({"workspace": workspace, "digest": digest, "text": text});
        let overview = Page {
            text: String::new(),
            cursor: None,
            data: Some(serde_json::json!({
                "overview": true,
                "digest": "combined",
                "workspaces": [
                    entry("atlas", "a1", "Memory \u{b7} atlas: tasks\n"),
                    entry("zephyr", "z1", "Memory \u{b7} zephyr: tasks\n"),
                ],
            })),
        };
        // Nothing shown yet: both lines and the hint.
        let Some((text, state)) = changed(&overview, &Shown::new()) else {
            return Err(io::Error::other("all lines changed"));
        };
        assert_eq!(
            text,
            "Memory \u{b7} atlas: tasks\nMemory \u{b7} zephyr: tasks\nMore: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n"
        );
        assert_eq!(state, shown(&[("atlas", "a1"), ("zephyr", "z1")]));
        // Nothing changed: nothing is printed.
        assert_eq!(changed(&overview, &state), None);
        // One workspace changed: only its line, but both digests stay current.
        let mut stale = state.clone();
        stale.insert("atlas".to_owned(), "a0".to_owned());
        let Some((text, state)) = changed(&overview, &stale) else {
            return Err(io::Error::other("atlas changed"));
        };
        assert_eq!(
            text,
            "Memory \u{b7} atlas: tasks\nMore: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n"
        );
        assert_eq!(state, shown(&[("atlas", "a1"), ("zephyr", "z1")]));
        // A workspace page is compared by its own name, so an unchanged workspace line is not
        // repeated after an overview.
        let single = Page {
            text: "Memory \u{b7} atlas: tasks\n".to_owned(),
            cursor: None,
            data: Some(serde_json::json!({"workspace": "atlas", "digest": "a1"})),
        };
        assert_eq!(changed(&single, &state), None);
        let mut other = state.clone();
        other.remove("atlas");
        let Some((text, state)) = changed(&single, &other) else {
            return Err(io::Error::other("atlas not shown yet"));
        };
        assert_eq!(text, single.text);
        assert_eq!(state, shown(&[("atlas", "a1"), ("zephyr", "z1")]));
        Ok(())
    }

    #[test]
    fn changed_lines_require_page_data() {
        let page = Page {
            text: "text".to_owned(),
            cursor: None,
            data: None,
        };
        assert_eq!(changed(&page, &Shown::new()), None);
    }

    /// note-85: an overview shown at `SessionStart` counts as shown, so the next prompt in
    /// one of its workspaces does not repeat an unchanged line.
    #[test]
    fn an_overview_is_shown_once_per_session_across_event_kinds() {
        let entry = |workspace: &str, digest: &str, text: &str| serde_json::json!({"workspace": workspace, "digest": digest, "text": text});
        let overview = Page {
            text: "Memory \u{b7} atlas: tasks\n".to_owned(),
            cursor: None,
            data: Some(serde_json::json!({
                "overview": true,
                "workspaces": [entry("atlas", "a1", "Memory \u{b7} atlas: tasks\n")],
            })),
        };
        let single = Page {
            text: "Memory \u{b7} atlas: tasks\n".to_owned(),
            cursor: None,
            data: Some(serde_json::json!({"workspace": "atlas", "digest": "a1"})),
        };
        // What SessionStart delivers records every digest of the overview.
        let shown = overview_shown(&overview).unwrap_or_default();
        assert_eq!(
            shown,
            super::tests::shown(&[("atlas", "a1")])
                .into_iter()
                .collect::<Shown>()
        );
        assert_eq!(changed(&single, &shown), None, "the line was just shown");
        assert_eq!(changed(&overview, &shown), None);
        // A full brief of one workspace records nothing: it carries no counts line.
        assert_eq!(overview_shown(&single), None);
    }
}
