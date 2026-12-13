//! Runtime note quota overrides stored in private resident state.

use std::{
    fmt,
    fs::{self, File, Metadata},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::Path,
    time::UNIX_EPOCH,
};

use agent_memory_core::notes::{Limits as NoteLimits, now_ms};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rustix::{
    fs::{AtFlags, Mode, OFlags, mkdirat, open, openat, renameat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Workspace};

const DIRECTORY: &str = "note-limit-settings";
const STORE_VERSION: u32 = 1;
const HOUR_MS: i64 = 3_600_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    adds_per_hour: u32,
    mutations_per_hour: u32,
    adds_per_day: u32,
    max_live: u32,
    max_unverified: u32,
}

impl From<&NoteLimits> for Limits {
    fn from(limits: &NoteLimits) -> Self {
        Self {
            adds_per_hour: limits.adds_per_hour,
            mutations_per_hour: limits.mutations_per_hour,
            adds_per_day: limits.adds_per_day,
            max_live: limits.max_live,
            max_unverified: limits.max_unverified,
        }
    }
}

impl Limits {
    /// Apply only the five quota fields controlled by the settings endpoint.
    fn apply(self, target: &mut NoteLimits) {
        target.adds_per_hour = self.adds_per_hour;
        target.mutations_per_hour = self.mutations_per_hour;
        target.adds_per_day = self.adds_per_day;
        target.max_live = self.max_live;
        target.max_unverified = self.max_unverified;
    }

    /// Check a custom base; TOML defaults may use values outside this UI range.
    fn valid(self) -> bool {
        self.values().iter().all(|n| (1..=100_000).contains(n))
    }

    fn values(self) -> [u32; 5] {
        [
            self.adds_per_hour,
            self.mutations_per_hour,
            self.adds_per_day,
            self.max_live,
            self.max_unverified,
        ]
    }

    /// Apply migration floors to the current base, retaining higher values.
    fn migration(self) -> Self {
        Self {
            adds_per_hour: self.adds_per_hour.max(2500),
            mutations_per_hour: self.mutations_per_hour.max(5000),
            adds_per_day: self.adds_per_day.max(3000),
            max_live: self.max_live.max(10_000),
            max_unverified: self.max_unverified.max(3000),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Get {},
    Save { revision: String, limits: Limits },
    Migrate { revision: String, hours: u32 },
    End { revision: String },
    Reset { revision: String },
}

impl Request {
    /// Validate action-specific values and return the expected revision for a mutation.
    fn expected(&self) -> Result<Option<&str>> {
        match self {
            Self::Get {} => Ok(None),
            Self::Save { revision, limits } => {
                ensure!(
                    limits.valid(),
                    SettingsError::Invalid("each limit must be between 1 and 100000")
                );
                Ok(Some(revision))
            }
            Self::Migrate { revision, hours } => {
                ensure!(
                    matches!(hours, 1 | 4 | 12 | 24 | 48 | 72),
                    SettingsError::Invalid("migration hours must be 1, 4, 12, 24, 48 or 72")
                );
                Ok(Some(revision))
            }
            Self::End { revision } | Self::Reset { revision } => Ok(Some(revision)),
        }
    }
}

#[derive(Debug)]
enum SettingsError {
    Invalid(&'static str),
    Conflict,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Conflict => f.write_str("workspace note settings changed; refresh before saving"),
        }
    }
}

impl std::error::Error for SettingsError {}

/// Map settings failures to the resident protocol's stable error codes.
pub(crate) fn error_code(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<SettingsError>() {
        Some(SettingsError::Invalid(_)) => "invalid_settings",
        Some(SettingsError::Conflict) => "settings_conflict",
        None => "settings_unavailable",
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    generation: u64,
    custom: Option<Limits>,
    expires_at_ms: Option<i64>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            generation: 0,
            custom: None,
            expires_at_ms: None,
        }
    }
}

impl Stored {
    /// Project the stored base and the migration's effect at one instant.
    fn limits(&self, defaults: Limits, now: i64) -> (Limits, Limits, Option<i64>) {
        let base = self.custom.unwrap_or(defaults);
        let expiry = self.expires_at_ms.filter(|expiry| *expiry > now);
        let effective = if expiry.is_some() {
            base.migration()
        } else {
            base
        };
        (base, effective, expiry)
    }

    /// Bind revisions to the workspace, configured defaults, write generation, and
    /// active migration. Expiring a migration also invalidates an older page.
    fn revision(&self, scope: &str, defaults: Limits, now: i64) -> String {
        let mut digest = Sha256::new();
        digest.update(scope);
        digest.update(self.generation.to_be_bytes());
        for value in defaults.values() {
            digest.update(value.to_be_bytes());
        }
        let expiry = self.expires_at_ms.filter(|expiry| *expiry > now);
        digest.update(expiry.unwrap_or_default().to_be_bytes());
        format!("{:x}", digest.finalize())
    }

    /// Apply a validated mutation and advance the revision, including on reset.
    fn update(&mut self, request: Request, now: i64) -> Result<()> {
        self.expires_at_ms = self.expires_at_ms.filter(|expiry| *expiry > now);
        match request {
            Request::Get {} => anyhow::bail!("expected a workspace note settings mutation"),
            Request::Save { limits, .. } => self.custom = Some(limits),
            Request::Migrate { hours, .. } => {
                self.expires_at_ms = Some(now + i64::from(hours) * HOUR_MS);
            }
            Request::End { .. } => self.expires_at_ms = None,
            Request::Reset { .. } => {
                self.custom = None;
                self.expires_at_ms = None;
            }
        }
        self.generation = self
            .generation
            .checked_add(1)
            .context("workspace note settings generation exhausted")?;
        Ok(())
    }
}

/// Derive a path-safe scope from trusted selection and the workspace state directory's
/// identity. Updating the workspace config or replacing its SQLite index keeps the scope.
pub(crate) fn scope(workspace: &Workspace) -> Result<String> {
    let path = workspace
        .db
        .parent()
        .context("missing workspace state directory")?;
    let current = fs::symlink_metadata(path).context("open workspace state identity")?;
    let identity = |meta: &Metadata| (meta.dev(), meta.ino(), meta.created().ok());
    let (device, inode, created) = identity(&workspace.state_metadata);
    ensure!(
        current.is_dir() && identity(&current) == (device, inode, created),
        "workspace state directory changed after discovery"
    );
    let path = path.canonicalize()?;
    let mut digest = Sha256::new();
    digest.update(workspace.name.as_bytes());
    digest.update([0]);
    digest.update(workspace.root.as_os_str().as_bytes());
    digest.update([0]);
    digest.update(path.as_os_str().as_bytes());
    digest.update([0]);
    digest.update(device.to_be_bytes());
    digest.update(inode.to_be_bytes());
    if let Some(duration) = created.and_then(|time| time.duration_since(UNIX_EPOCH).ok()) {
        digest.update(duration.as_secs().to_be_bytes());
        digest.update(duration.subsec_nanos().to_be_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Open the dedicated private directory relative to the configured resident state.
/// Later I/O uses this descriptor even if a pathname is renamed concurrently.
fn store_dir(state: &Path, create: bool) -> Result<Option<File>> {
    ensure!(
        state.is_absolute()
            && !state
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "resident state directory must be absolute without parent traversal"
    );
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let base = File::from(match open(state, flags, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::NOENT) if create => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(state)?;
            open(state, flags, Mode::empty())?
        }
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error).context("open resident state directory"),
    });
    let owner = rustix::process::geteuid().as_raw();
    let meta = base.metadata()?;
    ensure!(
        meta.uid() == owner && meta.mode() & 0o022 == 0,
        "resident state directory must be owned by the service user and not writable by others"
    );
    if create {
        match mkdirat(&base, DIRECTORY, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error).context("create workspace note settings directory"),
        }
        base.sync_all()?;
    }
    let dir = File::from(match openat(&base, DIRECTORY, flags, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(error) => return Err(error).context("open workspace note settings directory"),
    });
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == owner && meta.mode() & 0o077 == 0,
        "workspace note settings directory must be private to the service user"
    );
    Ok(Some(dir))
}

/// Open a regular service-private file without following symlinks.
fn open_private(dir: &File, name: &str, access: OFlags) -> Result<File> {
    let flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(
        openat(dir, name, flags, Mode::from_bits_truncate(0o600)).map_err(std::io::Error::from)?,
    );
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            // A reader may still hold the old inode after an atomic replacement.
            && meta.nlink() <= 1,
        "workspace note settings file must be private to the service user"
    );
    Ok(file)
}

/// Load one complete snapshot. A missing file has the initial revision.
fn load(dir: &File, scope: &str) -> Result<Stored> {
    const MAX_BYTES: u64 = 4096;
    let name = format!("{scope}.json");
    let file = match open_private(dir, &name, OFlags::RDONLY) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(Stored::default());
        }
        Err(error) => return Err(error),
    };
    let mut payload = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut payload)?;
    ensure!(
        payload.len() as u64 <= MAX_BYTES,
        "workspace note settings file is too large"
    );
    let stored: Stored =
        serde_json::from_slice(&payload).context("parse workspace note settings")?;
    ensure!(
        stored.version == STORE_VERSION
            && stored.generation > 0
            && stored.custom.is_none_or(Limits::valid)
            && stored.expires_at_ms.is_none_or(|expiry| expiry > 0),
        "invalid stored workspace note settings"
    );
    Ok(stored)
}

/// Replace the snapshot while holding the workspace lock. A leftover scratch file
/// from an interrupted write is discarded under the same lock.
fn save(dir: &File, scope: &str, stored: &Stored) -> Result<()> {
    let scratch = format!("{scope}.tmp");
    match unlinkat(dir, scratch.as_str(), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error).context("remove incomplete workspace settings write"),
    }
    let mut temp = open_private(
        dir,
        &scratch,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )?;
    let result = (|| {
        serde_json::to_writer(&mut temp, stored)?;
        temp.flush()?;
        temp.sync_all()?;
        renameat(dir, scratch.as_str(), dir, format!("{scope}.json").as_str())?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(dir, scratch.as_str(), AtFlags::empty());
    }
    result
}

/// Apply the stored effective quotas to the full runtime limits without writing state.
pub(crate) fn apply(workspace: &Workspace, state: &Path, limits: &mut NoteLimits) -> Result<()> {
    if let Some(dir) = store_dir(state, false)? {
        let stored = load(&dir, &scope(workspace)?)?;
        let (_, effective, _) = stored.limits(Limits::from(&*limits), now_ms());
        effective.apply(limits);
    }
    Ok(())
}

/// Read a settings page or perform a revision-checked mutation for a workspace that
/// the resident has already selected and authorized.
pub(crate) fn handle(
    workspace: &Workspace,
    service_config: Option<&Path>,
    args: &Value,
) -> Result<Value> {
    let service_config =
        service_config.context("workspace note settings require an explicit service config")?;
    let request: Request = serde_json::from_value(args.clone())
        .map_err(|_| SettingsError::Invalid("invalid workspace note settings arguments"))?;
    let expected = request.expected()?;
    let (defaults, state) = config::notes_limits_defaults(workspace, Some(service_config))?;
    let state = state.context("missing resident state directory")?;
    let defaults = Limits::from(&defaults);
    let scope = scope(workspace)?;
    let Some(revision) = expected else {
        let stored = match store_dir(&state, false)? {
            Some(dir) => load(&dir, &scope)?,
            None => Stored::default(),
        };
        return page(workspace, &scope, &stored, defaults, now_ms());
    };
    let dir = store_dir(&state, true)?.context("missing workspace note settings directory")?;
    // The lock file is never replaced. Independently opened descriptors serialize
    // both concurrent threads and separate resident processes.
    let lock = open_private(
        &dir,
        &format!("{scope}.lock"),
        OFlags::RDWR | OFlags::CREATE,
    )?;
    FileExt::lock_exclusive(&lock)?;
    let mut stored = load(&dir, &scope)?;
    let now = now_ms();
    ensure!(
        revision == stored.revision(&scope, defaults, now),
        SettingsError::Conflict
    );
    stored.update(request, now)?;
    let page = page(workspace, &scope, &stored, defaults, now)?;
    save(&dir, &scope, &stored)?;
    Ok(page)
}

/// Build the complete page before committing so that an unavailable usage snapshot
/// cannot turn a successful settings write into a reported failure.
fn page(
    workspace: &Workspace,
    scope: &str,
    stored: &Stored,
    defaults: Limits,
    now: i64,
) -> Result<Value> {
    let usage = crate::limit_usage::read(workspace)?;
    let (base, effective, expires_at_ms) = stored.limits(defaults, now);
    Ok(json!({
        "workspace": workspace.name,
        "revision": stored.revision(scope, defaults, now),
        "defaults": defaults,
        "base": base,
        "effective": effective,
        "expires_at_ms": expires_at_ms,
        "usage": usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, path::PathBuf, sync::Barrier, thread};

    fn workspace(root: &Path) -> Result<(Workspace, PathBuf)> {
        fs::create_dir(root)?;
        let config_path = config::init(
            Some(root),
            None,
            config::InitOptions {
                name: Some("example"),
                ..config::InitOptions::default()
            },
        )?
        .config;
        let existing = fs::read_to_string(&config_path)?;
        fs::write(
            &config_path,
            format!(
                "{existing}\n# retained note configuration\n[notes]\nmax_live = 123\ntitle_max_chars = 77\n"
            ),
        )?;
        Ok((config::discover(Some(root), None, None)?, config_path))
    }

    fn service(base: &Path) -> Result<(PathBuf, PathBuf)> {
        let config = base.join("service.toml");
        let state = base.join("state");
        fs::write(
            &config,
            format!(
                "# retained service configuration\n[service]\nstate_dir = {:?}\n[notes]\nmutations_per_hour = 55\n",
                state.to_string_lossy()
            ),
        )?;
        Ok((config, state))
    }

    fn custom(adds_per_hour: u32) -> Value {
        json!({
            "adds_per_hour": adds_per_hour,
            "mutations_per_hour": 80,
            "adds_per_day": 250,
            "max_live": 12_000,
            "max_unverified": 500,
        })
    }

    /// Exercise every action, persisted runtime quotas, isolation, and TOML preservation.
    #[test]
    fn settings_round_trip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (service_path, state_path) = service(temp.path())?;
        let (first, project_config) = workspace(&temp.path().join("first"))?;
        let (second, _) = workspace(&temp.path().join("second"))?;
        let project_toml = fs::read(&project_config)?;
        let service_toml = fs::read(&service_path)?;
        let call = |workspace, args| handle(workspace, Some(&service_path), &args);
        let get = json!({"action": "get"});
        let initial = call(&first, get.clone())?;
        let initial_revision = &initial["revision"];
        assert_eq!(initial["defaults"]["mutations_per_hour"], 55);
        assert_eq!(initial["defaults"]["max_live"], 123);
        assert_eq!(initial["defaults"], initial["effective"]);
        assert_eq!(initial["usage"]["adds_per_day"], 0);
        assert!(!state_path.exists());

        let saved = call(
            &first,
            json!({
                "action": "save", "revision": initial_revision, "limits": custom(30)
            }),
        )?;
        assert_eq!(saved["base"], custom(30));
        let reloaded = config::discover(Some(&first.root), None, None)?;
        let runtime = config::notes_limits(&reloaded, Some(&service_path))?;
        assert_eq!((runtime.adds_per_hour, runtime.title_max_chars), (30, 77));
        assert_eq!(config::notes_limits(&reloaded, None)?.max_live, 123);
        assert_eq!(call(&second, get.clone())?["base"]["max_live"], 123);

        let migrated = call(
            &first,
            json!({
                "action": "migrate", "revision": saved["revision"], "hours": 4
            }),
        )?;
        assert_eq!(migrated["base"], custom(30));
        assert_eq!(
            migrated["effective"],
            json!({
                "adds_per_hour": 2500, "mutations_per_hour": 5000, "adds_per_day": 3000,
                "max_live": 12000, "max_unverified": 3000
            })
        );
        assert!(migrated["expires_at_ms"].is_number());
        assert_eq!(
            config::notes_limits(&first, Some(&service_path))?.adds_per_hour,
            2500
        );

        let ended = call(
            &first,
            json!({"action": "end", "revision": migrated["revision"]}),
        )?;
        assert_eq!(ended["effective"], custom(30));
        assert!(ended["expires_at_ms"].is_null());
        let reset = call(
            &first,
            json!({"action": "reset", "revision": ended["revision"]}),
        )?;
        assert_eq!(reset["effective"], initial["defaults"]);
        assert_ne!(&reset["revision"], initial_revision);

        let error = call(
            &first,
            json!({"action": "reset", "revision": initial_revision}),
        )
        .err()
        .context("stale revision succeeded")?;
        assert_eq!(error_code(&error), "settings_conflict");
        for invalid in [
            json!({"action": "end"}),
            json!({"action": "get", "state_dir": "/tmp/injected"}),
            json!({"action": "save", "revision": reset["revision"], "limits": custom(0)}),
            json!({"action": "save", "revision": reset["revision"], "limits": custom(100_001)}),
            json!({"action": "migrate", "revision": reset["revision"], "hours": 2}),
        ] {
            let error = call(&first, invalid)
                .err()
                .context("invalid request succeeded")?;
            assert_eq!(error_code(&error), "invalid_settings");
        }
        let error = handle(&first, None, &get)
            .err()
            .context("implicit config accepted")?;
        assert_eq!(error_code(&error), "settings_unavailable");
        assert_eq!(fs::read(project_config)?, project_toml);
        assert_eq!(fs::read(service_path)?, service_toml);
        Ok(())
    }

    /// Expiry immediately restores the base and changes the visible revision.
    #[test]
    fn migration_expiry() -> Result<()> {
        let defaults = Limits::from(&NoteLimits::default());
        let mut stored = Stored::default();
        stored.update(
            Request::Migrate {
                revision: String::new(),
                hours: 1,
            },
            100,
        )?;
        let expiry = 100 + HOUR_MS;
        let (_, active, active_expiry) = stored.limits(defaults, expiry - 1);
        assert_eq!(active.adds_per_hour, 2500);
        assert_eq!(active_expiry, Some(expiry));
        let (_, expired, expired_at) = stored.limits(defaults, expiry);
        assert_eq!(expired.adds_per_hour, defaults.adds_per_hour);
        assert_eq!(expired_at, None);
        assert_ne!(
            stored.revision("workspace", defaults, expiry - 1),
            stored.revision("workspace", defaults, expiry)
        );
        Ok(())
    }

    /// Independent mutation requests competing for one revision yield exactly one write.
    #[test]
    fn concurrent_compare_and_save() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (service_path, _) = service(temp.path())?;
        let (workspace, _) = workspace(&temp.path().join("project"))?;
        let call = |args| handle(&workspace, Some(&service_path), &args);
        let initial = call(json!({"action": "get"}))?;
        let barrier = Barrier::new(2);
        let results = thread::scope(|threads| {
            let save = |adds| {
                barrier.wait();
                call(json!({
                    "action": "save", "revision": initial["revision"], "limits": custom(adds)
                }))
            };
            let first = threads.spawn(move || save(31));
            let second = threads.spawn(move || save(32));
            [first.join(), second.join()]
        });
        let mut successes = Vec::new();
        for result in results {
            match result.map_err(|_| anyhow::anyhow!("settings writer panicked"))? {
                Ok(page) => successes.push(page),
                Err(error) => assert_eq!(error_code(&error), "settings_conflict"),
            }
        }
        assert_eq!(successes.len(), 1);
        assert_eq!(call(json!({"action": "get"}))?, successes[0]);
        Ok(())
    }

    /// Refuse a stale Workspace after replacement, and reject a symlink as the store.
    #[test]
    fn replaced_workspace_and_untrusted_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (service_path, state_path) = service(temp.path())?;
        let (first, project_config) = workspace(&temp.path().join("project"))?;
        let get = json!({"action": "get"});
        let page = handle(&first, Some(&service_path), &get)?;
        handle(
            &first,
            Some(&service_path),
            &json!({
                "action": "save", "revision": page["revision"], "limits": custom(31)
            }),
        )?;

        fs::rename(&first.root, temp.path().join("previous-project"))?;
        let (replacement, _) = workspace(&first.root)?;
        assert!(handle(&first, Some(&service_path), &get).is_err());
        let page = handle(&replacement, Some(&service_path), &get)?;
        assert_eq!(page["base"], page["defaults"]);
        assert!(project_config.is_file());

        let outside = temp.path().join("outside");
        fs::rename(state_path.join(DIRECTORY), &outside)?;
        symlink(&outside, state_path.join(DIRECTORY))?;
        let failure = handle(&replacement, Some(&service_path), &get)
            .err()
            .context("settings store followed a symlink")?;
        assert_eq!(error_code(&failure), "settings_unavailable");
        Ok(())
    }
}
