//! Read-only migration inventory over pinned, byte-clean Git worktree files.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Component, Path},
    process::{Child, ChildStdout, Command, Stdio},
};

use agent_memory_core::{
    redact::{Redactor, eligible, safe_identifier},
    reference::{valid_path, valid_repo},
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
use sha2::{Digest, Sha256};

use super::{Section, Source};

const MAX_GIT_RECORD: usize = 16 * 1024;
const MAX_ATTRIBUTE_OUTPUT: usize = 16 * 1024 * 1024;
const MAX_DOCUMENT: usize = 512 * 1024;
const MAX_REFERENCE: usize = 2 * 1024 * 1024;
const MAX_DOCUMENT_SECTIONS: usize = 16_384;
const MAX_HEADING_BYTES: usize = 1_024;
#[cfg(target_os = "linux")]
const DIR_ACCESS: OFlags = OFlags::PATH;
#[cfg(not(target_os = "linux"))]
const DIR_ACCESS: OFlags = OFlags::RDONLY;
const DIR_FLAGS: OFlags = DIR_ACCESS
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);

/// Scan configured checkout roots in name order. Skipped documents have an empty
/// digest and section list. Repository errors fail the scan before it can return a partial inventory.
pub(super) fn scan(workspace: &crate::config::Workspace) -> Result<Vec<Source>> {
    let embedding = crate::config::EmbeddingConfig::resolve(workspace, None)?;
    let state = workspace
        .db
        .parent()
        .context("missing workspace state directory")?;
    let redactor = Redactor::with_key(embedding.read_key(state)?)?;
    inventory(workspace, &redactor)
}

/// Pin the repository and index, inventory documents, then apply workspace-wide references.
fn inventory(workspace: &crate::config::Workspace, redactor: &Redactor) -> Result<Vec<Source>> {
    let root = workspace.root.canonicalize()?;
    let mut repos: Vec<_> = workspace.repos.iter().collect();
    repos.sort_by(|a, b| a.name.cmp(&b.name));

    let mut names = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut pins = Vec::new();
    let mut references = References::default();
    for repo in repos {
        ensure!(
            valid_repo(&repo.name)
                && safe_identifier(redactor, &repo.name)
                && names.insert(&repo.name),
            "unsafe or duplicate migration repository name"
        );
        let path = repo
            .path
            .canonicalize()
            .context("resolve migration checkout")?;
        ensure!(
            path.starts_with(&root) && roots.insert(path.clone()),
            "migration checkout is outside the workspace or aliased"
        );
        let pin =
            Pin::open(&path).with_context(|| format!("pin migration repository {}", repo.name))?;
        for raw in pin
            .tree
            .keys()
            .chain(pin.index.keys().filter(|p| !pin.tree.contains_key(*p)))
        {
            if markdown(raw)
                && let Some(path) = safe_path(raw, redactor)
            {
                *references
                    .names
                    .entry(basename(path).to_lowercase())
                    .or_default() += 1;
            }
        }
        pins.push((&repo.name, path, pin.stamp));
    }

    let mut sources = Vec::new();
    for (repo, path, stamp) in &pins {
        let pin = Pin::open(path).with_context(|| format!("reopen migration repository {repo}"))?;
        pin.stamp.ensure_unchanged(stamp)?;
        scan_repo(repo, path, &pin, redactor, &mut references, &mut sources)
            .with_context(|| format!("scan migration repository {repo}"))?;
    }
    for (repo, path, stamp) in &pins {
        stamp
            .verify(path)
            .with_context(|| format!("recheck migration repository {repo}"))?;
    }
    for source in &mut sources {
        references.protect(source);
    }
    Ok(sources)
}

/// A tree or stage-zero index entry without path interpretation.
#[derive(Clone, Debug, Eq, PartialEq)]
struct GitEntry {
    mode: u32,
    oid: String,
}

impl GitEntry {
    /// Match the exact regular file modes Git tracks.
    fn regular(&self) -> bool {
        matches!(self.mode, 0o100644 | 0o100755)
    }
}

/// Full object and index pins with unresolved index stages represented by `None`.
struct Pin {
    stamp: PinStamp,
    tree: BTreeMap<Vec<u8>, GitEntry>,
    index: Index,
    directory: OwnedFd,
}

impl Pin {
    /// Confirm Git's checkout root and read HEAD and index without a refresh.
    fn open(path: &Path) -> Result<Self> {
        let directory = open_directory(path)?;
        let top = git_capture(path, &["rev-parse", "--show-toplevel"], MAX_GIT_RECORD)?;
        ensure!(
            top.strip_suffix(b"\n") == Some(path.as_os_str().as_bytes()),
            "configured migration checkout is not the Git worktree root"
        );
        let stat = fstat(&directory)?;
        let head = head(path)?;
        let mut tree = BTreeMap::new();
        git_list(
            path,
            &["ls-tree", "-rz", "--full-tree", &head],
            head.len(),
            false,
            |name, entry, _| {
                ensure!(
                    tree.insert(name.to_vec(), entry).is_none(),
                    "duplicate Git tree path"
                );
                Ok(())
            },
        )?;
        let (index, index_digest) = read_index(path, head.len())?;
        let stamp = PinStamp {
            head,
            index_digest,
            directory: stat,
        };
        stamp.verify(path)?;
        Ok(Self {
            stamp,
            tree,
            index,
            directory,
        })
    }
}

/// Checkout evidence retained across repository passes without keeping descriptors
/// or complete Git listings open.
struct PinStamp {
    head: String,
    index_digest: [u8; 32],
    directory: rustix::fs::Stat,
}

impl PinStamp {
    /// Reject mismatched checkout identity, HEAD or staged entries.
    fn ensure_unchanged(&self, other: &Self) -> Result<()> {
        ensure!(
            self.same_directory(&other.directory)
                && self.head == other.head
                && self.index_digest == other.index_digest,
            "migration checkout, HEAD, or Git index changed during scan"
        );
        Ok(())
    }

    /// Compare filesystem identity without depending on platform-specific stat field types.
    fn same_directory(&self, current: &rustix::fs::Stat) -> bool {
        (self.directory.st_dev, self.directory.st_ino) == (current.st_dev, current.st_ino)
    }

    /// Recheck the checkout and stream its staged entries into a digest.
    fn verify(&self, path: &Path) -> Result<()> {
        let current = fstat(open_directory(path)?)?;
        ensure!(
            self.same_directory(&current)
                && self.head == head(path)?
                && self.index_digest
                    == git_list(path, INDEX_ARGS, self.head.len(), true, |_, _, _| Ok(()))?,
            "migration checkout, HEAD, or Git index changed during scan"
        );
        Ok(())
    }
}

/// Open every component of a canonical checkout by descriptor with symlinks disabled.
fn open_directory(path: &Path) -> Result<OwnedFd> {
    ensure!(path.is_absolute(), "invalid migration checkout root");
    let mut directory = openat(rustix::fs::CWD, "/", DIR_FLAGS, Mode::empty())?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            anyhow::bail!("invalid migration checkout component");
        };
        directory = openat(&directory, name, DIR_FLAGS, Mode::empty())?;
    }
    Ok(directory)
}

/// Configure only local Git reads. Commands never use worktree conversion or diff plumbing.
fn git(path: &Path) -> Command {
    let mut safe = std::ffi::OsString::from("safe.directory=");
    safe.push(path);
    let mut command = Command::new("git");
    command
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args(["--no-replace-objects", "--no-pager", "-c"])
        .arg(safe)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-C",
        ])
        .arg(path)
        .stderr(Stdio::null());
    command
}

/// Capture bounded output and reap the Git process, including on an overflow.
fn git_capture(path: &Path, args: &[&str], max: usize) -> Result<Vec<u8>> {
    let mut child = git(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .context("missing Git stdout")?
        .take(u64::try_from(max)? + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() > max {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(
        bytes.len() <= max,
        "migration Git output exceeds size limit"
    );
    ensure!(
        status.success(),
        "migration Git {} failed ({status})",
        args[0]
    );
    Ok(bytes)
}

/// Peel HEAD to a full, lowercase commit ID.
fn head(path: &Path) -> Result<String> {
    let bytes = git_capture(path, &["rev-parse", "--verify", "HEAD^{commit}"], 128)?;
    let oid = std::str::from_utf8(bytes.strip_suffix(b"\n").context("missing Git HEAD")?)?;
    ensure!(
        matches!(oid.len(), 40 | 64) && valid_oid(oid, oid.len()),
        "invalid Git HEAD"
    );
    Ok(oid.to_owned())
}

/// Match a full SHA-1 or SHA-256 ID in Git plumbing output.
fn valid_oid(oid: &str, len: usize) -> bool {
    oid.len() == len
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Parse an individual NUL-terminated entry without interpreting path bytes.
fn git_record(entry: &[u8], oid_len: usize, index: bool) -> Result<(&[u8], GitEntry, u8)> {
    let entry = entry
        .strip_suffix(&[0])
        .context("incomplete Git path record")?;
    let tab = entry
        .iter()
        .position(|b| *b == b'\t')
        .context("missing Git path separator")?;
    let (header, path) = (&entry[..tab], &entry[tab + 1..]);
    let mut fields = std::str::from_utf8(header)?.split(' ');
    let mode = fields.next().context("missing Git entry mode")?;
    let mode = u32::from_str_radix(mode, 8).context("invalid Git entry mode")?;
    let second = fields.next().context("missing Git entry field")?;
    let third = fields.next().context("missing Git entry field")?;
    ensure!(
        !path.is_empty() && fields.next().is_none(),
        "invalid Git path record"
    );
    let (oid, stage) = if index {
        let stage = third.parse::<u8>().context("invalid Git index stage")?;
        ensure!(stage <= 3, "invalid Git index stage");
        (second, stage)
    } else {
        ensure!(
            matches!(
                (mode, second),
                (0o100644 | 0o100755 | 0o120000, "blob") | (0o160000, "commit")
            ),
            "unexpected Git tree entry"
        );
        (third, 0)
    };
    ensure!(valid_oid(oid, oid_len), "invalid Git entry ID");
    Ok((
        path,
        GitEntry {
            mode,
            oid: oid.to_owned(),
        },
        stage,
    ))
}

/// Stream tree or index entries within a per-record read bound and hash their exact bytes.
fn git_records(
    mut reader: impl BufRead,
    oid_len: usize,
    index: bool,
    mut record: impl FnMut(&[u8], GitEntry, u8) -> Result<()>,
) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut entry = Vec::new();
    loop {
        entry.clear();
        let size = reader
            .by_ref()
            .take(MAX_GIT_RECORD as u64 + 1)
            .read_until(0, &mut entry)?;
        if size == 0 {
            break;
        }
        ensure!(
            size <= MAX_GIT_RECORD,
            "migration Git path record exceeds size limit"
        );
        let (path, metadata, stage) = git_record(&entry, oid_len, index)?;
        record(path, metadata, stage)?;
        digest.update(&entry);
    }
    Ok(digest.finalize().into())
}

/// Validate streamed Git output and reap the child even when parsing fails.
fn git_list(
    path: &Path,
    args: &[&str],
    oid_len: usize,
    index: bool,
    record: impl FnMut(&[u8], GitEntry, u8) -> Result<()>,
) -> Result<[u8; 32]> {
    let mut child = git(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = child
        .stdout
        .take()
        .context("missing Git stdout")
        .and_then(|stdout| git_records(BufReader::new(stdout), oid_len, index, record));
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let digest = result?;
    ensure!(
        status.success(),
        "migration Git {} failed ({status})",
        args[0]
    );
    Ok(digest)
}

const INDEX_ARGS: &[&str] = &["ls-files", "--stage", "--full-name", "-z"];

type Index = BTreeMap<Vec<u8>, Option<GitEntry>>;

/// Read index stages directly. Any unmerged stage makes the path ineligible.
fn read_index(path: &Path, oid_len: usize) -> Result<(Index, [u8; 32])> {
    let mut index = Index::new();
    let digest = git_list(path, INDEX_ARGS, oid_len, true, |name, entry, stage| {
        if stage == 0 {
            ensure!(
                index.insert(name.to_vec(), Some(entry)).is_none(),
                "duplicate Git index path"
            );
        } else {
            ensure!(
                index.entry(name.to_vec()).or_insert(None).is_none(),
                "mixed Git index stages"
            );
        }
        Ok(())
    })?;
    Ok((index, digest))
}

/// Persistent raw Git object reader. Inspect sizes before requesting any bytes.
struct Objects {
    child: Child,
    out: BufReader<ChildStdout>,
}

impl Objects {
    /// Start a batch reader without filters or object replacements.
    fn open(path: &Path) -> Result<Self> {
        let mut child = git(path)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let out = child.stdout.take().context("missing Git batch stdout")?;
        Ok(Self {
            child,
            out: BufReader::new(out),
        })
    }

    /// Validate the object header returned for a controlled object ID.
    fn request(&mut self, action: &str, oid: &str) -> Result<usize> {
        let input = self
            .child
            .stdin
            .as_mut()
            .context("missing Git batch stdin")?;
        writeln!(input, "{action} {oid}")?;
        input.flush()?;
        let mut header = String::new();
        BufRead::read_line(&mut self.out.by_ref().take(256), &mut header)?;
        let mut fields = header
            .strip_suffix('\n')
            .context("incomplete Git object header")?
            .split(' ');
        ensure!(
            fields.next() == Some(oid) && fields.next() == Some("blob"),
            "missing pinned Git blob"
        );
        let size = fields.next().context("missing Git blob size")?.parse()?;
        ensure!(fields.next().is_none(), "invalid Git object header");
        Ok(size)
    }

    /// Fetch a blob only if it fits the caller's limit.
    fn blob(&mut self, oid: &str, max: usize) -> Result<Option<Vec<u8>>> {
        let size = self.request("info", oid)?;
        if size > max {
            return Ok(None);
        }
        ensure!(
            self.request("contents", oid)? == size,
            "Git blob size changed"
        );
        let mut body = vec![0; size];
        self.out.read_exact(&mut body)?;
        let mut separator = [0];
        self.out.read_exact(&mut separator)?;
        ensure!(separator == *b"\n", "invalid Git blob terminator");
        Ok(Some(body))
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A file read either produced the exact observed bytes and mode, or a skip reason.
enum Worktree {
    Bytes(Vec<u8>, u32),
    /// The reason and whether an in-scope reference source could not be inspected.
    Skipped(&'static str, bool),
}

/// Walk a validated path without following directory or leaf symlinks, then read a
/// bounded, singly linked regular file. Check identity and timestamps after the read.
fn worktree(root: &OwnedFd, path: &str, max: usize) -> Result<Worktree> {
    let mut directory = None;
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    if !parent.is_empty() {
        for component in parent.split('/') {
            match openat(
                directory.as_ref().unwrap_or(root),
                component,
                DIR_FLAGS,
                Mode::empty(),
            ) {
                Ok(next) => directory = Some(next),
                Err(error) => {
                    return Ok(Worktree::Skipped(
                        "unsafe or missing worktree directory",
                        !matches!(
                            error,
                            rustix::io::Errno::NOENT
                                | rustix::io::Errno::NOTDIR
                                | rustix::io::Errno::LOOP
                        ),
                    ));
                }
            }
        }
    }
    let directory = directory.as_ref().unwrap_or(root);
    let before = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(before) => before,
        Err(error) => {
            return Ok(Worktree::Skipped(
                "missing or unreadable worktree file",
                error != rustix::io::Errno::NOENT,
            ));
        }
    };
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1 {
        return Ok(Worktree::Skipped(
            "worktree path is not a singly linked regular file",
            false,
        ));
    }
    if before.st_size.unsigned_abs() > max as u64 {
        return Ok(Worktree::Skipped("worktree file exceeds size limit", true));
    }
    let Ok(file) = openat(directory, name, FILE_FLAGS, Mode::empty()) else {
        return Ok(Worktree::Skipped(
            "unsafe or unreadable worktree file",
            true,
        ));
    };
    let opened = fstat(&file)?;
    if !same_stat(&before, &opened) {
        return Ok(Worktree::Skipped(
            "worktree file changed while opening",
            true,
        ));
    }
    let mut bytes = Vec::new();
    let read = File::from(file)
        .take(max as u64 + 1)
        .read_to_end(&mut bytes);
    let after = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW);
    if read.is_err()
        || bytes.len() != before.st_size as usize
        || !after.is_ok_and(|after| same_stat(&before, &after))
    {
        return Ok(Worktree::Skipped(
            "worktree file changed or became unreadable while scanning",
            true,
        ));
    }
    let mode = if before.st_mode & 0o100 != 0 {
        0o100755
    } else {
        0o100644
    };
    Ok(Worktree::Bytes(bytes, mode))
}

/// Compare regular-file identity and modification metadata around a raw read.
fn same_stat(a: &rustix::fs::Stat, b: &rustix::fs::Stat) -> bool {
    (
        a.st_dev,
        a.st_ino,
        a.st_mode,
        a.st_nlink,
        a.st_size,
        a.st_mtime,
        a.st_mtime_nsec,
        a.st_ctime,
        a.st_ctime_nsec,
    ) == (
        b.st_dev,
        b.st_ino,
        b.st_mode,
        b.st_nlink,
        b.st_size,
        b.st_mtime,
        b.st_mtime_nsec,
        b.st_ctime,
        b.st_ctime_nsec,
    )
}

/// Detect Markdown by its ASCII extension even when its path is not valid UTF-8.
fn markdown(path: &[u8]) -> bool {
    let Some(dot) = path.iter().rposition(|byte| *byte == b'.') else {
        return false;
    };
    let ext = &path[dot + 1..];
    [
        b"md".as_slice(),
        b"markdown",
        b"mdown",
        b"mkd",
        b"mkdn",
        b"mdx",
    ]
    .iter()
    .any(|suffix| ext.eq_ignore_ascii_case(suffix))
}

/// Interpret only safe, eligible paths without exposing sensitive spellings.
fn safe_path<'a>(raw: &'a [u8], redactor: &Redactor) -> Option<&'a str> {
    std::str::from_utf8(raw)
        .ok()
        .filter(|path| valid_path(path) && eligible(path) && safe_identifier(redactor, path))
}

/// Get a repository-relative path's basename.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// File names carrying project policy, required entry points, or repository metadata.
fn mandatory(path: &str) -> bool {
    let name = basename(path);
    let stem = name.split(['.', '-', '_']).next().unwrap_or(name);
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "readme"
            | "agents"
            | "claude"
            | "gemini"
            | "contributing"
            | "security"
            | "license"
            | "licence"
            | "copying"
            | "notice"
            | "changelog"
            | "changes"
            | "history"
            | "authors"
            | "maintainers"
            | "governance"
            | "support"
            | "skill"
            | "summary"
            | "index"
            | "codeowners"
    ) || matches!(
        name.to_ascii_lowercase().as_str(),
        "code_of_conduct.md" | "code-of-conduct.md"
    ) || path.split('/').any(|part| {
        matches!(
            part.to_ascii_lowercase().as_str(),
            ".github" | ".gitlab" | ".agents" | ".codex"
        )
    })
}

/// Collect protection evidence using path names and fixed reason labels only.
#[derive(Default)]
struct References {
    names: BTreeMap<String, usize>,
    incoming: BTreeSet<String>,
    build: BTreeSet<String>,
    unknown: bool,
    dynamic: bool,
}

impl References {
    /// Record mentions from tracked text, including relative, encoded, and cross-repo paths.
    fn observe(&mut self, path: &str, bytes: &[u8]) {
        if bytes.contains(&0) {
            return;
        }
        let Ok(body) = std::str::from_utf8(bytes) else {
            self.unknown = true;
            return;
        };
        let build = build_input(path);
        let source = basename(path).to_lowercase();
        let lower = super::cleanup::normalized(body).to_lowercase();
        let decoded = decoded_path_text(&lower);
        for token in path_tokens(&decoded) {
            self.mention(&source, token, build);
        }
        if markdown(path.as_bytes()) {
            for tail in decoded.split("](").skip(1) {
                let destination = tail.trim_start().trim_start_matches('<');
                if let Some(path) = destination
                    .split(|ch: char| {
                        ch.is_whitespace() || matches!(ch, ')' | '>' | '#' | '?' | '\'' | '"')
                    })
                    .next()
                {
                    self.mention_route(&source, basename(path), build);
                }
            }
            for tail in decoded.split("[[").skip(1) {
                if let Some((destination, _)) = tail.split_once("]]") {
                    let name = basename(destination.split(['|', '#']).next().unwrap_or(""));
                    self.mention_route(&source, name.trim(), build);
                }
            }
        }
        if build
            && ([
                "*.md",
                "*.markdown",
                "**.md",
                "docs/**",
                "docs/*",
                "docs_dir",
                "mdbook",
                "include_str!(concat!",
                "include_bytes!(concat!",
            ]
            .iter()
            .any(|text| decoded.contains(text))
                || matches!(
                    source.as_str(),
                    "book.toml" | "mkdocs.yml" | "mkdocs.yaml" | "zensical.toml"
                )
                || source.starts_with("docusaurus.config."))
        {
            self.dynamic = true;
        }
    }

    /// Compare a path token against candidate basenames without emitting unrelated text.
    fn mention(&mut self, source: &str, token: &str, build: bool) {
        let name = token.trim_end_matches('.');
        if let Some(&count) = self.names.get(name)
            && (name != source || count > 1)
        {
            self.incoming.insert(name.to_owned());
            if build {
                self.build.insert(name.to_owned());
            }
        }
    }

    /// Resolve common extensionless documentation routes conservatively by basename.
    fn mention_route(&mut self, source: &str, token: &str, build: bool) {
        let token = token.trim_end_matches('.');
        if token.len() > 255 || token.is_empty() || markdown(token.as_bytes()) {
            return;
        }
        for suffix in [".md", ".markdown", ".mdown", ".mkd", ".mkdn", ".mdx"] {
            self.mention(source, &format!("{token}{suffix}"), build);
        }
    }

    /// Mark every plausible target of an incoming reference.
    fn protect(&self, source: &mut Source) {
        if source.sections.is_empty() {
            return;
        }
        let name = basename(&source.path).to_lowercase();
        if self.names.get(&name).is_some_and(|&n| n > 1) {
            source.protected.push("ambiguous Markdown basename".into());
        }
        if self.incoming.contains(&name) {
            source.protected.push("incoming tracked reference".into());
        }
        if self.build.contains(&name) || self.dynamic {
            source
                .protected
                .push("documentation build dependency".into());
        }
        if self.unknown {
            source
                .protected
                .push("incomplete incoming reference inspection".into());
        }
    }
}

/// Treat build manifests, build scripts, code, configuration, and CI as dependency evidence.
fn build_input(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = basename(&lower);
    lower.starts_with(".github/workflows/")
        || matches!(
            name,
            "makefile" | "justfile" | "dockerfile" | "gemfile" | "rakefile" | "jenkinsfile"
        )
        || name.starts_with("dockerfile.")
        || lower.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "rs" | "go"
                    | "js"
                    | "jsx"
                    | "ts"
                    | "tsx"
                    | "py"
                    | "sh"
                    | "rb"
                    | "php"
                    | "toml"
                    | "yaml"
                    | "yml"
                    | "json"
                    | "cmake"
                    | "gradle"
                    | "xml"
                    | "nix"
            )
        })
}

/// Split repository path spellings at directory separators and Markdown delimiters.
fn path_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '-' | '_' | '.'))
        .filter(|token| !token.is_empty())
}

/// Decode percent escapes and normalize case before looking for incoming paths.
fn decoded_path_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('%') {
        return text.into();
    }
    let mut decoded = Vec::with_capacity(text.len());
    let mut tail = text.as_bytes();
    while let Some((&byte, rest)) = tail.split_first() {
        if byte == b'%'
            && let [high, low, ..] = rest
            && let (Some(high), Some(low)) = (
                char::from(*high).to_digit(16),
                char::from(*low).to_digit(16),
            )
        {
            decoded.push((high * 16 + low) as u8);
            tail = &rest[2..];
        } else {
            decoded.push(byte);
            tail = rest;
        }
    }
    match String::from_utf8(decoded) {
        Ok(decoded) => decoded.to_lowercase().into(),
        Err(_) => text.into(),
    }
}

/// Cargo and documentation repositories often contain large opaque media assets.
fn known_binary(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "ico"
                | "avif"
                | "mp3"
                | "mp4"
                | "mov"
                | "wav"
                | "woff"
                | "woff2"
                | "ttf"
                | "otf"
                | "gz"
                | "zip"
                | "xz"
                | "pdf"
        )
    })
}

/// Read effective conversion attributes without invoking them. Converted files
/// require a separate policy because raw equality cannot model the filter.
fn converted_paths(path: &Path, candidates: &[&str]) -> Result<BTreeSet<String>> {
    let mut converted = BTreeSet::new();
    let mut remaining = candidates;
    while !remaining.is_empty() {
        // Keep argv small on platforms with a lower ARG_MAX even for deep paths.
        let mut bytes = 0;
        let count = remaining
            .iter()
            .take(64)
            .take_while(|name| {
                bytes += name.len() + 1;
                bytes <= 64 * 1024
            })
            .count();
        ensure!(count > 0, "migration Git attribute path exceeds size limit");
        let (batch, rest) = remaining.split_at(count);
        remaining = rest;
        let mut args = vec!["check-attr", "-z", "filter", "working-tree-encoding", "--"];
        args.extend_from_slice(batch);
        let output = git_capture(path, &args, MAX_ATTRIBUTE_OUTPUT)?;
        let mut fields = output
            .strip_suffix(&[0])
            .context("incomplete Git attribute output")?
            .split(|byte| *byte == 0);
        for &name in batch {
            for attr in [b"filter".as_slice(), b"working-tree-encoding"] {
                ensure!(
                    fields.next() == Some(name.as_bytes()) && fields.next() == Some(attr),
                    "unexpected Git attribute output"
                );
                let value = fields.next().context("missing Git attribute value")?;
                if !matches!(value, b"unspecified" | b"unset") {
                    converted.insert(name.to_owned());
                }
            }
        }
        ensure!(fields.next().is_none(), "extra Git attribute output");
    }
    Ok(converted)
}

/// Inspect committed, staged, and raw worktree text for references, then export
/// only regular Markdown whose index object, mode, and worktree all match HEAD.
fn scan_repo(
    repo: &str,
    checkout: &Path,
    pin: &Pin,
    redactor: &Redactor,
    references: &mut References,
    sources: &mut Vec<Source>,
) -> Result<()> {
    let paths: BTreeSet<_> = pin.tree.keys().chain(pin.index.keys()).collect();
    let candidates: Vec<_> = paths
        .iter()
        .filter(|raw| markdown(raw))
        .filter_map(|raw| safe_path(raw, redactor))
        .collect();
    let converted = converted_paths(checkout, &candidates)?;
    let mut objects = Objects::open(checkout)?;
    for raw in paths {
        let is_markdown = markdown(raw);
        let Some(path) = safe_path(raw, redactor) else {
            if is_markdown {
                let display = format!("skipped/{}.md", sha256(raw));
                sources.push(placeholder(
                    repo,
                    &display,
                    &pin.stamp.head,
                    "unsafe or excluded Markdown path",
                ));
            }
            continue;
        };
        if !is_markdown && known_binary(path) {
            continue;
        }
        let head = pin.tree.get(raw);
        let staged = pin.index.get(raw);
        let index = staged.and_then(Option::as_ref);
        let max = MAX_REFERENCE;
        let mut committed = None;
        if let Some(entry) = head
            && (entry.regular() || entry.mode == 0o120000)
        {
            committed = objects.blob(&entry.oid, max)?;
            if let Some(bytes) = &committed {
                references.observe(path, bytes);
            } else {
                references.unknown = true;
            }
        }
        if let Some(entry) = index
            && head != Some(entry)
            && (entry.regular() || entry.mode == 0o120000)
        {
            if let Some(bytes) = objects.blob(&entry.oid, max)? {
                references.observe(path, &bytes);
            } else {
                references.unknown = true;
            }
        }
        if staged == Some(&None) {
            references.unknown = true;
        }

        let may_be_regular =
            head.is_some_and(GitEntry::regular) || index.is_some_and(GitEntry::regular);
        let work = if may_be_regular {
            worktree(&pin.directory, path, max)?
        } else {
            Worktree::Skipped("Git does not track a regular file", false)
        };
        match &work {
            Worktree::Bytes(bytes, _) if committed.as_ref() != Some(bytes) => {
                references.observe(path, bytes);
            }
            Worktree::Skipped(_, true) => references.unknown = true,
            _ => {}
        }

        if !is_markdown {
            continue;
        }
        let skip = |reason| placeholder(repo, path, &pin.stamp.head, reason);
        let source = match (head, index, committed, work) {
            (Some(head), _, _, _) if !head.regular() => {
                skip("Git does not track a regular Markdown file")
            }
            (Some(head), Some(index), _, _) if head != index => skip("Markdown has staged changes"),
            (Some(_), None, _, _) => skip("Markdown has a staged deletion or index conflict"),
            (None, _, _, _) => skip("Markdown is absent from pinned HEAD"),
            (_, _, _, _) if converted.contains(path) => {
                skip("Markdown has a Git conversion attribute")
            }
            (_, _, None, _) => skip("pinned Markdown exceeds size limit"),
            (_, _, Some(pinned), _) if pinned.len() > MAX_DOCUMENT => {
                skip("pinned Markdown exceeds size limit")
            }
            (_, _, _, Worktree::Skipped(reason, _)) => skip(reason),
            (Some(head), _, Some(pinned), Worktree::Bytes(bytes, mode)) => {
                if head.mode != mode || pinned != bytes {
                    skip("Markdown has unstaged content or mode changes")
                } else {
                    export(repo, path, &pin.stamp.head, &bytes, redactor)
                }
            }
        };
        sources.push(source);
    }
    Ok(())
}

/// Create a metadata-only source whose file bytes must not enter the migration plan.
fn placeholder(repo: &str, path: &str, head: &str, reason: &str) -> Source {
    Source {
        repo: repo.into(),
        path: path.into(),
        head: head.into(),
        digest: String::new(),
        protected: vec![reason.into()],
        sections: Vec::new(),
    }
}

/// Export the exact bytes as UTF-8 only when they pass the common redaction policy.
fn export(repo: &str, path: &str, head: &str, bytes: &[u8], redactor: &Redactor) -> Source {
    let Ok(body) = std::str::from_utf8(bytes) else {
        return placeholder(repo, path, head, "Markdown is not UTF-8");
    };
    if !safe_identifier(redactor, body) {
        return placeholder(
            repo,
            path,
            head,
            "Markdown matches credential or control-byte policy",
        );
    }
    if body.starts_with("version https://git-lfs.github.com/spec/") {
        return placeholder(repo, path, head, "Markdown is a Git LFS pointer");
    }
    let mut source = Source {
        repo: repo.into(),
        path: path.into(),
        head: head.into(),
        digest: sha256(bytes),
        protected: Vec::new(),
        sections: Vec::new(),
    };
    if mandatory(path) {
        source
            .protected
            .push("required project documentation".into());
    }
    if external_reference(body) {
        source.protected.push("external link".into());
    }
    if body.is_empty() {
        source.protected.push("empty Markdown source".into());
        return source;
    }
    if path.to_ascii_lowercase().ends_with(".mdx")
        || basename(path)
            .chars()
            .any(|ch| !ch.is_alphanumeric() && !matches!(ch, '-' | '_' | '.'))
        || body
            .split_inclusive('\n')
            .any(|line| line.strip_suffix("\r\n").unwrap_or(line).contains('\r'))
        || ["{{", "{%", "!INCLUDE", "<!--", "[[", "](#"]
            .iter()
            .any(|marker| body.contains(marker))
    {
        source
            .protected
            .push("ambiguous Markdown structure or path".into());
    }
    let Some((sections, ambiguous, frontmatter)) = split_sections(repo, path, body) else {
        return placeholder(repo, path, head, "Markdown exceeds per-file section limit");
    };
    source.sections = sections;
    if frontmatter {
        source.protected.push("Markdown frontmatter".into());
    }
    if ambiguous
        && !source
            .protected
            .iter()
            .any(|reason| reason.starts_with("ambiguous Markdown"))
    {
        source.protected.push("ambiguous Markdown structure".into());
    }
    source
}

/// Detect external link spellings conservatively, including bare URLs and autolinks.
fn external_reference(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "://", "mailto:", "tel:", "data:", "urn:", "www.", "](//", "<//", ": //",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Encode a SHA-256 digest in the inventory's lowercase hexadecimal format.
fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A boundary points into the untouched Markdown and carries display metadata.
struct Boundary {
    offset: usize,
    line: usize,
    heading: String,
}

impl Boundary {
    /// Copy the exact source slice and key it by repo, path, position, and content.
    fn section(self, repo: &str, path: &str, body: &str) -> Section {
        let mut digest = Sha256::new();
        digest.update(b"agent-memory/markdown-migration/section/v1\0");
        for field in [repo, path, body] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        digest.update((self.offset as u64).to_be_bytes());
        Section {
            key: format!("{:x}", digest.finalize()),
            heading: self.heading,
            body: body.to_owned(),
            line: self.line,
        }
    }
}

/// Markdown blocks whose interior must remain in the surrounding section.
enum Block {
    Fence {
        mark: char,
        width: usize,
        indent: usize,
    },
    Frontmatter(&'static str),
    Html(Option<&'static str>),
    Table,
}

/// Split only on recognized top-level headings and checklist items. Blocks and
/// preamble remain exact slices, with every input byte in exactly one section.
/// Reject a single file whose section metadata would exceed the per-file bound.
fn split_sections(repo: &str, path: &str, body: &str) -> Option<(Vec<Section>, bool, bool)> {
    let mut sections = Vec::new();
    let mut boundary = Boundary {
        offset: 0,
        line: 1,
        heading: "Preamble".into(),
    };
    let mut lines = body.split_inclusive('\n').peekable();
    let mut offset = 0;
    let mut line = 0;
    let mut block = None;
    let mut ambiguous = false;
    let mut frontmatter = false;
    let mut list_base = None;
    let mut paragraph = false;
    while let Some(raw) = lines.next() {
        line += 1;
        let start = offset;
        offset += raw.len();
        let text = syntax(raw);
        let text = if line == 1 {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        let trimmed = text.trim_start_matches(' ');
        let indent = text.len() - trimmed.len();

        match block {
            Some(Block::Frontmatter(mark)) => {
                if text == mark || (mark == "---" && text == "...") {
                    block = None;
                }
                continue;
            }
            Some(Block::Fence {
                mark,
                width,
                indent: opening,
            }) => {
                if indent <= opening.max(3)
                    && trimmed.chars().take_while(|&ch| ch == mark).count() >= width
                    && trimmed.trim_start_matches(mark).trim().is_empty()
                {
                    block = None;
                }
                continue;
            }
            Some(Block::Html(end)) => {
                if end.is_some_and(|end| trimmed.to_ascii_lowercase().contains(end))
                    || (end.is_none() && trimmed.trim().is_empty())
                {
                    block = None;
                }
                continue;
            }
            Some(Block::Table) if trimmed.contains('|') => {
                ambiguous |= atx(trimmed).is_some() || checkbox(trimmed).is_some();
                continue;
            }
            Some(Block::Table) => block = None,
            None => {}
        }

        let was_paragraph = paragraph;
        paragraph = false;
        if line == 1 && matches!(text, "---" | "+++") {
            let mark = if text == "---" { "---" } else { "+++" };
            block = Some(Block::Frontmatter(mark));
            frontmatter = true;
            continue;
        }
        if trimmed.trim().is_empty() {
            continue;
        }
        if list_base.is_some_and(|base| indent <= base) {
            list_base = None;
        }
        let nested = list_base.is_some_and(|base| indent > base);
        if let Some((mark, width)) = fence(trimmed)
            && (indent < 4 || nested)
        {
            block = Some(Block::Fence {
                mark,
                width,
                indent,
            });
            ambiguous |= nested;
            continue;
        }
        if indent >= 4 || trimmed.starts_with('\t') {
            continue;
        }
        if let Some(end) = html_block(trimmed) {
            ambiguous = true;
            if end.is_none_or(|end| !trimmed.to_ascii_lowercase().contains(end)) {
                block = Some(Block::Html(end));
            }
            continue;
        }
        if trimmed.contains('|')
            && lines
                .peek()
                .is_some_and(|line| table_delimiter(syntax(line)))
        {
            block = Some(Block::Table);
            continue;
        }
        if list_item(trimmed).is_some() && !nested {
            list_base = Some(indent);
        }
        if nested {
            ambiguous |= atx(trimmed).is_some() || checkbox(trimmed).is_some();
            continue;
        }
        let heading = atx(trimmed).or_else(|| checkbox(trimmed));
        let heading = heading.or_else(|| {
            if !trimmed.starts_with(['>', '|'])
                && list_item(trimmed).is_none()
                && !setext(trimmed)
                && lines.peek().is_some_and(|line| setext(syntax(line)))
            {
                if was_paragraph {
                    ambiguous = true;
                    None
                } else {
                    Some(trimmed.trim_end())
                }
            } else {
                None
            }
        });
        if let Some(heading) = heading {
            if boundary.offset != start {
                if sections.len() == MAX_DOCUMENT_SECTIONS {
                    return None;
                }
                let slice = &body[boundary.offset..start];
                sections.push(boundary.section(repo, path, slice));
            }
            let heading = if heading.is_empty() {
                "Untitled".into()
            } else if heading.len() > MAX_HEADING_BYTES {
                ambiguous = true;
                "Heading exceeds inventory label limit".into()
            } else {
                heading.to_owned()
            };
            boundary = Boundary {
                offset: start,
                line,
                heading,
            };
        } else {
            paragraph =
                !trimmed.starts_with('>') && list_item(trimmed).is_none() && !setext(trimmed);
        }
    }
    ambiguous |= matches!(
        block,
        Some(Block::Fence { .. } | Block::Frontmatter(_) | Block::Html(Some(_)))
    );
    if sections.len() == MAX_DOCUMENT_SECTIONS {
        return None;
    }
    let slice = &body[boundary.offset..];
    sections.push(boundary.section(repo, path, slice));
    Some((sections, ambiguous, frontmatter))
}

/// Strip a line terminator for syntax recognition only.
fn syntax(raw: &str) -> &str {
    let line = raw.strip_suffix('\n').unwrap_or(raw);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Identify a Markdown code fence and its delimiter width.
fn fence(text: &str) -> Option<(char, usize)> {
    let mark = text.chars().next()?;
    if !matches!(mark, '`' | '~') {
        return None;
    }
    let width = text.chars().take_while(|&ch| ch == mark).count();
    (width >= 3 && (mark != '`' || !text[width..].contains('`'))).then_some((mark, width))
}

/// Recognize raw HTML containers where apparent Markdown boundaries can be literal.
fn html_block(text: &str) -> Option<Option<&'static str>> {
    let candidate = text.strip_prefix('<')?;
    let lower = candidate.to_ascii_lowercase();
    for (start, end) in [
        ("!--", "-->"),
        ("?", "?>"),
        ("![cdata[", "]]>"),
        ("script", "</script>"),
        ("pre", "</pre>"),
        ("style", "</style>"),
        ("textarea", "</textarea>"),
    ] {
        if lower.starts_with(start) {
            return Some(Some(end));
        }
    }
    let name = lower
        .trim_start_matches('/')
        .split([' ', '\t', '>', '/'])
        .next()?;
    (!name.is_empty()
        && name.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-'))
    .then_some(None)
}

/// Match a GFM table delimiter and keep the header and rows together.
fn table_delimiter(line: &str) -> bool {
    let line = line.trim();
    line.contains('|')
        && line.trim_matches('|').split('|').all(|cell| {
            let cell = cell.trim().trim_matches(':');
            !cell.is_empty() && cell.bytes().all(|b| b == b'-')
        })
}

/// Read an ATX heading, including the empty-heading form and a legal closing run.
fn atx(text: &str) -> Option<&str> {
    let count = text.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&count) {
        return None;
    }
    let tail = &text[count..];
    if !tail.is_empty() && !tail.starts_with([' ', '\t']) {
        return None;
    }
    let title = tail.trim();
    let unclosed = title.trim_end_matches('#');
    Some(if unclosed.ends_with([' ', '\t']) || unclosed.is_empty() {
        unclosed.trim_end()
    } else {
        title
    })
}

/// Match a Setext underline within the ordinary top-level indentation limit.
fn setext(line: &str) -> bool {
    let text = line.trim_start_matches(' ');
    if line.len() - text.len() > 3 {
        return false;
    }
    let text = text.trim_end();
    text.starts_with(['=', '-']) && text.bytes().all(|b| Some(b) == text.bytes().next())
}

/// Return the content following an unordered or ordered Markdown list marker.
fn list_item(text: &str) -> Option<&str> {
    if text.starts_with(['-', '+', '*']) {
        return text[1..]
            .starts_with([' ', '\t'])
            .then(|| text[1..].trim_start());
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let tail = &text[digits..];
    if !(1..=9).contains(&digits) || !tail.starts_with(['.', ')']) {
        return None;
    }
    tail[1..]
        .starts_with([' ', '\t'])
        .then(|| tail[1..].trim_start())
}

/// Identify checked and unchecked GFM task items without treating escapes as syntax.
fn checkbox(text: &str) -> Option<&str> {
    let item = list_item(text)?;
    let tail = item
        .strip_prefix("[ ]")
        .or_else(|| item.strip_prefix("[x]"))
        .or_else(|| item.strip_prefix("[X]"))?;
    (tail.is_empty() || tail.starts_with([' ', '\t'])).then(|| tail.trim_start().trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    /// Keep a BOM, CRLF, frontmatter, fences, tables, and an unterminated final line.
    #[test]
    fn splits_only_top_level_markdown_boundaries() -> Result<()> {
        let body = concat!(
            "\u{feff}---\r\n",
            "# frontmatter\r\n",
            "---\r\n",
            "# Heading ##\r\n",
            "````markdown\r\n",
            "```\r\n",
            "# literal\r\n",
            "- [ ] literal\r\n",
            "````\r\n",
            "| Table | Value |\r\n",
            "| --- | --- |\r\n",
            "- [ ] table row | value\r\n",
            "\r\n",
            "- [ ] Open\r\n",
            "  - [x] Nested\r\n",
            "1. [X] Done\r\n",
            "\r\n",
            "Setext heading\r\n",
            "==============\r\n",
            "final café",
        );
        let (sections, ambiguous, frontmatter) =
            split_sections("repo", "guide.md", body).context("fixture sections")?;
        assert!(ambiguous && frontmatter);
        assert_eq!(
            sections
                .iter()
                .map(|section| (section.line, section.heading.as_str()))
                .collect::<Vec<_>>(),
            [
                (1, "Preamble"),
                (4, "Heading"),
                (14, "Open"),
                (16, "Done"),
                (18, "Setext heading")
            ]
        );
        assert_eq!(
            sections
                .iter()
                .map(|section| section.body.as_str())
                .collect::<String>(),
            body
        );
        let keys: BTreeSet<_> = sections
            .iter()
            .map(|section| section.key.as_str())
            .collect();
        assert_eq!(keys.len(), sections.len());
        assert!(keys.iter().all(|key| valid_oid(key, 64)));
        let (other, _, _) =
            split_sections("another", "guide.md", body).context("fixture sections")?;
        assert_ne!(other[0].key, sections[0].key);
        Ok(())
    }

    /// The published digest covers exact bytes and secret-bearing sources expose metadata alone.
    #[test]
    fn exact_digest_and_private_placeholders() -> Result<()> {
        let redactor = Redactor::with_key(Some("synthetic-exact-credential".into()))?;
        let bytes = "# Café\r\n- [ ] café\r\n".as_bytes();
        let row = export("member", "guide.md", "head", bytes, &redactor);
        assert_eq!(
            row.digest,
            "4c61e67a0bcac84289f267a22d4b407fc9dc4ee0239983cc8b41c4486393654e"
        );
        assert!(row.protected.is_empty());
        for body in [
            b"only-in-synthetic-test\nAuthorization: Bearer synthetic".as_slice(),
            b"# synthetic-exact-credential\nNo data to export",
            b"\xff\xfe\x00#",
            b"zero\x00byte",
            b"version https://git-lfs.github.com/spec/v1\n",
        ] {
            let row = export("member", "draft.md", "head", body, &redactor);
            assert!(!row.protected.is_empty());
            assert!(row.sections.is_empty() && row.digest.is_empty());
        }
        let row = export(
            "member",
            "README.md",
            "head",
            b"[external](https://example.test/)",
            &redactor,
        );
        assert_eq!(
            row.protected,
            ["required project documentation", "external link"]
        );
        assert!(eligible("docs/guide.md") && !eligible(".aws/secret.md"));
        Ok(())
    }

    /// Cross-repository, encoded, and extensionless references protect plausible destinations.
    #[test]
    fn records_incoming_references_and_build_dependencies() {
        let mut references = References::default();
        references.names.extend([
            ("brief.md".into(), 1),
            ("guide.md".into(), 1),
            ("setup.md".into(), 2),
            ("portable.md".into(), 1),
        ]);
        references.observe(
            "notes/reference.md",
            b"[guide](../member/doc/%47uide.md#intro)\n[setup](../other/setup)",
        );
        references.observe(
            "sibling/link.html",
            br#"<a href="../target/docs/brief&#46;md">"#,
        );
        references.observe("build.rs", b"include_str!(\"docs/portable.md\")");
        assert_eq!(
            references
                .incoming
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["brief.md", "guide.md", "portable.md", "setup.md"]
        );
        assert_eq!(
            references
                .build
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["portable.md"]
        );
        assert!(!references.dynamic && !references.unknown);
        references.observe("book.toml", b"[book]\nsrc = \"pages\"\n");
        assert!(references.dynamic);
    }

    /// Malformed Git records fail closed and unusual paths survive without lossy decoding.
    #[test]
    fn validates_git_records_without_path_rewriting() -> Result<()> {
        let oid = "a".repeat(40);
        let record = format!("100644 blob {oid}\t--report\tname.MD\0");
        let mut paths = Vec::new();
        git_records(record.as_bytes(), 40, false, |path, entry, stage| {
            assert_eq!(stage, 0);
            assert!(entry.regular());
            assert!(markdown(path));
            paths.push(path.to_vec());
            Ok(())
        })?;
        assert_eq!(paths, [b"--report\tname.MD".to_vec()]);
        assert!(
            git_records(
                record.trim_end_matches('\0').as_bytes(),
                40,
                false,
                |_, _, _| Ok(())
            )
            .is_err()
        );
        assert!(
            git_records(
                b"100644 blob bad\tfile.md\0".as_slice(),
                40,
                false,
                |_, _, _| Ok(())
            )
            .is_err()
        );
        assert!(markdown(b"\xff.md"));
        assert!(!markdown(b"foo.md/folder/file"));
        Ok(())
    }

    /// Refuse symlink traversal, hardlinks, and oversize reads while allowing execute-only ancestors.
    #[cfg(target_os = "linux")]
    #[test]
    fn worktree_reads_stay_inside_the_checkout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ancestor = temp.path().join("ancestor");
        let checkout = ancestor.join("checkout");
        let other = temp.path().join("outside");
        fs::create_dir_all(&checkout)?;
        fs::create_dir(&other)?;
        fs::write(other.join("outside.md"), b"outside")?;
        fs::write(checkout.join("clean.md"), b"clean")?;
        symlink(other.join("outside.md"), checkout.join("link.md"))?;
        symlink(&other, checkout.join("nested"))?;
        fs::hard_link(other.join("outside.md"), checkout.join("hard.md"))?;
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o100))?;
        let result = open_directory(&checkout);
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700))?;
        let directory = result?;
        for name in ["link.md", "nested/outside.md", "hard.md"] {
            assert!(matches!(
                worktree(&directory, name, 32)?,
                Worktree::Skipped(_, false)
            ));
        }
        assert!(matches!(
            worktree(&directory, "clean.md", 4)?,
            Worktree::Skipped(_, true)
        ));
        assert!(matches!(
            worktree(&directory, "clean.md", 5)?,
            Worktree::Bytes(bytes, 0o100644) if bytes == b"clean"
        ));
        Ok(())
    }

    /// Oversized source metadata is reported against one file; other files remain eligible.
    #[test]
    fn reports_per_file_section_limit() -> Result<()> {
        let redactor = Redactor::with_key(None)?;
        let dense = "# x\n".repeat(MAX_DOCUMENT_SECTIONS + 1);
        let source = export("repo", "dense.md", "head", dense.as_bytes(), &redactor);
        assert!(source.digest.is_empty() && source.sections.is_empty());
        assert_eq!(
            source.protected,
            ["Markdown exceeds per-file section limit"]
        );
        let source = export("repo", "ordinary.md", "head", b"# One\n# Two\n", &redactor);
        assert_eq!(source.sections.len(), 2);
        Ok(())
    }

    /// A large listing is accepted, but a malformed record cannot grow the read buffer.
    #[test]
    fn streams_large_git_listings_and_bounds_individual_records() -> Result<()> {
        let name = "x".repeat(220);
        let line = format!("100644 blob {}\t{name}.md\0", "a".repeat(40));
        let records = 65_537;
        let listing = line.repeat(records);
        assert!(listing.len() > 16 * 1024 * 1024);
        let mut seen = 0;
        git_records(listing.as_bytes(), 40, false, |_, _, _| {
            seen += 1;
            Ok(())
        })?;
        assert_eq!(seen, records);
        let oversized = format!(
            "100644 blob {}\t{}.md\0",
            "a".repeat(40),
            "x".repeat(MAX_GIT_RECORD)
        );
        assert!(
            git_records(oversized.as_bytes(), 40, false, |_, _, _| {
                panic!("oversized record must never enter the inventory")
            })
            .is_err()
        );
        Ok(())
    }

    /// A Git-backed project can exceed former workspace document, byte, and section caps.
    #[test]
    fn inventories_every_document_above_former_workspace_limits() -> Result<()> {
        use std::fs;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let checkout = root.join("member");
        fs::create_dir(&checkout)?;
        let git_ok = |args| -> Result<()> {
            let status = git(&checkout).args(args).status()?;
            ensure!(status.success(), "fixture Git command failed: {status}");
            Ok(())
        };
        git_ok(&["init", "-q", "--template=", "-b", "main"][..])?;
        git_ok(&["config", "user.name", "Fixture"][..])?;
        git_ok(&["config", "user.email", "fixture@example.invalid"][..])?;
        let body = format!(
            "# Main\n{}\n[Last](guide-2048.md)\n{}",
            " ".repeat(12_300),
            "# Other\n".repeat(8)
        );
        for n in 0..2_049 {
            fs::write(checkout.join(format!("guide-{n:04}.md")), &body)?;
        }
        git_ok(&["add", "--", "."][..])?;
        git_ok(&["commit", "--no-gpg-sign", "-qm", "fixture"][..])?;
        crate::config::init(
            Some(&root),
            None,
            crate::config::InitOptions {
                name: Some("inventory-scale"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(&root), None, Some("inventory-scale"))?;
        let sources = scan(&workspace)?;
        assert_eq!(sources.len(), 2_049);
        assert_eq!(
            sources
                .iter()
                .map(|source| source.sections.len())
                .sum::<usize>(),
            18_441
        );
        let digest = sha256(body.as_bytes());
        assert!(sources.iter().all(|source| source.digest == digest));
        assert_eq!(sources[0].path, "guide-0000.md");
        let last = &sources[sources.len() - 1];
        assert_eq!(last.path, "guide-2048.md");
        assert!(
            last.protected
                .iter()
                .any(|reason| reason == "incoming tracked reference")
        );
        assert_eq!(
            last.sections
                .iter()
                .map(|section| section.body.as_str())
                .collect::<String>(),
            body
        );
        let pin = Pin::open(&checkout)?;
        git_ok(&["rm", "--cached", "-q", "--", "guide-2048.md"][..])?;
        assert!(pin.stamp.verify(&checkout).is_err());
        Ok(())
    }
}
