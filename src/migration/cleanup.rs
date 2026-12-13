//! Owner-only cleanup of reviewed Markdown in a standalone Git checkout.
//!
//! Git serializes the index and ref changes. The worktree has no equivalent lock. Keep renamed
//! originals until publication succeeds, and restore them only into vacant paths on failure.
//! Reference checks are conservative and local to tracked content. They cannot discover external
//! backlinks, renderer-specific routes, or links stored in ignored files or generated output.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags, openat, renameat_with, statat};
use rustix::io::Errno;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_TEXT: u64 = 16 * 1024 * 1024;
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

pub(super) fn run(
    repo: &Path,
    head: &str,
    files: &[(String, String)],
    apply: bool,
) -> Result<Value> {
    ensure!(
        !files.is_empty(),
        "cleanup requires reviewed Markdown paths"
    );
    ensure!(oid(head), "cleanup requires a full lowercase Git commit ID");
    let mut selected = BTreeMap::new();
    for (path, digest) in files {
        validate_path(path)?;
        ensure!(
            digest.len() == 64 && oid(digest),
            "invalid SHA-256 for {path}"
        );
        ensure!(
            selected.insert(path.as_str(), digest.as_str()).is_none(),
            "duplicate cleanup path {path}"
        );
    }

    let repo = Checkout::open(repo)?;
    let branch = repo.branch(head)?;
    repo.no_operation()?;
    let lock = if apply {
        Some(IndexLock::acquire(&repo.git_dir)?)
    } else {
        absent(&repo.git_dir.join("index.lock"))?;
        None
    };
    repo.validate(head, &branch, &selected)?;
    if !apply {
        absent(&repo.git_dir.join("index.lock"))?;
    }
    let commit = lock
        .map(|lock| repo.apply(head, &branch, &selected, lock))
        .transpose()?;
    Ok(json!({
        "repo": repo.path,
        "head": head,
        "files": selected.iter().map(|(path, digest)| json!({"path": path, "digest": digest})).collect::<Vec<_>>(),
        "apply": apply,
        "commit": commit,
    }))
}

fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.contains(['\\', ':'])
            && !path.chars().any(char::is_control)
            && path
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.') && part.trim() == part),
        "unsafe cleanup path {path:?}"
    );
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let lower = name.to_ascii_lowercase();
    let (stem, ext) = lower
        .rsplit_once('.')
        .context("cleanup path has no extension")?;
    ensure!(
        matches!(ext, "md" | "markdown" | "mdown" | "mkd"),
        "not a Markdown path: {path}"
    );
    const MANDATORY: &[&str] = &[
        "readme",
        "agents",
        "claude",
        "gemini",
        "copilot-instructions",
        "instructions",
        "skill",
        "contributing",
        "security",
        "license",
        "licence",
        "notice",
        "copyright",
        "code_of_conduct",
        "code-of-conduct",
        "changelog",
        "changes",
        "authors",
        "maintainers",
        "support",
        "governance",
        "install",
        "index",
        "codeowners",
        "cursor",
        "windsurf",
    ];
    ensure!(
        !parent
            .split('/')
            .any(|part| part.eq_ignore_ascii_case("skills"))
            && !MANDATORY.iter().any(|name| stem == *name
                || stem
                    .strip_prefix(name)
                    .is_some_and(|tail| tail.starts_with(['.', '-', '_']))),
        "protected documentation path {path}"
    );
    Ok(())
}

struct Checkout {
    path: PathBuf,
    git_dir: PathBuf,
    root: File,
}

impl Checkout {
    fn open(path: &Path) -> Result<Self> {
        // Canonical root spelling prevents aliases to another checkout and symlink ancestors.
        let absolute = std::path::absolute(path)?;
        let path = absolute
            .canonicalize()
            .context("resolve cleanup checkout")?;
        ensure!(
            absolute == path,
            "cleanup requires a canonical checkout path without symlinks"
        );
        let root = File::from(openat(CWD, &path, DIR, Mode::empty())?);
        let git_dir = path.join(".git");
        let _metadata = openat(&root, ".git", DIR, Mode::empty())
            .context("cleanup requires a standalone checkout with a real .git directory")?;
        let repo = Self {
            path,
            git_dir,
            root,
        };
        let top = repo.git_text(&["rev-parse", "--show-toplevel"])?;
        let git_dir = repo.git_text(&["rev-parse", "--absolute-git-dir"])?;
        ensure!(
            Path::new(&top) == repo.path && Path::new(&git_dir) == repo.git_dir,
            "Git did not identify this directory as its checkout root"
        );
        let filters = repo
            .command()
            .args([
                "config",
                "--includes",
                "--name-only",
                "--get-regexp",
                "^filter\\.",
            ])
            .output()?;
        ensure!(
            filters.status.code() == Some(1) && filters.stdout.is_empty(),
            "cleanup requires a checkout without configured Git filters"
        );
        Ok(repo)
    }

    fn command(&self) -> Command {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(key);
            }
        }
        // Fixture repositories must not inherit the runner's Git LFS filters.
        #[cfg(test)]
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        command
            .current_dir(&self.path)
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .args([
                "--no-optional-locks",
                "--no-replace-objects",
                "--no-lazy-fetch",
                "--literal-pathspecs",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.ignoreStat=false",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.trustctime=true",
                "-c",
                "core.checkStat=default",
            ]);
        command
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        checked(self.command().args(args).output()?, args[0])
    }

    fn git_text(&self, args: &[&str]) -> Result<String> {
        let output = String::from_utf8(self.git(args)?)?;
        Ok(output
            .strip_suffix('\n')
            .context("unterminated Git output")?
            .to_owned())
    }

    fn branch(&self, head: &str) -> Result<String> {
        let branch = self
            .git_text(&["symbolic-ref", "--no-recurse", "HEAD"])
            .context("cleanup requires an attached branch")?;
        ensure!(
            branch.starts_with("refs/heads/"),
            "HEAD does not point to a local branch"
        );
        ensure!(
            self.git_text(&["rev-parse", "--verify", "HEAD^{commit}"])? == head,
            "checkout HEAD differs from the reviewed commit"
        );
        Ok(branch)
    }

    fn no_operation(&self) -> Result<()> {
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "REBASE_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
            "BISECT_LOG",
            "AUTO_MERGE",
            "HEAD.lock",
            "packed-refs.lock",
            "commondir",
        ] {
            absent(&self.git_dir.join(marker))?;
        }
        Ok(())
    }

    fn status(&self) -> Result<Vec<u8>> {
        self.git(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
    }

    fn validate(&self, head: &str, branch: &str, selected: &BTreeMap<&str, &str>) -> Result<()> {
        ensure!(
            self.git(&["rev-parse", "--shared-index-path"])?.is_empty(),
            "cleanup requires a full Git index"
        );
        let index = self.git(&["ls-files", "-v", "-z"])?;
        ensure!(
            records(&index).all(|row| row.starts_with(b"H ")),
            "cleanup requires an ordinary index without conflicts, assume-unchanged or skip-worktree entries"
        );
        let tree = self.git(&["ls-tree", "-rz", "--full-tree", head])?;
        let tracked = records(&tree)
            .map(tree_entry)
            .collect::<Result<BTreeMap<_, _>>>()?;
        ensure!(
            self.status()?.is_empty(),
            "cleanup requires a clean checkout and index"
        );

        let mut names = Vec::new();
        for (&path, &digest) in selected {
            let &(mode, oid) = tracked
                .get(path.as_bytes())
                .with_context(|| format!("path absent from HEAD: {path}"))?;
            ensure!(
                matches!(mode, "100644" | "100755"),
                "not a regular tracked file: {path}"
            );
            let (parent, name) = self.parent(Path::new(path))?;
            let metadata = regular(&parent, name)?.metadata()?;
            ensure!(
                (metadata.mode() & 0o100 != 0) == (mode == "100755"),
                "file executable bit differs from HEAD: {path}"
            );
            let bytes = candidate(&parent, name, digest)
                .with_context(|| format!("verify reviewed file {path}"))?;
            ensure!(
                self.git_text(&["cat-file", "-s", oid])?.parse::<usize>()? == bytes.len()
                    && self.git(&["cat-file", "blob", oid])? == bytes,
                "file differs from HEAD: {path}"
            );
            let body = std::str::from_utf8(&bytes)
                .with_context(|| format!("non-UTF-8 Markdown: {path}"))?;
            ensure!(
                !body.contains('\0') && !outgoing(body),
                "outgoing link or asset reference in {path}"
            );
            let filename = name.to_string_lossy().to_lowercase();
            let stem = filename
                .rsplit_once('.')
                .context("missing Markdown extension")?
                .0
                .to_owned();
            names.push((path, filename, stem));
        }

        for (&path, &(mode, oid)) in &tracked {
            if std::str::from_utf8(path).is_ok_and(|path| selected.contains_key(path)) {
                continue;
            }
            // Symlink destinations are read as blobs. Regular file reads never follow symlinks.
            let path = Path::new(OsStr::from_bytes(path));
            let (parent, name) = self.parent(path)?;
            let body = if mode == "120000" {
                self.git(&["cat-file", "blob", oid])?
            } else {
                let mut file = regular(&parent, name)?;
                let mut prefix = Vec::new();
                (&mut file).take(8192).read_to_end(&mut prefix)?;
                if prefix.contains(&0) {
                    continue;
                }
                file.take(MAX_TEXT + 1 - prefix.len() as u64)
                    .read_to_end(&mut prefix)?;
                ensure!(
                    prefix.len() as u64 <= MAX_TEXT,
                    "reference scan exceeds size limit for {}",
                    path.display()
                );
                prefix
            };
            let body = normalized(&String::from_utf8_lossy(&body));
            for (target, name, stem) in &names {
                ensure!(
                    !incoming(&body, name, stem),
                    "possible incoming reference from {} to {target}",
                    path.display()
                );
            }
        }
        ensure!(
            self.branch(head)? == branch && self.status()?.is_empty(),
            "checkout changed during review"
        );
        self.no_operation()
    }

    fn parent<'p>(&self, path: &'p Path) -> Result<(File, &'p OsStr)> {
        let mut parent = self.root.try_clone()?;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let std::path::Component::Normal(name) = part else {
                bail!("unsafe tracked path {}", path.display());
            };
            if parts.peek().is_none() {
                return Ok((parent, name));
            }
            parent = File::from(
                openat(&parent, name, DIR, Mode::empty())
                    .with_context(|| format!("open parent of {}", path.display()))?,
            );
        }
        bail!("empty tracked path")
    }

    fn apply(
        &self,
        head: &str,
        branch: &str,
        selected: &BTreeMap<&str, &str>,
        mut lock: IndexLock,
    ) -> Result<String> {
        let scratch = tempfile::Builder::new()
            .prefix("markdown-cleanup-")
            .tempdir_in(&self.git_dir)?;
        let staged = scratch.path().join("index");
        std::io::copy(&mut &lock.original, &mut File::create(&staged)?)
            .context("copy index for cleanup")?;
        let mut edit = self
            .command()
            .env("GIT_INDEX_FILE", &staged)
            .args(["update-index", "--force-remove", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let input = edit.stdin.take().context("missing update-index stdin")?;
        let mut input = std::io::BufWriter::new(input);
        let write = (|| -> Result<()> {
            for path in selected.keys() {
                input.write_all(path.as_bytes())?;
                input.write_all(b"\0")?;
            }
            input.flush()?;
            Ok(())
        })();
        drop(input);
        checked(edit.wait_with_output()?, "update-index")?;
        write?;
        let tree = String::from_utf8(checked(
            self.command()
                .env("GIT_INDEX_FILE", &staged)
                .arg("write-tree")
                .output()?,
            "write-tree",
        )?)?;
        let tree = tree.trim_end();
        ensure!(oid(tree), "invalid cleanup tree ID");
        let expected = deletion_records(selected, b"D");
        let diff = self.git(&[
            "diff-tree",
            "-r",
            "--name-status",
            "--no-renames",
            "-z",
            head,
            tree,
        ])?;
        ensure!(
            records(&diff)
                .collect::<Vec<_>>()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| [pair[0], pair[1]].concat())
                .collect::<BTreeSet<_>>()
                == expected
                && records(&diff).count() == selected.len() * 2,
            "cleanup tree contains unexpected changes"
        );
        let commit = self.git_text(&[
            "commit-tree",
            tree,
            "-p",
            head,
            "--no-gpg-sign",
            "-m",
            "Remove reviewed migrated Markdown",
        ])?;
        ensure!(oid(&commit), "invalid cleanup commit ID");
        std::io::copy(&mut File::open(staged)?, &mut lock.file)?;
        lock.file.sync_all().context("sync cleanup index")?;

        let mut ref_update = RefUpdate::prepare(self, head, &commit)?;
        ensure!(
            self.branch(head)? == branch,
            "checkout branch changed before cleanup"
        );
        let backup = scratch.path().join("worktree");
        let mut removed = Vec::new();
        let quarantine = (|| -> Result<()> {
            for (&path, &digest) in selected {
                let (parent, name) = self.parent(Path::new(path))?;
                let name = name.to_os_string();
                let saved_dir = backup.join(
                    Path::new(path)
                        .parent()
                        .context("missing worktree parent")?,
                );
                fs::create_dir_all(&saved_dir)?;
                let saved = File::from(openat(CWD, &saved_dir, DIR, Mode::empty())?);
                candidate(&parent, &name, digest).with_context(|| format!("recheck {path}"))?;
                renameat_with(&parent, &name, &saved, &name, RenameFlags::NOREPLACE)
                    .with_context(|| format!("quarantine {path}"))?;
                removed.push(Removed {
                    path,
                    digest,
                    parent,
                    saved,
                    name,
                });
            }
            let status = self.status()?;
            ensure!(
                records(&status)
                    .map(<[u8]>::to_vec)
                    .collect::<BTreeSet<_>>()
                    == deletion_records(selected, b" D ")
                    && records(&status).count() == selected.len(),
                "checkout changed during cleanup"
            );
            for entry in &removed {
                entry.recheck(self)?;
            }
            lock.verify_index(&self.git_dir.join("index"))
        })();
        let publish = quarantine.and_then(|()| ref_update.commit());
        drop(ref_update);
        if let Err(error) = publish {
            if self.branch(head).is_ok_and(|current| current == branch) {
                if let Err(recovery) = restore(self, &removed) {
                    bail!(
                        "{error:#}; {recovery:#}; originals kept in {}",
                        scratch.keep().display()
                    );
                }
                return Err(error);
            }
            bail!(
                "{error:#}; ref publication uncertain for {commit}; originals kept in {}",
                scratch.keep().display()
            );
        }
        let install = (|| -> Result<()> {
            ensure!(
                self.branch(&commit)? == branch,
                "branch changed after publication"
            );
            lock.install(&self.git_dir.join("index"))
        })();
        if let Err(error) = install {
            bail!(
                "cleanup commit {commit} published but index installation failed: {error:#}; originals kept in {}",
                scratch.keep().display()
            );
        }
        for entry in &removed {
            if let Err(error) = entry.recheck(self) {
                bail!(
                    "cleanup commit {commit} published but worktree changed: {error:#}; originals kept in {}",
                    scratch.keep().display()
                );
            }
        }
        Ok(commit)
    }
}

fn checked(output: Output, action: &str) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "git {action} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
}

type TreeEntry<'a> = (&'a [u8], (&'a str, &'a str));

fn tree_entry(row: &[u8]) -> Result<TreeEntry<'_>> {
    let tab = row
        .iter()
        .position(|byte| *byte == b'\t')
        .context("invalid ls-tree record")?;
    let header = std::str::from_utf8(&row[..tab])?;
    let mut fields = header.split(' ');
    let mode = fields.next().context("missing Git tree mode")?;
    ensure!(
        fields.next() == Some("blob") && matches!(mode, "100644" | "100755" | "120000"),
        "cleanup does not support Git submodules or non-blob entries"
    );
    let id = fields.next().context("missing Git blob ID")?;
    ensure!(
        oid(id) && fields.next().is_none(),
        "invalid Git tree object ID"
    );
    Ok((&row[tab + 1..], (mode, id)))
}

fn deletion_records(selected: &BTreeMap<&str, &str>, prefix: &[u8]) -> BTreeSet<Vec<u8>> {
    selected
        .keys()
        .map(|path| [prefix, path.as_bytes()].concat())
        .collect()
}

fn regular(parent: &File, name: &OsStr) -> Result<File> {
    let file = File::from(openat(parent, name, READ, Mode::empty())?);
    ensure!(file.metadata()?.is_file(), "not a regular file: {name:?}");
    Ok(file)
}

fn candidate(parent: &File, name: &OsStr, digest: &str) -> Result<Vec<u8>> {
    let file = regular(parent, name)?;
    ensure!(
        file.metadata()?.nlink() == 1,
        "hardlinked cleanup candidate {name:?}"
    );
    let mut bytes = Vec::new();
    file.take(MAX_TEXT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_TEXT,
        "cleanup candidate exceeds size limit"
    );
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == digest,
        "reviewed SHA-256 differs"
    );
    Ok(bytes)
}

fn absent(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("cleanup refuses existing Git state at {}", path.display()),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

struct IndexLock {
    path: PathBuf,
    file: File,
    original: File,
    installed: bool,
}

impl IndexLock {
    fn acquire(git_dir: &Path) -> Result<Self> {
        let index = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(READ.bits() as i32)
            .open(git_dir.join("index"))?;
        let metadata = index.metadata()?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "cleanup requires an ordinary Git index"
        );
        let path = git_dir.join("index.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(metadata.mode() & 0o777)
            .open(&path)
            .context("acquire Git index lock")?;
        let lock = Self {
            path,
            file,
            original: index,
            installed: false,
        };
        lock.verify_index(&git_dir.join("index"))?;
        lock.file
            .set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))?;
        preserve_index_acl(&lock.original, &lock.file)?;
        Ok(lock)
    }

    fn owns_path(&self) -> Result<bool> {
        let open = self.file.metadata()?;
        let path = self.path.symlink_metadata()?;
        Ok((open.dev(), open.ino()) == (path.dev(), path.ino()))
    }

    fn verify_index(&self, index: &Path) -> Result<()> {
        ensure!(self.owns_path()?, "Git index lock was replaced");
        let original = self.original.metadata()?;
        let current = index.symlink_metadata()?;
        ensure!(
            (original.dev(), original.ino()) == (current.dev(), current.ino()),
            "Git index was replaced while locked"
        );
        Ok(())
    }

    fn install(&mut self, index: &Path) -> Result<()> {
        self.verify_index(index)?;
        fs::rename(&self.path, index)?;
        self.installed = true;
        Ok(())
    }
}

// An explicit access ACL on the original index must survive its atomic replacement.
fn preserve_index_acl(index: &File, lock: &File) -> Result<()> {
    use rustix::fs::{XattrFlags, fgetxattr, fgetxattr_query, fremovexattr, fsetxattr};
    const ACL: &str = "system.posix_acl_access";
    match fgetxattr_query(index, ACL) {
        Ok(size) => {
            let mut acl = vec![0; size];
            let size = fgetxattr(index, ACL, acl.as_mut_slice())?;
            fsetxattr(lock, ACL, &acl[..size], XattrFlags::empty())?;
        }
        Err(Errno::NODATA) => match fremovexattr(lock, ACL) {
            Ok(()) | Err(Errno::NODATA | Errno::NOTSUP) => {}
            Err(error) => return Err(error).context("clear inherited index lock ACL"),
        },
        Err(Errno::NOTSUP) => {}
        Err(error) => return Err(error).context("read Git index ACL"),
    }
    Ok(())
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if !self.installed && self.owns_path().unwrap_or(false) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct RefUpdate {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl RefUpdate {
    fn prepare(repo: &Checkout, head: &str, commit: &str) -> Result<Self> {
        let mut child = repo
            .command()
            .args([
                "update-ref",
                "-m",
                "Remove reviewed migrated Markdown",
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().context("missing update-ref stdout")?);
        let mut update = Self {
            child,
            input,
            output,
        };
        update.send("start\n", "start: ok\n")?;
        update.send(
            &format!("update HEAD {commit} {head}\nprepare\n"),
            "prepare: ok\n",
        )?;
        Ok(update)
    }

    fn send(&mut self, command: &str, expected: &str) -> Result<()> {
        let input = self.input.as_mut().context("missing update-ref stdin")?;
        input.write_all(command.as_bytes())?;
        input.flush()?;
        let mut response = String::new();
        self.output.read_line(&mut response)?;
        ensure!(
            response == expected,
            "Git ref transaction did not return {}",
            expected.trim()
        );
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.send("commit\n", "commit: ok\n")?;
        self.input.take();
        ensure!(self.child.wait()?.success(), "Git ref transaction failed");
        Ok(())
    }
}

impl Drop for RefUpdate {
    fn drop(&mut self) {
        // EOF aborts any prepared transaction whose commit command was not delivered.
        self.input.take();
        let _ = self.child.wait();
    }
}

struct Removed<'a> {
    path: &'a str,
    digest: &'a str,
    parent: File,
    saved: File,
    name: std::ffi::OsString,
}

impl Removed<'_> {
    fn check_parent(&self, repo: &Checkout) -> Result<()> {
        let (current, _) = repo.parent(Path::new(self.path))?;
        let current = current.metadata()?;
        let before = self.parent.metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (before.dev(), before.ino()),
            "parent directory changed for {}",
            self.path
        );
        Ok(())
    }

    fn recheck(&self, repo: &Checkout) -> Result<()> {
        self.check_parent(repo)?;
        ensure!(
            matches!(
                statat(&self.parent, &self.name, AtFlags::SYMLINK_NOFOLLOW),
                Err(Errno::NOENT)
            ),
            "worktree path reappeared: {}",
            self.path
        );
        candidate(&self.saved, &self.name, self.digest)
            .with_context(|| format!("quarantined file changed: {}", self.path))?;
        Ok(())
    }
}

fn restore(repo: &Checkout, removed: &[Removed<'_>]) -> Result<()> {
    let mut failures = Vec::new();
    for entry in removed.iter().rev() {
        let recovered = entry.check_parent(repo).and_then(|()| {
            renameat_with(
                &entry.saved,
                &entry.name,
                &entry.parent,
                &entry.name,
                RenameFlags::NOREPLACE,
            )
            .context("restore worktree entry without overwriting")
        });
        if let Err(error) = recovered {
            failures.push(format!("{} ({error:#})", entry.path));
        }
    }
    ensure!(
        failures.is_empty(),
        "could not restore {}",
        failures.join(", ")
    );
    Ok(())
}

// The notes parser handles explicit Markdown links. Also flag shapes it intentionally skips,
// including broken references, images, HTML attributes and includes.
fn outgoing(body: &str) -> bool {
    if !agent_memory_core::notes::document::links(body).is_empty() {
        return true;
    }
    let body = normalized(body);
    link_syntax(&body)
        || [
            ".png", ".jpg", ".jpeg", ".svg", ".webp", ".gif", ".avif", ".bmp", ".ico", ".pdf",
            ".mp4", ".webm",
        ]
        .iter()
        .any(|suffix| {
            body.match_indices(suffix).any(|(start, _)| {
                body[..start].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-'))
                    && !body[start + suffix.len()..].starts_with(|c: char| c.is_alphanumeric())
            })
        })
}

fn link_syntax(body: &str) -> bool {
    body.match_indices(']')
        .any(|(offset, _)| body[offset + 1..].trim_start().starts_with(['(', '[', ':']))
        || [
            "![", "[[", "://", "mailto:", "www.", "{{", "{%", "!include", "<include", "url(",
        ]
        .iter()
        .any(|marker| body.contains(marker))
        || body.split_once('<').is_some_and(|(_, html)| {
            html.match_indices('=').any(|(offset, _)| {
                let attr = html[..offset]
                    .trim_end()
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | ':'))
                    .next();
                matches!(
                    attr,
                    Some(
                        "href"
                            | "src"
                            | "srcset"
                            | "poster"
                            | "data"
                            | "xlink:href"
                            | "action"
                            | "cite"
                            | "background"
                            | "data-src"
                    )
                )
            })
        })
}

fn incoming(body: &str, filename: &str, stem: &str) -> bool {
    body.contains(filename) || (link_syntax(body) && has_path_word(body, stem))
}

fn has_path_word(body: &str, word: &str) -> bool {
    let segment = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    body.match_indices(word).any(|(offset, _)| {
        !body[..offset].ends_with(segment) && !body[offset + word.len()..].starts_with(segment)
    })
}

// Decode common destination spellings before matching. Keep malformed escapes as written.
pub(super) fn normalized(body: &str) -> String {
    let mut percent = Vec::with_capacity(body.len());
    let mut remaining = body.as_bytes();
    while let Some((&next, rest)) = remaining.split_first() {
        if next == b'%'
            && let [hi, lo, tail @ ..] = rest
            && let (Some(hi), Some(lo)) =
                (char::from(*hi).to_digit(16), char::from(*lo).to_digit(16))
        {
            percent.push(((hi << 4) | lo) as u8);
            remaining = tail;
        } else {
            percent.push(next);
            remaining = rest;
        }
    }
    let decoded = String::from_utf8_lossy(&percent);
    let mut remaining = decoded.as_ref();
    let mut result = String::with_capacity(remaining.len());
    while let Some(next) = remaining.chars().next() {
        remaining = &remaining[next.len_utf8()..];
        if next == '&'
            && let Some(stop) = remaining.bytes().take(13).position(|byte| byte == b';')
            && let Some(value) = entity(&remaining[..stop])
        {
            result.push(value);
            remaining = &remaining[stop + 1..];
        } else if next != '\\' || !remaining.starts_with(|c: char| c.is_ascii_punctuation()) {
            result.push(next);
        }
    }
    result.to_lowercase()
}

fn entity(value: &str) -> Option<char> {
    if let Some(hex) = value
        .strip_prefix("#x")
        .or_else(|| value.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(decimal) = value.strip_prefix('#') {
        return decimal.parse().ok().and_then(char::from_u32);
    }
    match value {
        "period" => Some('.'),
        "sol" => Some('/'),
        "lowbar" | "UnderBar" => Some('_'),
        "colon" => Some(':'),
        "lpar" => Some('('),
        "rpar" => Some(')'),
        "lbrack" | "lsqb" => Some('['),
        "rbrack" | "rsqb" => Some(']'),
        "equals" => Some('='),
        "Tab" => Some('\t'),
        "NewLine" => Some('\n'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(tempfile::TempDir, PathBuf, String)> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().canonicalize()?;
        let output = Command::new("git")
            .current_dir(&repo)
            .args(["init", "--quiet", "--template=", "-b", "main"])
            .output()?;
        checked(output, "init")?;
        let git = Checkout::open(&repo)?;
        git.git(&["config", "user.name", "Cleanup Test"])?;
        git.git(&["config", "user.email", "cleanup@example.invalid"])?;
        fs::create_dir(repo.join("docs"))?;
        fs::write(
            repo.join("docs/retired.md"),
            b"# Retired\n\nHistorical notes.\n",
        )?;
        fs::write(repo.join("README.md"), b"# Example\n")?;
        git.git(&["add", "--", "."])?;
        git.git(&["commit", "--no-gpg-sign", "-qm", "fixture"])?;
        let head = git.git_text(&["rev-parse", "HEAD"])?;
        Ok((tmp, repo, head))
    }

    fn selected(repo: &Path, path: &str) -> Result<(String, String)> {
        Ok((
            path.to_owned(),
            format!("{:x}", Sha256::digest(fs::read(repo.join(path))?)),
        ))
    }

    /// Local filters still block cleanup when global test settings are isolated.
    #[test]
    fn refuses_local_checkout_filter() -> Result<()> {
        let (_tmp, repo, _) = fixture()?;
        let checkout = Checkout::open(&repo)?;
        checkout.git(&["config", "filter.fixture.clean", "cat"])?;
        assert!(Checkout::open(&repo).is_err());
        Ok(())
    }

    #[test]
    fn dry_run_and_one_deletion_commit() -> Result<()> {
        let (_tmp, repo, head) = fixture()?;
        let files = [selected(&repo, "docs/retired.md")?];
        let checkout = Checkout::open(&repo)?;
        fs::create_dir(repo.join(".git/cleanup-hooks"))?;
        let hook = repo.join(".git/cleanup-hooks/reference-transaction");
        fs::write(&hook, b"#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(hook, fs::Permissions::from_mode(0o700))?;
        checkout.git(&["config", "core.hooksPath", ".git/cleanup-hooks"])?;
        let result = run(&repo, &head, &files, false)?;
        assert_eq!(result["head"], head);
        assert!(result["commit"].is_null());
        assert!(repo.join("docs/retired.md").is_file());
        assert_eq!(checkout.git_text(&["rev-parse", "HEAD"])?, head);

        let result = run(&repo, &head, &files, true)?;
        let commit = result["commit"]
            .as_str()
            .context("missing cleanup commit")?;
        assert_eq!(checkout.git_text(&["rev-parse", "HEAD"])?, commit);
        assert_eq!(checkout.git_text(&["rev-parse", "HEAD^"])?, head);
        assert_eq!(
            checkout.git(&["diff-tree", "-r", "--no-commit-id", "--name-status", "HEAD"])?,
            b"D\tdocs/retired.md\n"
        );
        assert!(!repo.join("docs/retired.md").exists());
        assert!(checkout.status()?.is_empty());
        assert!(repo.join("README.md").is_file());
        Ok(())
    }

    #[test]
    fn refuses_concealed_edits_and_encoded_backlinks() -> Result<()> {
        let (_tmp, repo, head) = fixture()?;
        let files = [selected(&repo, "docs/retired.md")?];
        let checkout = Checkout::open(&repo)?;
        assert!(run(&repo, &head, &[selected(&repo, "README.md")?], false).is_err());
        checkout.git(&["update-index", "--assume-unchanged", "docs/retired.md"])?;
        assert!(run(&repo, &head, &files, false).is_err());
        checkout.git(&["update-index", "--no-assume-unchanged", "docs/retired.md"])?;
        fs::write(
            repo.join("README.md"),
            b"[old]: <docs/%72etired&period;md#title>\n",
        )?;
        checkout.git(&["add", "README.md"])?;
        checkout.git(&["commit", "--no-gpg-sign", "-qm", "link"])?;
        let head = checkout.git_text(&["rev-parse", "HEAD"])?;
        let error = run(&repo, &head, &files, true)
            .err()
            .context("backlink must block cleanup")?;
        assert!(error.to_string().contains("possible incoming reference"));
        assert_eq!(checkout.git_text(&["rev-parse", "HEAD"])?, head);
        assert!(repo.join("docs/retired.md").is_file());
        assert!(checkout.status()?.is_empty());
        Ok(())
    }

    #[test]
    fn recovery_preserves_a_concurrent_replacement() -> Result<()> {
        let (_tmp, repo, _) = fixture()?;
        let checkout = Checkout::open(&repo)?;
        let path = "docs/retired.md";
        let (_, digest) = selected(&repo, path)?;
        let scratch = tempfile::tempdir_in(repo.join(".git"))?;
        let saved = File::from(openat(CWD, scratch.path(), DIR, Mode::empty())?);
        let (parent, name) = checkout.parent(Path::new(path))?;
        renameat_with(&parent, name, &saved, name, RenameFlags::NOREPLACE)?;
        fs::write(repo.join(path), b"Concurrent replacement")?;
        let removed = [Removed {
            path,
            digest: &digest,
            parent,
            saved,
            name: name.to_os_string(),
        }];
        assert!(restore(&checkout, &removed).is_err());
        assert_eq!(fs::read(repo.join(path))?, b"Concurrent replacement");
        assert_eq!(
            fs::read(scratch.path().join(name))?,
            b"# Retired\n\nHistorical notes.\n"
        );
        Ok(())
    }

    #[test]
    fn protects_link_and_path_spellings() {
        for path in [
            "docs//retired.md",
            "./retired.md",
            "../retired.md",
            "docs/AGENTS.local.md",
            "skills/tool/notes.md",
            ".github/notes.md",
        ] {
            assert!(validate_path(path).is_err(), "{path}");
        }
        for link in [
            "[link](#section)",
            "![asset](missing.png)",
            "[ref]: target\n",
            "[[Page]]",
            "<img\nsrcset='foo 2x'>",
            "{{ include 'missing' }}",
            "diagram.svg",
        ] {
            assert!(outgoing(link), "{link}");
        }
        assert!(incoming(
            &normalized("[old](docs/%72etired&#46;md#title)"),
            "retired.md",
            "retired"
        ));
        assert!(!outgoing(
            "# Historical notes\n\nRecorded an implementation decision.\n"
        ));
    }
}
