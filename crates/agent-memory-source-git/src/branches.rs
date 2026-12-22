//! Active work branches: linked worktrees of a member, indexed as overlays that hold only
//! their own committed changes on top of the base snapshot.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{SystemTime, UNIX_EPOCH},
};

use agent_memory_core::{
    redact::{Redactor, safe_identifier},
    reference::valid_oid,
    source::Repo,
};
use anyhow::{Context, Result, bail, ensure};

use crate::{MAX_TREE_LOG, capture, common_dir, git, git_fields, revision};

/// How linked worktrees are discovered and how many overlays a refresh may index. The default
/// discovers nothing and leaves configured worktrees unbounded.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// Absolute directories whose linked worktrees of a member become overlays; empty turns
    /// discovery off.
    pub roots: Vec<PathBuf>,
    /// Most overlays per workspace, configured worktrees included.
    pub max_overlays: usize,
    /// Most overlay files per workspace, summed over all overlays.
    pub max_files: usize,
    /// A discovered head committed longer ago than this many days is left out.
    pub idle_days: u32,
}

/// One selected overlay of a member: a committed head that is not in the base.
pub(crate) struct Overlay {
    /// Full head commit ID.
    pub head: String,
    /// Branch or checkout label, when it uses the label alphabet.
    pub name: Option<String>,
    /// Checkout path, for warnings.
    pub path: PathBuf,
    /// Committer time in Unix seconds; 0 for configured worktrees.
    pub time: i64,
    /// Listed in `worktrees = [...]`: always admitted, never idle or contained.
    pub configured: bool,
    /// Classified blobs the branch changed, once planned.
    pub files: BTreeMap<String, crate::Blob>,
}

impl Overlay {
    /// The label shown in warnings: the name, or the checkout path.
    pub(crate) fn describe(&self) -> String {
        match &self.name {
            Some(name) => format!("{name} ({})", self.path.display()),
            None => self.path.display().to_string(),
        }
    }
}

/// One entry of `git worktree list --porcelain -z`.
struct Listed {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    /// Bare or `prunable` (its directory is gone).
    unusable: bool,
}

/// Parse Git's NUL-separated worktree list; the first entry is the main worktree.
fn listed(repo: &Path) -> Result<Vec<Listed>> {
    let bytes = capture(
        git(repo).args(["worktree", "list", "--porcelain", "-z"]),
        1024 * 1024,
        "list worktrees",
    )?;
    let mut entries = Vec::new();
    for field in bytes.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            entries.push(Listed {
                path: PathBuf::from(OsStr::from_bytes(path)),
                head: None,
                branch: None,
                unusable: false,
            });
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        if let Some(oid) = field.strip_prefix(b"HEAD ") {
            entry.head = std::str::from_utf8(oid)
                .ok()
                .filter(|oid| valid_oid(oid, 40))
                .map(str::to_owned);
        } else if let Some(name) = field.strip_prefix(b"branch ") {
            entry.branch = std::str::from_utf8(name)
                .ok()
                .map(|name| name.strip_prefix("refs/heads/").unwrap_or(name).to_owned());
        } else if field == b"bare" || field.starts_with(b"prunable") {
            entry.unusable = true;
        }
    }
    Ok(entries)
}

/// A label shown next to refs: a branch-like name of at most 128 ASCII characters.
fn label_text(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['/', '.', '-'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

/// The branch short name, else the checkout directory name.
fn label(branch: Option<&str>, path: &Path) -> Option<String> {
    branch
        .filter(|name| label_text(name))
        .or_else(|| path.file_name()?.to_str().filter(|name| label_text(name)))
        .map(str::to_owned)
}

/// Whether `head` is an ancestor of (merged into) `base`.
fn merged(repo: &Path, head: &str, base: &str) -> Result<bool> {
    let status = git(repo)
        .args(["merge-base", "--is-ancestor", head, base])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("cannot determine whether {head} is merged into {base} ({status})"),
    }
}

/// Committer times of exact commits, in one Git call.
fn commit_times(repo: &Path, heads: &BTreeSet<&str>) -> Result<BTreeMap<String, i64>> {
    let bytes = capture(
        git(repo)
            .args(["log", "--no-walk=unsorted", "--format=%H %ct"])
            .args(heads)
            .arg("--"),
        128 * heads.len() + 128,
        "read branch commit times",
    )?;
    let mut times = BTreeMap::new();
    for line in std::str::from_utf8(&bytes)?.lines() {
        let (oid, time) = line.split_once(' ').context("malformed commit time")?;
        ensure!(valid_oid(oid, 40), "invalid commit ID in commit times");
        times.insert(oid.to_owned(), time.parse()?);
    }
    Ok(times)
}

/// The heads that are not an ancestor of the base or of another head, in one Git call.
fn independent(repo: &Path, base: &str, heads: &BTreeSet<&str>) -> Result<BTreeSet<String>> {
    let bytes = capture(
        git(repo)
            .args(["merge-base", "--independent", base])
            .args(heads),
        128 * heads.len() + 128,
        "compare branch heads",
    )?;
    Ok(std::str::from_utf8(&bytes)?
        .lines()
        .filter(|oid| valid_oid(oid, 40))
        .map(str::to_owned)
        .collect())
}

/// Paths a branch changed since it forked from the base, deletions excluded. `None` when the
/// histories share no commit, so every differing file counts.
pub(crate) fn changed_paths(
    repo: &Path,
    base: &str,
    head: &str,
) -> Result<Option<BTreeSet<String>>> {
    let output = git(repo)
        .args(["merge-base", base, head])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    match output.status.code() {
        Some(0) => {}
        Some(1) if output.stdout.is_empty() => return Ok(None),
        _ => bail!("find where {head} forked from {base} ({})", output.status),
    }
    let fork = std::str::from_utf8(&output.stdout)?.trim();
    ensure!(valid_oid(fork, 40), "unexpected merge base");
    let bytes = capture(
        git(repo).args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            "--diff-filter=d",
            fork,
            head,
            "--",
        ]),
        MAX_TREE_LOG,
        "list branch changes",
    )?;
    Ok(Some(
        git_fields(&bytes)
            .filter(|field| !field.is_empty())
            .filter_map(|field| std::str::from_utf8(field).ok().map(str::to_owned))
            .collect(),
    ))
}

/// Choose one member's overlays. Configured worktrees come first and stay unless merged into
/// the base. Discovered linked worktrees under the roots follow, most recent first, unless
/// idle, merged into the base, an ancestor of another candidate or sharing a head already
/// chosen. Problems become warnings; only a foreign configured worktree is an error.
pub(crate) fn select(
    repo: &Repo,
    base: &str,
    discovery: &Discovery,
    redactor: Option<&Redactor>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Overlay>> {
    let mut warn = |path: &Path, error: &anyhow::Error| {
        let text = format!(
            "{}: skipped worktree {}: {error:#}",
            repo.name,
            path.display()
        );
        warnings.push(redactor.map_or(text.clone(), |redactor| redactor.text(&text)));
    };
    let mut overlays: Vec<Overlay> = Vec::new();
    if !repo.worktrees.is_empty() {
        let common = common_dir(&repo.path)?;
        for worktree in &repo.worktrees {
            // A worktree that was removed or pruned, or whose HEAD no longer resolves, is
            // skipped with a warning; it must never fail the member's snapshot.
            let linked = match common_dir(worktree) {
                Ok(dir) => dir,
                Err(error) => {
                    warn(worktree, &error);
                    continue;
                }
            };
            ensure!(
                linked == common,
                "{}: configured worktree {} belongs to another repository",
                repo.name,
                worktree.display()
            );
            let head = match revision(worktree, "HEAD") {
                Ok(head) => head,
                Err(error) => {
                    warn(worktree, &error);
                    continue;
                }
            };
            if head == base || overlays.iter().any(|overlay| overlay.head == head) {
                continue;
            }
            match merged(&repo.path, &head, base) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    warn(
                        worktree,
                        &error.context(format!("in {}", worktree.display())),
                    );
                    continue;
                }
            }
            overlays.push(Overlay {
                name: worktree
                    .file_name()
                    .and_then(|part| part.to_str())
                    .filter(|name| redactor.is_none_or(|redactor| safe_identifier(redactor, name)))
                    .map(str::to_owned),
                head,
                path: worktree.clone(),
                time: 0,
                configured: true,
                files: BTreeMap::new(),
            });
        }
    }
    if discovery.roots.is_empty() {
        return Ok(overlays);
    }
    let entries = match listed(&repo.path) {
        Ok(entries) => entries,
        Err(error) => {
            warn(&repo.path, &error);
            return Ok(overlays);
        }
    };
    let main = repo
        .path
        .canonicalize()
        .unwrap_or_else(|_| repo.path.clone());
    let configured: Vec<PathBuf> = repo
        .worktrees
        .iter()
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()))
        .collect();
    let mut found: Vec<(String, Option<String>, PathBuf)> = entries
        .into_iter()
        .skip(1)
        .filter(|entry| !entry.unusable)
        .filter_map(|entry| {
            let head = entry.head?;
            let path = entry.path.canonicalize().unwrap_or(entry.path);
            let inside = discovery
                .roots
                .iter()
                .any(|root| path.starts_with(root) && path != *root);
            (inside && path != main && !configured.contains(&path))
                .then(|| (head, label(entry.branch.as_deref(), &path), path))
        })
        .collect();
    if found.is_empty() {
        return Ok(overlays);
    }
    let heads: BTreeSet<&str> = found.iter().map(|(head, ..)| head.as_str()).collect();
    let times = match commit_times(&repo.path, &heads) {
        Ok(times) => times,
        Err(error) => {
            warn(&repo.path, &error);
            return Ok(overlays);
        }
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let cutoff = i64::try_from(now)?.saturating_sub(i64::from(discovery.idle_days) * 86_400);
    found.retain(|(head, ..)| times.get(head).is_some_and(|time| *time >= cutoff));
    if found.is_empty() {
        return Ok(overlays);
    }
    let candidates: BTreeSet<&str> = found
        .iter()
        .map(|(head, ..)| head.as_str())
        .chain(overlays.iter().map(|overlay| overlay.head.as_str()))
        .collect();
    let keep = match independent(&repo.path, base, &candidates) {
        Ok(keep) => keep,
        Err(error) => {
            warn(&repo.path, &error);
            return Ok(overlays);
        }
    };
    found.retain(|(head, ..)| head != base && keep.contains(head));
    found.sort_by(|(a, _, left), (b, _, right)| times[b].cmp(&times[a]).then(left.cmp(right)));
    for (head, name, path) in found {
        if overlays.iter().any(|overlay| overlay.head == head) {
            continue;
        }
        let name =
            name.filter(|name| redactor.is_none_or(|redactor| safe_identifier(redactor, name)));
        overlays.push(Overlay {
            time: times[&head],
            head,
            name,
            path,
            configured: false,
            files: BTreeMap::new(),
        });
    }
    Ok(overlays)
}

/// One member's base and chosen overlays while a snapshot is planned.
pub(crate) struct Selection<'r> {
    pub repo: &'r Repo,
    /// Full base commit ID.
    pub base: String,
    pub overlays: Vec<Overlay>,
    /// Skipped worktrees and branches, already redacted.
    pub warnings: Vec<String>,
}

/// Discovered overlays across the workspace, most recent first: `(selection, head)`.
fn discovered(selections: &[Selection<'_>]) -> Vec<(usize, String)> {
    let mut rows: Vec<(i64, usize, String)> = selections
        .iter()
        .enumerate()
        .flat_map(|(at, selection)| {
            selection
                .overlays
                .iter()
                .filter(|overlay| !overlay.configured)
                .map(move |overlay| (overlay.time, at, overlay.head.clone()))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    rows.into_iter().map(|(_, at, head)| (at, head)).collect()
}

/// Remove one overlay by head and return it.
fn take(selection: &mut Selection<'_>, head: &str) -> Option<Overlay> {
    let index = selection.overlays.iter().position(|o| o.head == head)?;
    Some(selection.overlays.remove(index))
}

/// Drop, silently, discovered overlays without changed files: squash-merged or reverted
/// branches add nothing to the index. A branch whose merge into the base changes nothing has
/// had its files cleared, see [`crate::contained::Scratch`].
pub(crate) fn drop_unchanged(selections: &mut [Selection<'_>]) {
    for selection in selections {
        selection
            .overlays
            .retain(|overlay| overlay.configured || !overlay.files.is_empty());
    }
}

/// Keep at most `max_overlays` per workspace: configured ones always, then discovered ones
/// most recent first. Each left-out overlay becomes a warning.
pub(crate) fn cap(selections: &mut [Selection<'_>], discovery: &Discovery) {
    let configured = selections
        .iter()
        .flat_map(|selection| &selection.overlays)
        .filter(|overlay| overlay.configured)
        .count();
    let room = discovery.max_overlays.saturating_sub(configured);
    for (at, head) in discovered(selections).into_iter().skip(room) {
        let selection = &mut selections[at];
        if let Some(overlay) = take(selection, &head) {
            selection.warnings.push(format!(
                "{}: skipped branch {}: over the limit of {} overlays",
                selection.repo.name,
                overlay.describe(),
                discovery.max_overlays
            ));
        }
    }
}

/// Admit overlay files into the workspace budget: configured overlays always, then discovered
/// ones most recent first while their changed files fit.
pub(crate) fn budget(selections: &mut [Selection<'_>], discovery: &Discovery) {
    let mut used: usize = selections
        .iter()
        .flat_map(|selection| &selection.overlays)
        .filter(|overlay| overlay.configured)
        .map(|overlay| overlay.files.len())
        .sum();
    for (at, head) in discovered(selections) {
        let selection = &mut selections[at];
        let Some(index) = selection.overlays.iter().position(|o| o.head == head) else {
            continue;
        };
        let count = selection.overlays[index].files.len();
        if used + count > discovery.max_files {
            let overlay = selection.overlays.remove(index);
            selection.warnings.push(format!(
                "{}: skipped branch {}: {count} changed files exceed the remaining budget of {} (max_files {})",
                selection.repo.name,
                overlay.describe(),
                discovery.max_files.saturating_sub(used),
                discovery.max_files
            ));
        } else {
            used += count;
        }
    }
}
