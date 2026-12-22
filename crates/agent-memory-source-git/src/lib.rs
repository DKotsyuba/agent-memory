//! Git-object source for documents, code, configuration, and commit history.

mod branches;
#[cfg(test)]
mod branches_tests;
mod contained;
mod detect;
mod fetch;
#[cfg(unix)]
mod history;
mod mentions;
#[cfg(test)]
mod vanished;
mod work;
pub use branches::Discovery;
use branches::Selection;
pub use detect::{Checkout, checkout_kind, detect_base};
pub use fetch::{fetch_base, remote_base};
pub use mentions::{NamingCommit, commits_naming, last_change};
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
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
use sha2::{Digest, Sha256};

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
    /// Discovery and bounds of active work branches indexed as overlays.
    pub branches: &'a Discovery,
}

impl SourcePlugin for GitSource<'_> {
    fn stamp(&self) -> Result<Option<String>> {
        // The same overlay selection as `collect`, without reading trees: a commit, merge,
        // removed worktree or idle transition changes it, an uncommitted edit does not.
        let selections = self
            .repos
            .par_iter()
            .map(|repo| {
                let base = revision(&repo.path, &repo.base_revision())
                    .with_context(|| format!("{}: resolve base {}", repo.name, repo.base()))?;
                let mut warnings = Vec::new();
                let overlays = branches::select(repo, &base, self.branches, None, &mut warnings)?;
                Ok::<_, anyhow::Error>(Selection {
                    repo,
                    base,
                    overlays,
                    warnings,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Every candidate counts, also those a refresh leaves out: which ones are admitted
        // depends on their changed files, which are not read here.
        let mut out = String::from("git overlays v1\n");
        for selection in &selections {
            writeln!(out, "{}:{}", selection.repo.name, selection.base)?;
            for overlay in &selection.overlays {
                writeln!(
                    out,
                    "{} {}",
                    overlay.head,
                    overlay.name.as_deref().unwrap_or_default()
                )?;
            }
        }
        Ok(Some(out))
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
        self.collect_snapshot(redactor, &|_, _| false)
    }

    fn collect_with_source_digests(
        &self,
        redactor: &Redactor,
        _known: &agent_memory_core::work::SourceState,
        wants_digest: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> Result<SourceBatch> {
        self.collect_snapshot(redactor, wants_digest)
    }
}

struct FileInput<'a> {
    objects: Objects,
    cached: Option<rusqlite::Connection>,
    wants_digest: &'a (dyn Fn(&str, &str) -> bool + Sync),
}

impl GitSource<'_> {
    /// Collect all selected revisions, with raw digests only for requested files.
    fn collect_snapshot(
        &self,
        redactor: &Redactor,
        wants_digest: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> Result<SourceBatch> {
        let planned: Vec<_> = self
            .repos
            .par_iter()
            .map(|repo| {
                ensure!(
                    safe_identifier(redactor, &repo.name),
                    "repository name contains credential text"
                );
                self.plan(repo, redactor)
                    .with_context(|| format!("snapshot {}", repo.name))
            })
            .collect::<Result<_>>()?;
        let (mut selections, primaries): (Vec<_>, Vec<_>) = planned.into_iter().unzip();
        selections
            .par_iter_mut()
            .zip(primaries.par_iter())
            .for_each(|(selection, primary)| self.changes(selection, primary, redactor));
        // Squash-merged branches go first, so they never take the slot of an active branch.
        branches::drop_unchanged(&mut selections);
        branches::cap(&mut selections, self.branches);
        branches::budget(&mut selections, self.branches);
        let batches: Vec<_> = selections
            .into_par_iter()
            .zip(primaries)
            .map(|(selection, primary)| {
                let name = selection.repo.name.clone();
                self.read(selection, &primary, redactor, wants_digest)
                    .with_context(|| format!("snapshot {name}"))
            })
            .collect::<Result<_>>()?;
        let mut snapshot = SourceBatch::default();
        for batch in batches {
            snapshot.chunks.extend(batch.chunks);
            snapshot.files.extend(batch.files);
            snapshot.raw_source_digests.extend(batch.raw_source_digests);
            snapshot.commits.extend(batch.commits);
            snapshot.revisions.extend(batch.revisions);
            snapshot.worktrees.extend(batch.worktrees);
            snapshot.warnings.extend(batch.warnings);
        }
        Ok(snapshot)
    }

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

    /// Pin the member's base, read its tree and choose its overlays.
    fn plan<'r>(
        &self,
        repo: &'r Repo,
        redactor: &Redactor,
    ) -> Result<(Selection<'r>, BTreeMap<String, Blob>)> {
        let base = revision(&repo.path, &repo.base_revision())
            .with_context(|| format!("resolve base {}", repo.base()))?;
        let primary = tree(&repo.path, &base, redactor, None, |path| {
            self.file_kind(repo, path)
        })?;
        let mut warnings = Vec::new();
        let overlays = branches::select(repo, &base, self.branches, Some(redactor), &mut warnings)?;
        Ok((
            Selection {
                repo,
                base,
                overlays,
                warnings,
            },
            primary,
        ))
    }

    /// List each overlay's own changed files; an overlay whose changes cannot be read is
    /// skipped whole with a warning.
    fn changes(
        &self,
        selection: &mut Selection<'_>,
        primary: &BTreeMap<String, Blob>,
        redactor: &Redactor,
    ) {
        let repo = selection.repo;
        let base = selection.base.as_str();
        let mut warnings = Vec::new();
        // Built on first use: most refreshes have no discovered branch to test.
        let mut scratch = None;
        selection.overlays.retain_mut(|overlay| {
            match self.overlay_files(repo, base, primary, &overlay.head, redactor) {
                Ok(mut files) => {
                    if !overlay.configured && !files.is_empty() {
                        let merged = scratch
                            .get_or_insert_with(|| {
                                contained::Scratch::new(&repo.path).map_err(|error| {
                                    eprintln!(
                                        "{}: squash-merged branches stay indexed: {error:#}",
                                        repo.name
                                    );
                                })
                            })
                            .as_ref()
                            .is_ok_and(|scratch| {
                                scratch
                                    .contains(&repo.path, base, &overlay.head)
                                    .unwrap_or(false)
                            });
                        if merged {
                            files.clear();
                        }
                    }
                    overlay.files = files;
                    true
                }
                Err(error) => {
                    warnings.push(redactor.text(&format!(
                        "{}: skipped worktree {}: {error:#}",
                        repo.name,
                        overlay.path.display()
                    )));
                    false
                }
            }
        });
        selection.warnings.append(&mut warnings);
    }

    /// Classified blobs at `head` that the branch changed since it forked from the base and
    /// that differ from the base copy. Files the branch did not touch stay base-only.
    fn overlay_files(
        &self,
        repo: &Repo,
        base: &str,
        primary: &BTreeMap<String, Blob>,
        head: &str,
        redactor: &Redactor,
    ) -> Result<BTreeMap<String, Blob>> {
        let changed = branches::changed_paths(&repo.path, base, head)
            .with_context(|| format!("read changes of {head}"))?;
        let files = tree(&repo.path, head, redactor, None, |path| {
            self.file_kind(repo, path)
        })
        .with_context(|| format!("read tree of {head}"))?;
        Ok(files
            .into_iter()
            .filter(|(path, blob)| {
                changed
                    .as_ref()
                    .is_none_or(|changed| changed.contains(path))
                    && primary.get(path) != Some(blob)
            })
            .collect())
    }

    /// Read the base and admitted overlay blobs and the commits reachable from them. An
    /// overlay whose blobs cannot be read is skipped whole with a warning.
    fn read(
        &self,
        selection: Selection<'_>,
        primary: &BTreeMap<String, Blob>,
        redactor: &Redactor,
        wants_digest: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> Result<SourceBatch> {
        let Selection {
            repo,
            base,
            overlays,
            warnings,
        } = selection;
        let mut snapshot = SourceBatch {
            warnings,
            ..SourceBatch::default()
        };
        let mut input = FileInput {
            objects: Objects::open(&repo.path)?,
            cached: self
                .index
                .and_then(|path| agent_memory_core::store::readable(path).ok()),
            wants_digest,
        };
        self.files(
            &mut snapshot,
            repo,
            &base,
            primary.iter(),
            &mut input,
            redactor,
        )?;
        let mut revisions = vec![base];
        for overlay in overlays {
            let mut staged = SourceBatch::default();
            match self
                .files(
                    &mut staged,
                    repo,
                    &overlay.head,
                    overlay.files.iter(),
                    &mut input,
                    redactor,
                )
                .with_context(|| format!("read files of {}", overlay.head))
            {
                Ok(()) => {
                    snapshot.files.append(&mut staged.files);
                    snapshot
                        .raw_source_digests
                        .append(&mut staged.raw_source_digests);
                    if let Some(name) = overlay.name {
                        snapshot
                            .worktrees
                            .entry(repo.name.clone())
                            .or_default()
                            .insert(overlay.head.clone(), name);
                    }
                    revisions.push(overlay.head);
                }
                Err(error) => snapshot.warnings.push(redactor.text(&format!(
                    "{}: skipped worktree {}: {error:#}",
                    repo.name,
                    overlay.path.display()
                ))),
            }
        }
        self.commits(&mut snapshot, repo, &revisions, self.commit_days, redactor)?;
        snapshot.revisions.insert(repo.name.clone(), revisions);
        Ok(snapshot)
    }

    /// Read tracked text blobs by object ID through one Git process per repository.
    fn files<'a>(
        &self,
        snapshot: &mut SourceBatch,
        repo: &Repo,
        rev: &str,
        files: impl Iterator<Item = (&'a String, &'a Blob)>,
        input: &mut FileInput<'_>,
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
            let wants_digest = (input.wants_digest)(&repo.name, path);
            let raw = if wants_digest || cached.is_none() {
                match input.objects.blob(&blob.oid) {
                    Ok(bytes) => Some(bytes),
                    // Retain already searchable content when exact coverage cannot be verified.
                    Err(_) if cached.is_some() => None,
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            if let Some(bytes) = raw.as_ref().filter(|_| wants_digest) {
                let reference = FileRef {
                    repo: &repo.name,
                    rev,
                    path,
                    lines: None,
                    part: None,
                };
                snapshot.raw_source_digests.insert(
                    reference.to_string(),
                    format!("{:x}", Sha256::digest(bytes)),
                );
            }
            let body = if let Some(body) = cached {
                body
            } else {
                let Some(content) = raw.and_then(text_file) else {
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
/// The overrides keep a repository's configuration from starting a program: signature
/// verification of `log`, `show` and `reflog`, and the filesystem monitor.
pub(crate) fn git(path: &Path) -> Command {
    let mut safe_dir = std::ffi::OsString::from("safe.directory=");
    safe_dir.push(path.canonicalize().as_deref().unwrap_or(path));
    let mut command = Command::new("git");
    command
        .args(["--no-replace-objects", "--no-pager"])
        .args(["-c", "log.showSignature=false"])
        .args(["-c", "core.fsmonitor=false", "-c"])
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
        let size = fields.next().context("missing Git tree blob size")?;
        ensure!(valid_oid(oid, 40), "unexpected Git tree object ID");
        // Git emits BAD for an unavailable object. Keep its exact identity so
        // collection can reuse a cached body without claiming a raw digest.
        if size == "BAD" || size.parse::<usize>()? <= MAX_FILE {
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
