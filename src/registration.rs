//! Resident-side project registration: caller admission and persisted registrations.
//!
//! A caller only asks; the resident validates the request with its own privileges, creates
//! the project's private `.agent-memory` state as the service user and records the root in
//! its own state directory, never in the root-owned service config.

use std::{
    collections::BTreeSet,
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use agent_memory_core::{notes, store};
use agent_memory_mcp::ResidentError;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::config::{DIR, ResidentSettings};

/// File name of the persisted registrations inside the resident state directory.
const FILE: &str = "registrations.json";

/// The kernel-reported identity of a socket caller.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Peer {
    /// Effective UID from `SO_PEERCRED`.
    pub uid: u32,
    /// Effective GID from `SO_PEERCRED`.
    pub gid: u32,
    /// Process ID from `SO_PEERCRED`, used to read supplementary groups.
    pub pid: Option<i32>,
}

/// One project root registered by an allowed caller.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    /// Canonical project root.
    pub root: PathBuf,
    /// UID of the caller that registered it.
    pub uid: u32,
    /// Registration time in Unix seconds.
    pub registered_at: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    workspaces: Vec<Registration>,
}

/// Registrations persisted as private JSON in the resident's state directory.
#[derive(Clone)]
pub(crate) struct Registry {
    dir: PathBuf,
    owner: u32,
}

impl Registry {
    /// Address the registrations kept in `dir` by the resident running as `owner`.
    pub(crate) fn new(dir: PathBuf, owner: u32) -> Self {
        Self { dir, owner }
    }

    /// Read the registrations. A missing state directory or file means there are none.
    pub(crate) fn load(&self) -> Result<Vec<Registration>> {
        let path = self.dir.join(FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("open resident registrations"),
        };
        ensure!(
            meta.is_file() && meta.uid() == self.owner && meta.mode() & 0o077 == 0,
            "resident registrations at {} must be a private file owned by the service user",
            path.display()
        );
        let stored: Stored = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("parse resident registrations {}", path.display()))?;
        ensure!(
            stored.version == 1,
            "unsupported resident registrations version"
        );
        Ok(stored.workspaces)
    }

    /// Replace the registrations atomically, creating the private state directory if needed.
    pub(crate) fn save(&self, workspaces: &[Registration]) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .context("create resident state directory")?;
        let meta = fs::symlink_metadata(&self.dir)?;
        ensure!(
            meta.is_dir() && meta.uid() == self.owner && meta.mode() & 0o022 == 0,
            "resident state directory {} must be owned by the service user and not writable by others",
            self.dir.display()
        );
        let payload = serde_json::to_vec_pretty(&Stored {
            version: 1,
            workspaces: workspaces.to_vec(),
        })?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.dir)?;
        temporary.write_all(&payload)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(self.dir.join(FILE))
            .map_err(|error| error.error)?;
        Ok(())
    }
}

/// Validate a registration request with the service's own view of the filesystem.
///
/// The root must be canonical (no symlink components), an existing directory strictly
/// inside a canonicalized `register_roots` prefix, and owned or writable by the caller.
/// Returns the root and whether its `.agent-memory` already exists as service-owned state.
pub(crate) fn admit(
    settings: &ResidentSettings,
    owner: u32,
    peer: Peer,
    root: &Path,
) -> Result<(PathBuf, bool)> {
    ensure!(
        !settings.register_roots.is_empty(),
        ResidentError::RegistrationDisabled
    );
    let (root, meta) = canonical_root(root)?;
    ensure!(
        settings.registration_prefix(&root).is_some(),
        ResidentError::RootOutside
    );
    ensure!(may_manage(peer, &meta), ResidentError::RootDenied);
    let exists = service_state(&root, owner)?;
    Ok((root, exists))
}

/// Canonicalize a requested root and reject any path that is not already canonical.
pub(crate) fn canonical_root(root: &Path) -> Result<(PathBuf, fs::Metadata)> {
    ensure!(root.is_absolute(), ResidentError::RootOutside);
    let canonical = root.canonicalize().map_err(|error| {
        anyhow::Error::new(if error.kind() == io::ErrorKind::PermissionDenied {
            ResidentError::ServiceAccess
        } else {
            ResidentError::RootOutside
        })
    })?;
    ensure!(canonical == root, ResidentError::RootOutside);
    let meta = fs::metadata(&canonical).context(ResidentError::RootOutside)?;
    ensure!(meta.is_dir(), ResidentError::RootOutside);
    Ok((canonical, meta))
}

/// Check the project's `.agent-memory`: absent, or a private real directory owned by the
/// service. Another user's state is never adopted, chmodded or removed.
pub(crate) fn service_state(root: &Path, owner: u32) -> Result<bool> {
    match fs::symlink_metadata(root.join(DIR)) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_dir() && meta.uid() == owner && meta.mode() & 0o007 == 0,
                ResidentError::StateConflict
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Err(ResidentError::ServiceAccess.into())
        }
        Err(error) => Err(error.into()),
    }
}

/// Check a retained notes store before a workspace is registered or served. Opening
/// read-only avoids creating or upgrading unbound legacy stores during admission.
pub(crate) fn verify_notes_workspace(path: &Path, workspace: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => {
            result?;
        }
    }
    store::private_file(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    verify_notes_binding(&conn, workspace)
}

/// Check the binding in the caller's snapshot, keeping the safe resident error.
pub(crate) fn verify_notes_binding(conn: &Connection, workspace: &str) -> Result<()> {
    notes::spaces_v1::verify_workspace_binding(conn, workspace).map_err(|error| {
        if error
            .downcast_ref::<notes::NoteError>()
            .is_some_and(|note| note.code == "note_forbidden")
        {
            error.context(ResidentError::NotesWorkspaceMismatch)
        } else {
            error
        }
    })
}

/// True when the caller owns the directory or can write it through group or other bits.
/// Group membership includes the peer's effective GID and, when its process is still the
/// caller's, its supplementary groups. ACL grants are not considered.
pub(crate) fn may_manage(peer: Peer, meta: &fs::Metadata) -> bool {
    if meta.uid() == peer.uid || meta.mode() & 0o002 != 0 {
        return true;
    }
    meta.mode() & 0o020 != 0 && groups(peer).contains(&meta.gid())
}

/// The peer's effective GID plus supplementary groups read from `/proc/<pid>/status`.
fn groups(peer: Peer) -> BTreeSet<u32> {
    let mut groups = BTreeSet::from([peer.gid]);
    let Some(pid) = peer.pid.filter(|pid| *pid > 0) else {
        return groups;
    };
    let proc = PathBuf::from(format!("/proc/{pid}"));
    // A recycled PID would belong to another process, usually another owner.
    if fs::metadata(&proc).is_ok_and(|meta| meta.uid() == peer.uid)
        && let Ok(status) = fs::read_to_string(proc.join("status"))
        && let Some(line) = status.lines().find_map(|line| line.strip_prefix("Groups:"))
    {
        groups.extend(
            line.split_whitespace()
                .filter_map(|gid| gid.parse::<u32>().ok()),
        );
    }
    groups
}

/// Map an I/O permission failure anywhere in a state operation to the service-access error.
pub(crate) fn service_access(error: anyhow::Error) -> anyhow::Error {
    let denied = error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    });
    if denied {
        error.context(ResidentError::ServiceAccess)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn code(result: Result<(PathBuf, bool)>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(error) => error
                .downcast_ref::<ResidentError>()
                .map_or("other", |error| error.code()),
        }
    }

    /// Enforce the register prefix, canonical paths, caller write access and service-owned
    /// state before any project file is created.
    #[test]
    fn registration_admission() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let projects = base.join("projects");
        let outside = base.join("outside");
        fs::create_dir(&projects)?;
        fs::create_dir(&outside)?;
        let app = projects.join("app");
        fs::create_dir(&app)?;
        std::os::unix::fs::symlink(&outside, projects.join("escape"))?;
        std::os::unix::fs::symlink(&app, projects.join("alias"))?;
        let me = rustix::process::geteuid().as_raw();
        let mine = Peer {
            uid: me,
            gid: rustix::process::getegid().as_raw(),
            pid: Some(std::process::id() as i32),
        };
        let disabled = ResidentSettings::default();
        assert_eq!(
            code(admit(&disabled, me, mine, &app)),
            "registration_disabled"
        );
        let settings = ResidentSettings {
            register_roots: vec![projects.clone()],
            ..ResidentSettings::default()
        };
        assert_eq!(code(admit(&settings, me, mine, &app)), "ok");
        assert_eq!(code(admit(&settings, me, mine, &projects)), "root_outside");
        assert_eq!(code(admit(&settings, me, mine, &outside)), "root_outside");
        assert_eq!(
            code(admit(&settings, me, mine, &projects.join("escape"))),
            "root_outside"
        );
        assert_eq!(
            code(admit(&settings, me, mine, &projects.join("alias"))),
            "root_outside"
        );
        assert_eq!(
            code(admit(&settings, me, mine, &projects.join("missing"))),
            "root_outside"
        );
        assert_eq!(
            code(admit(&settings, me, mine, Path::new("projects/app"))),
            "root_outside"
        );

        // Another caller needs ownership or write access through group or other bits.
        let stranger = Peer {
            uid: me.wrapping_add(4242),
            gid: u32::MAX - 1,
            pid: None,
        };
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755))?;
        assert_eq!(code(admit(&settings, me, stranger, &app)), "root_denied");
        fs::set_permissions(&app, fs::Permissions::from_mode(0o757))?;
        assert_eq!(code(admit(&settings, me, stranger, &app)), "ok");
        let member = Peer {
            gid: fs::metadata(&app)?.gid(),
            ..stranger
        };
        fs::set_permissions(&app, fs::Permissions::from_mode(0o775))?;
        assert_eq!(code(admit(&settings, me, member, &app)), "ok");

        // State that belongs to another user is reported, never adopted.
        fs::DirBuilder::new().mode(0o700).create(app.join(DIR))?;
        assert!(admit(&settings, me, mine, &app)?.1);
        let foreign_service = me.wrapping_add(1);
        assert_eq!(
            code(admit(&settings, foreign_service, mine, &app)),
            "state_conflict"
        );
        assert_eq!(
            fs::metadata(app.join(DIR))?.permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir(app.join(DIR))?;
        std::os::unix::fs::symlink(&outside, app.join(DIR))?;
        assert_eq!(code(admit(&settings, me, mine, &app)), "state_conflict");
        Ok(())
    }

    /// Registrations survive a reload and stay private to the service user.
    #[test]
    fn registrations_round_trip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let me = rustix::process::geteuid().as_raw();
        let registry = Registry::new(temp.path().join("state"), me);
        assert!(registry.load()?.is_empty());
        let entry = Registration {
            root: "/projects/app".into(),
            uid: 1000,
            registered_at: 7,
        };
        registry.save(std::slice::from_ref(&entry))?;
        assert_eq!(registry.load()?, [entry]);
        let file = fs::metadata(temp.path().join("state").join(FILE))?;
        assert_eq!(file.mode() & 0o777, 0o600);
        assert!(
            Registry::new(temp.path().join("state"), me.wrapping_add(1))
                .load()
                .is_err()
        );
        Ok(())
    }
}
