//! What the caller's own checkout no longer matches in an answer: shown files whose local
//! content differs from the indexed revision, and a checkout HEAD that is not indexed.
//!
//! It runs only in the client process (CLI or MCP stdio), as the caller, never in the
//! resident, and only adds lines to a rendered answer: nothing local is indexed or sent.
//! Git reads objects and hashes files without filters, hooks, fsmonitor or lazy fetches.
//! A check that fails or times out says so; silence is not a claim that a file is unchanged.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::Write as _,
    future::Future,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_memory_core::reference::{file_refs, valid_base, valid_oid};
use agent_memory_mcp::{MAX_TEXT, Method, NEXT_CURSOR, Page};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

/// Time all Git calls of one phase may take together.
const DEADLINE: Duration = Duration::from_millis(1500);
/// Most shown files compared per answer.
const MAX_REFS: usize = 40;
/// Most files named in the marker.
const NAMED: usize = 5;
/// A local file larger than this differs from any indexed file, which is at most 1 MB.
const MAX_LOCAL: u64 = 4 * 1024 * 1024;
/// Branches idle longer than this are left out by default (`[branches].idle_days`).
const IDLE_DAYS: u64 = 14;

/// The facts of the published snapshot, as the status report and `last_build` carry them.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Facts {
    /// Member repository of the caller's working directory, when the service knows it.
    repo: Option<String>,
    revisions: BTreeMap<String, Vec<String>>,
    worktrees: BTreeMap<String, BTreeMap<String, String>>,
    bases: BTreeMap<String, String>,
    warnings: Vec<String>,
}

/// One checkout on the caller's side.
struct Checkout {
    root: PathBuf,
    head: String,
    branch: Option<String>,
    /// A linked worktree rather than the repository's main checkout.
    linked: bool,
    /// The member this checkout stands for, when its directory name says so.
    member: Option<String>,
}

/// One shown file: repository, displayed revision and path.
type Shown = (String, String, String);

/// An answer whose shown files can be compared with a checkout of the caller.
pub(crate) struct Scan {
    refs: Vec<Shown>,
    checkouts: Vec<Checkout>,
    program: OsString,
}

/// Lines to add to an answer.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Marker {
    /// Shown files whose local content differs, as `repo@rev:path`.
    changed: Vec<String>,
    /// Why the checkout HEAD is not indexed.
    unindexed: Option<String>,
    /// Why nothing could be checked.
    unchecked: Option<String>,
}

/// The refs of an answer: every `repo@rev:path` in its text, then the requested ones.
fn shown(text: &str, requested: &[&str]) -> Vec<Shown> {
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    for found in std::iter::once(text)
        .chain(requested.iter().copied())
        .flat_map(file_refs)
    {
        let item = (
            found.repo.to_owned(),
            found.rev.to_owned(),
            found.path.to_owned(),
        );
        if seen.insert(item.clone()) {
            refs.push(item);
        }
        if refs.len() == MAX_REFS {
            break;
        }
    }
    refs
}

/// Bounded Git runs in a checkout of the caller.
struct Git<'a> {
    program: &'a OsString,
    deadline: Instant,
}

impl Git<'_> {
    /// Run one read-only command; returns its exit code and output. The input and the
    /// output of every command used here stay far below a pipe buffer.
    fn run(&self, root: &Path, args: &[&str], input: &str) -> Result<(i32, String)> {
        ensure!(Instant::now() < self.deadline, "Git timed out");
        let mut child = Command::new(self.program)
            .args(["--no-pager", "--no-optional-locks", "--no-replace-objects"])
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "protocol.allow=never"])
            .arg("-C")
            .arg(root)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Git is unavailable")?;
        if let Some(mut stdin) = child.stdin.take() {
            // A command that exits without reading its input is judged by its status.
            let _ = stdin.write_all(input.as_bytes());
        }
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= self.deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Git timed out");
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let mut output = String::new();
        if let Some(stdout) = child.stdout.take() {
            stdout.take(1 << 20).read_to_string(&mut output)?;
        }
        Ok((status.code().unwrap_or(-1), output))
    }

    /// The checkout that contains `dir`, linked worktrees included.
    fn checkout(&self, dir: &Path) -> Option<Checkout> {
        let (code, output) = self
            .run(
                dir,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--show-toplevel",
                    "--git-dir",
                    "--git-common-dir",
                    "HEAD",
                    "--symbolic-full-name",
                    "HEAD",
                ],
                "",
            )
            .ok()?;
        let lines: Vec<_> = output.lines().collect();
        let [root, git_dir, common, head, name] = lines[..] else {
            return None;
        };
        (code == 0 && valid_oid(head, 40)).then(|| Checkout {
            root: PathBuf::from(root),
            head: head.to_owned(),
            branch: name.strip_prefix("refs/heads/").map(str::to_owned),
            linked: git_dir != common,
            member: None,
        })
    }

    /// Object IDs of `rev:path` or `rev^{commit}` names, `None` for a missing one.
    fn objects(&self, root: &Path, names: &[String]) -> Result<Vec<Option<String>>> {
        let input: String = names.iter().map(|name| format!("{name}\n")).collect();
        let (code, output) = self.run(root, &["cat-file", "--batch-check"], &input)?;
        ensure!(code == 0, "Git cannot read the checkout");
        let ids: Vec<_> = output
            .lines()
            .map(|line| {
                let mut fields = line.split(' ');
                let oid = fields.next().filter(|oid| valid_oid(oid, 40))?;
                matches!(fields.next(), Some("blob" | "commit")).then(|| oid.to_owned())
            })
            .collect();
        ensure!(ids.len() == names.len(), "unexpected Git object listing");
        Ok(ids)
    }

    fn ancestor(&self, root: &Path, rev: &str, of: &str) -> Result<bool> {
        let (code, _) = self.run(root, &["merge-base", "--is-ancestor", rev, of], "")?;
        Ok(code == 0)
    }
}

impl Scan {
    /// Find the shown files of an answer and the caller's checkouts: the member checkouts
    /// directly under `cwd` when it is a project directory, else the checkout containing
    /// `cwd`. `None` when there is nothing to compare with.
    pub(crate) fn new(text: &str, requested: &[&str], cwd: &Path) -> Option<Self> {
        Self::with_git(text, requested, cwd, "git".into(), DEADLINE)
    }

    fn with_git(
        text: &str,
        requested: &[&str],
        cwd: &Path,
        program: OsString,
        deadline: Duration,
    ) -> Option<Self> {
        let refs = shown(text, requested);
        let git = Git {
            program: &program,
            deadline: Instant::now() + deadline,
        };
        // A project directory holds member checkouts, whatever repository encloses it.
        let members: BTreeSet<&str> = refs.iter().map(|(repo, ..)| repo.as_str()).collect();
        let mut checkouts: Vec<Checkout> = members
            .into_iter()
            .filter(|member| cwd.join(member).join(".git").exists())
            .filter_map(|member| {
                Some(Checkout {
                    member: Some(member.to_owned()),
                    ..git.checkout(&cwd.join(member))?
                })
            })
            .collect();
        // Outside a repository there is no `.git` above, and Git need not run.
        if checkouts.is_empty() && cwd.ancestors().any(|dir| dir.join(".git").exists()) {
            checkouts.extend(git.checkout(cwd));
        }
        (!checkouts.is_empty()).then_some(Self {
            refs,
            checkouts,
            program,
        })
    }

    /// Compare with the snapshot facts. Without facts, or when Git fails, the marker says
    /// that local changes were not checked.
    pub(crate) fn finish(&self, facts: Option<&serde_json::Value>) -> Marker {
        self.finish_within(facts, DEADLINE)
    }

    fn finish_within(&self, facts: Option<&serde_json::Value>, deadline: Duration) -> Marker {
        let git = Git {
            program: &self.program,
            deadline: Instant::now() + deadline,
        };
        let unchecked = |reason: &str| Marker {
            unchecked: (!self.refs.is_empty()).then(|| reason.to_owned()),
            ..Marker::default()
        };
        let Some(facts) = facts.and_then(|facts| Facts::deserialize(facts).ok()) else {
            return unchecked("the index state is unavailable");
        };
        let mut marker = Marker::default();
        for checkout in &self.checkouts {
            if let Err(error) = self.compare(&git, checkout, &facts, &mut marker) {
                return unchecked(&error.to_string());
            }
        }
        marker
    }

    fn compare(
        &self,
        git: &Git<'_>,
        checkout: &Checkout,
        facts: &Facts,
        marker: &mut Marker,
    ) -> Result<()> {
        let Some(repo) = self.member(git, checkout, facts)? else {
            return Ok(());
        };
        let Some(base) = facts.revisions.get(&repo).and_then(|revs| revs.first()) else {
            return Ok(());
        };
        // A base alias names the indexed base; other revisions are commits.
        let refs: Vec<(&Shown, &str)> = self
            .refs
            .iter()
            .filter(|(name, ..)| *name == repo)
            .map(|item| {
                let rev = if valid_base(&item.1) { base } else { &item.1 };
                (item, rev.as_str())
            })
            .collect();
        let names: Vec<String> = refs
            .iter()
            .flat_map(|((_, _, path), rev)| [format!("{rev}^{{commit}}"), format!("{rev}:{path}")])
            .collect();
        let objects = git.objects(&checkout.root, &names)?;
        let mut local = Vec::new();
        for (((_, shown_rev, path), _), found) in refs.iter().zip(objects.chunks(2)) {
            let name = format!("{repo}@{shown_rev}:{path}");
            ensure!(
                found[0].is_some(),
                "the checkout lacks the indexed commit of {name}"
            );
            // A ref that names no file at its own revision is not a shown file.
            let Some(indexed) = &found[1] else { continue };
            let file = checkout.root.join(path);
            match file.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    marker.changed.push(format!("{name} (missing)"));
                }
                Err(error) => return Err(error).context("a local file is unreadable"),
                Ok(metadata) if !metadata.is_file() || metadata.len() > MAX_LOCAL => {
                    marker.changed.push(name);
                }
                Ok(_) => local.push((name, file, indexed)),
            }
        }
        if !local.is_empty() {
            let input: String = local
                .iter()
                .map(|(_, file, _)| format!("{}\n", file.display()))
                .collect();
            let (code, output) = git.run(
                &checkout.root,
                &["hash-object", "--no-filters", "--stdin-paths"],
                &input,
            )?;
            ensure!(
                code == 0 && output.lines().count() == local.len(),
                "Git cannot hash the local files"
            );
            for ((name, _, indexed), hashed) in local.into_iter().zip(output.lines()) {
                if hashed != indexed.as_str() {
                    marker.changed.push(name);
                }
            }
        }
        // A project directory has many checkouts; only the caller's own HEAD is worth a line.
        if checkout.member.is_none() {
            marker.unindexed = unindexed(git, checkout, facts, &repo)?;
        }
        Ok(())
    }

    /// Which member a checkout belongs to: the directory or service says so, else the one
    /// member whose indexed base commit the checkout holds.
    fn member(&self, git: &Git<'_>, checkout: &Checkout, facts: &Facts) -> Result<Option<String>> {
        if let Some(member) = checkout.member.as_ref().or(facts.repo.as_ref()) {
            return Ok(Some(member.clone()));
        }
        let bases: Vec<(&String, String)> = facts
            .revisions
            .iter()
            .filter_map(|(repo, revs)| Some((repo, format!("{}^{{commit}}", revs.first()?))))
            .collect();
        let names: Vec<_> = bases.iter().map(|(_, name)| name.clone()).collect();
        let mut held = bases
            .iter()
            .zip(git.objects(&checkout.root, &names)?)
            .filter(|(_, found)| found.is_some())
            .map(|((repo, _), _)| (*repo).clone());
        Ok(held.next().filter(|_| held.next().is_none()))
    }
}

/// Why the checkout HEAD has no indexed revision of its own, or `None` when it needs no
/// note: it is indexed, or the main checkout is merely behind its base.
fn unindexed(
    git: &Git<'_>,
    checkout: &Checkout,
    facts: &Facts,
    repo: &str,
) -> Result<Option<String>> {
    let Some(revs) = facts.revisions.get(repo) else {
        return Ok(None);
    };
    if revs.contains(&checkout.head) {
        return Ok(None);
    }
    let (base, overlays) = revs.split_first().context("no indexed base")?;
    let head = &checkout.head;
    let named = |rev: &str| {
        facts
            .worktrees
            .get(repo)
            .and_then(|names| names.get(rev))
            .map_or_else(|| rev.chars().take(12).collect(), String::clone)
    };
    let line = |reason: String| {
        Ok(Some(format!(
            "HEAD {} of your checkout is not indexed ({reason})",
            &head[..12]
        )))
    };
    let path = checkout.root.display().to_string();
    let skipped = facts.warnings.iter().find_map(|warning| {
        let rest = warning.strip_prefix(&format!("{repo}: skipped "))?;
        rest.split_once(&format!(" ({path}): "))
            .map(|(_, reason)| reason)
            .or_else(|| rest.strip_prefix(&format!("worktree {path}: ")))
    });
    if let Some(reason) = skipped {
        return line(reason.to_owned());
    }
    if git.ancestor(&checkout.root, head, base)? {
        if !checkout.linked {
            return Ok(None);
        }
        let alias = facts
            .bases
            .get(repo)
            .map_or(agent_memory_core::source::DEFAULT_BASE, String::as_str);
        return line(format!("already contained in {alias}"));
    }
    if !checkout.linked {
        return line("the main checkout is not indexed as a branch".into());
    }
    for overlay in overlays {
        // The overlay commit may be newer than this checkout knows; that is no ancestor.
        if git.ancestor(&checkout.root, head, overlay)? {
            return line(format!("covered by the indexed branch {}", named(overlay)));
        }
    }
    let directory = checkout.root.file_name().and_then(|name| name.to_str());
    if overlays.iter().any(|overlay| {
        let name = named(overlay);
        checkout.branch.as_deref() == Some(name.as_str()) || directory == Some(name.as_str())
    }) {
        return line("only an older commit of this branch is, until the next refresh".into());
    }
    let (_, time) = git.run(&checkout.root, &["log", "-1", "--format=%ct", head], "")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let days = time
        .trim()
        .parse::<u64>()
        .map_or(0, |time| now.saturating_sub(time) / 86_400);
    if days > IDLE_DAYS {
        return line(format!(
            "its last commit is {days} days old, and idle branches are left out"
        ));
    }
    line("the last refresh did not include it, or it is outside the branch roots".into())
}

/// Longest wait for the index facts.
const FACTS_DEADLINE: Duration = Duration::from_secs(2);

/// Mark a page against the caller's checkout at `cwd`, on the blocking pool. `facts` is
/// awaited only when there is a checkout to compare with.
pub(crate) async fn mark_page(
    page: &mut Page,
    requested: Vec<String>,
    cwd: PathBuf,
    reserved: usize,
    facts: impl Future<Output = Option<serde_json::Value>>,
) {
    let text = page.text.clone();
    let scan = tokio::task::spawn_blocking(move || {
        let requested: Vec<&str> = requested.iter().map(String::as_str).collect();
        Scan::new(&text, &requested, &cwd)
    })
    .await;
    let Ok(Some(scan)) = scan else {
        return;
    };
    let facts = tokio::time::timeout(FACTS_DEADLINE, facts).await;
    let facts = facts.ok().flatten();
    if let Ok(marker) = tokio::task::spawn_blocking(move || scan.finish(facts.as_ref())).await {
        marker.mark(page, reserved);
    }
}

/// The refs a read asked for by name, for methods whose answers are marked; `None` for
/// every other method.
pub(crate) fn requested(method: &Method) -> Option<Vec<String>> {
    match method {
        Method::Search(_) => Some(Vec::new()),
        // A note or report shows no file.
        Method::Show(args) => args
            .reference
            .contains('@')
            .then(|| vec![args.reference.clone()]),
        Method::ShowBatch(args) => Some(args.refs.clone()),
        Method::Pack(args) => Some(args.refs.clone()),
        _ => None,
    }
}

impl Marker {
    /// Put the marker first in a page when it fits the reply bound, leaving `reserved`
    /// bytes for a notice. The page itself is never shortened, so its cursor stays valid.
    pub(crate) fn mark(&self, page: &mut Page, reserved: usize) {
        let cursor = page
            .cursor
            .as_ref()
            .map_or(0, |cursor| NEXT_CURSOR.len() + cursor.len() + 2);
        let room = MAX_TEXT.saturating_sub(page.text.len() + cursor + reserved);
        page.text.insert_str(0, &self.lines(room));
    }

    /// The marker lines, shortened until they fit `room` bytes; empty when nothing fits or
    /// there is nothing to say.
    pub(crate) fn lines(&self, room: usize) -> String {
        let mut full = String::new();
        if !self.changed.is_empty() {
            let _ = write!(
                full,
                "Differs in your checkout, check the local file: {}",
                self.changed[..self.changed.len().min(NAMED)].join(", ")
            );
            if self.changed.len() > NAMED {
                let _ = write!(full, " (+{} more)", self.changed.len() - NAMED);
            }
            full.push('\n');
        }
        let mut short = String::new();
        if !self.changed.is_empty() {
            let _ = writeln!(
                short,
                "{} shown files differ locally; check them.",
                self.changed.len()
            );
        }
        if let Some(reason) = &self.unindexed {
            let _ = writeln!(full, "{reason}; results show the base and other branches.");
            short.push_str("Your HEAD is not indexed.\n");
        }
        if let Some(reason) = &self.unchecked {
            let _ = writeln!(full, "Local changes were not checked: {reason}.");
            short.push_str("Local changes not checked.\n");
        }
        [full, short]
            .into_iter()
            .find(|text| !text.is_empty() && text.len() <= room)
            .unwrap_or_default()
    }
}

#[cfg(test)]
#[path = "local_changes_tests.rs"]
mod tests;
