//! `agent-memory hook search`: a grep of indexed code is answered by `memory_search`.
//!
//! On a `PreToolUse` or `PostToolUse` event that shows a grep over files inside an indexed
//! repository, the hook prints one short line suggesting `memory_search`. The line appears at
//! most once per session and workspace; it never blocks the tool, and paths memory cannot see
//! stay quiet. A memory search followed by a grep is a miss: the hook appends it, and every
//! nudge, to a bounded local log in the hook's own private state directory. The workspace's
//! `.agent-memory` belongs to the memory service, so nothing is written there. No network.
//! Bridge pull reuses the same detection and suggestion line for `PreToolUse` without the
//! native envelope, with workspaces remembered in its own cookie.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{OnceLock, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_memory_mcp::ResidentError;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    Cli,
    brief::{
        Host, Input, Select, input_cwd, private_dir, private_file, read_input, session_name,
        state_dir,
    },
    config,
};

/// The same bound as the context hook, so a slow file system cannot stall the tool.
const DEADLINE: Duration = Duration::from_millis(1800);
/// Largest allowed size of the miss log; the oldest half is dropped beyond it.
const LOG_BYTES: u64 = 256 * 1024;
/// Longest miss record written; a longer one is skipped.
const LINE_BYTES: usize = 2048;
/// Longest pattern or query kept in a record.
const TEXT_CHARS: usize = 200;
/// The miss log, in the private per-user state directory the hooks share.
pub(crate) const MISSES: &str = "misses.jsonl";
/// Memory tools whose call precedes a grep fallback, with the argument that names the need.
const MEMORY_TOOLS: [(&str, [&str; 2]); 3] = [
    ("memory_search", ["query", "facets"]),
    ("memory_show", ["reference", "query"]),
    ("memory_pack", ["refs", "query"]),
];

/// A grep observed in a tool event that targets an indexed workspace.
#[derive(Clone)]
pub(crate) struct Nudge {
    /// Workspace that indexes the target.
    pub(crate) workspace: String,
    /// The one-line suggestion `hook search` prints.
    pub(crate) hint: String,
}

/// A grep observed in a tool event.
struct Grep {
    tool: &'static str,
    pattern: String,
    paths: Vec<String>,
    /// True when the grep reads standard input instead of files.
    stdin: bool,
}

/// An indexed repository of a workspace that contains a path.
struct Hit {
    workspace: String,
    repo: Option<String>,
    /// True when the path lies in what the workspace indexes.
    indexed: bool,
}

/// What one session already did: the workspaces it was nudged about and its last memory call.
#[derive(Default, Serialize, Deserialize)]
struct Seen {
    #[serde(default)]
    nudged: BTreeSet<String>,
    #[serde(default)]
    search: Option<Last>,
}

#[derive(Serialize, Deserialize)]
struct Last {
    tool: String,
    query: String,
    ms: u64,
}

/// The line for the host, and the misses to record once it is printed or skipped.
struct Outcome {
    event: &'static str,
    hint: Option<String>,
    misses: Vec<serde_json::Value>,
}

/// What an observed hint is for: the direct hook prints it, the collector suppresses it.
#[derive(Clone, Copy)]
enum Delivery {
    /// Return the context envelope for `hook search` to print.
    Hook,
    /// Return no text and write nothing; the caller delivers the hint itself.
    Collect,
}

/// `agent-memory hook search`: always exits successfully, printing at most one envelope.
pub(crate) fn hook(cli: &Cli, host: Host) {
    let select = Select::of(cli);
    let Some(envelope) = observe_and_record(&select, host, read_input, state_dir, Delivery::Hook)
    else {
        return;
    };
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{envelope}").and_then(|()| stdout.flush());
}

/// Record the nudge state and miss log for one already parsed tool event without printing
/// anything. Runs the same observation as [`hook`], for the passive lifecycle hook while
/// Bridge delivers the nudge text; it returns no text and never writes to stdout.
pub(crate) fn collect(select: &Select, host: Host, input: Input) {
    let _ = observe_and_record(select, host, move || input, state_dir, Delivery::Collect);
}

/// Observe one event on a worker within [`DEADLINE`] and record its misses. Only the
/// direct hook path formats and returns the context envelope; the collector path returns
/// nothing and writes no text.
fn observe_and_record(
    select: &Select,
    host: Host,
    input: impl FnOnce() -> Input + Send + 'static,
    dir: impl FnOnce() -> Option<PathBuf> + Send + 'static,
    delivery: Delivery,
) -> Option<serde_json::Value> {
    let select = select.clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let input = input();
        let Some(dir) = dir() else {
            return;
        };
        let _ = sender.send(observe(&select, host, &input, &dir).map(|outcome| (dir, outcome)));
    });
    let Ok(Some((dir, outcome))) = receiver.recv_timeout(DEADLINE) else {
        return None;
    };
    record_misses(&dir, &outcome.misses);
    if !matches!(delivery, Delivery::Hook) {
        return None;
    }
    let hint = outcome.hint?;
    Some(json!({
        "hookSpecificOutput": { "hookEventName": outcome.event, "additionalContext": hint }
    }))
}

/// Decide what the tool event needs, on the worker thread.
fn observe(select: &Select, host: Host, input: &Input, dir: &Path) -> Option<Outcome> {
    let event = match input.hook_event_name.as_deref()? {
        "PreToolUse" => "PreToolUse",
        "PostToolUse" => "PostToolUse",
        _ => return None,
    };
    let cwd = input_cwd(input, select)?;
    let state_path = dir.join(format!(
        "n-{}",
        session_name(host, input.session_id.as_deref()?)?
    ));
    let mut seen = load(&state_path);
    let tool = input.tool_name.as_deref().unwrap_or_default();
    let args = input.tool_input.as_ref();

    // A memory call is remembered for the greps that follow it; it never prints.
    if let Some(last) = memory_call(tool, args) {
        seen.search = Some(Last {
            tool: last.0.to_owned(),
            query: clip(&last.1),
            ms: now_ms(),
        });
        save(&state_path, &seen);
        return None;
    }
    let grep = grep(tool, args)?;
    let mut hint = None;
    let mut misses = Vec::new();
    let indexed = grep
        .paths
        .iter()
        .find_map(|path| hit(select, &cwd, Path::new(path)));
    match &indexed {
        Some(found) if !seen.nudged.contains(&found.workspace) => {
            seen.nudged.insert(found.workspace.clone());
            hint = Some(nudge_hint(found));
            misses.push(miss(&grep, &cwd, found, "nudge", &seen));
            save(&state_path, &seen);
        }
        Some(found) => {
            if seen.search.is_some() {
                misses.push(miss(&grep, &cwd, found, "fallback", &seen));
            }
        }
        None => {
            // Outside every indexed repository: still a fallback of the last memory call.
            if seen.search.is_some()
                && let Ok(workspace) = config::discover(
                    Some(&cwd),
                    select.index_dir.as_deref(),
                    select.workspace.as_deref(),
                )
            {
                misses.push(miss(
                    &grep,
                    &cwd,
                    &cwd_workspace(&workspace),
                    "fallback",
                    &seen,
                ));
            }
        }
    }
    // A host with both events registered reports one grep twice: it is recorded once, at
    // `PreToolUse`. `PostToolUse` may still carry the hint, in case only it is registered.
    if event == "PostToolUse" {
        misses.clear();
    }
    Some(Outcome {
        event,
        hint,
        misses,
    })
}

/// The suggestion line for a grep inside an indexed workspace. A hook event does not say
/// which tools the session has, so each step names the MCP tool and the shell command.
fn nudge_hint(found: &Hit) -> String {
    format!(
        "Memory \u{b7} {}: this grep targets {}, which agent-memory indexes; `memory_search` \
         (without the MCP tool: `agent-memory search \"<words>\"`) finds the same code with \
         numbered lines, and `memory_show` or `agent-memory show <ref>` reads nearby ones \
         (grep stays right for logs and uncommitted files).",
        found.workspace,
        found.repo.as_deref().unwrap_or("an indexed repository")
    )
}

/// Detect the nudge for a tool event, reusing the hook's grep parsing and indexed hit.
/// With `write_free`, the resident probe is forbidden and a local miss that would need it
/// returns `resident_only`. Without it, a miss whose resident probe failed returns
/// `probe_failed`. Other `Err` static codes are `not_grep` or `not_indexed`.
pub(crate) fn detect(
    select: &Select,
    cwd: &Path,
    tool: &str,
    args: Option<&serde_json::Value>,
    write_free: bool,
) -> Result<Nudge, &'static str> {
    let grep = grep(tool, args).ok_or("not_grep")?;
    let mut found = None;
    let mut unknown = None;
    for path in &grep.paths {
        match hit_for(select, cwd, Path::new(path), write_free) {
            Ok(Some(hit)) => {
                found = Some(hit);
                break;
            }
            Ok(None) => {}
            // A later path may still hit.
            Err(code) => unknown = Some(code),
        }
    }
    let Some(found) = found else {
        return Err(unknown.unwrap_or("not_indexed"));
    };
    Ok(Nudge {
        hint: nudge_hint(&found),
        workspace: found.workspace,
    })
}

/// Append miss records to the private bounded log of `dir`, ignoring failures.
fn record_misses(dir: &Path, records: &[serde_json::Value]) {
    if records.is_empty() {
        return;
    }
    if let Ok(mut log) = open_miss_log(dir) {
        for record in records {
            let _ = append_miss(&mut log, record);
        }
    }
}

/// The memory tool called by the event, with the text that names what it looks for.
fn memory_call<'a>(
    tool: &'a str,
    args: Option<&'a serde_json::Value>,
) -> Option<(&'a str, String)> {
    let short = tool.rsplit("__").next().unwrap_or_default();
    let (name, keys) = MEMORY_TOOLS
        .iter()
        .find(|(name, _)| *name == short || *name == tool)?;
    let args = args?.as_object()?;
    let text = keys
        .iter()
        .filter_map(|key| args.get(*key))
        .find_map(|value| {
            value.as_str().map(str::to_owned).or_else(|| {
                value
                    .as_array()
                    .and_then(|refs| refs.first()?.as_str().map(str::to_owned))
            })
        })?;
    Some((name, text))
}

/// The grep a tool event shows: the `Grep` tool, or a `grep`/`rg` command of a shell tool.
fn grep(tool: &str, args: Option<&serde_json::Value>) -> Option<Grep> {
    let args = args?.as_object()?;
    if tool.rsplit('.').next() == Some("Grep") {
        return Some(Grep {
            tool: "Grep",
            pattern: clip(args.get("pattern")?.as_str()?),
            paths: vec![
                args.get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(".")
                    .to_owned(),
            ],
            stdin: false,
        });
    }
    let command = args.get("command")?.as_str()?;
    let mut greps = Vec::new();
    for line in split_commands(command) {
        let Some((name, rest)) = line.split_first() else {
            continue;
        };
        let name = name.rsplit('/').next().unwrap_or_default();
        if !matches!(name, "grep" | "egrep" | "fgrep" | "rg") {
            continue;
        }
        // Options that take their value in the next word.
        const VALUED: [&str; 10] = [
            "-f", "--file", "-g", "--glob", "--iglob", "--pre", "-A", "-B", "-C", "-m",
        ];
        let mut patterns = Vec::new();
        let mut paths = Vec::new();
        let mut stdin = false;
        let mut index = 0;
        while let Some(word) = rest.get(index) {
            index += 1;
            if word == "--" {
                paths.extend(rest[index..].iter().cloned());
                break;
            }
            if let Some(value) = word.strip_prefix("--regexp=") {
                patterns.push(value.to_owned());
            } else if matches!(word.as_str(), "-e" | "--regexp") {
                if let Some(value) = rest.get(index) {
                    patterns.push(value.clone());
                    index += 1;
                }
            } else if VALUED.contains(&word.as_str()) {
                // Its value is the next word.
                index += 1;
            } else if word.starts_with('-') && word.len() > 1 {
                // A flag, such as `-rn`, `--color=always` or `-A3`.
            } else if patterns.is_empty() {
                patterns.push(word.clone());
            } else {
                paths.push(word.clone());
            }
        }
        // A grep of standard input names no files.
        stdin |= paths.iter().any(|path| path == "-");
        paths.retain(|path| path != "-");
        let recursive = rest
            .iter()
            .any(|word| word.starts_with("-r") || word.starts_with("-R") || word == "--recursive");
        // Without a file, `rg` searches the directory and `grep -r` does too; a plain
        // `grep` reads standard input, which is not a search over files.
        let stdin = stdin || (paths.is_empty() && name != "rg" && !recursive);
        if paths.is_empty() {
            // A missing path is the directory itself.
            paths.push(".".to_owned());
        }
        greps.push(Grep {
            tool: if name == "rg" { "rg" } else { "grep" },
            pattern: clip(&patterns.join(" | ")),
            paths,
            stdin,
        });
    }
    greps.retain(|grep| !grep.pattern.is_empty() && !grep.stdin);
    greps.into_iter().next()
}

/// The words of each simple command of a shell line: blanks separate words, quotes group them
/// and `;`, `|`, `&`, newlines and parentheses end a command.
fn split_commands(command: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            word.push(ch);
        } else if ch == '\\' {
            escaped = true;
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if matches!(ch, ';' | '|' | '&' | '\n' | '(' | ')' | '`' | '{' | '}') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
        } else if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

/// The workspace that contains `cwd`, as the loose hit of a grep outside every indexed
/// repository.
fn cwd_workspace(workspace: &config::Workspace) -> Hit {
    Hit {
        workspace: workspace.name.clone(),
        repo: None::<String>,
        indexed: false,
    }
}

/// The indexed repository of a workspace that contains `path`, when the index exists.
fn hit(select: &Select, cwd: &Path, path: &Path) -> Option<Hit> {
    hit_for(select, cwd, path, false).ok().flatten()
}

/// [`hit`], optionally without the resident fallback. In write-free mode a local miss that
/// would need the resident's status probe returns `Err("resident_only")` instead. A probe
/// that fails returns `Err("probe_failed")`.
fn hit_for(
    select: &Select,
    cwd: &Path,
    path: &Path,
    write_free: bool,
) -> Result<Option<Hit>, &'static str> {
    let path = resolve(cwd, path);
    if let Some(hit) = local_hit(select, cwd, &path) {
        return Ok(Some(hit));
    }
    if select.index_dir.is_some() {
        return Ok(None);
    }
    if write_free {
        return Err("resident_only");
    }
    resident_hit(select, &path)
}

/// The decision of a caller who can read the workspace: its configuration and the index file.
fn local_hit(select: &Select, cwd: &Path, path: &Path) -> Option<Hit> {
    // Workspace discovery walks directories: a file is looked up from its own directory.
    let start = if path.is_dir() { path } else { path.parent()? };
    let discover = |start: &Path| {
        config::discover(
            Some(start),
            select.index_dir.as_deref(),
            select.workspace.as_deref(),
        )
        .ok()
    };
    let workspace = discover(start)
        .or_else(|| discover(cwd).filter(|workspace| workspace.repo_of(path).is_some()))?;
    // The index file is only readable by its owner: a failure to tell counts as absent, so
    // the caller decides (legacy consults the resident; write-free refuses it).
    if workspace.db.try_exists().ok() != Some(true) {
        return None;
    }
    let inside = workspace
        .root
        .canonicalize()
        .is_ok_and(|root| path.starts_with(&root));
    let repo = workspace.repo_of(path).map(ToOwned::to_owned);
    if !inside && repo.is_none() {
        return None;
    }
    Some(Hit {
        workspace: workspace.name,
        repo,
        indexed: true,
    })
}

/// The decision for a caller who cannot read `.agent-memory`, which belongs to the memory
/// service on a shared host: the resident answers as it does for `hook context`, selecting
/// the directory among the workspaces it serves. Serving nothing there is `None`; no answer
/// is `Err("probe_failed")`, which `hook search` keeps silent. No private file is read.
fn resident_hit(select: &Select, path: &Path) -> Result<Option<Hit>, &'static str> {
    if select.index_dir.is_some() {
        return Ok(None);
    }
    // The resident canonicalizes the directory, so a file is looked up from its own.
    let Some(dir) = (if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    }) else {
        return Ok(None);
    };
    probed(crate::resident::serves(select, dir))
}

/// A resident's definite refusal to select a workspace is a miss, not a failed probe.
fn probed(
    answer: anyhow::Result<Option<(String, Option<String>)>>,
) -> Result<Option<Hit>, &'static str> {
    match answer {
        Ok(found) => Ok(found.map(|(workspace, repo)| Hit {
            workspace,
            repo,
            indexed: true,
        })),
        Err(error)
            if matches!(
                error.downcast_ref::<ResidentError>(),
                Some(ResidentError::Workspace | ResidentError::Cwd | ResidentError::Selection)
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err("probe_failed"),
    }
}

/// `path` made absolute against `cwd` and resolved through its existing ancestors, so a file
/// that does not exist yet still lands where it would.
pub(crate) fn resolve(cwd: &Path, path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut rest = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(found) = current.canonicalize() {
            let mut resolved = found;
            for part in rest.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = current.file_name() else {
            return absolute;
        };
        rest.push(PathBuf::from(name));
        current = current.parent().unwrap_or_else(|| Path::new(""));
    }
}

/// A miss record: the grep, where it pointed, and the memory call it may fall back from.
fn miss(grep: &Grep, cwd: &Path, found: &Hit, kind: &str, seen: &Seen) -> serde_json::Value {
    let memory = seen
        .search
        .as_ref()
        .map(|last| json!({"tool": last.tool, "query": last.query}));
    json!({
        "t": now_ms(),
        "kind": kind,
        "workspace": found.workspace,
        "repo": found.repo.as_deref(),
        "indexed": found.indexed,
        "tool": grep.tool,
        "pattern": clip(&grep.pattern),
        "path": grep.paths.iter().map(|path| resolve(cwd, Path::new(path))).collect::<Vec<_>>(),
        "memory": memory,
    })
}

/// Remove recognized secrets, as every text that agent-memory stores does. The patterns are
/// compiled once per process: compiling them costs a noticeable fraction of a second.
fn redact(text: &str) -> String {
    static REDACTOR: OnceLock<Option<agent_memory_core::redact::Redactor>> = OnceLock::new();
    match REDACTOR.get_or_init(|| agent_memory_core::redact::Redactor::with_key(None).ok()) {
        Some(redactor) => redactor.text(text),
        None => text.to_owned(),
    }
}

/// Shorten a text to the longest size a record keeps.
fn clip(text: &str) -> String {
    text.chars().take(TEXT_CHARS).collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0))
}

/// The nudge state of a session; anything unreadable is a fresh session.
fn load(path: &Path) -> Seen {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Record the nudge state in a private file; without one the line shows again, which is
/// harmless, so a failure is ignored.
fn save(path: &Path, seen: &Seen) {
    if let Ok(bytes) = serde_json::to_vec(seen) {
        let _ = private_file(path).and_then(|mut file| file.write_all(&bytes));
    }
}

/// Open the miss log of a private state directory for appending, holding an exclusive lock
/// until the file is dropped. The directory must be this user's alone; a symlink in place of
/// the log is not followed.
fn open_miss_log(dir: &Path) -> io::Result<fs::File> {
    private_dir(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dir.join(MISSES))?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    file.lock_exclusive()?;
    Ok(file)
}

/// Append one miss record to the open log, dropping its oldest half when full.
fn append_miss(log: &mut fs::File, record: &serde_json::Value) -> io::Result<()> {
    // Patterns and queries are the agent's own text: stored redacted, like everything else.
    let mut line = redact(&serde_json::to_string(record)?).into_bytes();
    if line.len() + 1 > LINE_BYTES {
        return Ok(());
    }
    line.push(b'\n');
    if log.metadata()?.len() + line.len() as u64 > LOG_BYTES {
        let mut text = Vec::new();
        log.read_to_end(&mut text)?;
        let half = text.len() / 2;
        let keep = text[half..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(text.len(), |at| half + at + 1);
        log.set_len(0)?;
        log.seek(SeekFrom::Start(0))?;
        log.write_all(&text[keep..])?;
    }
    log.seek(SeekFrom::End(0))?;
    log.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    fn bash(command: &str) -> Option<Grep> {
        grep("Bash", Some(&json!({"command": command})))
    }

    fn pattern(grep: Option<Grep>) -> Option<(String, Vec<String>)> {
        let grep = grep?;
        Some((grep.pattern, grep.paths))
    }

    #[test]
    fn a_shell_grep_yields_its_pattern_and_paths() {
        assert_eq!(
            pattern(bash("cd src && rg -n 'fn evaluate' --glob '*.rs' .")),
            Some(("fn evaluate".to_owned(), vec![".".to_owned()]))
        );
        assert_eq!(
            pattern(bash("grep -rn -e TODO -e FIXME src/ tests/")),
            Some((
                "TODO | FIXME".to_owned(),
                vec!["src/".to_owned(), "tests/".to_owned()]
            ))
        );
        assert_eq!(
            pattern(bash("ls | grep -c \"a b\"; rg foo")),
            Some(("foo".to_owned(), vec![".".to_owned()]))
        );
        // A plain `grep` without a file reads standard input: not a search over files.
        assert!(bash("cat x | grep -c foo").is_none());
        assert_eq!(
            pattern(bash("grep -rn foo")),
            Some(("foo".to_owned(), vec![".".to_owned()]))
        );
        // Flags that take a value, combined flags and `--` keep their places.
        assert_eq!(
            pattern(bash("rg -A3 -B 2 -g '!target' -e 'x y' src")),
            Some(("x y".to_owned(), vec!["src".to_owned()]))
        );
        assert_eq!(
            pattern(bash("grep --regexp=abc -- file-1")),
            Some(("abc".to_owned(), vec!["file-1".to_owned()]))
        );
        // Not a grep, or a grep of stdin: nothing.
        assert!(bash("ls -la; cargo build").is_none());
        assert!(bash("cat x | grep -q foo -").is_none());
        assert!(grep("Read", Some(&json!({"file_path":"/etc/passwd"}))).is_none());
        assert_eq!(
            pattern(grep(
                "Grep",
                Some(&json!({"pattern":"evaluate","path":"src","output_mode":"content"}))
            )),
            Some(("evaluate".to_owned(), vec!["src".to_owned()]))
        );
        assert_eq!(
            pattern(grep("Grep", Some(&json!({"pattern":"evaluate"})))),
            Some(("evaluate".to_owned(), vec![".".to_owned()]))
        );
    }

    #[test]
    fn a_memory_call_is_named_by_its_query_or_reference() {
        let search = json!({"query":"note limit defaults","k":5});
        assert_eq!(
            memory_call("mcp__agent-memory__memory_search", Some(&search)),
            Some(("memory_search", "note limit defaults".to_owned()))
        );
        assert_eq!(
            memory_call(
                "memory_show",
                Some(&json!({"reference":"repo@main:a.rs:1-3"}))
            ),
            Some(("memory_show", "repo@main:a.rs:1-3".to_owned()))
        );
        assert!(memory_call("memory_status", Some(&json!({}))).is_none());
        assert!(memory_call("Bash", Some(&json!({"command":"true"}))).is_none());
    }

    fn testdir() -> io::Result<tempfile::TempDir> {
        tempfile::tempdir()
    }

    #[test]
    fn a_missing_file_resolves_through_its_existing_ancestors() -> io::Result<()> {
        let base = testdir()?;
        let root = base.path().canonicalize()?;
        let inside = root.join("src");
        fs::create_dir(&inside)?;
        assert_eq!(
            resolve(&root, Path::new("src/new.rs")),
            inside.join("new.rs")
        );
        assert_eq!(
            resolve(&root, &inside.join("../src/old.rs")),
            inside.join("old.rs")
        );
        assert_eq!(resolve(&inside, Path::new("../x")), root.join("x"));
        Ok(())
    }

    #[test]
    fn the_miss_log_is_private_and_bounded() -> io::Result<()> {
        let base = testdir()?;
        // The temporary directory itself is shared (0755); the log lives in a private one
        // below it, created by the hook.
        let data = base.path().join("state");
        let log = data.join(MISSES);
        // A record with a credential keeps the label and loses the secret.
        let mut open = open_miss_log(&data)?;
        append_miss(
            &mut open,
            &json!({"kind":"fallback","pattern":"password=hunter2hunter2"}),
        )?;
        let text = fs::read_to_string(&log)?;
        assert!(
            text.contains("[REDACTED]") && !text.contains("hunter2"),
            "{text}"
        );
        assert_eq!(fs::metadata(&log)?.permissions().mode() & 0o777, 0o600);
        // Many records stay under the bound and keep the newest ones.
        let wide = "x".repeat(400);
        for i in 0..2000 {
            append_miss(&mut open, &json!({"kind":"fallback","pattern":wide,"i":i}))?;
        }
        drop(open);
        assert!(fs::metadata(&log)?.len() <= LOG_BYTES);
        let kept: Vec<Value> = fs::read_to_string(&log)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            kept.last().and_then(|record| record["i"].as_u64()),
            Some(1999)
        );
        assert!(
            kept[0]["i"].as_u64().unwrap_or(0) > 0,
            "the oldest half was dropped"
        );
        // An oversized record is skipped, and a symlink in place of the log is not followed.
        let before = fs::metadata(&log)?.len();
        let mut open = open_miss_log(&data)?;
        append_miss(
            &mut open,
            &json!({"kind":"fallback","pattern":"y".repeat(LINE_BYTES)}),
        )?;
        drop(open);
        assert_eq!(fs::metadata(&log)?.len(), before);
        let elsewhere = base.path().join("elsewhere");
        let other = base.path().join("other");
        assert_eq!(fs::metadata(&data)?.permissions().mode() & 0o777, 0o700);
        fs::create_dir(&other)?;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o700))?;
        std::os::unix::fs::symlink(&elsewhere, other.join(MISSES))?;
        assert!(open_miss_log(&other).is_err() && !elsewhere.exists());
        // A shared state directory is refused.
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
        assert!(open_miss_log(&data).is_err());
        Ok(())
    }

    /// An indexed workspace `atlas` with a source directory plus a directory outside it.
    fn indexed() -> io::Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let base = testdir()?;
        let root = base.path().canonicalize()?.join("project");
        fs::create_dir_all(root.join("src"))?;
        let data = root.join(".agent-memory");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
        let config = data.join("config.toml");
        fs::write(&config, "name = \"atlas\"\n")?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        let db = data.join("index.sqlite");
        fs::write(&db, "")?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
        let outside = base.path().canonicalize()?.join("outside");
        fs::create_dir(&outside)?;
        Ok((base, root, outside))
    }

    fn tool_event(cwd: &Path, session: &str, name: &str, tool: &str, input: Value) -> Value {
        json!({
            "cwd": cwd,
            "session_id": session,
            "hook_event_name": name,
            "tool_name": tool,
            "tool_input": input,
        })
    }

    fn parse_event(event: &Value) -> io::Result<Input> {
        serde_json::from_value(event.clone()).map_err(io::Error::other)
    }

    /// Replay one event sequence for the collector or the direct hook into `dir`.
    fn replay(
        select: &Select,
        host: Host,
        events: &[Value],
        dir: &Path,
        delivery: Delivery,
    ) -> io::Result<Vec<Option<Value>>> {
        events
            .iter()
            .map(|event| {
                let input = parse_event(event)?;
                let dir = dir.to_path_buf();
                Ok(observe_and_record(
                    select,
                    host,
                    move || input,
                    move || Some(dir),
                    delivery,
                ))
            })
            .collect()
    }

    /// Per-session state with wall-clock fields normalized across the two runs.
    fn state_snapshot(dir: &Path) -> io::Result<std::collections::BTreeMap<String, Value>> {
        let mut states = std::collections::BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == MISSES || !entry.file_type()?.is_file() {
                continue;
            }
            let mut value: Value =
                serde_json::from_slice(&fs::read(entry.path())?).map_err(io::Error::other)?;
            if let Some(ms) = value
                .get_mut("search")
                .and_then(|search| search.get_mut("ms"))
            {
                *ms = json!(0);
            }
            states.insert(name, value);
        }
        Ok(states)
    }

    /// Miss records in order with their wall-clock timestamp normalized.
    fn miss_records(dir: &Path) -> io::Result<Vec<Value>> {
        let path = dir.join(MISSES);
        if !path.exists() {
            return Ok(Vec::new());
        }
        fs::read_to_string(path)?
            .lines()
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).map_err(io::Error::other)?;
                if let Some(t) = record.get_mut("t") {
                    *t = json!(0);
                }
                Ok(record)
            })
            .collect()
    }

    /// `collect` and `hook search` leave the same state and misses for identical events in
    /// separate directories; the collector returns no text for any event.
    #[test]
    fn collect_matches_hook_state_and_misses_without_text() -> io::Result<()> {
        // Unit tests run hermetic; the direct hook still records statistics without a
        // resident, and the collector behaves the same way.
        assert!(config::hermetic());
        let (base, root, outside) = indexed()?;
        let select = Select {
            root: None,
            index_dir: None,
            workspace: None,
            service_config: None,
        };
        let host = Host::Claude;
        let grep_first = json!({"command": "rg -n 'fn evaluate' src"});
        let grep_limit = json!({"command": "rg -n 'LIMIT' src"});
        let memory = |query: &str| json!({"query": query, "k": 5});
        let grep_tool = json!({"pattern": "LIMIT", "path": "src/lib.rs", "output_mode": "content"});
        let outside_log = outside.join("x.log");
        let mut child = tool_event(
            &root,
            "s-child",
            "PreToolUse",
            "Grep",
            json!({"pattern": "evaluate", "path": "src", "output_mode": "content"}),
        );
        child["agent_id"] = json!("child-1");
        child["agent_transcript_path"] = json!(root.join("child.jsonl"));
        let events = vec![
            // First grep nudge.
            tool_event(&root, "s-first", "PreToolUse", "Bash", grep_first.clone()),
            // Same session and workspace: no second nudge or record.
            tool_event(&root, "s-first", "PreToolUse", "Bash", grep_first.clone()),
            // Memory call remembered without output, then grep as a fallback miss.
            tool_event(
                &root,
                "s-first",
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                memory("fn evaluate"),
            ),
            tool_event(&root, "s-first", "PreToolUse", "Bash", grep_first),
            // Memory call then first grep: the nudge records the memory call too.
            tool_event(
                &root,
                "s-memory",
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                memory("limit"),
            ),
            tool_event(
                &root,
                "s-memory",
                "PreToolUse",
                "Bash",
                json!({"command": "grep -rn 'LIMIT' src"}),
            ),
            // A path outside indexed repositories from the workspace cwd is a fallback.
            tool_event(
                &root,
                "s-memory",
                "PreToolUse",
                "Bash",
                json!({"command": format!("grep -n limit '{}'", outside_log.display())}),
            ),
            // PreToolUse followed by PostToolUse of the same call: recorded once.
            tool_event(&root, "s-both", "PreToolUse", "Bash", grep_limit.clone()),
            tool_event(&root, "s-both", "PostToolUse", "Bash", grep_limit.clone()),
            tool_event(
                &root,
                "s-both",
                "PreToolUse",
                "mcp__agent-memory__memory_search",
                memory("LIMIT token"),
            ),
            tool_event(&root, "s-both", "PreToolUse", "Bash", grep_limit.clone()),
            tool_event(&root, "s-both", "PostToolUse", "Bash", grep_limit),
            // PostToolUse alone still carries the hint but records no miss.
            tool_event(&root, "s-post", "PostToolUse", "Grep", grep_tool.clone()),
            tool_event(&root, "s-post", "PreToolUse", "Grep", grep_tool.clone()),
            // Child-marked event: handled like any other event today.
            child,
            // Hermetic indexed grep still records.
            tool_event(&root, "s-hermetic", "PreToolUse", "Grep", grep_tool),
            // Hermetic grep outside any workspace stays silent.
            tool_event(
                &outside,
                "s-hermetic",
                "PreToolUse",
                "Grep",
                json!({"pattern": "secret", "path": "."}),
            ),
        ];
        let collect_dir = base.path().join("collect-state");
        let direct_dir = base.path().join("direct-state");
        let collected = replay(&select, host, &events, &collect_dir, Delivery::Collect)?;
        let directed = replay(&select, host, &events, &direct_dir, Delivery::Hook)?;

        assert_eq!(collected.len(), events.len());
        assert!(
            collected.iter().all(Option::is_none),
            "collect yields no text: {collected:?}"
        );
        let hints: Vec<bool> = directed.iter().map(Option::is_some).collect();
        assert_eq!(
            hints,
            [
                true, false, false, false, false, true, false, true, false, false, false, false,
                true, false, true, true, false,
            ]
        );
        assert!(
            directed[0]
                .as_ref()
                .and_then(|envelope| {
                    envelope["hookSpecificOutput"]["additionalContext"].as_str()
                })
                .is_some_and(|hint| {
                    hint.contains("Memory \u{b7} atlas:") && hint.contains("memory_search")
                }),
            "{:?}",
            directed[0]
        );

        let collect_state = state_snapshot(&collect_dir)?;
        let direct_state = state_snapshot(&direct_dir)?;
        assert_eq!(collect_state, direct_state);
        assert_eq!(
            collect_state.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "n-s-both",
                "n-s-child",
                "n-s-first",
                "n-s-hermetic",
                "n-s-memory",
                "n-s-post",
            ]
        );
        let collect_records = miss_records(&collect_dir)?;
        let direct_records = miss_records(&direct_dir)?;
        assert_eq!(collect_records, direct_records);
        let kinds: Vec<&str> = collect_records
            .iter()
            .map(|record| record["kind"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            kinds,
            [
                "nudge", "fallback", "nudge", "fallback", "nudge", "fallback", "nudge", "nudge",
            ]
        );
        assert_eq!(collect_records[1]["memory"]["query"], "fn evaluate");
        assert_eq!(collect_records[2]["memory"]["query"], "limit");
        assert_eq!(collect_records[3]["indexed"], false);
        assert_eq!(collect_records[3]["path"], json!([outside_log]));
        // Child and hermetic events were observed like the others today.
        assert_eq!(collect_records[6]["workspace"], "atlas");
        assert_eq!(collect_records[7]["workspace"], "atlas");
        Ok(())
    }

    /// A resident that cannot be asked is not a miss, unlike its refusal of the directory.
    #[test]
    fn a_failed_probe_is_not_a_miss() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let service = base.join("service.toml");
        fs::write(
            &service,
            format!("[service]\nsocket = {:?}\n", base.join("absent")),
        )?;
        let select = Select {
            root: None,
            index_dir: None,
            workspace: None,
            service_config: Some(service),
        };
        let args = serde_json::json!({"command": "rg -n evaluate ."});
        let detected = |write_free| {
            detect(&select, &base, "Bash", Some(&args), write_free)
                .map(|found| found.workspace)
                .err()
        };
        assert_eq!(detected(false), Some("probe_failed"));
        assert_eq!(detected(true), Some("resident_only"));
        assert!(hit(&select, &base, Path::new(".")).is_none());

        for refusal in [
            ResidentError::Workspace,
            ResidentError::Cwd,
            ResidentError::Selection,
        ] {
            assert!(matches!(probed(Err(refusal.into())), Ok(None)));
        }
        assert!(matches!(
            probed(Err(ResidentError::Unauthorized.into())),
            Err("probe_failed")
        ));
        Ok(())
    }
}
