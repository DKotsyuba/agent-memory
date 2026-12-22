//! Whether the base already holds everything a branch changed, such as after a squash merge
//! followed by further edits of the same files.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use agent_memory_core::reference::valid_oid;
use anyhow::{Context, Result, ensure};

use crate::{capture, common_dir, git};

/// A bare repository of our own that borrows a member's objects and none of its
/// configuration or attributes, so merging there cannot start a configured merge driver.
/// Trees written by a merge stay in it and go with it.
pub(crate) struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    pub(crate) fn new(member: &Path) -> Result<Self> {
        let objects = common_dir(member)?.join("objects");
        let objects = objects
            .to_str()
            .filter(|path| !path.contains('\n'))
            .context("object directory path is not usable")?;
        let dir = tempfile::tempdir().context("create a scratch repository")?;
        fs::create_dir_all(dir.path().join("objects/info"))?;
        fs::create_dir_all(dir.path().join("refs/heads"))?;
        fs::write(dir.path().join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(
            dir.path().join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
        )?;
        fs::write(
            dir.path().join("objects/info/alternates"),
            format!("{objects}\n"),
        )?;
        Ok(Self { dir })
    }

    /// Whether merging `head` into `base` yields the tree of `base`. A conflict, or a merge
    /// Git cannot compute, counts as not contained.
    pub(crate) fn contains(&self, member: &Path, base: &str, head: &str) -> Result<bool> {
        ensure!(
            valid_oid(base, 40) && valid_oid(head, 40),
            "invalid commit ID"
        );
        let tree = capture(
            git(member).args([
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{tree}}"),
            ]),
            256,
            "git rev-parse",
        )?;
        let output = Command::new("git")
            .args(["--no-replace-objects", "--no-pager", "--git-dir"])
            .arg(self.dir.path())
            .args(["merge-tree", "--write-tree", "--no-messages", base, head])
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        Ok(output.status.success() && output.stdout.trim_ascii() == tree.trim_ascii())
    }
}
