use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use agent_memory_core::{
    redact::Redactor,
    reference::valid_oid,
    source::Repo,
    work::{RunWindow, WorkCommit},
};
use anyhow::{Result, ensure};
use rayon::prelude::*;

use crate::{capture, git};

const AFTER_SECONDS: f64 = 45.0 * 60.0;

pub(super) fn commits(
    repos: &[Repo],
    runs: &[RunWindow],
    redactor: &Redactor,
) -> Result<Vec<WorkCommit>> {
    let groups = repos
        .par_iter()
        .map(|repo| repo_commits(repo, runs, redactor))
        .collect::<Result<Vec<_>>>()?;
    let mut by_commit = BTreeMap::<_, WorkCommit>::new();
    for row in groups.into_iter().flatten() {
        let key = (row.repo.clone(), row.commit.clone());
        // Multiple reflogs can see the same commit, notably for manually advanced branches.
        // Keep only uniquely stronger evidence for a lineage.
        use std::collections::btree_map::Entry;
        match by_commit.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(row);
            }
            Entry::Occupied(mut slot) => {
                let prior = slot.get_mut();
                if row.confidence > prior.confidence.abs() {
                    *prior = row;
                } else if row.confidence == prior.confidence.abs() && row.lineage != prior.lineage {
                    prior.confidence = -prior.confidence.abs();
                }
            }
        }
    }
    Ok(by_commit
        .into_values()
        .filter(|row| row.confidence > 0.0)
        .collect())
}

/// Only known Git worktree roots establish the repository boundary.
fn repo_commits(repo: &Repo, runs: &[RunWindow], redactor: &Redactor) -> Result<Vec<WorkCommit>> {
    let checkouts = checkout_roots(&repo.path)?;
    let mut groups = BTreeMap::<&Path, Vec<&RunWindow>>::new();
    for run in runs {
        if let Some(tree) = checkouts
            .iter()
            .filter(|path| run.workdir.starts_with(path))
            .max_by_key(|path| path.components().count())
        {
            groups.entry(tree).or_default().push(run);
        }
    }
    let results = groups
        .into_par_iter()
        .map(|(tree, runs)| reflog(repo, tree, &runs, redactor))
        .collect::<Result<Vec<_>>>()?;
    Ok(results.into_iter().flatten().collect())
}

/// List live roots from Git's linked-worktree metadata.
pub fn checkout_roots(repo: &Path) -> Result<Vec<PathBuf>> {
    let list = capture(
        git(repo).args(["worktree", "list", "--porcelain", "-z"]),
        1024 * 1024,
        "list indexed repository worktrees",
    )?;
    let checkouts: Vec<_> = list
        .split(|byte| *byte == 0)
        .filter_map(|field| {
            let field = std::str::from_utf8(field.strip_prefix(b"worktree ")?).ok()?;
            let path = PathBuf::from(field);
            path.is_dir().then_some(path)
        })
        .collect();
    Ok(checkouts)
}

fn reflog(
    repo: &Repo,
    tree: &Path,
    runs: &[&RunWindow],
    redactor: &Redactor,
) -> Result<Vec<WorkCommit>> {
    let output = git(tree)
        .args([
            "reflog",
            "show",
            "-z",
            "--date=unix",
            "--format=%H%x00%ct%x00%gD%x00%gs%x00%an%x00%P%x00%s",
            "--max-count=6000",
            "HEAD",
        ])
        .output()?;
    // Bare or deleted/detached administrative checkouts may have no readable reflog.
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let branch = git(tree)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()?;
    let branch = String::from_utf8_lossy(&branch.stdout);
    let branch = branch.trim();
    let mut rows = Vec::new();
    let output = output.stdout.strip_suffix(b"\0").unwrap_or(&output.stdout);
    if output.is_empty() {
        return Ok(rows);
    }
    let fields: Vec<_> = output.split(|byte| *byte == 0).collect();
    let (entries, rest) = fields.as_chunks::<7>();
    ensure!(rest.is_empty(), "invalid worktree reflog fields");
    for [oid, timestamp, selector, action, actor, parents, subject] in entries {
        let oid = lossy(oid);
        ensure!(valid_oid(&oid, 40), "invalid worktree reflog object");
        let timestamp: f64 = lossy(timestamp).parse()?;
        let selector = lossy(selector);
        let Some(at) = selector
            .split_once("@{")
            .and_then(|(_, date)| date.strip_suffix('}'))
            .and_then(|date| date.parse::<f64>().ok())
        else {
            continue;
        };
        let action = lossy(action);
        let action_type = action
            .split_once(':')
            .map_or(action.as_ref(), |(kind, _)| kind);
        if !(action_type == "commit"
            || action_type.starts_with("commit (")
            || action_type == "merge")
            || (at - timestamp).abs() > 5.0 * 60.0
        {
            continue;
        }
        let mut matches: Vec<_> = runs
            .iter()
            .filter_map(|run| {
                let at_start = at >= run.started.floor();
                let after = run.finished.map_or(0.0, |end| (at - end.ceil()).max(0.0));
                (at_start && after <= AFTER_SECONDS).then_some((after, *run))
            })
            .collect();
        matches.sort_by(|(a, left), (b, right)| {
            a.total_cmp(b)
                .then_with(|| right.started.total_cmp(&left.started))
        });
        let Some(&(after, run)) = matches.first() else {
            continue;
        };
        if matches
            .iter()
            .skip(1)
            .any(|(distance, other)| *distance == after && other.lineage != run.lineage)
        {
            continue;
        }
        let parent = lossy(parents).split_whitespace().next().map(str::to_owned);
        let evidence = redactor.text(&format!(
            "Git HEAD reflog {selector}; worktree {}; current branch {}; {action_type} at {at:.0}; commit author {}; execution {}; {}",
            tree.display(), if branch.is_empty() {"detached"} else {branch}, lossy(actor), run.execution,
            if after == 0.0 {"inside execution window"} else {"within 45 minutes of execution finish"},
        ));
        rows.push(WorkCommit {
            repo: repo.name.clone(),
            commit: oid.into_owned(),
            at,
            parent,
            subject: redactor.text(&lossy(subject)),
            execution: run.execution.clone(),
            lineage: run.lineage.clone(),
            confidence: if after == 0.0 { 0.98 } else { 0.84 },
            evidence,
        });
    }
    Ok(rows)
}

fn lossy(value: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(value)
}
