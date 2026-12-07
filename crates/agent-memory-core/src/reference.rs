//! Stable, validated Git file references and source coordinates.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, ensure};

/// Inclusive one-based source line coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    /// Pinned Git object ID or the origin/main alias.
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
        ensure!(
            rev == "origin/main" || valid_oid(rev, 7),
            "invalid revision"
        );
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

/// Accept abbreviated or full SHA-1/SHA-256 object names.
pub fn valid_oid(oid: &str, minimum: usize) -> bool {
    (minimum..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trip a path with spaces and reject traversal, revision expressions and bad coordinates.
    #[test]
    fn file_refs() -> Result<()> {
        let text = "agent-run@origin/main:docs/Run Guide.md:2-7#3";
        let parsed = FileRef::parse(text)?;
        assert_eq!(parsed.to_string(), text);
        assert_eq!(parsed.lines, Some(Lines { first: 2, last: 7 }));
        for invalid in [
            "r@HEAD:a",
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
}
