//! Member checkout classification and snapshot base detection for workspace setup.

use std::{fs, io::Read, path::Path};

use agent_memory_core::reference::valid_base;
use anyhow::{Result, bail};

use crate::{capture, git, revision};

/// How a directory takes part in Git, judged from its `.git` entry without following links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checkout {
    /// A repository with its own `.git` directory, or a `gitdir:` file outside `worktrees/`.
    Repository,
    /// A linked worktree whose `gitdir:` points into another repository's `worktrees/`.
    LinkedWorktree,
    /// No `.git` entry, or one that is a symlink or unreadable.
    None,
}

/// Classify `path/.git`. Symlinked entries are never followed, so a checkout link cannot
/// pull a directory outside the project into a workspace.
pub fn checkout_kind(path: &Path) -> Checkout {
    let dotgit = path.join(".git");
    let Ok(meta) = dotgit.symlink_metadata() else {
        return Checkout::None;
    };
    if meta.is_dir() {
        return if dotgit.join("HEAD").is_file() {
            Checkout::Repository
        } else {
            Checkout::None
        };
    }
    if !meta.is_file() {
        return Checkout::None;
    }
    let mut text = String::new();
    let read = fs::File::open(&dotgit).and_then(|file| file.take(4096).read_to_string(&mut text));
    match text.strip_prefix("gitdir:").map(str::trim) {
        Some(target) if read.is_ok() => {
            if Path::new(target)
                .components()
                .any(|part| part.as_os_str() == "worktrees")
            {
                Checkout::LinkedWorktree
            } else {
                Checkout::Repository
            }
        }
        _ => Checkout::None,
    }
}

/// Choose a repository's snapshot base: the target of `origin/HEAD`, else `origin/main`,
/// else `origin/master`, else the local `HEAD` of a repository without those remote refs.
///
/// Reads only local refs; it never fetches. Fails for a repository without any commit.
pub fn detect_base(path: &Path) -> Result<String> {
    let resolves = |base: &str| {
        let rev = if base == "HEAD" {
            "HEAD".to_owned()
        } else {
            format!("refs/remotes/{base}")
        };
        revision(path, &rev).is_ok()
    };
    if let Ok(target) = capture(
        git(path).args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]),
        1024,
        "read origin/HEAD",
    ) && let Some(base) = std::str::from_utf8(&target)
        .ok()
        .map(str::trim)
        .and_then(|target| target.strip_prefix("refs/remotes/"))
        && valid_base(base)
        && resolves(base)
    {
        return Ok(base.to_owned());
    }
    for base in ["origin/main", "origin/master", "HEAD"] {
        if resolves(base) {
            return Ok(base.to_owned());
        }
    }
    bail!("repository has no commits")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run(path: &Path, args: &[&str]) -> Result<()> {
        let status = Command::new("git")
            .current_dir(path)
            .args([
                "-c",
                "user.name=Memory Test",
                "-c",
                "user.email=memory@example.test",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
        Ok(())
    }

    fn repository(path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        run(path, &["init", "-q", "-b", "trunk"])?;
        fs::write(path.join("a.md"), "fixture")?;
        run(path, &["add", "a.md"])?;
        run(path, &["commit", "-q", "-m", "fixture"])
    }

    /// Follow origin/HEAD, fall back to main then master, and use HEAD without a remote.
    #[test]
    fn bases_follow_remote_default() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let followed = temp.path().join("followed");
        repository(&followed)?;
        run(
            &followed,
            &["update-ref", "refs/remotes/origin/master", "HEAD"],
        )?;
        run(
            &followed,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        )?;
        run(
            &followed,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/master",
            ],
        )?;
        assert_eq!(detect_base(&followed)?, "origin/master");

        let master = temp.path().join("master");
        repository(&master)?;
        run(
            &master,
            &["update-ref", "refs/remotes/origin/master", "HEAD"],
        )?;
        assert_eq!(detect_base(&master)?, "origin/master");

        let main = temp.path().join("main");
        repository(&main)?;
        run(&main, &["update-ref", "refs/remotes/origin/master", "HEAD"])?;
        run(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        assert_eq!(detect_base(&main)?, "origin/main");

        let local = temp.path().join("local");
        repository(&local)?;
        assert_eq!(detect_base(&local)?, "HEAD");

        let empty = temp.path().join("empty");
        fs::create_dir(&empty)?;
        run(&empty, &["init", "-q"])?;
        assert!(detect_base(&empty).is_err());
        Ok(())
    }

    /// Distinguish repositories from linked worktrees and ignore plain directories.
    #[test]
    fn checkouts_are_classified() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        repository(&repo)?;
        let linked = temp.path().join("linked");
        let linked_path = linked.to_str().ok_or_else(|| anyhow::anyhow!("path"))?;
        run(&repo, &["worktree", "add", "-q", "-b", "task", linked_path])?;
        assert_eq!(checkout_kind(&repo), Checkout::Repository);
        assert_eq!(checkout_kind(&linked), Checkout::LinkedWorktree);
        assert_eq!(checkout_kind(temp.path()), Checkout::None);
        Ok(())
    }
}
