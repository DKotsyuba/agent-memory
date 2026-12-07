//! Bounded first-parent Git patch collection.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::Result;

use agent_memory_core::{
    redact::{Redactor, eligible, safe_identifier},
    reference::{Lines, valid_oid},
    source::{Change, Repo},
};

use super::{GitSource, MAX_TREE_LOG, Objects, capture, git, text_file};

/// Historical blobs are shared across repeated hunks and commits.
type Variants = BTreeMap<String, Option<Arc<str>>>;

impl GitSource<'_> {
    /// Collect file and symbol evidence from a first-parent patch.
    pub(super) fn history(
        &self,
        repo: &Repo,
        revision: (&str, Option<&str>),
        redactor: &Redactor,
        objects: &mut Objects,
        variants: &mut Variants,
        out: &mut Vec<Change>,
    ) -> Result<()> {
        let (commit, parent) = revision;
        let options = [
            "--",
            ":(exclude)**/vendor/**",
            ":(exclude)**/*.lock",
            ":(exclude)**/.env*",
            ":(exclude)**/*.key",
            ":(exclude)**/*.pem",
            ":(exclude)**/fixtures/**",
            ":(exclude)**/node_modules/**",
        ];
        let patch = capture(
            git(&repo.path)
                .args([
                    "-c",
                    "core.quotePath=false",
                    "show",
                    "--format=",
                    "--first-parent",
                    "--diff-merges=first-parent",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--full-index",
                    "--unified=0",
                    commit,
                ])
                .args(options),
            MAX_TREE_LOG,
            "read first-parent patch",
        );
        let Ok(patch) = patch else {
            if let Ok(files) = capture(
                git(&repo.path)
                    .args([
                        "show",
                        "--format=",
                        "--first-parent",
                        "--diff-merges=first-parent",
                        "--name-only",
                        "-z",
                        "--no-renames",
                        commit,
                    ])
                    .args(options),
                MAX_TREE_LOG,
                "read first-parent paths",
            ) {
                for file in files
                    .split(|b| *b == 0)
                    .filter_map(|file| std::str::from_utf8(file).ok())
                {
                    if self.history_path(repo, file, redactor) {
                        out.push(Change {
                            repo: repo.name.clone(),
                            commit: commit.into(),
                            rev: commit.into(),
                            path: file.into(),
                            ranges: Vec::new(),
                            body: None,
                            projection: None,
                        });
                    }
                }
            }
            return Ok(());
        };
        let patch = String::from_utf8_lossy(&patch);
        let patch = patch.trim_start();
        let patch = patch.strip_prefix("diff --git ").unwrap_or(patch);
        for part in patch.split("\ndiff --git ") {
            let header = part.lines().next().unwrap_or_default();
            let mut path = header
                .split_once(" b/")
                .and_then(|(old, new)| (old.strip_prefix("a/") == Some(new)).then_some(new));
            let mut oids = None;
            let (mut added, mut removed) = (Vec::new(), Vec::new());
            let mut in_hunks = false;
            for line in part.lines().skip(1) {
                if !in_hunks
                    && let Some(new) = line
                        .strip_prefix("+++ b/")
                        .or_else(|| line.strip_prefix("--- a/"))
                {
                    path = Some(new.trim_end_matches('\t'));
                } else if let Some(index) = line.strip_prefix("index ") {
                    oids = index
                        .split_whitespace()
                        .next()
                        .and_then(|value| value.split_once(".."));
                } else if let Some(hunk) = line.strip_prefix("@@ -") {
                    in_hunks = true;
                    let mut fields = hunk.split_whitespace();
                    let old = fields.next().and_then(range);
                    let new = fields
                        .next()
                        .and_then(|field| field.strip_prefix('+'))
                        .and_then(range);
                    if let Some(new) = new {
                        added.push(new);
                    } else if let Some(old) = old {
                        removed.push(old);
                    }
                }
            }
            let Some(path) = path.filter(|path| self.history_path(repo, path, redactor)) else {
                continue;
            };
            let parse = self
                .languages
                .iter()
                .any(|lang| lang.grammar(std::path::Path::new(path)).is_some());
            let mut emitted = false;
            for (rev, oid, ranges) in [
                (Some(commit), oids.map(|(_, new)| new), added),
                (parent, oids.map(|(old, _)| old), removed),
            ] {
                let Some(rev) = rev.filter(|_| !ranges.is_empty()) else {
                    continue;
                };
                let body = if parse {
                    load_blob(objects, variants, oid, redactor)
                } else {
                    None
                };
                out.push(Change {
                    repo: repo.name.clone(),
                    commit: commit.into(),
                    rev: rev.into(),
                    path: path.into(),
                    ranges,
                    body,
                    projection: None,
                });
                emitted = true;
            }
            if !emitted {
                out.push(Change {
                    repo: repo.name.clone(),
                    commit: commit.into(),
                    rev: commit.into(),
                    path: path.into(),
                    ranges: Vec::new(),
                    body: None,
                    projection: None,
                });
            }
        }
        Ok(())
    }

    /// Keep commit provenance for tracked text even when the current snapshot did not classify it.
    fn history_path(&self, repo: &Repo, path: &str, redactor: &Redactor) -> bool {
        eligible(path) && safe_identifier(redactor, path) && self.file_kind(repo, path).is_some()
    }
}

/// Parse Git's inclusive start and hunk size without creating an empty range.
fn range(raw: &str) -> Option<Lines> {
    let (a, b) = raw.split_once(',').unwrap_or((raw, "1"));
    let first = a.parse::<usize>().ok()?;
    let count = b.parse::<usize>().ok()?;
    (first > 0 && count > 0).then(|| Lines {
        first,
        last: first.saturating_add(count - 1),
    })
}

/// Load a complete local blob at most once, using independent subprocesses on batch failure.
fn load_blob(
    objects: &mut Objects,
    variants: &mut Variants,
    oid: Option<&str>,
    redactor: &Redactor,
) -> Option<Arc<str>> {
    let oid = oid.filter(|oid| valid_oid(oid, 40) && !oid.bytes().all(|b| b == b'0'))?;
    variants
        .entry(oid.into())
        .or_insert_with(|| {
            objects
                .blob(oid)
                .ok()
                .and_then(text_file)
                .map(|body| Arc::from(redactor.text(&body)))
        })
        .clone()
}
