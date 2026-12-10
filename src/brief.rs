//! `agent-memory brief` and `agent-memory hook context`: the project memory brief for an
//! agent session, and its delivery as host hook context for Claude Code and Codex.
//!
//! Both read `notes.sqlite` only. A private index is read through the resident like search.
//! Callers run these blindly, so a missing workspace or disabled notes print nothing and the
//! hook never fails.

use std::{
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
use sha2::{Digest, Sha256};

use crate::{
    Cli,
    config::{self, NoWorkspace, PrivateState},
    notes, resident,
};

/// Budget used when `--budget` is omitted.
pub(crate) const DEFAULT: u32 = DEFAULT_BUDGET as u32;

/// The hook, including a slow service, answers within this time, leaving headroom under the
/// two seconds hosts allow for process start and exit.
const HOOK_DEADLINE: Duration = Duration::from_millis(1800);
/// Largest host JSON read from stdin.
const INPUT_BYTES: u64 = 1024 * 1024;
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
    fn name(self) -> &'static str {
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
    /// one-line counts only when they differ from the last line shown in the session. Never
    /// fails: any error prints nothing and exits 0, within two seconds.
    Context {
        /// Host harness; both consume the same `additionalContext` envelope.
        #[arg(long, value_enum, default_value = "claude")]
        host: Host,
    },
}

/// The caller's workspace selection, owned so a hook worker thread can hold it.
#[derive(Clone)]
pub(crate) struct Select {
    root: Option<PathBuf>,
    index_dir: Option<PathBuf>,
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
    let Ok(cwd) = cwd.canonicalize() else {
        return Ok(None);
    };
    let start = select
        .index_dir
        .as_ref()
        .and(select.root.as_deref())
        .unwrap_or(&cwd);
    let through_resident = || resident::brief(select, &cwd, args);
    let workspace = match config::discover(
        Some(start),
        select.index_dir.as_deref(),
        select.workspace.as_deref(),
    ) {
        Ok(workspace) => workspace,
        // Above the served workspaces (an orchestrator's directory): the resident answers with
        // an overview of the workspaces below. Without one, there is nothing to show.
        Err(error) if error.downcast_ref::<NoWorkspace>().is_some() => {
            return Ok(through_resident().ok().flatten());
        }
        Err(error)
            if select.index_dir.is_none() && error.downcast_ref::<PrivateState>().is_some() =>
        {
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
    let limits = config::notes_limits(&workspace, select.service_config.as_deref())?;
    notes::brief_method(args, Some(&cwd), &workspace, limits.enabled).map(Some)
}

/// `agent-memory brief`: print the brief, or its JSON with `--json`; nothing when empty.
pub(crate) fn cli(
    cli: &Cli,
    out: &mut impl Write,
    cwd: Option<&Path>,
    budget: u32,
    counts: bool,
) -> Result<()> {
    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => cli.root.clone().map_or_else(std::env::current_dir, Ok)?,
    };
    let args = BriefArgs {
        budget: Some(u64::from(budget)),
        counts: Some(counts),
    };
    let Some(page) = fetch(&Select::of(cli), &cwd, &args)? else {
        return Ok(());
    };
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

/// What the host sends on stdin; prompt text is never read.
#[derive(Default, Deserialize)]
struct Input {
    cwd: Option<String>,
    session_id: Option<String>,
    hook_event_name: Option<String>,
}

/// One context block ready for the host, and the state to record once it is printed.
struct Delivery {
    event: &'static str,
    text: String,
    record: Option<(PathBuf, String)>,
}

/// `agent-memory hook context`: always exits successfully, printing at most one envelope.
pub(crate) fn hook(cli: &Cli, host: Host) {
    let select = Select::of(cli);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(deliver(&select, host));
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
        && let Some((path, digest)) = delivery.record
    {
        let _ = remember(&path, &digest);
    }
}

/// Decide what the hook event needs, on the worker thread.
fn deliver(select: &Select, host: Host) -> Option<Delivery> {
    let mut bytes = Vec::new();
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let _ = stdin.lock().take(INPUT_BYTES).read_to_end(&mut bytes);
    }
    let input: Input = serde_json::from_slice(&bytes).unwrap_or_default();
    let cwd = input
        .cwd
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
        .map_or_else(
            || select.root.clone().map_or_else(std::env::current_dir, Ok),
            Ok,
        )
        .ok()?;
    let session = input
        .session_id
        .as_deref()
        .and_then(|id| session_file(host, id));
    match input.hook_event_name.as_deref() {
        Some("SessionStart") => {
            // The context was just reset, so the counts line is due again at the next prompt.
            if let Some(path) = &session {
                let _ = fs::remove_file(path);
            }
            let page = fetch(select, &cwd, &BriefArgs::default()).ok()??;
            (!page.text.is_empty()).then_some(Delivery {
                event: "SessionStart",
                text: page.text,
                record: None,
            })
        }
        None | Some("UserPromptSubmit") => {
            let args = BriefArgs {
                budget: None,
                counts: Some(true),
            };
            let page = fetch(select, &cwd, &args).ok()??;
            let digest = page.data.as_ref()?.get("digest")?.as_str()?.to_owned();
            if page.text.is_empty() {
                return None;
            }
            if let Some(path) = &session
                && last_shown(path).as_deref() == Some(digest.as_str())
            {
                return None;
            }
            Some(Delivery {
                event: "UserPromptSubmit",
                text: page.text,
                record: session.map(|path| (path, digest)),
            })
        }
        Some(_) => None,
    }
}

/// `$XDG_STATE_HOME` or `~/.local/state`, then `agent-memory/hooks`.
fn state_dir() -> Option<PathBuf> {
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
fn session_file(host: Host, id: &str) -> Option<PathBuf> {
    Some(state_dir()?.join(session_name(host, id)?))
}

/// The state file name of a session. A plain identifier is the name itself; anything else is
/// hashed so a host-supplied id can never leave the directory.
fn session_name(host: Host, id: &str) -> Option<String> {
    if id.trim().is_empty() || id.len() > 1024 {
        return None;
    }
    let plain = id.len() <= 128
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

/// The counts digest last shown in the session.
fn last_shown(path: &Path) -> Option<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    (&mut file).take(64).read_to_string(&mut text).ok()?;
    Some(text.trim().to_owned())
}

/// Record the shown digest in a private file and prune sessions older than a week.
fn remember(path: &Path, digest: &str) -> io::Result<()> {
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
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    file.write_all(digest.as_bytes())
}

/// Delete regular state files not changed for [`STATE_DAYS`] days.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let limit = Duration::from_secs(STATE_DAYS * 86_400);
    for entry in entries.flatten().take(PRUNE_ENTRIES) {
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

    #[test]
    fn remembered_digest_is_private_and_old_sessions_are_pruned() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let dir = base.path().join("agent-memory/hooks");
        let current = dir.join("current");
        remember(&current, "0123456789abcdef")?;
        assert_eq!(last_shown(&current).as_deref(), Some("0123456789abcdef"));
        assert_eq!(fs::metadata(&current)?.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir)?.mode() & 0o777, 0o700);
        // An old session goes at the next write; a recent one stays.
        let old = dir.join("old");
        remember(&old, "aaaaaaaaaaaaaaaa")?;
        let aged = SystemTime::now() - Duration::from_secs(8 * 86_400);
        fs::File::options()
            .write(true)
            .open(&old)?
            .set_modified(aged)?;
        remember(&current, "bbbbbbbbbbbbbbbb")?;
        assert!(!old.exists() && current.exists());
        assert_eq!(last_shown(&current).as_deref(), Some("bbbbbbbbbbbbbbbb"));
        // A shared directory is refused.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        assert!(remember(&current, "cccccccccccccccc").is_err());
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
        assert!(remember(&dir.join("s"), "dddddddddddddddd").is_err());
        assert_eq!(fs::read_to_string(&target)?, "keep");
        assert_eq!(last_shown(&dir.join("s")), None);
        Ok(())
    }
}
