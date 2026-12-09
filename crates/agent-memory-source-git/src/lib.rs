//! Git-object source for documents, code, configuration, and commit history.

mod detect;
mod fetch;
#[cfg(unix)]
mod history;
#[cfg(test)]
mod vanished;
mod work;
pub use detect::{Checkout, checkout_kind, detect_base};
pub use fetch::{fetch_base, remote_base};
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
};
pub use work::checkout_roots;

use agent_memory_core::{
    chunk::{Origin, chunks, prefix},
    classify::{Classifier, FileKind},
    language::LanguagePlugin,
    redact::{Redactor, eligible, safe_identifier},
    reference::{FileRef, valid_base, valid_oid},
    source::{Change, CommitSource, DEFAULT_BASE, Repo, SnapshotFile, SourceBatch, SourcePlugin},
};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;

const MAX_FILE: usize = 1_000_000;
const MAX_TREE_LOG: usize = 64 * 1024 * 1024;

/// Git source configured independently for one workspace.
pub struct GitSource<'a> {
    /// Member repositories and selected worktrees.
    pub repos: &'a [Repo],
    /// Optional project-local doc roots, as absolute paths.
    pub docs_roots: &'a [PathBuf],
    /// Workspace glob rules.
    pub classifier: &'a Classifier,
    /// Number of days of commit messages to index.
    pub commit_days: u32,
    /// Optional published index for reusing already redacted immutable blobs.
    pub index: Option<&'a Path>,
    /// Registered language plug-ins for optional language observations.
    pub languages: &'a [&'a dyn LanguagePlugin],
}

impl SourcePlugin for GitSource<'_> {
    fn stamp(&self) -> Result<Option<String>> {
        let refs: Vec<_> = self
            .repos
            .par_iter()
            .map(|repo| {
                let base = revision(&repo.path, &repo.base_revision())
                    .with_context(|| format!("{}: resolve base {}", repo.name, repo.base()))?;
                let mut out = format!("{}:{base}\n", repo.name);
                for checkout in &repo.worktrees {
                    // A vanished or unreadable worktree is skipped by the build, so it only
                    // changes the stamp, which makes the next refresh retire its content.
                    match revision(checkout, "HEAD") {
                        Ok(head) => out.push_str(&head),
                        Err(_) => {
                            out.push_str("unavailable ");
                            out.push_str(&checkout.display().to_string());
                        }
                    }
                    out.push('\n');
                }
                Ok::<_, anyhow::Error>(out)
            })
            .collect::<Result<_>>()?;
        Ok(Some(refs.join("")))
    }

    fn history(&self, commits: &[CommitSource], redactor: &Redactor) -> Result<Vec<Change>> {
        let mut revisions: BTreeMap<&str, Vec<&CommitSource>> = BTreeMap::new();
        for commit in commits {
            revisions.entry(&commit.repo).or_default().push(commit);
        }
        let groups: Vec<_> = self
            .repos
            .par_iter()
            .filter_map(|repo| {
                revisions
                    .get(repo.name.as_str())
                    .map(|commits| (repo, commits))
            })
            .map(|(repo, commits)| {
                let mut objects = Objects::open(&repo.path)?;
                let mut variants = BTreeMap::new();
                let mut changes = Vec::new();
                for commit in commits {
                    self.history(
                        repo,
                        (&commit.rev, commit.parent.as_deref()),
                        redactor,
                        &mut objects,
                        &mut variants,
                        &mut changes,
                    )?;
                }
                Ok::<_, anyhow::Error>(changes)
            })
            .collect::<Result<_>>()?;
        Ok(groups.into_iter().flatten().collect())
    }

    fn work_commits(
        &self,
        runs: &[agent_memory_core::work::RunWindow],
        redactor: &Redactor,
    ) -> Result<Vec<agent_memory_core::work::WorkCommit>> {
        work::commits(self.repos, runs, redactor)
    }

    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch> {
        let batches: Vec<_> = self
            .repos
            .par_iter()
            .map(|repo| {
                let mut batch = SourceBatch::default();
                ensure!(
                    safe_identifier(redactor, &repo.name),
                    "repository name contains credential text"
                );
                self.repo(&mut batch, repo, redactor)
                    .with_context(|| format!("snapshot {}", repo.name))?;
                Ok::<_, anyhow::Error>(batch)
            })
            .collect::<Result<_>>()?;
        let mut snapshot = SourceBatch::default();
        for batch in batches {
            snapshot.chunks.extend(batch.chunks);
            snapshot.files.extend(batch.files);
            snapshot.commits.extend(batch.commits);
            snapshot.revisions.extend(batch.revisions);
            snapshot.worktrees.extend(batch.worktrees);
            snapshot.warnings.extend(batch.warnings);
        }
        Ok(snapshot)
    }
}

struct FileInput {
    objects: Objects,
    cached: Option<rusqlite::Connection>,
}

impl GitSource<'_> {
    /// Classify a Git path using configured globs and optional docs root filters.
    fn file_kind(&self, repo: &Repo, path: &str) -> Option<FileKind> {
        let kind = self.classifier.kind(path)?;
        if kind == FileKind::Doc
            && !self.docs_roots.is_empty()
            && !self
                .docs_roots
                .iter()
                .any(|root| repo.path.join(path).starts_with(root))
        {
            return None;
        }
        Some(kind)
    }

    /// Pin the member's base and include only differing blobs and commits from HEADs not
    /// merged into it.
    fn repo(&self, snapshot: &mut SourceBatch, repo: &Repo, redactor: &Redactor) -> Result<()> {
        let base = revision(&repo.path, &repo.base_revision())
            .with_context(|| format!("resolve base {}", repo.base()))?;
        let primary = tree(&repo.path, &base, redactor, None, |path| {
            self.file_kind(repo, path)
        })?;
        let mut input = FileInput {
            objects: Objects::open(&repo.path)?,
            cached: self
                .index
                .and_then(|path| agent_memory_core::store::readable(path).ok()),
        };
        let mut revisions = vec![base.clone()];
        self.files(snapshot, repo, &base, primary.iter(), &mut input, redactor)?;
        let common = common_dir(&repo.path)?;
        for worktree in &repo.worktrees {
            // A worktree that was removed or pruned, or whose HEAD no longer resolves, is
            // skipped with a warning; it must never fail the member's snapshot.
            let linked = match common_dir(worktree) {
                Ok(dir) => dir,
                Err(error) => {
                    warn(snapshot, repo, worktree, &error, redactor);
                    continue;
                }
            };
            ensure!(
                linked == common,
                "{}: configured worktree {} belongs to another repository",
                repo.name,
                worktree.display()
            );
            let mut staged = SourceBatch::default();
            match self.linked(
                &mut staged,
                (repo, worktree),
                (&base, &primary, &revisions),
                &mut input,
                redactor,
            ) {
                Ok(Some(head)) => {
                    snapshot.files.append(&mut staged.files);
                    for (name, heads) in staged.worktrees {
                        snapshot.worktrees.entry(name).or_default().extend(heads);
                    }
                    revisions.push(head);
                }
                Ok(None) => {}
                Err(error) => warn(snapshot, repo, worktree, &error, redactor),
            }
        }
        self.commits(snapshot, repo, &revisions, self.commit_days, redactor)?;
        snapshot.revisions.insert(repo.name.clone(), revisions);
        Ok(())
    }

    /// Stage the files and name of one configured worktree whose HEAD is not merged into the
    /// base. Returns the head to pin, or `None` when it adds nothing. Nothing reaches the
    /// snapshot on failure, so the caller can skip the worktree whole.
    fn linked(
        &self,
        staged: &mut SourceBatch,
        (repo, worktree): (&Repo, &Path),
        (base, primary, revisions): (&str, &BTreeMap<String, Blob>, &[String]),
        input: &mut FileInput,
        redactor: &Redactor,
    ) -> Result<Option<String>> {
        let head = revision(worktree, "HEAD")?;
        if revisions.contains(&head) {
            return Ok(None);
        }
        let status = git(worktree)
            .args(["merge-base", "--is-ancestor", &head, base])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        match status.code() {
            Some(0) => return Ok(None),
            Some(1) => {}
            _ => bail!(
                "cannot determine whether {head} is merged into {base} ({status}) in {}",
                worktree.display()
            ),
        }
        let files = tree(worktree, &head, redactor, None, |path| {
            self.file_kind(repo, path)
        })
        .with_context(|| format!("read tree of {head}"))?;
        self.files(
            staged,
            repo,
            &head,
            files
                .iter()
                .filter(|(path, oid)| primary.get(*path) != Some(*oid)),
            input,
            redactor,
        )
        .with_context(|| format!("read files of {head}"))?;
        if let Some(name) = worktree
            .file_name()
            .and_then(|part| part.to_str())
            .filter(|name| safe_identifier(redactor, name))
        {
            staged
                .worktrees
                .entry(repo.name.clone())
                .or_default()
                .insert(head.clone(), name.into());
        }
        Ok(Some(head))
    }

    /// Read tracked text blobs by object ID through one Git process per repository.
    fn files<'a>(
        &self,
        snapshot: &mut SourceBatch,
        repo: &Repo,
        rev: &str,
        files: impl Iterator<Item = (&'a String, &'a Blob)>,
        input: &mut FileInput,
        redactor: &Redactor,
    ) -> Result<()> {
        for (path, blob) in files {
            let cached = input.cached.as_ref().and_then(|conn| {
                let reference = FileRef {
                    repo: &repo.name,
                    rev,
                    path,
                    lines: None,
                    part: None,
                };
                agent_memory_core::store::snapshot_source(conn, &reference, redactor)
                    .ok()
                    .flatten()
            });
            let body = if let Some(body) = cached {
                body
            } else {
                let Some(content) = text_file(input.objects.blob(&blob.oid)?) else {
                    continue;
                };
                redactor.text(&content)
            };
            snapshot.files.push(SnapshotFile {
                repo: repo.name.clone(),
                rev: rev.into(),
                path: path.clone(),
                kind: blob.kind,
                body,
            });
        }
        Ok(())
    }

    /// Index recent commit messages reachable from the selected snapshots, with Git deduplication.
    fn commits(
        &self,
        snapshot: &mut SourceBatch,
        repo: &Repo,
        revisions: &[String],
        days: u32,
        redactor: &Redactor,
    ) -> Result<()> {
        let data = capture(
            git(&repo.path)
                .args([
                    "log",
                    "-z",
                    "--format=%H%x00%P%x00%cs%x00%B",
                    &format!("--since-as-filter={days}.days"),
                    "--no-notes",
                    "--no-show-signature",
                ])
                .args(revisions)
                .arg("--"),
            MAX_TREE_LOG,
            "read commit history",
        )?;
        let mut fields = git_fields(&data);
        while let Some(oid) = fields.next() {
            let oid = std::str::from_utf8(oid)?;
            ensure!(valid_oid(oid, 40), "invalid Git log object ID");
            let parents = fields.next().context("missing Git log parent")?;
            let parent = std::str::from_utf8(parents)?.split_whitespace().next();
            let date = std::str::from_utf8(fields.next().context("missing Git log date")?)?;
            let body = String::from_utf8_lossy(fields.next().context("missing Git log message")?);
            let body = redactor.text(&body);
            let subject = prefix(body.lines().next().unwrap_or_default(), 512);
            snapshot.chunks.extend(chunks(
                Origin::Commit {
                    repo: &repo.name,
                    rev: oid,
                },
                Some(date),
                &format!("{} {subject}", repo.name),
                &body,
            ));
            snapshot.commits.push(CommitSource {
                repo: repo.name.clone(),
                rev: oid.into(),
                parent: parent.map(str::to_owned),
            });
        }
        Ok(())
    }

    /// Resolve full source from the requested Git tree, bypassing any dirty worktree content.
    /// A base alias, including the legacy `origin/main`, reads the member's configured base.
    pub fn show(&self, reference: &FileRef<'_>, redactor: &Redactor) -> Result<String> {
        let repo = self
            .repos
            .iter()
            .find(|repo| repo.name == reference.repo)
            .context("repository is not configured")?;
        let base;
        let rev = if valid_base(reference.rev) {
            ensure!(
                reference.rev == repo.base() || reference.rev == DEFAULT_BASE,
                "revision alias is not the member's configured base"
            );
            base = repo.base_revision();
            &base
        } else {
            reference.rev
        };
        let commit = format!("{rev}^{{commit}}");
        let files = tree(
            &repo.path,
            &commit,
            redactor,
            Some(reference.path),
            |path| self.file_kind(repo, path),
        )?;
        let blob = files
            .get(reference.path)
            .context("source blob missing, excluded, or too large")?;
        let bytes = Objects::open(&repo.path)?.blob(&blob.oid)?;
        let source = text_file(bytes).context("source blob is not supported UTF-8 text")?;
        Ok(redactor.text(&source))
    }
}

/// Run local Git object reads without lazy fetches, replacements, or global trust changes.
pub(crate) fn git(path: &Path) -> Command {
    let mut safe_dir = std::ffi::OsString::from("safe.directory=");
    safe_dir.push(path.canonicalize().as_deref().unwrap_or(path));
    let mut command = Command::new("git");
    command
        .args(["--no-replace-objects", "--no-pager", "-c"])
        .arg(safe_dir)
        .arg("-C")
        .arg(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

/// Record a skipped worktree in the build report instead of failing the refresh.
fn warn(
    snapshot: &mut SourceBatch,
    repo: &Repo,
    worktree: &Path,
    error: &anyhow::Error,
    redactor: &Redactor,
) {
    snapshot.warnings.push(redactor.text(&format!(
        "{}: skipped worktree {}: {error:#}",
        repo.name,
        worktree.display()
    )));
}

/// Peel a controlled revision to a full commit object ID.
fn revision(repo: &Path, rev: &str) -> Result<String> {
    let bytes = capture(
        git(repo).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ]),
        256,
        "git rev-parse",
    )
    .with_context(|| format!("resolve {rev} in {}", repo.display()))?;
    let value = std::str::from_utf8(&bytes)?.trim();
    ensure!(valid_oid(value, 40), "unexpected Git commit ID");
    Ok(value.to_owned())
}

/// Resolve the common object repository for normal and linked worktrees.
fn common_dir(path: &Path) -> Result<std::path::PathBuf> {
    let bytes = capture(
        git(path).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        8192,
        "git rev-parse --git-common-dir",
    )
    .with_context(|| format!("resolve Git common directory of {}", path.display()))?;
    Ok(Path::new(std::str::from_utf8(&bytes)?.trim_end_matches('\n')).canonicalize()?)
}

/// A classified regular blob in a committed tree.
#[derive(PartialEq, Eq)]
struct Blob {
    oid: String,
    kind: FileKind,
}

/// Read the eligible path-to-object mapping without following Git symlinks or submodules.
fn tree(
    repo: &Path,
    rev: &str,
    redactor: &Redactor,
    path: Option<&str>,
    classify: impl Fn(&str) -> Option<FileKind>,
) -> Result<BTreeMap<String, Blob>> {
    let mut command = git(repo);
    command.args(["ls-tree", "-r", "-l", "-z", "--full-tree", rev, "--"]);
    if let Some(path) = path {
        command.arg(format!(":(literal){path}"));
    }
    let bytes = capture(&mut command, MAX_TREE_LOG, "read Git tree")?;
    let mut files = BTreeMap::new();
    for entry in git_fields(&bytes) {
        let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
            bail!("malformed Git tree entry");
        };
        let Ok(name) = std::str::from_utf8(&entry[separator + 1..]) else {
            continue;
        };
        if !eligible(name) || !safe_identifier(redactor, name) {
            continue;
        }
        let Some(kind) = classify(name) else { continue };
        let mut fields = std::str::from_utf8(&entry[..separator])?.split_whitespace();
        if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob") {
            continue;
        }
        let oid = fields.next().context("missing Git tree object ID")?;
        let size: usize = fields
            .next()
            .context("missing Git tree blob size")?
            .parse()?;
        ensure!(valid_oid(oid, 40), "unexpected Git tree object ID");
        if size <= MAX_FILE {
            files.insert(
                name.to_owned(),
                Blob {
                    oid: oid.to_owned(),
                    kind,
                },
            );
        }
    }
    Ok(files)
}

/// Read NUL-separated Git fields without discarding empty fields inside a record.
fn git_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|b| *b == 0)
        .map(|field| field.strip_suffix(b"\0").unwrap_or(field))
}

/// Persistent Git batch reader. Its child is always reaped.
struct Objects {
    child: Child,
    out: BufReader<ChildStdout>,
}

impl Objects {
    /// Start a reader with requests sent as checked object IDs.
    fn open(repo: &Path) -> Result<Self> {
        let mut child = git(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let out = child
            .stdout
            .take()
            .context("Git batch output unavailable")?;
        Ok(Self {
            child,
            out: BufReader::new(out),
        })
    }

    /// Read one exact blob and validate the response before allocating its body.
    fn blob(&mut self, oid: &str) -> Result<Vec<u8>> {
        ensure!(valid_oid(oid, 40), "invalid blob ID");
        let input = self
            .child
            .stdin
            .as_mut()
            .context("Git batch input closed")?;
        writeln!(input, "{oid}")?;
        input.flush()?;
        let mut header = String::new();
        self.out.by_ref().take(256).read_line(&mut header)?;
        let mut fields = header.split_whitespace();
        ensure!(
            header.ends_with('\n') && fields.next() == Some(oid) && fields.next() == Some("blob"),
            "Git cannot read indexed blob"
        );
        let size: usize = fields
            .next()
            .context("missing Git batch blob size")?
            .parse()?;
        if size > MAX_FILE {
            // Keep the batch stream aligned for remaining historical blobs.
            let drained = io::copy(
                &mut self.out.by_ref().take(size as u64 + 1),
                &mut io::sink(),
            )?;
            ensure!(drained == size as u64 + 1, "truncated oversized Git blob");
            bail!("Git blob exceeds size limit");
        }
        let mut data = vec![0; size];
        self.out.read_exact(&mut data)?;
        let mut separator = [0];
        self.out.read_exact(&mut separator)?;
        ensure!(separator == *b"\n", "invalid Git batch terminator");
        Ok(data)
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Fetch a bounded command result without exposing subprocess diagnostics or source bytes.
fn capture(command: &mut Command, limit: usize, operation: &str) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| operation.to_owned())?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .context("missing subprocess stdout")?
        .take(u64::try_from(limit)? + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() > limit {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result.with_context(|| operation.to_owned())?;
    ensure!(
        bytes.len() <= limit,
        "{operation}: output exceeds size limit"
    );
    ensure!(status.success(), "{operation}: {status}");
    Ok(bytes)
}

/// Ignore oversized, binary, and non-UTF-8 source files.
fn text_file(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() > MAX_FILE || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Keep every relevant checkout's info/exclude current, including newly configured members.
pub fn ensure_git_exclusions(root: &Path, members: impl Iterator<Item = PathBuf>) -> Result<()> {
    let checkouts = std::iter::once(root.to_owned()).chain(members);
    let mut excludes = BTreeSet::new();
    for path in checkouts {
        if let Some(exclude) = git_exclude(&path)? {
            excludes.insert(exclude);
        }
    }
    for exclude in excludes {
        exclude_memory(&exclude)?;
    }
    Ok(())
}

/// Get the Git info/exclude for a real checkout and reject already tracked workspace files.
fn git_exclude(path: &Path) -> Result<Option<PathBuf>> {
    let dotgit = path.join(".git");
    if !(dotgit.is_file() || dotgit.join("HEAD").is_file()) {
        return Ok(None);
    }
    let probe = git(path)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(std::process::Stdio::null())
        .output()?;
    if !probe.status.success() {
        bail!("open Git checkout in {}", path.display());
    }
    let tracked = git(path)
        .args(["ls-files", "-z", "--", ".agent-memory"])
        .output()?;
    ensure!(
        tracked.status.success(),
        "check tracked workspace paths in {}",
        path.display()
    );
    ensure!(
        tracked.stdout.is_empty(),
        ".agent-memory has tracked files in {}",
        path.display()
    );
    let location = git(path)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ])
        .output()?;
    ensure!(
        location.status.success(),
        "resolve .git/info/exclude in {}",
        path.display()
    );
    Ok(Some(PathBuf::from(
        std::str::from_utf8(&location.stdout)?.trim_end_matches('\n'),
    )))
}

/// Append an anchored directory rule without changing .gitignore.
fn exclude_memory(path: &Path) -> Result<()> {
    const RULE: &str = "/.agent-memory/";
    let existing = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    if existing.lines().any(|line| line == RULE) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    let mut out = options
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("update {}", path.display()))?;
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    out.write_all(format!("{separator}{RULE}\n").as_bytes())?;
    Ok(())
}
