//! Durable, directory-relative storage for opaque encrypted archive replicas.

use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::{
    AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat, flock, fstat, openat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use rustix::process::geteuid;

const MAX_BYTES: usize = 40 * 1024 * 1024;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);
const NOFOLLOW: AtFlags = AtFlags::SYMLINK_NOFOLLOW;

/// Pins the inode of a preprovisioned private replica directory.
pub(super) struct Replica {
    path: PathBuf,
    directory: File,
    device: u64,
}

impl Replica {
    /// Open an existing canonical directory owned by the effective user with mode 0700.
    pub(super) fn open(dir: &Path) -> Result<Self> {
        let directory = open_directory(dir)?;
        let device = directory.metadata()?.dev();
        let replica = Self {
            path: dir.to_owned(),
            directory,
            device,
        };
        replica.recheck_directory()?;
        Ok(replica)
    }

    /// Bind receipts to the same directory across calls, even after remounts.
    pub(super) fn identity(&self) -> Result<String> {
        self.recheck_directory()?;
        Ok(format!(
            "{}:{}",
            self.device,
            self.directory.metadata()?.ino()
        ))
    }

    /// Return the pinned directory's device ID for replica placement checks.
    pub(super) fn device(&self) -> u64 {
        self.device
    }

    /// Publish ciphertext durably, or verify an existing replica byte for byte.
    pub(super) fn put(&self, id: &str, bytes: &[u8]) -> Result<()> {
        check_id(id)?;
        ensure!(
            bytes.len() <= MAX_BYTES,
            "replica ciphertext exceeds 40 MiB"
        );
        let _lock = self.lock(FlockOperation::LockExclusive)?;
        let pending = pending_name(id);
        let existing = self.read_entry(id)?;
        self.unlink_entry(&pending)?;
        let (file, readback) = match existing {
            Some(existing) => existing,
            None => {
                self.publish(&pending, id, bytes)?;
                self.read_entry(id)?
                    .context("published replica is missing")?
            }
        };
        ensure!(
            readback == bytes,
            "replica ciphertext differs from expected bytes"
        );
        file.sync_all().context("sync replica ciphertext")?;
        self.sync_directory()
    }

    /// Read bounded ciphertext. The archive layer authenticates the returned bytes.
    pub(super) fn read(&self, id: &str) -> Result<Vec<u8>> {
        check_id(id)?;
        let _lock = self.lock(FlockOperation::LockShared)?;
        let (_, bytes) = self
            .read_entry(id)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            .context("replica ciphertext is missing")?;
        self.recheck_directory()?;
        Ok(bytes)
    }

    /// Remove a replica and its own unfinished publication, syncing even on an absent retry.
    pub(super) fn remove(&self, id: &str) -> Result<()> {
        check_id(id)?;
        let _lock = self.lock(FlockOperation::LockExclusive)?;
        self.unlink_entry(&pending_name(id))?;
        self.unlink_entry(id)?;
        self.sync_directory()
    }

    /// Reject a changed pathname binding, owner or directory mode.
    fn recheck_directory(&self) -> Result<()> {
        let current = open_directory(&self.path)?;
        ensure!(
            same_inode(&fstat(&current)?, &fstat(&self.directory)?),
            "replica directory changed after opening"
        );
        Ok(())
    }

    /// Acquire a fresh lock on the directory so separate opens and threads serialize writers.
    /// The caller holds the returned descriptor through the operation.
    fn lock(&self, operation: FlockOperation) -> Result<File> {
        let lock = File::from(openat(
            &self.directory,
            ".",
            DIRECTORY_FLAGS,
            Mode::empty(),
        )?);
        flock(&lock, operation).context("lock replica directory")?;
        self.recheck_directory()?;
        Ok(lock)
    }

    /// Commit directory entry changes and check the pathname binding before returning success.
    fn sync_directory(&self) -> Result<()> {
        self.directory
            .sync_all()
            .context("sync replica directory")?;
        self.recheck_directory()
    }

    /// Inspect a direct child without opening special files or following links.
    fn entry(&self, name: &str) -> Result<Option<Stat>> {
        let stat = match statat(&self.directory, name, NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).context("inspect replica entry"),
        };
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_uid == geteuid().as_raw()
                && stat.st_mode & (0o7777 & !0o600) == 0
                && stat.st_nlink == 1
                && stat.st_dev == fstat(&self.directory)?.st_dev,
            "replica entry must be an owner-private regular file with one link on the replica device"
        );
        Ok(Some(stat))
    }

    /// Read a checked inode and reject changes to the entry during the bounded read.
    fn read_entry(&self, name: &str) -> Result<Option<(File, Vec<u8>)>> {
        let Some(before) = self.entry(name)? else {
            return Ok(None);
        };
        let size = usize::try_from(before.st_size).context("invalid replica ciphertext size")?;
        ensure!(size <= MAX_BYTES, "replica ciphertext exceeds 40 MiB");
        let mut file = File::from(openat(
            &self.directory,
            name,
            OFlags::RDONLY | FILE_FLAGS,
            Mode::empty(),
        )?);
        ensure!(
            same_snapshot(&before, &fstat(&file)?),
            "replica entry changed while opening"
        );
        let mut bytes = Vec::with_capacity(size + 1);
        (&mut file)
            .take((size + 1) as u64)
            .read_to_end(&mut bytes)
            .context("read replica ciphertext")?;
        let after = self
            .entry(name)?
            .context("replica entry disappeared during read")?;
        ensure!(
            bytes.len() == size && same_snapshot(&before, &after),
            "replica entry changed during read"
        );
        Ok(Some((file, bytes)))
    }

    /// Stage a new inode under the exclusive lock and publish without replacing a destination.
    fn publish(&self, pending: &str, id: &str, bytes: &[u8]) -> Result<()> {
        let mut file = File::from(openat(
            &self.directory,
            pending,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | FILE_FLAGS,
            Mode::from_bits_truncate(0o600),
        )?);
        let result = (|| -> Result<bool> {
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(bytes).context("write replica ciphertext")?;
            file.sync_all().context("sync pending replica ciphertext")?;
            self.recheck_directory()?;
            let entry = self
                .entry(pending)?
                .context("pending replica disappeared")?;
            ensure!(
                same_inode(&entry, &fstat(&file)?),
                "pending replica changed"
            );
            match renameat_with(
                &self.directory,
                pending,
                &self.directory,
                id,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => Ok(true),
                Err(Errno::EXIST) => Ok(false),
                Err(error) => Err(error).context("publish replica ciphertext"),
            }
        })();
        match result {
            Ok(true) => Ok(()),
            Ok(false) => self.unlink_entry(pending),
            Err(error) => {
                let _ = self.unlink_entry(pending);
                Err(error)
            }
        }
    }

    /// Unlink only a checked direct child. Ciphertext size and contents do not gate removal.
    fn unlink_entry(&self, name: &str) -> Result<()> {
        if self.entry(name)?.is_some() {
            match unlinkat(&self.directory, name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => (),
                Err(error) => return Err(error).context("remove replica entry"),
            }
        }
        Ok(())
    }
}

/// Reject aliases and follow no symlink, including in ancestor components.
fn open_directory(path: &Path) -> Result<File> {
    let mut parts = path.components();
    ensure!(
        parts.next() == Some(Component::RootDir),
        "replica directory must be absolute"
    );
    let mut normalized = PathBuf::from("/");
    for part in parts.clone() {
        let Component::Normal(name) = part else {
            anyhow::bail!("replica directory path must be canonical");
        };
        normalized.push(name);
    }
    ensure!(
        normalized.as_os_str() == path.as_os_str(),
        "replica directory path must be canonical"
    );
    let mut directory = openat(CWD, "/", DIRECTORY_FLAGS, Mode::empty())?;
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        let flags = if parts.peek().is_none() {
            DIRECTORY_FLAGS
        } else {
            #[cfg(target_os = "linux")]
            let access = OFlags::PATH;
            #[cfg(not(target_os = "linux"))]
            let access = OFlags::RDONLY;
            DIRECTORY_FLAGS | access
        };
        directory = openat(&directory, part.as_os_str(), flags, Mode::empty())
            .context("open replica directory without following symlinks")?;
    }
    let stat = fstat(&directory)?;
    ensure!(
        stat.st_uid == geteuid().as_raw() && stat.st_mode & 0o7777 == 0o700,
        "replica directory must be owned by the effective user with mode 0700"
    );
    Ok(File::from(directory))
}

/// An opaque ID names exactly one safe component in the replica directory.
fn check_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "invalid replica identifier"
    );
    Ok(())
}

/// Keep unfinished writes addressable by ID so repair and removal can recover after a crash.
fn pending_name(id: &str) -> String {
    format!(".{id}.pending")
}

/// Compare identities while at least one descriptor pins the inode.
fn same_inode(first: &Stat, second: &Stat) -> bool {
    first.st_dev == second.st_dev && first.st_ino == second.st_ino
}

/// Check security fields and modification times while allowing reads to update access time.
fn same_snapshot(first: &Stat, second: &Stat) -> bool {
    same_inode(first, second)
        && first.st_mode == second.st_mode
        && first.st_uid == second.st_uid
        && first.st_nlink == second.st_nlink
        && first.st_size == second.st_size
        && first.st_mtime == second.st_mtime
        && first.st_mtime_nsec == second.st_mtime_nsec
        && first.st_ctime == second.st_ctime
        && first.st_ctime_nsec == second.st_ctime_nsec
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Create an isolated canonical directory with the provisioned replica permissions.
    fn fixture() -> Result<(tempfile::TempDir, PathBuf, Replica)> {
        let parent = tempfile::tempdir()?;
        let dir = parent.path().canonicalize()?.join("replica");
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        let replica = Replica::open(&dir)?;
        Ok((parent, dir, replica))
    }

    /// Write a regular ciphertext or a partial publication with private permissions.
    fn private_file(path: &Path, bytes: &[u8]) -> Result<()> {
        fs::write(path, bytes)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(())
    }

    /// Accept an exact retry across opens and keep the original inode on a conflict.
    #[test]
    fn retry_verifies_bytes_without_replacing_the_replica() -> Result<()> {
        let (_parent, dir, replica) = fixture()?;
        assert_eq!(replica.device(), fs::metadata(&dir)?.dev());
        replica.put(ID, b"ciphertext")?;
        let path = dir.join(ID);
        let inode = fs::metadata(&path)?.ino();
        let reopened = Replica::open(&dir)?;
        reopened.put(ID, b"ciphertext")?;
        assert!(reopened.put(ID, b"different!").is_err());
        assert_eq!(reopened.read(ID)?, b"ciphertext");
        assert_eq!(fs::metadata(path)?.ino(), inode);
        reopened.remove(ID)?;
        reopened.remove(ID)?;
        assert!(reopened.read(ID).is_err());
        Ok(())
    }

    /// Preserve damaged ciphertext until an explicit removal authorizes a fresh write.
    #[test]
    fn corruption_requires_removal_before_repair() -> Result<()> {
        let (_parent, dir, replica) = fixture()?;
        replica.put(ID, b"ciphertext")?;
        let path = dir.join(ID);
        fs::write(&path, b"corruption")?;
        assert!(replica.put(ID, b"ciphertext").is_err());
        assert_eq!(fs::read(&path)?, b"corruption");
        File::options()
            .write(true)
            .open(&path)?
            .set_len(MAX_BYTES as u64 + 1)?;
        assert!(replica.read(ID).is_err());
        assert!(replica.put(ID, b"ciphertext").is_err());
        replica.remove(ID)?;
        replica.put(ID, b"ciphertext")?;
        assert_eq!(replica.read(ID)?, b"ciphertext");
        Ok(())
    }

    /// Recover abandoned work by its exact ID while preserving unrelated entries.
    #[test]
    fn retry_and_remove_clear_only_their_pending_file() -> Result<()> {
        let (_parent, dir, replica) = fixture()?;
        let pending = dir.join(pending_name(ID));
        let unrelated = dir.join(pending_name(&"a".repeat(64)));
        private_file(&unrelated, b"unrelated")?;
        private_file(&pending, b"partial")?;
        replica.remove(ID)?;
        assert!(!pending.exists());
        private_file(&pending, b"partial")?;
        replica.put(ID, b"ciphertext")?;
        assert!(!pending.exists());
        assert_eq!(replica.read(ID)?, b"ciphertext");
        assert_eq!(fs::read(unrelated)?, b"unrelated");
        Ok(())
    }

    /// Reject traversal, symlinked directories and changes to a pinned directory binding.
    #[test]
    fn rejects_hostile_directory_paths_and_replacement() -> Result<()> {
        let (parent, dir, replica) = fixture()?;
        let alias = parent.path().canonicalize()?.join("alias");
        symlink(&dir, &alias)?;
        assert!(Replica::open(&alias).is_err());
        fs::create_dir(dir.join("child"))?;
        fs::set_permissions(dir.join("child"), Permissions::from_mode(0o700))?;
        assert!(Replica::open(&alias.join("child")).is_err());
        assert!(Replica::open(&dir.join("child/..")).is_err());
        assert!(Replica::open(Path::new("relative")).is_err());
        for id in [
            "../escape".to_owned(),
            ID.to_uppercase(),
            "1".repeat(63),
            "a".repeat(65),
        ] {
            assert!(replica.put(&id, b"rejected").is_err());
            assert!(replica.read(&id).is_err());
            assert!(replica.remove(&id).is_err());
        }
        replica.put(ID, b"original")?;
        fs::set_permissions(&dir, Permissions::from_mode(0o750))?;
        assert!(Replica::open(&dir).is_err());
        assert!(replica.read(ID).is_err());
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        let moved = dir.with_file_name("moved");
        fs::rename(&dir, &moved)?;
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        let replacement = Replica::open(&dir)?;
        replacement.put(ID, b"replacement")?;
        assert!(replica.read(ID).is_err());
        assert!(replica.put(ID, b"original").is_err());
        assert!(replica.remove(ID).is_err());
        assert_eq!(fs::read(moved.join(ID))?, b"original");
        assert_eq!(replacement.read(ID)?, b"replacement");
        Ok(())
    }

    /// Leave hostile child entries and their targets intact for every operation.
    #[test]
    fn rejects_symlinks_hardlinks_and_insecure_files() -> Result<()> {
        let (parent, dir, replica) = fixture()?;
        let outside = parent.path().join("outside");
        private_file(&outside, b"outside")?;
        let entry = dir.join(ID);
        let reject = || {
            assert!(replica.read(ID).is_err());
            assert!(replica.put(ID, b"new").is_err());
            assert!(replica.remove(ID).is_err());
        };
        symlink(&outside, &entry)?;
        reject();
        assert!(fs::symlink_metadata(&entry)?.is_symlink());
        fs::remove_file(&entry)?;
        fs::hard_link(&outside, &entry)?;
        reject();
        assert_eq!(fs::metadata(&entry)?.nlink(), 2);
        fs::remove_file(&entry)?;
        private_file(&entry, b"insecure")?;
        fs::set_permissions(&entry, Permissions::from_mode(0o644))?;
        reject();
        assert_eq!(fs::read(&entry)?, b"insecure");
        fs::remove_file(&entry)?;
        fs::create_dir(&entry)?;
        reject();
        assert!(entry.is_dir());
        assert_eq!(fs::read(outside)?, b"outside");
        Ok(())
    }
}
