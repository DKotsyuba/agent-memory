//! What base history says about open tasks: commits whose message names an identifier, such
//! as a tracker id or `note-N`, and the last change of a path.

use std::path::Path;

use agent_memory_core::reference::valid_oid;
use anyhow::{Context, Result, ensure};

use crate::{MAX_TREE_LOG, capture, git, git_fields};

/// Newest matching commits read per repository.
const MAX_MATCHES: usize = 1000;

/// One commit whose message contains a searched identifier.
pub struct NamingCommit {
    /// Full commit ID.
    pub rev: String,
    /// Committer time in Unix seconds.
    pub time: i64,
    /// Raw commit message; not redacted, so it must not be stored or shown.
    pub message: String,
}

/// Commits reachable from `tip`, newest first, whose message contains any of `names` as
/// fixed text ignoring case. This is a prefilter: the caller decides what a whole-word
/// mention is. An empty `names` reads nothing.
pub fn commits_naming(repo: &Path, tip: &str, names: &[String]) -> Result<Vec<NamingCommit>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(valid_oid(tip, 40), "invalid commit ID");
    let data = capture(
        git(repo)
            .args([
                "log",
                "-z",
                "--format=%H%x00%ct%x00%B",
                "--no-notes",
                "--no-show-signature",
                "--fixed-strings",
                "--regexp-ignore-case",
                &format!("--max-count={MAX_MATCHES}"),
            ])
            .args(names.iter().map(|name| format!("--grep={name}")))
            .arg(tip)
            .arg("--"),
        MAX_TREE_LOG,
        "search commit messages",
    )?;
    let mut fields = git_fields(&data);
    let mut commits = Vec::new();
    while let Some(rev) = fields.next() {
        let rev = std::str::from_utf8(rev)?;
        ensure!(valid_oid(rev, 40), "invalid Git log object ID");
        let time = fields.next().context("missing Git log time")?;
        let message = fields.next().context("missing Git log message")?;
        commits.push(NamingCommit {
            rev: rev.to_owned(),
            time: std::str::from_utf8(time)?.parse()?,
            message: String::from_utf8_lossy(message).into_owned(),
        });
    }
    Ok(commits)
}

/// Committer time in Unix seconds of the newest commit reachable from `tip` that changes
/// `path`; `None` when none does.
pub fn last_change(repo: &Path, tip: &str, path: &str) -> Result<Option<i64>> {
    ensure!(valid_oid(tip, 40), "invalid commit ID");
    let data = capture(
        git(repo)
            .args([
                "log",
                "-1",
                "--no-show-signature",
                "--no-patch",
                "--format=%ct",
                tip,
                "--",
            ])
            .arg(format!(":(literal){path}")),
        64,
        "read the last change of a path",
    )?;
    let time = std::str::from_utf8(&data)?.trim();
    (!time.is_empty())
        .then(|| time.parse().context("invalid Git log time"))
        .transpose()
}
