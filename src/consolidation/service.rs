//! Per-workspace conversation service. Every operation requires a peer UID and a scoped grant.
use super::*;
#[cfg(test)]
mod cold_scenario;
mod maintenance;
mod restore_read;
mod v1;
use anyhow::bail;
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
};
pub(crate) use v1::read_v1;

// Match the raw input limit of the vacuum briefing. Cycle preparation also checks the rendered size.
const MAX_CYCLE_BYTES: usize = 24 * 1024;
/// Root-provisioned scheduler capabilities, one `<workspace>.toml` per workspace.
const SCHEDULER_CAPABILITIES: &str = "/etc/agent-memory-conversations/vacuum";

/// Commands for an explicitly configured private archive.
#[derive(clap::Subcommand)]
pub(crate) enum Action {
    /// Rehearse tier migration in a disposable copy, leaving active storage on v1.
    ArchivePilot {
        #[arg(long)]
        config: PathBuf,
    },
    /// Atomically replace one stopped v1 archive with its verified v2 copy.
    ArchiveUpgrade {
        #[arg(long)]
        config: PathBuf,
    },
    /// Recover authorized cold events into an empty offline archive.
    ArchiveRecover {
        /// Latest deletion receipt held independently of the restore set.
        #[arg(long)]
        forget_receipt: String,
        #[arg(long)]
        config: PathBuf,
    },
    /// Serve one workspace and its authorized clients.
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    /// Provision the separate restore-safe forget ledger for an offline archive.
    InitializeForgetLedger {
        #[arg(long)]
        config: PathBuf,
    },
    /// Expose the five conversation read tools over stdio.
    Mcp {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        structured: bool,
    },
    /// Read a host event from stdin. Never block a host on capture failure.
    Hook {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        host: String,
    },
    /// Apply the exact owner-approved note operation supplied as JSON on stdin.
    OwnerApply {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        cycle: String,
    },
    /// Undo one recorded application by its proposal ID.
    OwnerUndo {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        proposal: String,
    },
    /// Retrieve a committed apply or undo receipt without repeating the mutation.
    OwnerRecover {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        proposal: String,
    },
    /// Submit a single scoped request on stdin for a trusted local integration.
    Request {
        #[arg(long)]
        config: PathBuf,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    cold: Option<cold::Config>,
    policy: PathBuf,
    archive_uid: u32,
    scope: Scope,
    directory: PathBuf,
    socket: PathBuf,
    grants: Vec<Grant>,
    forget_ledger: Option<PathBuf>,
    notes_writer: Option<owner::Endpoint>,
    embedding: Option<agent_memory_core::embedding::Provider>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    uid: u32,
    token_sha256: String,
    permissions: Vec<String>,
}

/// Local archive endpoint and the capability provisioned for one workspace.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Client {
    workspace: String,
    socket: PathBuf,
    server_uid: u32,
    token: String,
    /// The archive principal whose promotions the resident scheduler may write as
    /// unverified notes. Absent keeps consolidation preview-only.
    principal: Option<String>,
    /// Opt in separately from vacuum model admission.
    #[serde(default)]
    archive_maintenance: bool,
    pub(super) transcript: Option<PathBuf>,
    pub(super) root: Option<PathBuf>,
    pub(super) codex: Option<PathBuf>,
    pub(super) claude: Option<PathBuf>,
}

/// Config files may carry a client capability. Do not follow links or read shared files.
pub(super) fn settings<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    use std::os::unix::fs::OpenOptionsExt;

    const LIMIT: u64 = 65_536;
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
            && (meta.uid() == 0 || meta.uid() == rustix::process::geteuid().as_raw())
            && meta.len() <= LIMIT,
        "unsafe configuration"
    );
    let mut s = String::new();
    file.take(LIMIT + 1).read_to_string(&mut s)?;
    ensure!(s.len() as u64 <= LIMIT, "unsafe configuration");
    toml::from_str(&s).map_err(|_| anyhow::anyhow!("invalid conversation configuration"))
}

impl Client {
    /// Authenticate the local archive service before sending a scoped request.
    pub(super) fn send(&self, request: Value) -> Result<Value> {
        transport::request(
            &self.socket,
            self.server_uid,
            &json!({"workspace":self.workspace,"token":self.token,"request":request}),
        )
    }
}

/// Send a cycle or assisted-promotion request with the workspace's explicitly
/// provisioned scheduler capability. `None` means the capability file is absent.
/// A configured archive may reply with JSON null.
pub(crate) fn scheduler_request(workspace: &str, request: Value) -> Result<Option<Value>> {
    let directory = Path::new(SCHEDULER_CAPABILITIES);
    let Some(client) = scheduler_client(directory, workspace, &request)? else {
        return Ok(None);
    };
    client.send(request).map(Some)
}

/// Return the archive scope that assisted promotion writes for, bound from the
/// root-provisioned scheduler capability. `None` keeps consolidation preview-only:
/// the capability is absent or names no `principal`.
pub(crate) fn scheduler_scope(workspace: &str) -> Result<Option<Scope>> {
    scheduler_scope_in(Path::new(SCHEDULER_CAPABILITIES), workspace)
}

fn scheduler_scope_in(directory: &Path, workspace: &str) -> Result<Option<Scope>> {
    let Some(principal) =
        scheduler_config(directory, workspace)?.and_then(|client| client.principal)
    else {
        return Ok(None);
    };
    ensure!(
        valid(&Redactor::with_key(None)?, &principal),
        "invalid scheduler principal"
    );
    Ok(Some(Scope {
        workspace: workspace.to_owned(),
        principal,
    }))
}

/// Operations reserved to the resident scheduler's capability and cgroup.
fn scheduler_operation(op: &str) -> bool {
    matches!(
        op,
        "archive_maintain" | "prepare" | "complete" | "promote" | "acknowledge" | "reconcile"
    )
}

/// Run a local batch even when model selection or quota checks will fail.
pub(crate) fn scheduled_maintenance(
    workspace: &str,
    day: &str,
    deadline: i64,
) -> Result<Option<Value>> {
    let request = json!({"op":"archive_maintain","day":day,"deadline_ms":deadline});
    let Some(client) = scheduler_client(Path::new(SCHEDULER_CAPABILITIES), workspace, &request)?
    else {
        return Ok(None);
    };
    if !client.archive_maintenance {
        return Ok(None);
    }
    Ok(Some(client.send(request)?))
}

/// Validate workspace and operation before opening the workspace-specific capability.
fn scheduler_client(directory: &Path, workspace: &str, request: &Value) -> Result<Option<Client>> {
    ensure!(
        agent_memory_core::reference::valid_repo(workspace),
        "invalid vacuum workspace"
    );
    ensure!(
        scheduler_operation(field(request, "op")?),
        "invalid vacuum operation"
    );
    ensure!(
        request
            .get("workspace")
            .is_none_or(|value| value == workspace),
        "wrong project"
    );
    scheduler_config(directory, workspace)
}

/// Open the workspace's scheduler capability. `None` means the file is absent.
fn scheduler_config(directory: &Path, workspace: &str) -> Result<Option<Client>> {
    ensure!(
        agent_memory_core::reference::valid_repo(workspace),
        "invalid vacuum workspace"
    );
    let config = directory.join(format!("{workspace}.toml"));
    match settings::<Client>(&config) {
        Ok(client) => {
            ensure!(client.workspace == workspace, "wrong project");
            Ok(Some(client))
        }
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

type ArchiveState = Mutex<(Connection, Option<ForgetState>)>;

/// Choose a bounded prefix, guaranteeing progress even on a large first row.
#[cfg(any(target_os = "linux", test))]
fn batch_len(events: &[Event], budget: usize) -> usize {
    let mut bytes = 0;
    for (index, event) in events.iter().enumerate() {
        bytes += event.text.len();
        if bytes > budget {
            return index.max(1);
        }
    }
    events.len()
}

/// Encode outside the archive lock. Revalidate the policy and each source revision
/// after inference so a concurrent forget or revocation cannot restore its vectors.
#[cfg(target_os = "linux")]
fn project_local(cfg: &Settings, state: &ArchiveState) -> Result<usize> {
    let provider = cfg.embedding.as_ref().context("missing provider")?;
    let fingerprint = serde_json::to_string(provider)?;
    let snapshot = || -> Result<_> {
        let mut locked = state
            .lock()
            .map_err(|_| anyhow::anyhow!("archive unavailable"))?;
        let lease = guard(cfg)?;
        let (db, ledger) = &mut *locked;
        recover_forget(db, ledger.as_mut())?;
        let policy = policy::read_trusted(&cfg.policy)?;
        let events = visible(
            &cfg.scope,
            db,
            archive::read(db, &cfg.scope)?,
            Some(&policy),
            false,
        )?;
        Ok((locked, lease, policy, events))
    };
    let (mut pending, policy) = {
        let (locked, _lease, policy, events) = snapshot()?;
        (
            local_index::pending(&locked.0, &cfg.scope, &events, &fingerprint, 128)?,
            policy,
        )
    };
    if pending.is_empty() {
        return Ok(0);
    }
    // Cap each commit as well as each encoder request. Keep a single long
    // message intact and let the offline model pool all its token windows.
    pending.truncate(batch_len(&pending, 96 * 1024));
    let mut encoded = std::collections::HashMap::new();
    let mut rest = pending.as_slice();
    while !rest.is_empty() {
        let count = batch_len(&rest[..rest.len().min(16)], 16 * 1024);
        let chunk = &rest[..count];
        rest = &rest[count..];
        ensure!(
            policy::read_trusted(&cfg.policy)? == policy,
            "archive policy changed"
        );
        let texts = chunk
            .iter()
            .map(|event| event.text.clone())
            .collect::<Vec<_>>();
        let vectors = local_encoder::encode(provider, &texts, "passage")?;
        encoded.extend(texts.into_iter().zip(vectors));
    }
    let (mut locked, _lease, current, events) = snapshot()?;
    ensure!(current == policy, "archive policy changed");
    let by_id: std::collections::HashMap<_, _> = events.iter().map(|e| (&e.id, e)).collect();
    ensure!(
        pending.iter().all(|e| by_id.get(&e.id) == Some(&e)),
        "archive source changed"
    );
    semantic::index(&mut locked.0, &cfg.scope, &pending, &fingerprint, |texts| {
        texts
            .iter()
            .map(|text| encoded.get(text).cloned().context("missing local vector"))
            .collect()
    })?;
    Ok(pending.len())
}

/// Configuring the offline encoder opts a single archive into incremental indexing.
fn start_indexer(
    cfg: &std::sync::Arc<Settings>,
    state: &std::sync::Arc<ArchiveState>,
) -> Result<()> {
    if let Some(provider) = cfg.embedding.as_ref().filter(|p| local_encoder::local(p)) {
        local_encoder::verify(provider)?;
        #[cfg(not(target_os = "linux"))]
        bail!("local archive encoder requires Linux");
        #[cfg(target_os = "linux")]
        {
            let cfg = std::sync::Arc::clone(cfg);
            let state = std::sync::Arc::clone(state);
            std::thread::Builder::new()
                .name("archive-index".into())
                .spawn(move || {
                    loop {
                        let delay = match project_local(&cfg, &state) {
                            Ok(0) => 30_000,
                            Ok(_) => 150,
                            Err(_) => {
                                eprintln!("Local conversation index refresh deferred.");
                                10_000
                            }
                        };
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                })?;
        }
    }
    Ok(())
}

fn stdin() -> Result<Value> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(4 * 1024 * 1024)
        .read_to_end(&mut input)?;
    ensure!(input.len() < 4 * 1024 * 1024, "request too large");
    serde_json::from_slice(&input).map_err(|_| anyhow::anyhow!("invalid input"))
}

/// Isolate the MCP runtime from stdout locking and keep hook failures non-fatal.
/// Route structured archive reads and the shadow restore read before any writer
/// lease, cleanup or recovery.
pub(crate) fn run(action: &Action) -> Result<()> {
    match action {
        Action::ArchivePilot { config } | Action::ArchiveUpgrade { config } => {
            let cfg: Settings = settings(config)?;
            check_identity(&cfg)?;
            writeln!(
                io::stdout(),
                "{}",
                maintenance::pilot(&cfg, matches!(action, Action::ArchiveUpgrade { .. }))?
            )?;
            Ok(())
        }
        Action::ArchiveRecover {
            config,
            forget_receipt,
        } => {
            let cfg: Settings = settings(config)?;
            check_identity(&cfg)?;
            let _guard = guard(&cfg)?;
            ensure!(
                !cfg.socket.try_exists()?,
                "stop the archive service before recovery"
            );
            let cold = cfg.cold.as_ref().context("missing cold configuration")?;
            let mut ledger = restore::Ledger::open(
                cfg.forget_ledger.as_deref().context("missing ledger")?,
                &cfg.scope,
            )?;
            let bytes = policy::read_trusted(&cfg.policy)?;
            let mut db = open(&cfg)?;
            ledger.reconcile(&mut db)?;
            ensure!(
                cold::receipt(ledger.cold_db(&db, &cfg.scope)?)? == *forget_receipt,
                "stale forget ledger or receipt"
            );
            let count = cold.recover(&mut db, &cfg.scope, &mut ledger, &bytes, || {
                ensure!(
                    policy::read_trusted(&cfg.policy)? == bytes,
                    "policy changed during recovery"
                );
                Ok(())
            })?;
            writeln!(io::stdout(), "{}", json!({"recovered":count}))?;
            Ok(())
        }
        Action::Serve { config } => {
            let cfg: Settings = settings(config)?;
            check_identity(&cfg)?;
            let socket = cfg.socket.clone();
            let state = {
                let _guard = guard(&cfg)?;
                let mut db = open(&cfg)?;
                let mut ledger = cfg
                    .forget_ledger
                    .as_deref()
                    .map(|dir| restore::Ledger::open(dir, &cfg.scope).map(ForgetState::new))
                    .transpose()?;
                recover_forget(&mut db, ledger.as_mut())?;
                Mutex::new((db, ledger))
            };
            let cfg = std::sync::Arc::new(cfg);
            let state = std::sync::Arc::new(state);
            start_indexer(&cfg, &state)?;
            transport::serve(&socket, move |uid, pid, mut envelope| {
                if envelope["request"]["op"] == "read_v1" {
                    return Ok(v1::handle(
                        &cfg,
                        &state,
                        uid,
                        &envelope,
                        policy::read_trusted,
                    ));
                }
                if restore_read::requested(&envelope) {
                    return restore_read::handle(
                        &cfg,
                        &state,
                        uid,
                        &envelope,
                        |request, digest| {
                            policy::authorize_with_policy(
                                &cfg.policy,
                                &cfg.scope,
                                uid,
                                digest,
                                request,
                            )
                        },
                    );
                }
                let mut state = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("archive unavailable"))?;
                let lease = guard(&cfg)?;
                let digest = capability_digest(&cfg.scope, &envelope)?;
                let (request, policy_bytes) = policy::authorize_with_policy(
                    &cfg.policy,
                    &cfg.scope,
                    uid,
                    &digest,
                    &envelope["request"],
                )?;
                envelope["request"] = request;
                let op = field(&envelope["request"], "op")?;
                // The scheduler UID can also be a worker UID, so the kernel-verified
                // resident cgroup is what keeps ordinary worker peers out.
                let resident = scheduler_operation(op);
                if resident {
                    require_resident_peer(pid)?;
                }
                let (db, ledger) = &mut *state;
                recover_forget(db, ledger.as_mut())?;
                dispatch_peer(
                    &cfg,
                    db,
                    (uid, resident),
                    (&envelope["request"], &digest),
                    Some(&policy_bytes),
                    ledger.as_mut(),
                    Some(&lease),
                )
            })
        }
        Action::InitializeForgetLedger { config } => {
            let cfg: Settings = settings(config)?;
            check_identity(&cfg)?;
            initialize_forget_ledger(&cfg)
        }
        Action::Mcp { config, structured } => {
            let c: Client = settings(config)?;
            let handler = move |tool: &str, args: Value| -> Result<String> {
                let result = c.send(json!({"op":"read","tool":tool,"args":args}))?;
                Ok(result
                    .as_str()
                    .context("missing conversation text")?
                    .to_owned())
            };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(agent_memory_mcp::replay::serve(handler, *structured))
        }
        Action::Hook { config, host } => {
            let config = config.clone();
            let host = host.clone();
            let capture = move || -> Result<Option<Value>> {
                let c: Client = settings(&config)?;
                let root = c.root.as_deref().context("missing workspace root")?;
                let transcripts = match host.as_str() {
                    "codex" => &c.codex,
                    "claude" => &c.claude,
                    _ => bail!("unsupported host"),
                };
                client::capture(
                    root,
                    transcripts.as_deref().context("missing transcript root")?,
                    &host,
                    &stdin()?,
                    |v| c.send(v),
                )
            };
            let (send, recv) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = send.send(capture());
            });
            match recv.recv_timeout(std::time::Duration::from_millis(1500)) {
                Ok(Ok(Some(v))) => writeln!(io::stdout(), "{v}")?,
                Err(_) | Ok(Err(_)) => eprintln!("Conversation capture unavailable."),
                _ => {}
            }
            Ok(())
        }
        Action::OwnerApply { config, cycle } => {
            ensure!(
                valid(&Redactor::with_key(None)?, cycle),
                "invalid consolidation cycle"
            );
            let operation = application::ApprovedOperation::deserialize(stdin()?)
                .map_err(|_| anyhow::anyhow!("invalid approved operation JSON"))?;
            let proposal = application::approved_proposal(cycle, &operation)?;
            let request = json!({"op":"owner_apply","cycle":cycle,"operation":operation});
            owner_call(config, &proposal, request)
        }
        Action::OwnerUndo { config, proposal } => owner_call(
            config,
            proposal,
            json!({"op":"owner_undo","proposal":proposal}),
        ),
        Action::OwnerRecover { config, proposal } => owner_call(
            config,
            proposal,
            json!({"op":"owner_recover","proposal":proposal}),
        ),
        Action::Request { config } => {
            let c: Client = settings(config)?;
            let response = c.send(stdin()?)?;
            writeln!(io::stdout(), "{response}")?;
            Ok(())
        }
    }
}

/// Print the actual receipt and preserve the proposal ID even after a lost reply.
fn owner_call(config: &Path, proposal: &str, request: Value) -> Result<()> {
    ensure!(
        valid(&Redactor::with_key(None)?, proposal),
        "invalid consolidation proposal ID"
    );
    let client: Client = settings(config)?;
    let response = client
        .send(request)
        .with_context(|| format!("consolidation proposal {proposal}"))?;
    writeln!(io::stdout(), "{response}")?;
    ensure!(
        response.get("error").is_none(),
        "consolidation proposal {proposal} was refused"
    );
    Ok(())
}

/// Require the kernel-reported socket peer to belong to the system resident unit.
fn require_resident_peer(pid: Option<i32>) -> Result<()> {
    let pid = pid.filter(|pid| *pid > 0).context("missing peer process")?;
    ensure!(
        resident_cgroup(&fs::read_to_string(format!("/proc/{pid}/cgroup"))?),
        "vacuum requires resident peer"
    );
    Ok(())
}

/// Match the exact cgroup v2 unit, including its system slice and path boundary.
fn resident_cgroup(cgroups: &str) -> bool {
    cgroups
        .lines()
        .any(|line| line == "0::/system.slice/agent-memory.service")
}

/// Never serve the archive from a coordinator, Run or privileged account.
fn check_identity(cfg: &Settings) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        uid != 0 && uid == cfg.archive_uid && !cfg.grants.iter().any(|g| g.uid == uid),
        "a dedicated conversation service account is required"
    );
    Ok(())
}

/// Serialize deletion, indexing and proposal ingestion across independent processes.
fn guard(cfg: &Settings) -> Result<fs::File> {
    let file = operation_lease(cfg, false)?;
    maintenance::cleanup(&cfg.directory)?;
    Ok(file)
}

/// Read-only operations can share the existing private lock. They must never
/// create a replacement lock or remove migration staging files.
fn operation_lease(cfg: &Settings, read_only: bool) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let uid = rustix::process::geteuid().as_raw();
    let directory = cfg.directory.symlink_metadata()?;
    ensure!(
        directory.is_dir()
            && directory.uid() == uid
            && directory.mode() & 0o7777 == 0o700
            && cfg.directory.is_absolute()
            && cfg.directory.canonicalize()?.as_os_str() == cfg.directory.as_os_str(),
        "archive operation lease requires a private canonical directory"
    );
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(!read_only)
        .create(!read_only)
        .truncate(false)
        .mode(0o600)
        .custom_flags(flags.bits() as i32)
        .open(cfg.directory.join("archive.lock"))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.mode() & 0o7777 == 0o600
            && metadata.nlink() == 1,
        "unsafe archive operation lease"
    );
    if read_only {
        fs2::FileExt::try_lock_shared(&file)
    } else {
        fs2::FileExt::try_lock_exclusive(&file)
    }
    .context("archive maintenance in progress")?;
    Ok(file)
}

/// A directory cannot be repurposed for another workspace or principal.
fn open(cfg: &Settings) -> Result<Connection> {
    ensure!(
        !cfg.scope.workspace.is_empty() && !cfg.scope.principal.is_empty(),
        "missing scope"
    );
    let db = storage::open(&cfg.directory)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS archive_identity(id INTEGER PRIMARY KEY CHECK(id=1),workspace TEXT NOT NULL,principal TEXT NOT NULL);")?;
    db.execute(
        "INSERT OR IGNORE INTO archive_identity VALUES(1,?1,?2)",
        params![cfg.scope.workspace, cfg.scope.principal],
    )?;
    ensure!(
        db.query_row(
            "SELECT workspace=?1 AND principal=?2 FROM archive_identity WHERE id=1",
            params![cfg.scope.workspace, cfg.scope.principal],
            |r| r.get::<_, bool>(0)
        )?,
        "archive scope mismatch"
    );
    authority::init(&db)?;
    Ok(db)
}

/// Keep failed durable intents ahead of every subsequent archive operation.
struct ForgetState {
    ledger: restore::Ledger,
    reconcile_pending: bool,
}

impl ForgetState {
    fn new(ledger: restore::Ledger) -> Self {
        Self {
            ledger,
            reconcile_pending: true,
        }
    }

    /// Replay and checkpoint committed deletions under the archive guard.
    fn recover(&mut self, db: &mut Connection) -> Result<()> {
        if self.reconcile_pending {
            self.ledger.reconcile(db)?;
            ensure!(!wal_pending(db)?, "archive forget checkpoint is pending");
            self.reconcile_pending = false;
        }
        Ok(())
    }

    /// Attempt immediate reconciliation on error and retain the recovery fence on failure.
    fn forget(&mut self, db: &mut Connection, session: &str) -> Result<(usize, bool)> {
        self.reconcile_pending = true;
        let result = self
            .ledger
            .forget(db, session)
            .and_then(|removed| Ok((removed, wal_pending(db)?)));
        match result {
            Ok((removed, pending)) => {
                self.reconcile_pending = pending;
                Ok((removed, pending))
            }
            Err(error) => {
                self.recover(db)
                    .context("archive forget recovery required")?;
                Err(error)
            }
        }
    }
}

/// Older archives can forget in place until their first ledger is provisioned.
fn recover_forget(db: &mut Connection, state: Option<&mut ForgetState>) -> Result<()> {
    if let Some(state) = state {
        return state.recover(db);
    }
    ensure!(
        !ledger_bound(db)?,
        "archive requires its separate forget ledger"
    );
    Ok(())
}

fn ledger_bound(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='consolidation_forget_ledger')",
        [],
        |r| r.get(0),
    )?)
}

fn wal_pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    })? != 0)
}

/// Provision one ledger while offline and seed it with any legacy tombstones.
fn initialize_forget_ledger(cfg: &Settings) -> Result<()> {
    let path = cfg
        .forget_ledger
        .as_deref()
        .context("missing forget ledger path")?;
    let _guard = guard(cfg)?;
    let mut db = open(cfg)?;
    ensure!(
        !ledger_bound(&db)?,
        "archive already has a forget ledger binding"
    );
    let canonical = path.canonicalize()?;
    ensure!(
        !canonical.starts_with(&cfg.directory) && !cfg.directory.starts_with(&canonical),
        "forget ledger and archive directories must be separate"
    );
    ForgetState::new(restore::Ledger::initialize(path, &cfg.scope)?).recover(&mut db)
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .context("missing string")
}

/// Validate the scoped envelope and hash its capability once for both grants.
fn capability_digest(scope: &Scope, envelope: &Value) -> Result<String> {
    let token = field(envelope, "token")?;
    ensure!(
        token.len() >= 32 && field(envelope, "workspace")? == scope.workspace,
        "invalid scope"
    );
    Ok(format!("{:x}", Sha256::digest(token.as_bytes())))
}

/// The startup grant remains a ceiling on the independently reloadable policy.
fn startup_granted(cfg: &Settings, uid: u32, digest: &str, op: &str) -> bool {
    cfg.grants
        .iter()
        .any(|g| g.uid == uid && g.token_sha256 == digest && g.permissions.iter().any(|p| p == op))
}

/// Exercise archive dispatch without a privileged policy file or peer socket. The
/// caller is treated as the verified resident peer.
#[cfg(test)]
fn handle(cfg: &Settings, db: &mut Connection, uid: u32, envelope: &Value) -> Result<Value> {
    let digest = capability_digest(&cfg.scope, envelope)?;
    dispatch_peer(
        cfg,
        db,
        (uid, true),
        (&envelope["request"], &digest),
        None,
        None,
        None,
    )
}

/// Exercise dispatch for a peer whose cgroup is not the verified resident unit.
#[cfg(test)]
fn dispatch(
    cfg: &Settings,
    db: &mut Connection,
    uid: u32,
    envelope: &Value,
    policy_bytes: Option<&[u8]>,
    forget_state: Option<&mut ForgetState>,
) -> Result<Value> {
    let digest = capability_digest(&cfg.scope, envelope)?;
    dispatch_peer(
        cfg,
        db,
        (uid, false),
        (&envelope["request"], &digest),
        policy_bytes,
        forget_state,
        None,
    )
}

/// Enforce the configured grant and use the exact socket policy snapshot for dispatch.
/// The peer is the kernel-reported UID and whether its cgroup is the verified
/// resident unit. Scheduler operations require that verified resident peer.
fn dispatch_peer(
    cfg: &Settings,
    db: &mut Connection,
    (uid, resident): (u32, bool),
    (input, digest): (&Value, &str),
    policy_bytes: Option<&[u8]>,
    forget_state: Option<&mut ForgetState>,
    lease: Option<&fs::File>,
) -> Result<Value> {
    let scope = &cfg.scope;
    let op = field(input, "op")?;
    ensure!(
        input
            .get("workspace")
            .is_none_or(|value| value == &scope.workspace),
        "wrong project"
    );
    ensure!(
        !scheduler_operation(op) || resident,
        "vacuum requires resident peer"
    );
    // Promotion phases carry the principal the resident bound from its capability.
    ensure!(
        !matches!(op, "promote" | "acknowledge" | "reconcile")
            || input["principal"].as_str() == Some(scope.principal.as_str()),
        "consolidation principal mismatch"
    );
    ensure!(startup_granted(cfg, uid, digest, op), "permission denied");
    let semantic_browse = op == "browse" && input["args"]["mode"] == "semantic";
    let allowed = if semantic_browse
        || matches!(
            op,
            "semantic"
                | "prepare"
                | "complete"
                | "promote"
                | "owner_apply"
                | "pending"
                | "review"
                | "assert_owner"
                | "timeline"
        ) {
        let events = archive::read(db, scope)?;
        let count = events.len();
        let visible = visible(scope, db, events, policy_bytes, false)?;
        ensure!(
            visible.len() == count
                || matches!(op, "browse" | "assert_owner" | "timeline" | "pending"),
            "source revoked, invalidate derived state first"
        );
        visible
    } else {
        Vec::new()
    };
    match op {
        "archive_maintain" => {
            ensure!(
                forget_state.is_some() && lease.is_some(),
                "archive maintenance requires a guarded forget ledger"
            );
            ensure!(
                input["deadline_ms"]
                    .as_i64()
                    .is_some_and(|deadline| crate::agents::now_ms() < deadline),
                "maintenance window closed"
            );
            let mut report = maintenance::run(db, scope, field(input, "day")?)?;
            if let Some(cold) = &cfg.cold
                && report["complete"] == true
            {
                let bytes = policy_bytes.context("missing archive policy")?;
                let state = forget_state.context("missing ledger")?;
                let deadline = input["deadline_ms"].as_i64().context("missing deadline")?;
                let result = cold.run(
                    db,
                    scope,
                    &mut state.ledger,
                    bytes,
                    crate::agents::now_ms(),
                    || {
                        ensure!(
                            crate::agents::now_ms() < deadline
                                && policy::read_trusted(&cfg.policy)? == bytes,
                            "cold maintenance lease or policy expired"
                        );
                        Ok(())
                    },
                )?;
                report["complete"] = result["complete"].clone();
                report["cold"] = result;
            }
            Ok(report)
        }
        "stats" => {
            ensure!(
                input.as_object().is_some_and(|fields| fields.len() == 1),
                "stats accepts no arguments"
            );
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
            let now_ms = i64::try_from(now.as_millis())?;
            let mut result = archive_stats::read(db, scope, now_ms)?;
            if cfg.cold.is_some() {
                let ledger = &mut forget_state.context("missing cold ledger")?.ledger;
                result["cold"] = cold::report(ledger.cold_db(db, scope)?)?;
            }
            result["as_of_ms"] = json!(now_ms);
            result["dry_run"] = json!(true);
            Ok(result)
        }

        "checkpoint" => {
            let stream = field(input, "stream")?;
            let offset = archive::checkpoint(db, scope, stream)?;
            let boundary=db.query_row("SELECT boundary FROM consolidation_checkpoints WHERE workspace=?1 AND principal=?2 AND stream=?3",params![scope.workspace,scope.principal,stream],|r|r.get::<_,String>(0)).optional()?.unwrap_or_default();
            Ok(json!({"offset":offset,"boundary":boundary}))
        }
        "ingest" | "projection" => ingest(db, scope, input, op == "projection", policy_bytes),
        "forget" => {
            let session = field(input, "session")?;
            let mut forget_state = forget_state;
            let (removed, pending) = match forget_state.as_deref_mut() {
                Some(state) => state.forget(db, session)?,
                None => (storage::forget(db, scope, session)?, wal_pending(db)?),
            };
            let mut answer = json!({"removed":removed,"wal_pending":pending});
            if cfg.cold.is_some()
                && let Some(state) = forget_state
            {
                let keys = state.ledger.cold_db(db, scope)?;
                answer["forget_receipt"] = json!(cold::receipt(keys)?);
                answer["pending_cold_deletes"] = cold::report(keys)?["pending_delete"].clone();
            }
            Ok(answer)
        }
        "prepare" => {
            let day = field(input, "day")?;
            ensure!(
                chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok(),
                "invalid cycle date"
            );
            if input.get("id").is_some() {
                return cycle::exact(db, scope, &allowed, field(input, "id")?);
            }
            if let Some(provider) = &cfg.embedding
                && !local_encoder::local(provider)
                && !allowed.is_empty()
            {
                // The service holds the archive lock across indexing and purge. Recheck
                // the externally managed policy before and after each provider batch.
                let visibility_policy =
                    policy_bytes.context("missing authenticated archive policy")?;
                let check_policy = || {
                    let (_, current_policy) =
                        policy::authorize_with_policy(&cfg.policy, scope, uid, digest, input)?;
                    ensure!(
                        current_policy == visibility_policy,
                        "archive policy changed during embedding"
                    );
                    Ok(())
                };
                check_policy()?;
                let redactor = Redactor::with_key(std::env::var("OPENAI_API_KEY").ok())?;
                let encoder = crate::registry::embedder(provider, &redactor, false)
                    .context("provider unavailable")?;
                semantic::index(
                    db,
                    scope,
                    &allowed,
                    &serde_json::to_string(provider)?,
                    |texts| {
                        check_policy()?;
                        let vectors = encoder.embed(texts)?.vectors;
                        check_policy()?;
                        Ok(vectors)
                    },
                )?;
                check_policy()?;
            }
            cycle::prepare(db, scope, &allowed, day, MAX_CYCLE_BYTES)
        }
        "complete" => Ok(
            json!({"review":cycle::complete(db,scope,field(input,"id")?,&allowed,&input["proposals"])?}),
        ),
        "promote" => {
            let reserved = application::promote(
                db,
                scope,
                field(input, "id")?,
                &allowed,
                &input["proposals"],
            )?;
            Ok(json!({"applications": serde_json::to_value(reserved)?}))
        }
        "acknowledge" => {
            let invalid = || anyhow::anyhow!("invalid consolidation acknowledgement");
            match (input.get("result"), input.get("absent")) {
                (Some(result), None) => {
                    let result =
                        application::NotesResult::deserialize(result).map_err(|_| invalid())?;
                    let receipt = application::record_promotion(db, scope, &result)?;
                    Ok(json!({"receipt": serde_json::to_value(receipt)?}))
                }
                (None, Some(absent)) => {
                    let absent =
                        application::RecoveryRequest::deserialize(absent).map_err(|_| invalid())?;
                    Ok(json!({"released": application::release(db, scope, &absent)?}))
                }
                _ => Err(invalid()),
            }
        }
        "reconcile" => {
            let pending = application::pending_recoveries(db, scope, application::RECONCILE_LIMIT)?;
            Ok(json!({"pending": serde_json::to_value(pending)?}))
        }
        "owner_apply" | "owner_undo" | "owner_recover" => {
            let lease = lease.context("missing protected archive lease")?;
            let endpoint = cfg
                .notes_writer
                .as_ref()
                .context("protected notes writer is disabled")?;
            let policy_bytes = policy_bytes.context("missing authenticated owner policy")?;
            owner::execute(db, scope, &allowed, op, input, |request| {
                let (_, current_policy) =
                    policy::authorize_with_policy(&cfg.policy, scope, uid, digest, input)?;
                ensure!(
                    current_policy == policy_bytes,
                    "archive policy changed during approval"
                );
                endpoint.call(scope, uid, lease, request)
            })
        }
        "pending" => review::filtered(db, scope, &allowed, input.get("id"), input.get("day")),
        "review" => review::decide(
            db,
            scope,
            field(input, "id")?,
            field(input, "action")?,
            field(input, "reason")?,
        ),
        "assert_owner" => {
            let policy_bytes = policy_bytes.context("missing authenticated archive policy")?;
            let owner = authority::OwnerReview::from_authenticated_operation(
                scope,
                uid,
                policy_bytes,
                authority::OwnerOperation::Assert,
            );
            let assertion = authority::ReviewInput::deserialize(&input["assertion"])
                .map_err(|_| anyhow::anyhow!("invalid owner assertion"))?;
            Ok(json!({"inserted": authority::assert_owner(db, &owner, &allowed, assertion)?}))
        }
        "withdraw_owner" => {
            let policy_bytes = policy_bytes.context("missing authenticated archive policy")?;
            let owner = authority::OwnerReview::from_authenticated_operation(
                scope,
                uid,
                policy_bytes,
                authority::OwnerOperation::Withdraw,
            );
            Ok(json!({"withdrawn": authority::withdraw(db, &owner, field(input, "id")?)?}))
        }
        "timeline" => {
            let policy_bytes = policy_bytes.context("missing authenticated archive policy")?;
            let assertions = authority::verified_assertions(db, scope, policy_bytes, &allowed)?;
            timeline::render(scope, assertions, &input["args"])
        }
        "clear_vectors" => {
            semantic::purge(db, scope)?;
            Ok(json!({"cleared":true}))
        }
        "browse" if semantic_browse => {
            let args = &input["args"];
            let query = local_index::semantic_query(args)?;
            let provider = cfg.embedding.as_ref().context("semantic search disabled")?;
            let vector = local_encoder::query(provider, query)?;
            let (_, current) =
                policy::authorize_with_policy(&cfg.policy, scope, uid, digest, input)?;
            ensure!(
                Some(current.as_slice()) == policy_bytes,
                "archive policy changed during search"
            );
            local_index::browse(
                db,
                scope,
                &allowed,
                &serde_json::to_string(provider)?,
                &vector,
                args,
            )
        }
        "browse" => browse_archive(db, scope, &input["args"], policy_bytes),
        "read" => {
            let args = &input["args"];
            let session = args["session"].as_str();
            let as_of = args["as_of"].as_i64().unwrap_or(i64::MAX);
            let events = match session {
                Some(session) => archive::read_session(db, scope, session, as_of)?,
                None => archive::read(db, scope)?,
            };
            let events = visible(scope, db, events, policy_bytes, session.is_some())?;
            let body = recall::render(
                &events,
                field(input, "tool")?,
                args["query"].as_str().unwrap_or_default(),
                session,
                as_of,
                usize::try_from(args["offset"].as_u64().unwrap_or(0))?,
                usize::try_from(args["limit"].as_u64().unwrap_or(10))?,
            )?;
            Ok(Value::String(body))
        }
        "semantic" => {
            let provider = cfg.embedding.as_ref().context("semantic search disabled")?;
            if local_encoder::local(provider) {
                let vector = local_encoder::query(provider, field(input, "query")?)?;
                let (_, current) =
                    policy::authorize_with_policy(&cfg.policy, scope, uid, digest, input)?;
                ensure!(
                    Some(current.as_slice()) == policy_bytes,
                    "archive policy changed during search"
                );
                return Ok(json!(semantic::search_visible(
                    db,
                    scope,
                    &allowed,
                    &serde_json::to_string(provider)?,
                    &vector,
                    20
                )?));
            }
            let redactor = Redactor::with_key(std::env::var("OPENAI_API_KEY").ok())?;
            let encoder = crate::registry::embedder(provider, &redactor, false)
                .context("provider unavailable")?;
            let vector = encoder.embed(&[redactor.text(field(input, "query")?)])?;
            let ids = semantic::search(
                db,
                scope,
                &serde_json::to_string(provider)?,
                vector.vectors.first().context("missing vector")?,
                20,
            )?;
            Ok(json!(ids))
        }
        _ => bail!("unknown operation"),
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

/// Only the trusted projection grant can submit correspondence. Native calls cannot assert owner identity.
fn ingest(
    db: &mut Connection,
    scope: &Scope,
    input: &Value,
    projection: bool,
    policy_bytes: Option<&[u8]>,
) -> Result<Value> {
    let stream = field(input, "stream")?;
    let expected = input["expected"].as_i64().context("missing checkpoint")?;
    let next = input["next"].as_i64().context("missing next position")?;
    let boundary = field(input, "boundary")?;
    let skipped = input["skipped"].as_i64().unwrap_or(0);
    ensure!(
        stream.len() == 64
            && boundary.len() == 64
            && stream
                .bytes()
                .chain(boundary.bytes())
                .all(|b| b.is_ascii_hexdigit())
            && skipped >= 0
            && next > expected,
        "invalid stream"
    );
    let redactor = Redactor::with_key(None)?;
    let mut events = Vec::new();
    let mut proofs = std::collections::HashMap::new();
    for row in input["events"].as_array().context("missing events")? {
        let mut event = if projection {
            sources::project_enrolled(scope, &row["binding"], &row["row"], |id| {
                policy_bytes.is_some_and(|bytes| policy::primary_target(scope, bytes, id))
            })
            .context("inadmissible projection")?
        } else {
            let ev: Event = serde_json::from_value(row.clone())?;
            ensure!(
                ev.id.starts_with(&format!("{stream}:"))
                    && ev.kind == "message"
                    && matches!(ev.actor.as_str(), "agent" | "unknown")
                    && matches!(ev.origin.as_str(), "primary" | "native_child"),
                "invalid native event"
            );
            ev
        };
        ensure!(
            event.at >= 0 && valid(&redactor, &event.session) && valid(&redactor, &event.id),
            "invalid event identity"
        );
        if !storage::forgotten(db, scope, &event.session)? {
            event.text = redactor.text(&event.text);
            if projection {
                proofs.insert(event.id.clone(), policy::row_digest(&row["row"])?);
            }
            events.push(event);
        }
    }
    let inserted = archive::ingest_proven(
        db,
        scope,
        stream,
        (expected, next),
        &events,
        (boundary, skipped),
        &proofs,
    )?;
    Ok(json!({"inserted":inserted}))
}

/// Scan authorized rows and assemble one Hub response within a single database snapshot.
fn browse_archive(
    db: &Connection,
    scope: &Scope,
    args: &Value,
    policy_bytes: Option<&[u8]>,
) -> Result<Value> {
    use archive_scan::{PageLimits, SessionWindow};

    let tx = db.unchecked_transaction()?;
    let scan = |mut visibility: Option<revocation::Visibility<'_>>| {
        let mut proofs = tx.prepare_cached(
            "SELECT proof FROM consolidation_evidence WHERE workspace=?1 AND principal=?2 AND id=?3",
        )?;
        let limits = PageLimits {
            events: 256,
            bytes: archive::READ_BYTE_LIMIT,
        };
        browse::browse(args, |session, direction, visit| {
            let window = session.map(|session| SessionWindow {
                session,
                as_of: i64::MAX,
            });
            archive_scan::visit_until(&tx, scope, direction, limits, window, |event, _| {
                if let Some(visibility) = &mut visibility
                    && !row_visible(scope, visibility, &mut proofs, &event)?
                {
                    return Ok(true);
                }
                visit(event)
            })
        })
    };
    let reply = match policy_bytes {
        Some(bytes) => {
            revocation::with_visibility(bytes, scope, |visibility| scan(Some(visibility)))?
        }
        #[cfg(test)]
        None => scan(None)?,
        #[cfg(not(test))]
        None => bail!("missing authenticated archive policy"),
    };
    tx.commit()?;
    Ok(reply)
}

/// Check row enrollment and any projection proof in the scanner's snapshot.
fn row_visible(
    scope: &Scope,
    visibility: &mut revocation::Visibility<'_>,
    proofs: &mut rusqlite::Statement<'_>,
    event: &Event,
) -> Result<bool> {
    let proof: Option<String> = if visibility.needs_proof(event) {
        proofs
            .query_row(params![scope.workspace, scope.principal, event.id], |r| {
                r.get(0)
            })
            .optional()?
    } else {
        None
    };
    Ok(visibility.allows(scope, event, proof.as_deref()))
}

/// Apply the request's policy snapshot and load only relevant proofs for session reads.
fn visible(
    scope: &Scope,
    db: &Connection,
    events: Vec<Event>,
    policy_bytes: Option<&[u8]>,
    selected_proofs_only: bool,
) -> Result<Vec<Event>> {
    #[cfg(test)]
    if policy_bytes.is_none() {
        return Ok(events);
    }
    let bytes = policy_bytes.context("missing authenticated archive policy")?;
    let proofs = if selected_proofs_only {
        let mut query = db.prepare_cached(
            "SELECT proof FROM consolidation_evidence WHERE workspace=?1 AND principal=?2 AND id=?3",
        )?;
        let mut proofs = std::collections::HashMap::new();
        for event in &events {
            if let Some(proof) = query
                .query_row(params![scope.workspace, scope.principal, event.id], |r| {
                    r.get(0)
                })
                .optional()?
            {
                proofs.insert(event.id.clone(), proof);
            }
        }
        proofs
    } else {
        let mut query = db.prepare(
            "SELECT id,proof FROM consolidation_evidence WHERE workspace=?1 AND principal=?2",
        )?;
        query
            .query_map(params![scope.workspace, scope.principal], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<std::collections::HashMap<String, String>>>()?
    };
    if proofs.is_empty() {
        revocation::filter(bytes, scope, events)
    } else {
        revocation::filter_pinned(bytes, scope, events, &proofs)
    }
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    #[test]
    fn large_index_rows_make_progress_without_overloading_the_next_request() {
        let event = Event {
            id: "id".into(),
            session: "chat".into(),
            origin: "primary".into(),
            actor: "agent".into(),
            at: 1,
            kind: "message".into(),
            text: "ю".repeat(8192),
        };
        let rows = [event.clone(), event];
        assert_eq!(batch_len(&rows, 16 * 1024), 1);
        assert_eq!(batch_len(&rows, 1), 1);
        assert_eq!(batch_len(&rows, 32 * 1024), 2);
        assert_eq!(batch_len(&[], 1), 0);
    }

    const WORKSPACE: &str = "synthetic.workspace";

    #[test]
    fn scheduler_peer_requires_the_exact_system_cgroup() {
        assert!(resident_cgroup("0::/system.slice/agent-memory.service\n"));
        for invalid in [
            "1:cpu:/system.slice/agent-memory.service\n",
            "0::/system.slice/agent-memory.service/worker\n",
            "0::/system.slice/agent-memory.service-other\n",
            "0::/user.slice/agent-memory.service\n",
        ] {
            assert!(!resident_cgroup(invalid));
        }
        assert!(require_resident_peer(None).is_err());
        assert!(require_resident_peer(Some(0)).is_err());
    }

    #[test]
    fn scheduler_capability_absence_and_configuration_errors_are_distinct() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(format!("{WORKSPACE}.toml"));
        let prepare = json!({"op":"prepare","day":"2026-12-11"});
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare)?.is_none());
        assert!(scheduler_client(directory.path(), "../elsewhere", &prepare).is_err());
        assert!(scheduler_client(directory.path(), WORKSPACE, &json!({"op":"browse"})).is_err());
        assert!(
            scheduler_client(
                directory.path(),
                WORKSPACE,
                &json!({"op":"prepare","workspace":"other"}),
            )
            .is_err()
        );

        symlink(directory.path().join("absent.toml"), &path)?;
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare).is_err());
        fs::remove_file(&path)?;
        let mut file = fs::OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&path)?;
        writeln!(file, "invalid client TOML")?;
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare).is_err());
        let config = |workspace| {
            format!(
                "workspace = {workspace:?}\nsocket = \"/synthetic/archive.sock\"\nserver_uid = 4100\ntoken = \"synthetic-vacuum-capability-for-tests\"\n"
            )
        };
        fs::write(&path, config("other"))?;
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare).is_err());
        fs::write(&path, config(WORKSPACE))?;
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare)?.is_some());
        for op in ["complete", "promote", "acknowledge", "reconcile"] {
            let request = json!({ "op": op });
            assert!(scheduler_client(directory.path(), WORKSPACE, &request)?.is_some());
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        assert!(scheduler_client(directory.path(), WORKSPACE, &prepare).is_err());
        Ok(())
    }

    /// Only a valid principal in a safe capability enables assisted promotion.
    #[test]
    fn scheduler_principal_enables_promotion_only_when_valid() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let scope = |directory: &Path| scheduler_scope_in(directory, WORKSPACE);
        assert!(scope(directory.path())?.is_none());
        let path = directory.path().join(format!("{WORKSPACE}.toml"));
        let base = format!(
            "workspace = {WORKSPACE:?}\nsocket = \"/synthetic/archive.sock\"\nserver_uid = 4100\ntoken = \"synthetic-vacuum-capability-for-tests\"\n"
        );
        fs::OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&path)?
            .write_all(base.as_bytes())?;
        assert!(scope(directory.path())?.is_none(), "preview-only");
        // TOML values: empty, a control character and a secret-shaped principal.
        for invalid in [
            r#""""#,
            r#""bad\u0007principal""#,
            r#""sk-syntheticsecretvalue""#,
        ] {
            fs::write(&path, format!("{base}principal = {invalid}\n"))?;
            assert!(scope(directory.path()).is_err(), "{invalid}");
        }
        fs::write(
            &path,
            format!("{base}principal = \"synthetic-principal\"\n"),
        )?;
        assert_eq!(
            scope(directory.path())?,
            Some(Scope {
                workspace: WORKSPACE.into(),
                principal: "synthetic-principal".into(),
            })
        );
        assert!(scheduler_scope_in(directory.path(), "../elsewhere").is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(scope(directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn granted_lexical_prepare_and_complete_use_the_frozen_cycle() -> Result<()> {
        let uid = 4200;
        let token = "synthetic-vacuum-capability-for-tests";
        let cfg = Settings {
            policy: PathBuf::from("fixture-only"),
            archive_uid: 4100,
            scope: Scope {
                workspace: WORKSPACE.into(),
                principal: "synthetic-principal".into(),
            },
            directory: PathBuf::new(),
            socket: PathBuf::new(),
            grants: vec![Grant {
                uid,
                token_sha256: format!("{:x}", Sha256::digest(token)),
                permissions: vec!["prepare".into(), "complete".into(), "pending".into()],
            }],
            forget_ledger: None,
            notes_writer: None,
            cold: None,
            embedding: None,
        };
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let stream = "a".repeat(64);
        let uncited_stream = "b".repeat(64);
        let unrelated_stream = "c".repeat(64);
        let event = Event {
            id: format!("{stream}:0"),
            session: "synthetic-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 0,
            text: "A synthetic observation.".into(),
        };
        let uncited = Event {
            id: format!("{uncited_stream}:1"),
            at: 1,
            ..event.clone()
        };
        archive::ingest(
            &mut db,
            &cfg.scope,
            &stream,
            0,
            1,
            std::slice::from_ref(&event),
        )?;
        archive::ingest(
            &mut db,
            &cfg.scope,
            &uncited_stream,
            0,
            1,
            std::slice::from_ref(&uncited),
        )?;
        let envelope = |request| json!({"workspace":WORKSPACE, "token":token, "request":request});
        let day = "2026-12-11";
        let prepare = envelope(json!({"op":"prepare","day":day}));
        assert!(handle(&cfg, &mut db, uid + 1, &prepare).is_err());
        let batch = handle(&cfg, &mut db, uid, &prepare)?;
        let id = field(&batch, "id")?;
        assert!(
            handle(
                &cfg,
                &mut db,
                uid,
                &envelope(json!({"op":"prepare","day":day,"id":"unknown"})),
            )
            .is_err()
        );
        assert!(
            handle(
                &cfg,
                &mut db,
                uid,
                &envelope(json!({"op":"prepare","id":id})),
            )
            .is_err()
        );
        let exact = envelope(json!({"op":"prepare","day":day,"id":id}));
        assert_eq!(handle(&cfg, &mut db, uid, &exact)?, batch);
        let complete = envelope(json!({"op":"complete","id":id,"proposals":[{
            "kind": "fact", "target": "Synthetic observation",
            "evidence": [{"id": event.id, "quote": "A synthetic observation."}]
        }]}));
        assert!(
            handle(&cfg, &mut db, uid, &complete)?
                .get("review")
                .is_some()
        );
        assert!(handle(&cfg, &mut db, uid, &prepare)?.is_null());
        assert_eq!(handle(&cfg, &mut db, uid, &exact)?, batch);

        // `pending` selects one cycle by an exact string ID. Only an omitted
        // ID lists every cycle; a present ID of another type is refused.
        let pending = handle(&cfg, &mut db, uid, &envelope(json!({"op":"pending"})))?;
        assert_eq!(pending.as_array().map(Vec::len), Some(1));
        assert_eq!(
            handle(
                &cfg,
                &mut db,
                uid,
                &envelope(json!({"op":"pending","id":id}))
            )?,
            pending
        );
        assert_eq!(
            handle(
                &cfg,
                &mut db,
                uid,
                &envelope(json!({"op":"pending","id":"0".repeat(32)})),
            )?,
            json!([])
        );
        for wrong in [json!(null), json!(7), json!({"id": id}), json!("")] {
            assert!(
                handle(
                    &cfg,
                    &mut db,
                    uid,
                    &envelope(json!({"op":"pending","id":wrong}))
                )
                .is_err()
            );
        }
        let unrelated = Event {
            id: format!("{unrelated_stream}:2"),
            ..event.clone()
        };
        archive::ingest(&mut db, &cfg.scope, &unrelated_stream, 0, 1, &[unrelated])?;
        let native = |id: &str| json!({"kind":"native", "id":id, "session":event.session, "origin":"primary"});
        let policy = |streams| {
            serde_json::to_vec(&json!({
                "version":1, "workspace":WORKSPACE, "principal":cfg.scope.principal,
                "archive_uid":4100, "worker_uids":[uid], "grants":[], "streams":streams
            }))
        };
        let allowed = policy(vec![native(&stream), native(&uncited_stream)])?;
        let revoked = policy(vec![native(&stream)])?;
        let read = |db: &mut Connection, selector: Value, bytes: &[u8]| {
            dispatch(&cfg, db, uid, &envelope(selector), Some(bytes), None)
        };
        assert_eq!(read(&mut db, json!({"op":"pending"}), &allowed)?, pending);
        // A different night freezes the previously unrelated event.
        let other_day = "2026-12-12";
        let other_batch = handle(
            &cfg,
            &mut db,
            uid,
            &envelope(json!({"op":"prepare","day":other_day})),
        )?;
        let other_id = field(&other_batch, "id")?;
        let other_complete = envelope(json!({"op":"complete","id":other_id,"proposals":[{
            "kind":"fact", "target":"Other observation",
            "evidence":[{"id":format!("{unrelated_stream}:2"), "quote":event.text}]
        }]}));
        handle(&cfg, &mut db, uid, &other_complete)?;
        let by_id = json!({"op":"pending","id":id});
        let by_day = json!({"op":"pending","day":day});
        assert_eq!(read(&mut db, by_id.clone(), &allowed)?, pending);
        assert_eq!(read(&mut db, by_day.clone(), &allowed)?, pending);
        assert!(read(&mut db, json!({"op":"pending","day":other_day}), &allowed).is_err());
        assert!(read(&mut db, json!({"op":"pending"}), &allowed).is_err());
        assert!(read(&mut db, by_day.clone(), &revoked).is_err());
        assert!(read(&mut db, by_id, &revoked).is_err());
        assert!(
            dispatch_peer(
                &cfg,
                &mut db,
                (uid, true),
                (&prepare["request"], &cfg.grants[0].token_sha256),
                Some(&allowed),
                None,
                None
            )
            .is_err()
        );
        db.execute(
            "DELETE FROM consolidation_events WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
            params![cfg.scope.workspace, cfg.scope.principal, uncited.id],
        )?;
        assert!(read(&mut db, by_day, &allowed).is_err());
        Ok(())
    }

    /// The verified resident reserves, applies, acknowledges and reconciles one
    /// promotion through granted phases. An unverified peer, another UID and a
    /// missing or foreign principal are refused before the archive changes.
    #[test]
    fn granted_promotion_phases_round_trip_through_dispatch() -> Result<()> {
        use crate::consolidation::application::{ApplyRequest, Preparation};
        use agent_memory_core::notes::{Author, Limits, open_writable, write};

        let uid = 4200;
        let token = "synthetic-vacuum-capability-for-tests";
        let principal = "synthetic-principal";
        let cfg = Settings {
            policy: PathBuf::from("fixture-only"),
            archive_uid: 4100,
            scope: Scope {
                workspace: WORKSPACE.into(),
                principal: principal.into(),
            },
            directory: PathBuf::new(),
            socket: PathBuf::new(),
            grants: vec![Grant {
                uid,
                token_sha256: format!("{:x}", Sha256::digest(token)),
                permissions: ["prepare", "complete", "promote", "acknowledge", "reconcile"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            }],
            forget_ledger: None,
            notes_writer: None,
            cold: None,
            embedding: None,
        };
        let mut db = Connection::open_in_memory()?;
        archive::init(&db)?;
        let event = Event {
            id: "synthetic-event".into(),
            session: "synthetic-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 0,
            text: "A synthetic observation.".into(),
        };
        let visible = std::slice::from_ref(&event);
        archive::ingest(&mut db, &cfg.scope, "synthetic-stream", 0, 1, visible)?;
        let envelope = |request| json!({"workspace":WORKSPACE, "token":token, "request":request});
        let prepare = envelope(json!({"op":"prepare","day":"2026-12-11"}));
        let batch = handle(&cfg, &mut db, uid, &prepare)?;
        let id = field(&batch, "id")?.to_owned();
        let proposals = json!([{
            "kind": "fact", "target": "Synthetic observation",
            "evidence": [{"id": event.id, "quote": event.text}]
        }]);
        let complete = envelope(json!({"op":"complete","id":id,"proposals":proposals}));
        handle(&cfg, &mut db, uid, &complete)?;

        let promote = envelope(json!({
            "op":"promote","id":id,"proposals":proposals,"principal":principal
        }));
        let reconcile = envelope(json!({"op":"reconcile","principal":principal}));
        assert!(dispatch(&cfg, &mut db, uid, &promote, None, None).is_err());
        assert!(dispatch(&cfg, &mut db, uid, &reconcile, None, None).is_err());
        assert!(handle(&cfg, &mut db, uid + 1, &promote).is_err());
        let mut foreign = promote.clone();
        foreign["request"]["principal"] = json!("other");
        assert!(handle(&cfg, &mut db, uid, &foreign).is_err());
        foreign["request"]
            .as_object_mut()
            .context("synthetic request")?
            .remove("principal");
        assert!(handle(&cfg, &mut db, uid, &foreign).is_err());
        assert_eq!(
            handle(&cfg, &mut db, uid, &reconcile)?,
            json!({"pending":[]})
        );

        let reply = handle(&cfg, &mut db, uid, &promote)?;
        let mut reserved = Vec::<Preparation<ApplyRequest>>::deserialize(&reply["applications"])?;
        let (Some(Preparation::Dispatch(request)), true) = (reserved.pop(), reserved.is_empty())
        else {
            bail!("expected one promotion request");
        };
        let pending = handle(&cfg, &mut db, uid, &reconcile)?;
        assert_eq!(pending["pending"].as_array().map(Vec::len), Some(1));

        // The resident applies exactly the draft it derived from the same evidence.
        let notes = tempfile::tempdir()?;
        let mut store = open_writable(&notes.path().join("notes.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = write::Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: 1_796_000_000_000,
            workspace: WORKSPACE,
            batch: None,
        };
        let expected = promotion::candidates(visible, &proposals)?;
        let author = Author::cli(uid);
        let result = application::apply_promotion(
            &mut store, &cfg.scope, &ctx, &author, &request, &id, &expected,
        )?;
        let acknowledge = envelope(json!({
            "op":"acknowledge","principal":principal,"result":serde_json::to_value(&result)?
        }));
        assert!(dispatch(&cfg, &mut db, uid, &acknowledge, None, None).is_err());
        let receipt = handle(&cfg, &mut db, uid, &acknowledge)?;
        assert_eq!(
            receipt["receipt"]["applied"],
            serde_json::to_value(result.applied())?
        );
        assert_eq!(
            handle(&cfg, &mut db, uid, &reconcile)?,
            json!({"pending":[]})
        );
        let settled = handle(&cfg, &mut db, uid, &promote)?;
        assert!(settled["applications"][0].get("recorded").is_some());
        Ok(())
    }
}

/// Resolve a Codex thread from the host's per-call metadata. A child never inherits
/// the parent's session. The session selector is not a substitute for an archive grant.
fn native_thread(meta: Option<&Value>) -> Result<String> {
    let raw = meta.context("missing turn metadata")?;
    let parsed;
    let turn = if let Some(text) = raw.as_str() {
        ensure!(text.len() <= 65536, "oversized metadata");
        parsed = serde_json::from_str::<Value>(text)?;
        &parsed
    } else {
        raw
    };
    let id = super::hook_dispatch::session_id(&turn["thread_id"]).context("missing thread")?;
    ensure!(
        turn["parent_thread_id"].as_str() != Some(id),
        "ambiguous parent"
    );
    Ok(id.to_owned())
}

/// Use the same private per-session configuration as native capture. The default
/// MCP never takes client paths or selects credentials from model arguments.
pub(crate) fn conversation_handler(
    explicit: Option<&Path>,
    cwd: &Path,
    workspace: Option<&str>,
) -> Result<Option<agent_memory_mcp::ConversationHandler>> {
    let workspace = workspace.map(str::to_owned);
    let cwd = cwd.to_owned();
    let explicit = explicit.map(Path::to_owned);
    if let Some(path) = explicit.as_deref() {
        let c: Client = settings(path)?;
        ensure!(
            workspace.as_ref().is_none_or(|name| name == &c.workspace),
            "archive workspace mismatch"
        );
    } else if std::env::var_os("AGENT_MEMORY_HERMETIC").is_some() {
        return Ok(None);
    }
    Ok(Some(std::sync::Arc::new(move |tool, mut args, meta| {
        let c: Client = if let Some(path) = explicit.as_deref() {
            settings(path)?
        } else {
            let id = native_thread(meta.as_ref())?;
            ensure!(
                args.get("session").is_none_or(|s| s == &id),
                "session mismatch"
            );
            args["session"] = json!(id);
            let uid = rustix::process::geteuid().as_raw();
            let path = PathBuf::from(format!(
                "/etc/agent-memory-conversations/clients/{uid}/{id}.toml"
            ));
            let c: Client = settings(&path)?;
            let root = c.root.as_deref().context("missing project root")?;
            ensure!(
                root.is_absolute() && cwd.starts_with(root.canonicalize()?),
                "archive root mismatch"
            );
            ensure!(c.codex.is_some(), "wrong host");
            c
        };
        ensure!(
            workspace.as_ref().is_none_or(|name| name == &c.workspace),
            "archive workspace mismatch"
        );
        let text = c.send(json!({"op":"read","tool":tool,"args":args}))?;
        Ok(text
            .as_str()
            .context("missing conversation text")?
            .to_owned())
    })))
}

#[cfg(test)]
mod native_thread_tests {
    use super::*;
    #[test]
    fn resolves_only_the_calling_thread() -> Result<()> {
        let meta = json!({"thread_id":"child","parent_thread_id":"root"});
        assert_eq!(native_thread(Some(&meta))?, "child");
        assert_eq!(native_thread(Some(&json!(meta.to_string())))?, "child");
        assert!(native_thread(Some(&json!({"parent_thread_id":"root"}))).is_err());
        assert!(native_thread(Some(&json!({"thread_id":"../x"}))).is_err());
        assert!(
            native_thread(Some(&json!({"thread_id":"root","parent_thread_id":"root"}))).is_err()
        );
        assert!(native_thread(None).is_err());
        Ok(())
    }
}
