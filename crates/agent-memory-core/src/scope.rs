//! Validated, repository-relative preferences shared by evidence ranking.

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha2::{Digest, Sha256};

use crate::reference::{FileRef, valid_path, valid_repo};

/// A compiled preference for matching evidence locations.
#[derive(Debug)]
pub struct Scope {
    repo: Option<String>,
    path: Option<String>,
    glob: Option<GlobSet>,
}

impl Scope {
    /// Validate and compile a repository name, path prefix or glob, or both.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty preference, invalid repository name, or
    /// invalid path or glob. Repository membership is checked by the caller.
    pub fn compile(repo: Option<&str>, path: Option<&str>) -> Result<Self> {
        ensure!(repo.is_some() || path.is_some(), "scope needs repo or path");
        ensure!(
            repo.is_none_or(|repo| repo.len() <= 128 && valid_repo(repo)),
            "scope repo must be a repository name of at most 128 bytes"
        );
        let mut glob = None;
        if let Some(path) = path {
            let pattern = path.contains(['*', '?', '[', ']', '{', '}']);
            let prefix = path.strip_suffix('/').unwrap_or(path);
            ensure!(
                path.len() <= 256 && !path.trim().is_empty() && valid_path(prefix),
                "scope path must be a repository-relative path of at most 256 bytes"
            );
            if pattern {
                ensure!(
                    !path.ends_with('/'),
                    "scope glob must end within a path component"
                );
                let pattern = GlobBuilder::new(path)
                    .literal_separator(true)
                    .backslash_escape(false)
                    .build()
                    .context("invalid scope glob")?;
                glob = Some(
                    GlobSetBuilder::new()
                        .add(pattern)
                        .build()
                        .context("could not compile scope glob")?,
                );
            }
        }
        Ok(Self {
            repo: repo.map(str::to_owned),
            path: path.map(str::to_owned),
            glob,
        })
    }

    /// Match evidence against every supplied component.
    pub(crate) fn matches(&self, reference: &str) -> bool {
        if let Some(repo) = self.repo.as_deref()
            && reference.split_once('@').map(|(name, _)| name) != Some(repo)
        {
            return false;
        }
        let Some(path) = self.path.as_deref() else {
            return true;
        };
        let Ok(file) = FileRef::parse(reference) else {
            return false;
        };
        if let Some(glob) = &self.glob {
            return glob.is_match(file.path);
        }
        let prefix = path.strip_suffix('/').unwrap_or(path);
        file.path == prefix
            || file
                .path
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('/'))
    }

    /// Give matching evidence a bounded score multiplier within its relevance tier.
    pub(crate) fn weight(&self, reference: &str) -> f64 {
        if self.matches(reference) { 1.25 } else { 1.0 }
    }

    /// Bind an evidence cursor to these scope arguments without exposing them in the cursor.
    pub fn update_digest(&self, digest: &mut Sha256) {
        digest.update(b"\0agent-memory/scope\0");
        digest.update(self.repo.as_deref().unwrap_or_default().as_bytes());
        digest.update([0]);
        digest.update(self.path.as_deref().unwrap_or_default().as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prefixes respect path component boundaries and a glob's wildcard respects separators.
    #[test]
    fn scopes_match_repository_paths() -> Result<()> {
        let prefix = Scope::compile(Some("demo"), Some("src/"))?;
        assert!(prefix.matches("demo@HEAD:src/api.rs:1-3"));
        assert!(!prefix.matches("demo@HEAD:src-old/api.rs:1-3"));
        assert!(!prefix.matches("other@HEAD:src/api.rs:1-3"));
        assert!(!prefix.matches("demo@abcdef123456"));
        assert!(Scope::compile(Some("demo"), None)?.matches("demo@abcdef123456"));
        let glob = Scope::compile(None, Some("src/*.rs"))?;
        assert!(glob.matches("other@HEAD:src/api.rs"));
        assert!(!glob.matches("other@HEAD:src/http/api.rs"));
        assert!(Scope::compile(None, Some("src/**/*.rs"))?.matches("other@HEAD:src/http/api.rs"));
        Ok(())
    }

    /// Reject ambiguous paths, malformed glob syntax and oversized scope fields.
    #[test]
    fn invalid_scope_is_rejected() {
        for path in [
            "",
            " ",
            "/src",
            "src//",
            "src/../file",
            "src/[abc",
            "src/*/",
            "src\\file",
            "src:\nfile",
            &"x".repeat(257),
        ] {
            assert!(Scope::compile(None, Some(path)).is_err(), "{path:?}");
        }
        assert!(Scope::compile(None, None).is_err());
        assert!(Scope::compile(Some("demo/*"), None).is_err());
        assert!(Scope::compile(Some(&"x".repeat(129)), None).is_err());
    }
}
