//! Anchor staleness (design §7). After a full refresh stages its new snapshot, every
//! code, file, symbol, commit and path-glob link of a live note is checked against it:
//! anchors that still match advance to the new revision, anchors whose text moved are
//! re-pointed, and the others are flagged `stale` or `gone` with a reason.
//!
//! The check is recomputed from scratch on every refresh, so a status written to
//! `notes.sqlite` after the index commit can be lost in a crash without being wrong.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{
    Limits, TargetType,
    project::{Projection, render},
    write::{self, LinkRow, Snapshot},
};
use crate::reference::{FileRef, Labels, Lines};

/// The anchored lines are no longer in the file.
pub const LINES_CHANGED: &str = "lines-changed";
/// The anchored declaration still exists but its text changed.
pub const SYMBOL_CHANGED: &str = "symbol-changed";
/// The anchored file is absent from the new base.
pub const PATH_REMOVED: &str = "path-removed";
/// The member repository left the workspace.
pub const REPO_REMOVED: &str = "repo-removed";
/// A worktree anchor whose branch left the index and whose text is in neither the base nor
/// another indexed branch.
pub const BRANCH_GONE: &str = "branch-gone";
/// A linked commit is no longer reachable from any indexed revision.
pub const COMMIT_UNREACHABLE: &str = "commit-unreachable";
/// An open task whose work may already be merged; the reason continues with the evidence.
/// It is a hint, not staleness: the note gets no stale date, label, count or rank penalty.
pub const POSSIBLY_DONE: &str = "possibly-done";
/// A path glob matches no file of the member.
pub const SCOPE_EMPTY: &str = "scope-empty";
/// A todo whose touched code changed: the work may be done.
pub const MAYBE_DONE: &str = "code-changed-maybe-done";
/// A howto verified longer ago than `howto_reverify_days`. Soft: listed, not a search label.
pub const UNVERIFIED_AGE: &str = "unverified-age";

const DAY: i64 = 86_400_000;

/// The stale reason that search shows; the soft howto age flag stays in lists and a
/// possibly-done hint is no staleness.
pub fn visible(reason: Option<&str>) -> Option<String> {
    reason
        .filter(|r| *r != UNVERIFIED_AGE && !hint(r))
        .map(str::to_owned)
}

/// Whether a stored reason is the possibly-done hint rather than staleness.
pub fn hint(reason: &str) -> bool {
    reason.starts_with(POSSIBLY_DONE)
}

/// Whether a path holds prose, as opposed to code or configuration.
pub fn prose(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        ["md", "mdx", "markdown", "txt", "rst", "adoc"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// Whether a changed anchor marks only its link, not the whole note, because the change is
/// what the note asks for: a document a decision `affects` is expected to be updated, and
/// the code a task `touches` is expected to change while the task is worked on or done.
fn expected_change(category: &str, status: Option<&str>, link: &LinkRow) -> bool {
    match (category, link.kind.as_str()) {
        ("decision", "affects") => link.path.as_deref().is_some_and(prose),
        ("task", "touches") => !matches!(status, Some("backlog" | "cancelled")),
        _ => false,
    }
}

/// Revisions of the snapshot being published and worktree names of the previous one.
#[derive(Debug, Default)]
pub struct Revisions {
    /// Member → pinned base revision.
    pub primary: BTreeMap<String, String>,
    /// Member → worktree revision → configured checkout name.
    pub worktrees: BTreeMap<String, BTreeMap<String, String>>,
    /// Labels of the previous snapshot, to follow a worktree anchor by checkout name.
    pub previous: Labels,
}

impl Revisions {
    /// Build from a snapshot's `revisions` (base first) and `worktrees` maps.
    pub fn new(
        revisions: &BTreeMap<String, Vec<String>>,
        worktrees: &BTreeMap<String, BTreeMap<String, String>>,
        previous: Labels,
    ) -> Self {
        Self {
            primary: revisions
                .iter()
                .filter_map(|(repo, revs)| Some((repo.clone(), revs.first()?.clone())))
                .collect(),
            worktrees: worktrees.clone(),
            previous,
        }
    }
}

/// A base commit whose message contains the name of an open task.
#[derive(Debug, Clone)]
pub struct BaseCommit {
    /// Member repository.
    pub repo: String,
    /// Full commit ID.
    pub rev: String,
    /// Committer time in milliseconds.
    pub time: i64,
    /// Commit message; used for matching only, never stored or shown.
    pub message: String,
}

/// Read access to the snapshot being published.
pub trait Sources {
    /// Redacted text of a file at a revision.
    fn file(&self, repo: &str, rev: &str, path: &str) -> Result<Option<String>>;
    /// Path and line span of a declaration, preferring `path`.
    fn symbol(
        &self,
        key: &str,
        repo: &str,
        rev: &str,
        path: &str,
    ) -> Result<Option<(String, usize, usize)>>;
    /// Every file path of a member at a revision.
    fn paths(&self, repo: &str, rev: &str) -> Result<Vec<String>>;
    /// Whether a commit ref is reachable from an indexed revision; `None` when unknown.
    fn commit(&self, repo: &str, target: &str) -> Result<Option<bool>>;
    /// Whether a commit ref is in its member's base, so its work is merged; `false` when
    /// unknown.
    fn merged(&self, repo: &str, target: &str) -> bool;
    /// Base commits that contain the name of an open task.
    fn base_commits(&self) -> &[BaseCommit];
    /// Whether the member's base has a commit after `since` (milliseconds) that changes
    /// `path`; `false` when unknown.
    fn changed_since(&self, repo: &str, path: &str, since: i64) -> bool;
}

/// [`Sources`] over the main index inside a refresh transaction: the new `source_files`
/// and the staged (or live) graph.
pub struct IndexSources<'a> {
    /// The refresh transaction.
    pub conn: &'a Connection,
    /// Git reachability of `(repo, commit sha)` for commits missing from the graph.
    pub reachable: &'a dyn Fn(&str, &str) -> Option<bool>,
    /// Git reachability of `(repo, commit sha)` from the member's base alone.
    pub merged: &'a dyn Fn(&str, &str) -> Option<bool>,
    /// Base commits that contain the name of an open task, see [`task_names`].
    pub base_commits: &'a [BaseCommit],
    /// Committer time in milliseconds of the last base commit that changes `(repo, path)`.
    pub last_change: &'a dyn Fn(&str, &str) -> Option<i64>,
}

impl Sources for IndexSources<'_> {
    fn file(&self, repo: &str, rev: &str, path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT b.body FROM source_files f JOIN source_blobs b ON f.digest=b.digest
                 WHERE f.repo=? AND f.rev=? AND f.path=?",
            )?
            .query_row(params![repo, rev, path], |r| r.get(0))
            .optional()?)
    }

    fn symbol(
        &self,
        key: &str,
        repo: &str,
        rev: &str,
        path: &str,
    ) -> Result<Option<(String, usize, usize)>> {
        let row: Option<(String, i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT n.path,min(s.first_line),max(s.last_line) FROM nodes n
                 JOIN spans s ON s.node_id=n.id
                 WHERE n.symbol_key=?1 AND n.repo=?2 AND n.rev=?3 AND n.kind='symbol' AND n.path IS NOT NULL
                 GROUP BY n.id ORDER BY n.path IS NOT ?4, n.id LIMIT 1",
            )?
            .query_row(params![key, repo, rev, path], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        Ok(row.and_then(|(path, first, last)| {
            Some((
                path,
                usize::try_from(first).ok()?,
                usize::try_from(last).ok()?,
            ))
        }))
    }

    fn paths(&self, repo: &str, rev: &str) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT path FROM source_files WHERE repo=? AND rev=?")?
            .query_map(params![repo, rev], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn commit(&self, repo: &str, target: &str) -> Result<Option<bool>> {
        let indexed: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE ref=? AND kind='commit')",
            [target],
            |r| r.get(0),
        )?;
        if indexed {
            return Ok(Some(true));
        }
        let sha = target.split_once('@').map_or(target, |(_, sha)| sha);
        Ok((self.reachable)(repo, sha))
    }

    fn merged(&self, repo: &str, target: &str) -> bool {
        let sha = target.split_once('@').map_or(target, |(_, sha)| sha);
        (self.merged)(repo, sha) == Some(true)
    }

    fn base_commits(&self) -> &[BaseCommit] {
        self.base_commits
    }

    fn changed_since(&self, repo: &str, path: &str, since: i64) -> bool {
        (self.last_change)(repo, path).is_some_and(|time| time > since)
    }
}

/// The result of checking one note.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// Note id.
    pub id: i64,
    /// Time of the note's last author change as read for the check.
    pub updated_at: i64,
    /// Links as read for the check.
    pub before: Vec<LinkRow>,
    /// Links with new revisions, positions and statuses.
    pub after: Vec<LinkRow>,
    /// First stale reason, or `None` when the note is fresh.
    pub stale: Option<String>,
}

/// Outcome of one anchor check at one revision.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// The anchored text is where it was.
    Same(String),
    /// The anchored text occurs once elsewhere.
    Moved {
        rev: String,
        path: String,
        first: usize,
        last: usize,
    },
    Stale(&'static str),
    Gone(&'static str),
}

impl Verdict {
    fn found(&self) -> bool {
        matches!(self, Self::Same(_) | Self::Moved { .. })
    }
}

/// Digest of whitespace-normalized lines, identical to the writer's anchor digest.
fn window_digest(lines: &[String]) -> String {
    let mut hash = Sha256::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            hash.update(b"\n");
        }
        hash.update(line.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn normalize(body: &str) -> Vec<String> {
    body.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// One-based starts of every window of `count` lines whose digest matches.
fn occurrences(lines: &[String], count: usize, digest: &str) -> Vec<usize> {
    if count == 0 || count > lines.len() {
        return Vec::new();
    }
    (0..=lines.len() - count)
        .filter(|start| window_digest(&lines[*start..start + count]) == digest)
        .map(|start| start + 1)
        .collect()
}

fn span_digest(lines: &[String], first: usize, last: usize) -> Option<String> {
    (first >= 1 && first <= last && last <= lines.len())
        .then(|| window_digest(&lines[first - 1..last]))
}

/// Check one code, file or symbol anchor at revision `rev`.
fn check_anchor(link: &LinkRow, rev: &str, sources: &dyn Sources) -> Result<Option<Verdict>> {
    let (Some(repo), Some(path), Some(digest)) = (&link.repo, &link.path, &link.anchor_digest)
    else {
        return Ok(None);
    };
    let symbol = || -> Result<Option<(String, usize, usize)>> {
        match &link.symbol_key {
            Some(key) => sources.symbol(key, repo, rev, path),
            None => Ok(None),
        }
    };
    let Some(body) = sources.file(repo, rev, path)? else {
        // A declaration may have moved to another file.
        if link.target_type == TargetType::Symbol
            && let Some((other, first, last)) = symbol()?
        {
            let lines = normalize(&sources.file(repo, rev, &other)?.unwrap_or_default());
            return Ok(Some(
                if span_digest(&lines, first, last).as_deref() == Some(digest) {
                    Verdict::Moved {
                        rev: rev.to_owned(),
                        path: other,
                        first,
                        last,
                    }
                } else {
                    Verdict::Stale(SYMBOL_CHANGED)
                },
            ));
        }
        return Ok(Some(Verdict::Gone(PATH_REMOVED)));
    };
    let lines = normalize(&body);
    let (Some(first), Some(last)) = (link.first_line, link.last_line) else {
        // A whole-file anchor.
        return Ok(Some(if window_digest(&lines) == *digest {
            Verdict::Same(rev.to_owned())
        } else {
            Verdict::Stale(LINES_CHANGED)
        }));
    };
    let (Ok(first), Ok(last)) = (usize::try_from(first), usize::try_from(last)) else {
        return Ok(None);
    };
    if span_digest(&lines, first, last).as_deref() == Some(digest) {
        return Ok(Some(Verdict::Same(rev.to_owned())));
    }
    let count = last.saturating_sub(first) + 1;
    let mut starts = occurrences(&lines, count, digest);
    let declared = if starts.len() == 1 { None } else { symbol()? };
    if starts.len() > 1 {
        // Duplicated text: the enclosing declaration disambiguates, otherwise it is stale.
        starts.retain(|start| {
            declared
                .as_ref()
                .is_some_and(|(at, a, b)| at == path && *a <= *start && start + count - 1 <= *b)
        });
    }
    if let [start] = starts[..] {
        return Ok(Some(Verdict::Moved {
            rev: rev.to_owned(),
            path: path.clone(),
            first: start,
            last: start + count - 1,
        }));
    }
    Ok(Some(match declared {
        Some((other, first, last)) if link.target_type == TargetType::Symbol && other != *path => {
            let lines = normalize(&sources.file(repo, rev, &other)?.unwrap_or_default());
            if span_digest(&lines, first, last).as_deref() == Some(digest) {
                Verdict::Moved {
                    rev: rev.to_owned(),
                    path: other,
                    first,
                    last,
                }
            } else {
                Verdict::Stale(SYMBOL_CHANGED)
            }
        }
        Some(_) => Verdict::Stale(SYMBOL_CHANGED),
        None => Verdict::Stale(LINES_CHANGED),
    }))
}

/// Re-render a code or file target at a new revision and position.
fn target(link: &LinkRow, rev: &str) -> String {
    let (Some(repo), Some(path)) = (&link.repo, &link.path) else {
        return link.target.clone();
    };
    let lines = match (link.first_line, link.last_line) {
        (Some(first), Some(last)) => Some(Lines {
            first: usize::try_from(first).unwrap_or(1),
            last: usize::try_from(last).unwrap_or(1),
        }),
        _ => None,
    };
    let full = FileRef {
        repo,
        rev,
        path,
        lines,
        part: None,
    }
    .to_string();
    Labels::default().canonical(&full)
}

fn apply(link: &LinkRow, verdict: Verdict, base: bool) -> (LinkRow, Option<&'static str>) {
    let mut row = link.clone();
    let rev = match verdict {
        Verdict::Same(rev) => {
            row.status = if link.status == "moved" && link.anchor_base == base {
                "moved".into()
            } else {
                "fresh".into()
            };
            rev
        }
        Verdict::Moved {
            rev,
            path,
            first,
            last,
        } => {
            row.status = "moved".into();
            row.path = Some(path);
            if row.first_line.is_some() {
                row.first_line = Some(first as i64);
                row.last_line = Some(last as i64);
            }
            rev
        }
        Verdict::Stale(reason) => {
            row.status = "stale".into();
            return (row, Some(reason));
        }
        Verdict::Gone(reason) => {
            row.status = "gone".into();
            return (row, Some(reason));
        }
    };
    row.anchor_base = base;
    if matches!(row.target_type, TargetType::Code | TargetType::File) {
        row.target = target(&row, &rev);
    }
    row.rev = Some(rev);
    (row, None)
}

/// Check one link; returns the updated row and its stale reason.
fn check_link(
    link: &LinkRow,
    revisions: &Revisions,
    sources: &dyn Sources,
) -> Result<(LinkRow, Option<&'static str>)> {
    let unchanged = |reason| Ok((link.clone(), reason));
    match link.target_type {
        TargetType::Code | TargetType::File | TargetType::Symbol => {
            let (Some(repo), Some(_)) = (&link.repo, &link.anchor_digest) else {
                return unchanged(None);
            };
            let primary = revisions.primary.get(repo);
            if link.anchor_base {
                let Some(primary) = primary else {
                    return Ok(apply(link, Verdict::Gone(REPO_REMOVED), true));
                };
                return Ok(match check_anchor(link, primary, sources)? {
                    Some(verdict) => apply(link, verdict, true),
                    None => (link.clone(), None),
                });
            }
            // A worktree anchor is promoted once its text is in the base.
            if let Some(primary) = primary
                && let Some(verdict) = check_anchor(link, primary, sources)?
                && verdict.found()
            {
                return Ok(apply(link, verdict, true));
            }
            let current = revisions.worktrees.get(repo);
            let rev = link.rev.as_deref().unwrap_or_default();
            let name = revisions
                .previous
                .worktree_name(repo, rev)
                .or_else(|| current.and_then(|names| names.get(rev)).map(String::as_str));
            let named = current
                .into_iter()
                .flatten()
                .find(|(_, checkout)| name.is_some_and(|name| checkout.as_str() == name));
            if let Some((candidate, _)) = named {
                return Ok(match check_anchor(link, candidate, sources)? {
                    Some(verdict) => apply(link, verdict, false),
                    None => (link.clone(), None),
                });
            }
            // An unnamed anchor, or a branch that left the index (merged into another active
            // branch or removed): follow the text into any current overlay.
            for candidate in current
                .into_iter()
                .flatten()
                .map(|(candidate, _)| candidate)
            {
                if let Some(verdict) = check_anchor(link, candidate, sources)?
                    && verdict.found()
                {
                    return Ok(apply(link, verdict, false));
                }
            }
            Ok(apply(link, Verdict::Gone(BRANCH_GONE), false))
        }
        TargetType::Commit => {
            let Some(repo) = &link.repo else {
                return unchanged(None);
            };
            let mut row = link.clone();
            match sources.commit(repo, &link.target)? {
                Some(true) => {
                    row.status = "fresh".into();
                    Ok((row, None))
                }
                Some(false) => {
                    row.status = "gone".into();
                    Ok((row, Some(COMMIT_UNREACHABLE)))
                }
                None if link.status == "gone" => unchanged(Some(COMMIT_UNREACHABLE)),
                None => unchanged(None),
            }
        }
        TargetType::PathGlob => {
            let (Some(repo), Some(glob)) = (&link.repo, &link.path) else {
                return unchanged(None);
            };
            let matcher = globset::Glob::new(glob).map(|glob| glob.compile_matcher());
            let matched = match (revisions.primary.get(repo), &matcher) {
                (Some(rev), Ok(matcher)) => sources
                    .paths(repo, rev)?
                    .iter()
                    .any(|path| matcher.is_match(path)),
                _ => false,
            };
            let mut row = link.clone();
            if matched {
                row.status = "fresh".into();
                Ok((row, None))
            } else {
                row.status = "stale".into();
                Ok((row, Some(SCOPE_EMPTY)))
            }
        }
        TargetType::Report | TargetType::Pool | TargetType::Note | TargetType::Url => {
            unchanged(None)
        }
    }
}

/// Whether a howto's `verified_at` (`YYYY-MM-DD…`) is older than the re-verify age.
fn howto_aged(verified_at: Option<&str>, limits: &Limits, now: i64) -> bool {
    let Some(at) = verified_at
        .and_then(|text| text.get(..10))
        .and_then(super::parse_date)
    else {
        return false;
    };
    now - at > i64::from(limits.howto_reverify_days) * DAY
}

/// Whether a note is a task whose work is still expected: open, in progress or blocked.
fn open_task(category: &str, status: Option<&str>) -> bool {
    category == "task" && matches!(status, Some("open" | "in_progress" | "blocked"))
}

/// A tracker id specific enough to search commit messages for: at least four characters,
/// with both letters and digits. A word or a bare number would match by accident.
fn distinctive(id: &str) -> bool {
    id.len() >= 4
        && id.bytes().any(|b| b.is_ascii_alphabetic())
        && id.bytes().any(|b| b.is_ascii_digit())
}

/// The names a commit message can call an open task by: `note-N` and its distinctive
/// tracker id. Empty for every other note.
pub fn task_names(note: &Projection) -> Vec<String> {
    if !open_task(&note.meta.category, note.meta.status.as_deref()) {
        return Vec::new();
    }
    std::iter::once(note.reference())
        .chain(note.external_id.clone().filter(|id| distinctive(id)))
        .collect()
}

/// Whether `message` contains `name` as a whole word, ignoring ASCII case: it is not part of
/// a longer word, number, hyphenated name or dotted version.
fn mentions(message: &str, name: &str) -> bool {
    let (text, name) = (message.to_ascii_lowercase(), name.to_ascii_lowercase());
    let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    text.match_indices(&name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let mut after = text[at + name.len()..].chars();
        let next = after.next();
        !before.is_some_and(word)
            && !next.is_some_and(word)
            && !(next == Some('.') && after.next().is_some_and(|c| c.is_ascii_digit()))
    })
}

/// The strongest evidence that an open task's work may already be merged: a `done_by`
/// commit in the base, else a base commit that names it, else a base change of touched code.
/// Only commits newer than the task's last update count for the two weaker hints, so
/// updating the task dismisses them. `None` without evidence. The status stays.
fn possibly_done(note: &Projection, links: &[LinkRow], sources: &dyn Sources) -> Option<String> {
    if let Some(link) = links.iter().find(|link| {
        link.kind == "done_by"
            && link
                .repo
                .as_deref()
                .is_some_and(|repo| sources.merged(repo, &link.target))
    }) {
        return Some(format!(
            "{POSSIBLY_DONE}: done_by {} is in the base",
            link.target
        ));
    }
    let names = task_names(note);
    if let Some((commit, name)) = sources
        .base_commits()
        .iter()
        .filter(|commit| commit.time > note.updated_at)
        .filter_map(|commit| {
            let name = names.iter().find(|name| mentions(&commit.message, name))?;
            Some((commit, name))
        })
        .max_by(|a, b| (a.0.time, &a.0.rev).cmp(&(b.0.time, &b.0.rev)))
    {
        return Some(format!(
            "{POSSIBLY_DONE}: merged commit {}@{} ({}) mentions {name}, a hint only",
            commit.repo,
            commit.rev.get(..12).unwrap_or(&commit.rev),
            super::date(commit.time),
        ));
    }
    links
        .iter()
        .find(|link| {
            link.kind == "touches"
                && link.status == "stale"
                && link
                    .repo
                    .as_deref()
                    .zip(link.path.as_deref())
                    .is_some_and(|(repo, path)| sources.changed_since(repo, path, note.updated_at))
        })
        .map(|link| {
            format!(
                "{POSSIBLY_DONE}: touched code changed since the task's last update: {}, \
                 a hint only",
                link.target
            )
        })
}

/// Something an answer shows that a newer decision may make outdated.
#[derive(Debug, Clone, Copy)]
pub enum Shown<'a> {
    /// A note or document, by id.
    Note(i64),
    /// A repository file, optionally a line range of it.
    File {
        /// Member repository.
        repo: &'a str,
        /// Repository-relative path.
        path: &'a str,
        /// Shown lines; `None` for the whole file.
        lines: Option<Lines>,
    },
}

/// A newer accepted decision that affects something shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outdating {
    /// Decision note id.
    pub decision: i64,
    /// `decided_at`, else the date the decision was recorded.
    pub date: String,
}

/// The warning shown next to what the decision affects.
impl std::fmt::Display for Outdating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "newer decision note-{} ({}) concerns this, check it",
            self.decision, self.date
        )
    }
}

/// The newest live accepted decision that links `shown` with `affects` or `about` and is
/// newer than it. Only declared links count; nothing is inferred from text.
///
/// A note is older when it was last changed before the decision was recorded (and not after
/// the decision date). A file is older while its linked text is unchanged: once a refresh
/// flags the anchor, the file was edited after the link and the warning stops.
pub fn outdated_by(notes: &Connection, shown: Shown<'_>) -> Result<Option<Outdating>> {
    let (target, repo, updated) = match shown {
        Shown::Note(id) => {
            let updated: Option<i64> = notes
                .prepare_cached("SELECT updated_at FROM notes WHERE id=? AND space_slot=1")?
                .query_row([id], |r| r.get(0))
                .optional()?;
            let Some(updated) = updated else {
                return Ok(None);
            };
            (format!("note-{id}"), None, Some(updated))
        }
        Shown::File { repo, .. } => (String::new(), Some(repo), None),
    };
    let mut statement = notes.prepare_cached(
        "SELECT n.id,n.created_at,d.decided_at,l.target_type,l.path,l.first_line,l.last_line,
                l.status
         FROM note_links l JOIN notes n ON n.id=l.note_id JOIN note_decision d ON d.note_id=n.id
         WHERE n.space_slot=1 AND n.category='decision' AND n.state='active'
           AND d.status='accepted' AND l.kind IN ('affects','about')
           AND ((?2 IS NULL AND l.target_type='note' AND l.target=?1)
             OR (l.repo=?2 AND l.target_type IN ('file','code','symbol','path_glob')))",
    )?;
    let mut rows = statement.query(params![target, repo])?;
    let mut newest: Option<(i64, Outdating)> = None;
    while let Some(row) = rows.next()? {
        let (decision, created): (i64, i64) = (row.get(0)?, row.get(1)?);
        let decided: Option<String> = row.get(2)?;
        let decided = decided
            .as_deref()
            .and_then(|text| text.get(..10))
            .and_then(super::parse_date);
        match shown {
            Shown::Note(id) => {
                let Some(updated) = updated else { continue };
                // Both the record and the stated decision day must not precede the change.
                if decision == id
                    || created <= updated
                    || decided.is_some_and(|day| day + DAY <= updated)
                {
                    continue;
                }
            }
            Shown::File { path, lines, .. } => {
                let target_type: String = row.get(3)?;
                let linked: Option<String> = row.get(4)?;
                let Some(linked) = linked else { continue };
                if target_type == "path_glob" {
                    if !globset::Glob::new(&linked)
                        .is_ok_and(|glob| glob.compile_matcher().is_match(path))
                    {
                        continue;
                    }
                } else {
                    let status: String = row.get(7)?;
                    let span: (Option<i64>, Option<i64>) = (row.get(5)?, row.get(6)?);
                    let apart = matches!(
                        (lines, span),
                        (Some(lines), (Some(first), Some(last)))
                            if (lines.last as i64) < first || (lines.first as i64) > last
                    );
                    if linked != path || apart || !matches!(status.as_str(), "fresh" | "moved") {
                        continue;
                    }
                }
            }
        }
        let at = decided.unwrap_or(created);
        if newest
            .as_ref()
            .is_none_or(|(best, found)| (at, decision) > (*best, found.decision))
        {
            newest = Some((
                at,
                Outdating {
                    decision,
                    date: super::date(at),
                },
            ));
        }
    }
    Ok(newest.map(|(_, found)| found))
}

/// Check every link of one live note.
pub fn check_note(
    note: &Projection,
    revisions: &Revisions,
    sources: &dyn Sources,
    limits: &Limits,
    now: i64,
) -> Result<Checked> {
    let mut after = Vec::with_capacity(note.links.len());
    let mut stale = None;
    for link in &note.links {
        if note.meta.category == super::experiment::CATEGORY
            && super::experiment::evidence_link(&link.kind)
        {
            // An experiment cites the original evidence rather than following the current file.
            after.push(link.clone());
            continue;
        }
        let (row, mut reason) = check_link(link, revisions, sources)?;
        if note.meta.category == "todo" && row.kind == "touches" && row.status == "stale" {
            reason = Some(MAYBE_DONE);
        }
        if matches!(reason, Some(LINES_CHANGED | SYMBOL_CHANGED | PATH_REMOVED))
            && expected_change(&note.meta.category, note.meta.status.as_deref(), &row)
        {
            reason = None;
        }
        if stale.is_none() {
            stale = reason.map(str::to_owned);
        }
        after.push(row);
    }
    if open_task(&note.meta.category, note.meta.status.as_deref())
        && let Some(evidence) = possibly_done(note, &after, sources)
    {
        stale = Some(evidence);
    }
    if stale.is_none()
        && note.meta.category == "howto"
        && howto_aged(note.verified_at.as_deref(), limits, now)
    {
        stale = Some(UNVERIFIED_AGE.to_owned());
    }
    Ok(Checked {
        id: note.id,
        updated_at: note.updated_at,
        before: note.links.clone(),
        after,
        stale,
    })
}

/// Check all live notes of a refresh.
pub fn check(
    notes: &[Projection],
    revisions: &Revisions,
    sources: &dyn Sources,
    limits: &Limits,
    now: i64,
) -> Result<Vec<Checked>> {
    notes
        .iter()
        .map(|note| check_note(note, revisions, sources, limits, now))
        .collect()
}

/// Carry a check into the projection staged by the same refresh.
pub fn apply_to(note: &mut Projection, checked: &Checked) {
    note.links.clone_from(&checked.after);
    note.meta.stale = visible(checked.stale.as_deref());
}

/// Recompute the note flag after an author edit: re-anchored links clear it, and an edit
/// dismisses the possibly-done hints that depend on the task's last update.
pub(crate) fn after_edit(before: &Snapshot, after: &mut Snapshot, limits: &Limits, now: i64) {
    let status = after
        .fields
        .get("status")
        .and_then(serde_json::Value::as_str);
    let broken = after.links.iter().any(|link| {
        matches!(link.status.as_str(), "stale" | "gone")
            && !expected_change(&after.category, status, link)
    });
    // A `done_by` commit in the base stays evidence while the task is open and links it.
    let done = before.stale_reason.clone().filter(|reason| {
        open_task(&after.category, status)
            && after.links.iter().any(|link| {
                link.kind == "done_by"
                    && *reason == format!("{POSSIBLY_DONE}: done_by {} is in the base", link.target)
            })
    });
    let reason = if done.is_some() {
        done
    } else if broken {
        before
            .stale_reason
            .clone()
            .filter(|reason| reason != UNVERIFIED_AGE && !hint(reason))
            .or_else(|| Some(LINES_CHANGED.to_owned()))
    } else if after.category == "howto"
        && howto_aged(
            after
                .fields
                .get("verified_at")
                .and_then(serde_json::Value::as_str),
            limits,
            now,
        )
    {
        Some(UNVERIFIED_AGE.to_owned())
    } else {
        None
    };
    after.stale_since = reason
        .as_deref()
        .filter(|reason| !hint(reason))
        .map(|_| before.stale_since.unwrap_or(now));
    after.stale_reason = reason;
}

/// A snapshot without the fields that refreshes maintain (anchor positions, link status
/// and the stale flag), so an author's undo survives later re-anchoring.
pub(crate) fn untracked(snap: &Snapshot) -> Snapshot {
    let mut out = snap.clone();
    out.stale_since = None;
    out.stale_reason = None;
    for link in &mut out.links {
        link.status = String::new();
        if matches!(
            link.target_type,
            TargetType::Code | TargetType::File | TargetType::Symbol
        ) {
            link.rev = None;
            link.path = None;
            link.first_line = None;
            link.last_line = None;
            link.anchor_base = true;
            if link.target_type != TargetType::Symbol {
                link.target = String::new();
            }
        }
    }
    out
}

/// Position of an anchor: a change is journaled, a bare revision advance is not.
fn position(link: &LinkRow) -> (&str, Option<&str>, Option<i64>, Option<i64>, bool) {
    (
        &link.status,
        link.path.as_deref(),
        link.first_line,
        link.last_line,
        link.anchor_base,
    )
}

/// Counts of one write-back.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Notes newly flagged stale (or with a new reason).
    pub flagged: usize,
    /// Notes whose flag was cleared.
    pub cleared: usize,
    /// Tasks newly hinted as possibly done.
    pub hinted: usize,
    /// Notes with re-pointed or promoted anchors and no flag change.
    pub reanchored: usize,
    /// Notes whose anchors only advanced to the new revision (not journaled).
    pub advanced: usize,
    /// Notes skipped because they changed after the check read them.
    pub skipped: usize,
}

impl Summary {
    /// Whether anything was journaled.
    pub fn journaled(&self) -> usize {
        self.flagged + self.cleared + self.hinted + self.reanchored
    }
}

/// Write link statuses and note flags after the main index committed. Flag changes and
/// re-anchoring are journaled in one `refresh` batch; notes edited since the check are
/// left for the next refresh. A note whose staged projection already shows the result
/// stays projected.
pub fn write_back(
    notes: &mut Connection,
    results: &[Checked],
    staged: &[Projection],
    now: i64,
) -> Result<Summary> {
    let mut summary = Summary::default();
    let tx = write::begin(notes)?;
    let mut batch: Option<String> = None;
    for result in results {
        let Some(current) = write::snapshot(&tx, result.id)? else {
            continue;
        };
        // An edit since the check also voids a hint judged against the older note.
        if !current.state().live()
            || current.updated_at != result.updated_at
            || current.links != result.before
        {
            summary.skipped += 1;
            continue;
        }
        let mut next = current.clone();
        next.links.clone_from(&result.after);
        next.stale_since = result
            .stale
            .as_deref()
            .filter(|reason| !hint(reason))
            .map(|_| current.stale_since.unwrap_or(now));
        next.stale_reason.clone_from(&result.stale);
        if next == current {
            continue;
        }
        let moved = current
            .links
            .iter()
            .zip(&next.links)
            .filter(|(a, b)| position(a) != position(b))
            .count();
        if moved == 0 && current.stale_reason == next.stale_reason {
            write::write_parts(&tx, &next)?;
            summary.advanced += 1;
            continue;
        }
        let (projected, seq): (i64, i64) = tx.query_row(
            "SELECT projected_seq,seq FROM notes WHERE id=?",
            [result.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        write::store(&tx, &next)?;
        let (op, reason) = match (&current.stale_reason, &next.stale_reason) {
            (old, Some(reason)) if old.as_ref() != Some(reason) && hint(reason) => {
                summary.hinted += 1;
                ("hint", reason.clone())
            }
            (old, Some(reason)) if old.as_ref() != Some(reason) => {
                summary.flagged += 1;
                let link = next
                    .links
                    .iter()
                    .find(|link| link.status == "stale" || link.status == "gone")
                    .map(|link| format!(" at {}", link.target))
                    .unwrap_or_default();
                ("stale", format!("{reason}{link}"))
            }
            (Some(_), None) => {
                summary.cleared += 1;
                ("unstale", "anchors match the new snapshot".to_owned())
            }
            _ => {
                summary.reanchored += 1;
                ("reanchor", format!("re-pointed {moved} links"))
            }
        };
        let id = match &batch {
            Some(id) => id.clone(),
            None => {
                let id: String =
                    tx.query_row("SELECT 'b-'||lower(hex(randomblob(8)))", [], |r| r.get(0))?;
                tx.execute(
                    "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at,finished_at)
                     VALUES(?1,'refresh',NULL,'refresh',?2,?2)",
                    params![id, now],
                )?;
                batch = Some(id.clone());
                id
            }
        };
        write::journal(
            &tx,
            (&id, now),
            op,
            result.id,
            Some(&reason),
            Some(&current),
            Some(&next),
        )?;
        let shown = staged.iter().find(|note| note.id == result.id);
        if projected == seq && shown.is_some_and(|note| same_projection(note, &next)) {
            tx.execute("UPDATE notes SET projected_seq=seq WHERE id=?", [result.id])?;
        }
    }
    if let Some(id) = &batch {
        tx.execute(
            "UPDATE note_batches SET summary=? WHERE id=?",
            params![
                format!(
                    "refresh: {} stale, {} cleared, {} possibly done, {} re-anchored",
                    summary.flagged, summary.cleared, summary.hinted, summary.reanchored
                ),
                id
            ],
        )?;
    }
    tx.commit()?;
    Ok(summary)
}

/// Whether the projection staged by the refresh already shows this snapshot.
fn same_projection(staged: &Projection, snap: &Snapshot) -> bool {
    let rendered = render(snap, staged.meta.seq);
    rendered.body == staged.body && rendered.meta == staged.meta && rendered.title == staged.title
}
