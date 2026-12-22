//! Resolve current linked checkouts from Git administration records of configured members.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags, open};

use super::Workspace;

/// Find the deepest verified checkout containing a canonical caller path.
pub(super) fn matching_member<'a>(
    workspace: &'a Workspace,
    cwd: &Path,
) -> Option<(&'a str, usize)> {
    let roots: Vec<_> = workspace
        .branch_selection_roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .filter(|root| cwd.starts_with(root))
        .collect();
    let project = &workspace.root;
    if roots.is_empty() || project.canonicalize().ok()? != *project {
        return None;
    }
    let mut members = None;
    cwd.ancestors()
        .take_while(|checkout| {
            roots
                .iter()
                .any(|root| checkout.starts_with(root) && *checkout != root.as_path())
        })
        .find_map(|checkout| {
            let forward = path_record(&checkout.join(".git"), b"gitdir: ")?;
            let admin = checkout.join(forward).canonicalize().ok()?;
            let registrations = admin.parent()?;
            if registrations.file_name()? != "worktrees" || !registrations.starts_with(project) {
                return None;
            }
            let members = members.get_or_insert_with(|| primary_members(workspace));
            let (name, common) = members
                .iter()
                .rfind(|(_, common)| registrations.parent() == Some(common.as_path()))?;
            valid_registration(common, &admin, checkout)
                .then(|| (*name, checkout.components().count()))
        })
}

/// The member, administration directory and checkout of the verified linked worktree
/// containing a canonical caller path.
fn linked_admin<'a, 'b>(
    workspace: &'a Workspace,
    cwd: &'b Path,
) -> Option<(&'a str, PathBuf, &'b Path)> {
    let checkout = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
    let forward = path_record(&checkout.join(".git"), b"gitdir: ")?;
    let admin = checkout.join(forward).canonicalize().ok()?;
    let registrations = admin.parent()?;
    if registrations.file_name()? != "worktrees" {
        return None;
    }
    let members = primary_members(workspace);
    let (name, common) = members
        .iter()
        .rfind(|(_, common)| registrations.parent() == Some(common.as_path()))?;
    valid_registration(common, &admin, checkout).then_some((*name, admin, checkout))
}

/// The member of the linked worktree containing a canonical caller path, and the names an
/// overlay of it can be recorded under: its branch and directory, or its detached head.
/// Only Git's administration records are read; no Git runs in the caller's checkout.
pub(super) fn linked_branch<'a>(
    workspace: &'a Workspace,
    cwd: &Path,
) -> Option<(&'a str, Vec<String>)> {
    let (name, admin, checkout) = linked_admin(workspace, cwd)?;
    let head = read_record(&admin.join("HEAD"))?;
    let head = record_content(&head);
    let mut names = Vec::new();
    match head.strip_prefix(b"ref: refs/heads/") {
        Some(branch) => {
            names.push(std::str::from_utf8(branch).ok()?.to_owned());
            names.extend(checkout.file_name()?.to_str().map(str::to_owned));
        }
        None => names.push(std::str::from_utf8(head).ok()?.to_owned()),
    }
    Some((name, names))
}

/// The topic branch checked out around a canonical caller path, in a member's primary
/// checkout or a verified linked worktree of one. `None` for `main`, `master`, a detached
/// head and anything that cannot be verified or read from a regular file.
pub(super) fn topic_branch(workspace: &Workspace, cwd: &Path) -> Option<String> {
    let admin = match linked_admin(workspace, cwd) {
        Some((_, admin, _)) => admin,
        None => {
            let checkout = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
            let member = workspace
                .repos
                .iter()
                .any(|repo| repo.path.canonicalize().is_ok_and(|path| path == checkout));
            member.then(|| primary_git_dir(checkout, &workspace.root))??
        }
    };
    let head = read_record(&admin.join("HEAD"))?;
    let branch = record_content(&head).strip_prefix(b"ref: refs/heads/")?;
    let branch = std::str::from_utf8(branch).ok()?;
    (!matches!(branch, "main" | "master")).then(|| branch.to_owned())
}

/// Resolve configured primary administration directories once for a lookup with candidates.
fn primary_members(workspace: &Workspace) -> Vec<(&str, PathBuf)> {
    let project = &workspace.root;
    workspace
        .repos
        .iter()
        .filter_map(|repo| {
            let member = repo.path.canonicalize().ok()?;
            if !member.starts_with(project) {
                return None;
            }
            Some((repo.name.as_str(), primary_git_dir(&member, project)?))
        })
        .collect()
}

/// Anchor discovery in a primary checkout's administration directory inside the project.
fn primary_git_dir(member: &Path, project: &Path) -> Option<PathBuf> {
    let marker = member.join(".git");
    let dir = if marker.symlink_metadata().ok()?.is_dir() {
        marker
    } else {
        member.join(path_record(&marker, b"gitdir: ")?)
    };
    let dir = dir.canonicalize().ok()?;
    if !dir.starts_with(project) || !dir.is_dir() {
        return None;
    }
    // A configured linked checkout must not confer membership on sibling worktrees.
    if !matches!(
        dir.join("commondir").symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ) {
        return None;
    }
    valid_head(&dir.join("HEAD")).then_some(dir)
}

/// Verify the administration entry points back to the same live canonical checkout.
fn valid_registration(common: &Path, admin: &Path, checkout: &Path) -> bool {
    let Some(marker) = path_record(&admin.join("gitdir"), b"").map(|path| admin.join(path)) else {
        return false;
    };
    marker.file_name().is_some_and(|name| name == ".git")
        && marker.parent().is_some_and(|parent| {
            parent
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
                && parent.canonicalize().is_ok_and(|path| path == checkout)
        })
        && path_record(&admin.join("commondir"), b"")
            .and_then(|path| admin.join(path).canonicalize().ok())
            .is_some_and(|path| path == common)
        && valid_head(&admin.join("HEAD"))
}

/// Recognize detached SHA-1/SHA-256 HEADs and symbolic HEADs naming valid refs.
fn valid_head(file: &Path) -> bool {
    let Some(bytes) = read_record(file) else {
        return false;
    };
    let value = record_content(&bytes);
    if let Some(reference) = value.strip_prefix(b"ref: ") {
        return reference.starts_with(b"refs/")
            && !reference.ends_with(b".")
            && !reference
                .windows(2)
                .any(|pair| matches!(pair, b".." | b"@{"))
            && !reference
                .iter()
                .any(|byte| *byte <= b' ' || *byte == 127 || b"~^:?*[\\".contains(byte))
            && reference.split(|&byte| byte == b'/').all(|part| {
                !part.is_empty() && !part.starts_with(b".") && !part.ends_with(b".lock")
            });
    }
    matches!(value.len(), 40 | 64) && value.iter().all(u8::is_ascii_hexdigit)
}

/// Read a Git path record, preserving non-UTF-8 paths.
fn path_record(file: &Path, prefix: &[u8]) -> Option<PathBuf> {
    let bytes = read_record(file)?;
    let path = record_content(&bytes).strip_prefix(prefix)?;
    (!path.is_empty() && !path.contains(&0)).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

/// Strip the optional line ending from a Git administration record.
fn record_content(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

/// Read a bounded Git record from a regular file, without following a marker symlink.
fn read_record(file: &Path) -> Option<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = File::from(open(file, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}
