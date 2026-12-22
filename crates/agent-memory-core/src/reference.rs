//! Stable, validated Git file references and source coordinates.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, ensure};

/// Inclusive one-based source line coordinates.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Lines {
    /// First line, inclusive.
    pub first: usize,
    /// Last line, inclusive.
    pub last: usize,
}

impl FromStr for Lines {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (first, last) = text.split_once('-').context("expected FIRST-LAST")?;
        let (first, last) = (first.parse()?, last.parse()?);
        ensure!(first > 0 && last >= first, "invalid line range");
        Ok(Self { first, last })
    }
}

/// An indexed Git file, optionally identifying a chunk and its source coordinates.
#[derive(Debug, PartialEq, Eq)]
pub struct FileRef<'a> {
    /// Repository name within the workspace.
    pub repo: &'a str,
    /// Pinned Git object ID or a snapshot base alias such as `origin/main` or `HEAD`.
    pub rev: &'a str,
    /// Repository-relative file path.
    pub path: &'a str,
    /// Optional coordinates of the indexed chunk.
    pub lines: Option<Lines>,
    /// Disambiguator for chunks sharing coordinates.
    pub part: Option<usize>,
}

impl<'a> FileRef<'a> {
    /// Parse `repo@rev:path[:first-last[#part]]` without accepting Git revision expressions.
    pub fn parse(text: &'a str) -> Result<Self> {
        let (identity, location) = text.split_once(':').context("expected repo@rev:path")?;
        let (repo, rev) = identity.split_once('@').context("expected repo@rev")?;
        ensure!(valid_repo(repo), "invalid repository name");
        ensure!(valid_base(rev) || valid_oid(rev, 7), "invalid revision");
        let (path, lines, part) = if let Some((path, range)) = location.split_once(':') {
            let (range, part) = match range.split_once('#') {
                Some((range, part)) => {
                    let part = part.parse::<usize>()?;
                    ensure!(part > 0, "part must be positive");
                    (range, Some(part))
                }
                None => (range, None),
            };
            (path, Some(range.parse()?), part)
        } else {
            (location, None, None)
        };
        ensure!(valid_path(path), "invalid source path");
        Ok(Self {
            repo,
            rev,
            path,
            lines,
            part,
        })
    }
}

impl fmt::Display for FileRef<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}@{}:{}", self.repo, self.rev, self.path)?;
        if let Some(lines) = self.lines {
            write!(out, ":{}-{}", lines.first, lines.last)?;
            if let Some(part) = self.part {
                write!(out, "#{part}")?;
            }
        }
        Ok(())
    }
}

/// Every file ref written inside `text`, such as a rendered page. A path with spaces is
/// found when a line range follows it.
pub fn file_refs(text: &str) -> impl Iterator<Item = FileRef<'_>> {
    static REF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?P<repo>[A-Za-z0-9_.-]+)@(?P<rev>[0-9a-f]{7,64}|HEAD|[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+):(?:(?P<spanned>[^\n:⟨⟩()"'`,;]+):[0-9]+-[0-9]+|(?P<bare>[^\s:⟨⟩()"'`,;\[\]]+))"#,
        )
        .unwrap_or_else(|error| panic!("checked ref expression: {error}"))
    });
    REF.captures_iter(text).filter_map(|found| {
        let path = found.name("spanned").or_else(|| found.name("bare"))?;
        let (repo, rev) = (found.name("repo")?.as_str(), found.name("rev")?.as_str());
        let path = path.as_str().trim_end_matches('.');
        (valid_repo(repo) && (valid_base(rev) || valid_oid(rev, 7)) && valid_path(path)).then_some(
            FileRef {
                repo,
                rev,
                path,
                lines: None,
                part: None,
            },
        )
    })
}

/// Normalize a single copied evidence ref, including the legacy pack heading.
pub fn normalize_copy(text: &str) -> std::borrow::Cow<'_, str> {
    let text = text.trim();
    let Some((inner, suffix)) = text.strip_prefix('⟨').and_then(|s| s.split_once('⟩')) else {
        return text.into();
    };
    if suffix.trim().is_empty() {
        return inner.into();
    }
    if let Ok(file) = FileRef::parse(inner)
        && let Ok(lines) = suffix.trim().parse()
    {
        return FileRef {
            lines: Some(lines),
            part: None,
            ..file
        }
        .to_string()
        .into();
    }
    text.into()
}

/// Identify refs with real source rather than unresolved or external graph vertices.
pub fn openable(reference: &str) -> bool {
    if FileRef::parse(reference).is_ok() {
        return true;
    }
    let base = reference
        .split_once('#')
        .map_or(reference, |(base, _)| base);
    if let Some((repo, oid)) = base.split_once('@') {
        return valid_repo(repo) && valid_oid(oid, 7);
    }
    (base.starts_with("ag-") || base.starts_with("pool-")) && crate::archive::valid_id(base)
        || crate::notes::parse_ref(base).is_some()
}

/// Check the repository-name subset used in refs.
pub fn valid_repo(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Check unambiguous forwards-slash paths without traversal or ref delimiters.
pub fn valid_path(path: &str) -> bool {
    !path.contains([':', '\\'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Check a snapshot base alias: `HEAD` or a remote-tracking branch `REMOTE/BRANCH`.
///
/// Every component is a nonempty run of ASCII letters, digits, `-`, `_` and `.` that does
/// not start with `.` or `-` and does not end with `.lock`, so an alias can never carry a
/// Git revision expression, traversal or ref delimiter. Aliases contain `/` (or are `HEAD`)
/// and therefore never collide with hexadecimal object names.
pub fn valid_base(base: &str) -> bool {
    base == "HEAD"
        || (base.len() <= 200
            && base.contains('/')
            && base.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with(['.', '-'])
                    && !part.ends_with(".lock")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            }))
}

/// Accept abbreviated or full SHA-1/SHA-256 object names.
pub fn valid_oid(oid: &str, minimum: usize) -> bool {
    (minimum..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_refs_preserve_the_exact_range() {
        let path = "agent-run@abcdef123456:src/lib.rs";
        assert_eq!(
            normalize_copy(&format!("⟨{path}⟩ 150-155")),
            format!("{path}:150-155")
        );
        assert_eq!(
            normalize_copy(&format!(" ⟨{path}:2-7⟩ ")),
            format!("{path}:2-7")
        );
        assert!(!openable("external:rust-use:std::sync"));
    }

    /// Round-trip a path with spaces and reject traversal, revision expressions and bad coordinates.
    #[test]
    fn file_refs() -> Result<()> {
        let text = "agent-run@origin/main:docs/Run Guide.md:2-7#3";
        let parsed = FileRef::parse(text)?;
        assert_eq!(parsed.to_string(), text);
        assert_eq!(parsed.lines, Some(Lines { first: 2, last: 7 }));
        for alias in ["r@HEAD:a", "r@origin/master:a", "r@upstream/release/1.x:a"] {
            assert_eq!(FileRef::parse(alias)?.to_string(), alias);
        }
        for invalid in [
            "r@HEAD~1:a",
            "r@main:a",
            "r@origin/../x:a",
            "r@origin/.hidden:a",
            "r@origin/x.lock:a",
            "r@origin//x:a",
            "r@abcdef1^:a",
            "r@abcdef1:/a",
            "r@abcdef1:a/../b",
            "r@abcdef1:a:0-2",
            "r@abcdef1:a:2-1",
            "r@abcdef1:a:2-3#0",
        ] {
            assert!(FileRef::parse(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    /// Display each member's own base alias, pin it and the legacy alias, and keep
    /// `origin/main` for members without a recorded base.
    #[test]
    fn labels_use_member_base_aliases() {
        let platform = "a".repeat(40);
        let family = "b".repeat(40);
        let labels = Labels {
            primary: [
                ("platform".to_owned(), platform.clone()),
                ("family".to_owned(), family.clone()),
            ]
            .into(),
            bases: [("platform".to_owned(), "origin/master".to_owned())].into(),
            worktrees: Default::default(),
        };
        let exact = format!("platform@{platform}:src/app.py:3-4#2");
        assert_eq!(
            labels.display(&exact),
            "platform@origin/master:src/app.py:3-4"
        );
        assert_eq!(
            labels.display(&format!("family@{family}:a.rs")),
            "family@origin/main:a.rs"
        );
        for alias in ["origin/master", "origin/main"] {
            assert_eq!(
                labels.pin(&format!("platform@{alias}:src/app.py")),
                format!("platform@{platform}:src/app.py")
            );
        }
        assert_eq!(
            labels.pin("platform@HEAD:src/app.py"),
            "platform@HEAD:src/app.py"
        );
        assert_eq!(
            labels.evidence(&format!("calls platform@{platform}:src/app.py:3-4")),
            "calls platform@origin/master:src/app.py:3-4"
        );
    }
}

/// Snapshot labels for rendering external refs while retaining exact indexed IDs.
#[derive(Debug, Default)]
pub struct Labels {
    primary: std::collections::BTreeMap<String, String>,
    bases: std::collections::BTreeMap<String, String>,
    worktrees: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

impl Labels {
    /// Read the primary revision, base aliases and configured checkout names from snapshot
    /// metadata. A repository without a recorded base uses [`crate::source::DEFAULT_BASE`].
    pub fn from_snapshot(conn: &rusqlite::Connection) -> Result<Self> {
        let Some(snapshot) = crate::store::meta(conn, "last_build")? else {
            return Ok(Self::default());
        };
        let model: serde_json::Value = serde_json::from_str(&snapshot)?;
        let primary = model["revisions"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(repo, revs)| Some((repo.clone(), revs.get(0)?.as_str()?.into())))
            .collect();
        let bases = model["bases"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(repo, base)| {
                let base = base.as_str().filter(|base| valid_base(base))?;
                Some((repo.clone(), base.to_owned()))
            })
            .collect();
        let worktrees = serde_json::from_value(model["worktrees"].clone()).unwrap_or_default();
        Ok(Self {
            primary,
            bases,
            worktrees,
        })
    }

    /// The base alias displayed for a repository's pinned snapshot revision.
    pub fn base<'a>(&'a self, repo: &str) -> &'a str {
        self.bases
            .get(repo)
            .map_or(crate::source::DEFAULT_BASE, String::as_str)
    }

    /// Reopen a displayed base alias at the revision used to build the index. The legacy
    /// `origin/main` alias also names the pinned snapshot of a repository with another base.
    pub fn pin(&self, reference: &str) -> String {
        if let Ok(file) = FileRef::parse(reference) {
            if valid_base(file.rev) {
                if (file.rev == self.base(file.repo) || file.rev == crate::source::DEFAULT_BASE)
                    && let Some(rev) = self.primary.get(file.repo)
                {
                    return FileRef { rev, ..file }.to_string();
                }
            } else if file.rev.len() < 40 {
                let mut candidates = self
                    .primary
                    .get(file.repo)
                    .into_iter()
                    .chain(
                        self.worktrees
                            .get(file.repo)
                            .into_iter()
                            .flat_map(|m| m.keys()),
                    )
                    .filter(|rev| rev.starts_with(file.rev));
                if let Some(rev) = candidates.next()
                    && candidates.all(|other| other == rev)
                {
                    return FileRef { rev, ..file }.to_string();
                }
            }
        }
        reference.into()
    }

    /// Repositories with a primary revision in this index snapshot.
    pub(crate) fn repositories(&self) -> impl Iterator<Item = &str> {
        self.primary.keys().map(String::as_str)
    }

    /// Check whether an exact hash denotes this index's pinned base snapshot.
    pub fn is_primary(&self, repo: &str, rev: &str) -> bool {
        self.primary.get(repo).is_some_and(|sha| sha == rev)
    }

    /// The branch label of an indexed overlay revision: its recorded checkout or branch name,
    /// else its short commit. `None` for the base and for members without a recorded base.
    pub fn overlay(&self, repo: &str, rev: &str) -> Option<String> {
        (self.primary.contains_key(repo) && !self.is_primary(repo, rev))
            .then(|| self.worktree(repo, rev))
    }

    /// The branch label of a file ref at an overlay revision; `None` for anything else.
    pub fn branch_of(&self, reference: &str) -> Option<String> {
        let file = FileRef::parse(reference).ok()?;
        if valid_base(file.rev) {
            return None;
        }
        self.overlay(file.repo, file.rev)
    }

    /// The overlay revision recorded under one of `names`, or equal to one.
    pub fn overlay_revision(&self, repo: &str, names: &[String]) -> Option<&str> {
        let overlays = self.worktrees.get(repo)?;
        names.iter().find_map(|name| {
            overlays
                .iter()
                .find(|(rev, label)| *label == name || *rev == name)
                .map(|(rev, _)| rev.as_str())
        })
    }

    /// The configured checkout name recorded for a worktree revision, if any.
    pub fn worktree_name(&self, repo: &str, rev: &str) -> Option<&str> {
        self.worktrees
            .get(repo)
            .and_then(|refs| refs.get(rev))
            .map(String::as_str)
    }

    /// Display a configured checkout name or its short commit SHA.
    pub fn worktree(&self, repo: &str, rev: &str) -> String {
        self.worktrees
            .get(repo)
            .and_then(|refs| refs.get(rev))
            .cloned()
            .unwrap_or_else(|| short(rev).into())
    }

    /// Send exact coordinates with a short alias and no internal chunk disambiguator.
    pub fn display(&self, reference: &str) -> String {
        if let Ok(file) = FileRef::parse(reference) {
            let rev = if self.is_primary(file.repo, file.rev) {
                self.base(file.repo)
            } else {
                short(file.rev)
            };
            return FileRef {
                rev,
                part: None,
                ..file
            }
            .to_string();
        }
        if let Some((repo, commit)) = reference.split_once('@') {
            let hash = commit.split_once('#').map_or(commit, |(sha, _)| sha);
            if valid_repo(repo) && valid_oid(hash, 7) {
                return format!("{repo}@{}", short(hash));
            }
        }
        if let Some((id, part)) = reference.split_once('#')
            && (id.starts_with("ag-") || id.starts_with("pool-"))
            && !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
        {
            return id.into();
        }

        reference.into()
    }

    /// Freeze a displayed file ref to the indexed revision for copy and replay.
    pub fn canonical(&self, reference: &str) -> String {
        let pinned = self.pin(reference);
        if let Ok(file) = FileRef::parse(&pinned) {
            return FileRef {
                rev: short(file.rev),
                part: None,
                ..file
            }
            .to_string();
        }
        self.display(reference)
    }

    /// Shorten refs embedded in evidence without changing the surrounding rule text.
    pub fn evidence(&self, text: &str) -> String {
        static REVS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?P<repo>[A-Za-z0-9_.-]+)@(?P<sha>[0-9a-f]{40,64})(?::|#|\b)")
                .unwrap_or_else(|e| panic!("checked revision expression: {e}"))
        });
        static PARTS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(:[0-9]+-[0-9]+)#[0-9]+\b")
                .unwrap_or_else(|e| panic!("checked part expression: {e}"))
        });
        let rendered = REVS.replace_all(text, |m: &regex::Captures<'_>| {
            let repo = &m["repo"];
            let sha = &m["sha"];
            let suffix = m[0]
                .strip_prefix(repo)
                .and_then(|part| part.strip_prefix('@'))
                .and_then(|part| part.strip_prefix(sha))
                .unwrap_or("");
            let rev = if suffix == ":" && self.is_primary(repo, sha) {
                self.base(repo)
            } else {
                short(sha)
            };
            format!("{repo}@{rev}{suffix}")
        });
        PARTS.replace_all(&rendered, "$1").into_owned()
    }
}

/// Keep explicit shortened Git commitments copyable across CLI commands.
fn short(rev: &str) -> &str {
    if valid_oid(rev, 13) { &rev[..12] } else { rev }
}
