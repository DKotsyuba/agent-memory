//! Owner-authenticated Unix service and MCP client dispatch.

use std::{
    collections::{BTreeSet, VecDeque},
    env, fs,
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, lchown},
        net::UnixStream as BlockingStream,
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_memory_core::{graph, query_cache::QueryCache, redact::Redactor, search::Search, store};
use agent_memory_mcp::{
    ExchangeError, MAX_FRAME, MAX_TEXT, Method, Page, Request, ResidentError, Response, Selection,
    VERSION,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
};

use crate::{
    Cli, Operation, build,
    config::{self, EmbeddingConfig, Workspace},
    registry,
};

const READERS: usize = 2;
const PAGE_BYTES: usize = MAX_TEXT - 160;

/// Launch transport modes without holding the terminal stdout lock across MCP stdio.
pub(super) fn run(cli: Cli) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let settings = config::resident_settings(cli.service_config.as_deref())?;
            let socket = match &cli.command {
                Operation::Serve { socket, .. }
                | Operation::Mcp { socket }
                | Operation::Refresh { socket } => socket
                    .clone()
                    .or(settings.socket.clone())
                    .unwrap_or_else(default_socket),
                _ => unreachable!(),
            };
            ensure!(
                socket.is_absolute()
                    && !socket.components().any(|part| part == Component::ParentDir),
                "resident socket must be an absolute path without parent traversal"
            );
            match &cli.command {
                Operation::Serve {
                    workspace_root,
                    refresh_seconds,
                    ..
                } => {
                    listen(
                        &cli,
                        &settings,
                        workspace_root,
                        &socket,
                        refresh_seconds.unwrap_or(settings.refresh_seconds),
                    )
                    .await
                }
                Operation::Refresh { .. } => {
                    let page = agent_memory_mcp::exchange(
                        &socket,
                        resident_uid(&settings, &socket)?,
                        &Request {
                            version: VERSION,
                            selection: Selection {
                                workspace: cli.workspace.clone(),
                                cwd: Some(cli.cwd()?),
                            },
                            cursor: None,
                            method: Method::Refresh,
                        },
                    )
                    .await
                    .map_err(|error| match error {
                        ExchangeError::Absent => {
                            anyhow::anyhow!("agent-memory resident is not running")
                        }
                        ExchangeError::Failed(error) => error,
                    })?;
                    writeln!(io::stdout(), "{}", page.render()?)?;
                    Ok(())
                }
                Operation::Mcp { .. } => mcp(cli, settings, socket).await,
                _ => unreachable!(),
            }
        })
}

impl Cli {
    fn cwd(&self) -> Result<PathBuf> {
        self.root
            .clone()
            .map_or_else(env::current_dir, Ok)?
            .canonicalize()
            .context("resolve workspace working directory")
    }
}

fn default_socket() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(
            || {
                env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
                    })
                    .unwrap_or_else(|| PathBuf::from("/run"))
            },
            PathBuf::from,
        )
        .join("agent-memory/memory.sock")
}

struct Target {
    workspace: Workspace,
    service_config: Option<PathBuf>,
    bm25: bool,
}

impl Target {
    /// Resolve credentials at the workspace boundary and keep them inside the redactor.
    fn context(&self, refresh: bool) -> Result<(EmbeddingConfig, Redactor)> {
        let embedding = EmbeddingConfig::resolve(&self.workspace, self.service_config.as_deref())?;
        let state = self
            .workspace
            .db
            .parent()
            .context("missing workspace state directory")?
            .canonicalize()?;
        let key = embedding.read_key(&state);
        let key = if refresh {
            key?
        } else {
            key.unwrap_or_else(|error| {
                eprintln!("embedding credential unavailable: {error:#}");
                None
            })
        };
        let redactor = Redactor::with_key(key)?;
        ensure!(
            agent_memory_core::redact::safe_identifier(&redactor, &embedding.provider.base_url)
                && agent_memory_core::redact::safe_identifier(&redactor, &embedding.provider.model),
            "embedding provider URL and model must not contain credentials"
        );
        Ok((embedding, redactor))
    }
}

/// Pin the peer UID explicitly or derive it from a protected shared runtime directory.
fn resident_uid(settings: &config::ResidentSettings, socket: &Path) -> Result<u32> {
    if let Some(uid) = settings.socket_uid {
        return Ok(uid);
    }
    let Some(gid) = settings.socket_gid else {
        return Ok(rustix::process::geteuid().as_raw());
    };
    let parent = socket
        .parent()
        .context("missing resident socket directory")?;
    let dir = parent.symlink_metadata().map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            ResidentError::Unauthorized
        } else {
            ResidentError::Unavailable
        }
    })?;
    ensure!(
        dir.is_dir() && dir.gid() == gid && dir.mode() & 0o7777 == 0o750,
        "shared resident socket directory has unexpected ownership or mode"
    );
    let owner = dir.uid();
    for ancestor in parent.ancestors().skip(1) {
        let entry = ancestor.symlink_metadata()?;
        ensure!(
            entry.is_dir()
                && (entry.uid() == 0 || entry.uid() == owner)
                && entry.mode() & 0o022 == 0,
            "shared socket has an untrusted ancestor; configure service.socket_uid"
        );
    }
    Ok(owner)
}

/// Follow the nearest registered project even when its worktree lives elsewhere.
fn select<T>(entries: &[T], choice: &Selection, target: impl Fn(&T) -> &Target) -> Result<usize> {
    if let Some(name) = &choice.workspace {
        return entries
            .iter()
            .position(|entry| target(entry).workspace.name == *name)
            .context(ResidentError::Workspace);
    }
    let cwd = choice
        .cwd
        .as_ref()
        .map(|path| -> Result<_> {
            ensure!(path.is_absolute(), ResidentError::Cwd);
            path.canonicalize().context(ResidentError::Cwd)
        })
        .transpose()?;
    if let Some(cwd) = cwd {
        entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let workspace = &target(entry).workspace;
                workspace.selection_depth(&cwd).map(|depth| (depth, i))
            })
            .max()
            .map(|(_, i)| i)
            .context(ResidentError::Cwd)
    } else {
        ensure!(entries.len() == 1, ResidentError::Selection);
        Ok(0)
    }
}

fn targets(
    cli: &Cli,
    settings: &config::ResidentSettings,
    extra: &[PathBuf],
) -> Result<Vec<Arc<Target>>> {
    let mut list = Vec::new();
    if settings.socket_gid.is_none()
        && (cli.root.is_some()
            || cli.index_dir.is_some()
            || (settings.workspaces.is_empty() && extra.is_empty()))
    {
        list.push(config::discover(
            cli.root.as_deref(),
            cli.index_dir.as_deref(),
            cli.workspace.as_deref(),
        )?);
    }
    for path in settings.workspaces.iter().chain(extra) {
        let workspace = config::discover(Some(path), None, None)?;
        ensure!(
            workspace.root == path.canonicalize()?,
            "resident workspace entries must name exact project roots"
        );
        if list.iter().any(|entry| entry.root == workspace.root) {
            continue;
        }
        ensure!(
            !list.iter().any(|entry| entry.name == workspace.name),
            "duplicate resident workspace"
        );
        list.push(workspace);
    }
    Ok(list
        .into_iter()
        .map(|workspace| {
            Arc::new(Target {
                workspace,
                service_config: cli.service_config.clone(),
                bm25: settings.bm25,
            })
        })
        .collect())
}

async fn mcp(cli: Cli, settings: config::ResidentSettings, socket: PathBuf) -> Result<()> {
    let cwd = cli.cwd()?;
    let configured = cli.root.is_some() || !settings.workspaces.is_empty();
    // Discovery waits until fallback, so an MCP client can ask the resident for a
    // named workspace even when its startup cwd has no project.
    let cli = Arc::new(cli);
    let fallback_capacity = Arc::new(Semaphore::new(READERS));
    let backend: agent_memory_mcp::Backend = Arc::new(move |mut request| {
        let socket = socket.clone();
        let cli = Arc::clone(&cli);
        let settings = settings.clone();
        let capacity = Arc::clone(&fallback_capacity);
        Box::pin(async move {
            if request.selection.workspace.is_none() {
                request.selection.workspace.clone_from(&cli.workspace);
            }
            let owner = resident_uid(&settings, &socket)?;
            match agent_memory_mcp::exchange(&socket, owner, &request).await {
                Ok(page) => Ok(page),
                Err(ExchangeError::Failed(error)) => Err(error),
                Err(ExchangeError::Absent) if rustix::process::geteuid().as_raw() != owner => {
                    Err(ResidentError::Unavailable.into())
                }
                Err(ExchangeError::Absent) => {
                    let permit = capacity.try_acquire_owned().context(ResidentError::Busy)?;
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let target = if configured {
                            let entries = targets(&cli, &settings, &[])?;
                            let i = select(&entries, &request.selection, |entry| entry)?;
                            Arc::clone(&entries[i])
                        } else {
                            let workspace = config::discover(
                                request.selection.cwd.as_deref(),
                                None,
                                request.selection.workspace.as_deref(),
                            )
                            .context(ResidentError::Selection)?;
                            Arc::new(Target {
                                workspace,
                                service_config: cli.service_config.clone(),
                                bm25: settings.bm25,
                            })
                        };
                        let (embedding, redactor) = target.context(false)?;
                        let conn = store::readable(&target.workspace.db)
                            .context(ResidentError::NotReady)?;
                        let tx = conn.unchecked_transaction()?;
                        let client =
                            registry::embedder(&embedding.provider, &redactor, target.bm25);
                        let mut search = None;
                        render(
                            &target,
                            &tx,
                            &redactor,
                            ReadInputs {
                                client: client.as_deref(),
                                cache: None,
                                blobs: &mut crate::SourceCache::default(),
                            },
                            &mut search,
                            request,
                            "in-process read-only",
                        )
                    })
                    .await?
                }
            }
        })
    });
    agent_memory_mcp::serve(backend, cwd).await
}

type Reply = oneshot::Sender<Result<Page>>;
type Job = (Request, Reply);

struct Resident {
    target: Arc<Target>,
    readers: [mpsc::Sender<Job>; READERS],
    next_reader: AtomicUsize,
    refresh: mpsc::Sender<()>,
}

impl Resident {
    async fn dispatch(&self, request: Request) -> Result<Page> {
        if matches!(request.method, Method::Refresh) {
            ensure!(
                request.cursor.is_none(),
                "refresh does not accept a continuation"
            );
            let message = match self.refresh.try_send(()) {
                Ok(()) => "Refresh queued",
                Err(mpsc::error::TrySendError::Full(())) => "Refresh already queued",
                Err(mpsc::error::TrySendError::Closed(())) => bail!("refresh worker unavailable"),
            };
            return Ok(Page {
                text: format!("{message} for {}", self.target.workspace.name),
                cursor: None,
            });
        }
        let (reply, result) = oneshot::channel();
        let next = self.next_reader.fetch_add(1, Ordering::Relaxed) % READERS;
        let mut job = (request, reply);
        for lane in 0..READERS {
            match self.readers[(next + lane) % READERS].try_send(job) {
                Ok(()) => return result.await.context("read worker stopped")?,
                Err(error) => job = error.into_inner(),
            }
        }
        Err(ResidentError::Busy.into())
    }
}

type PageKey = ([u8; 32], [u8; 32]);

/// Immutable pages shared by the workspace's SQLite readers.
#[derive(Default)]
struct ResponseCache(RwLock<VecDeque<(PageKey, Page)>>);

impl ResponseCache {
    fn get(&self, generation: [u8; 32], query: [u8; 32]) -> Option<Page> {
        self.0
            .read()
            .ok()?
            .iter()
            .find(|(key, _)| *key == (generation, query))
            .map(|(_, page)| page.clone())
    }

    fn put(&self, generation: [u8; 32], query: [u8; 32], page: &Page) {
        if let Ok(mut pages) = self.0.write() {
            if pages.iter().any(|(key, _)| *key == (generation, query)) {
                return;
            }
            if pages.len() >= 256 {
                pages.pop_front();
            }
            pages.push_back(((generation, query), page.clone()));
        }
    }

    fn clear(&self) {
        if let Ok(mut pages) = self.0.write() {
            pages.clear();
        }
    }
}

fn read_worker(
    target: &Target,
    jobs: &mut mpsc::Receiver<Job>,
    refresh: &watch::Receiver<String>,
    pages: &ResponseCache,
) {
    while let Some((request, reply)) = jobs.blocking_recv() {
        let ready = (|| {
            Ok((
                store::readable(&target.workspace.db)?,
                target.context(false)?,
            ))
        })();
        let (conn, (embedding, redactor)) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                let _ = reply.send(Err(error));
                continue;
            }
        };
        let client = registry::embedder(&embedding.provider, &redactor, target.bm25);
        let cache = client.as_ref().and_then(|_| {
            QueryCache::open(&target.workspace.db.with_file_name("query-cache.sqlite"))
                .map_err(|error| eprintln!("query embedding cache unavailable: {error:#}"))
                .ok()
        });
        let mut search = None;
        let mut blobs = crate::SourceCache::default();
        let mut version = None;
        let mut generation = [0; 32];
        let mut job = Some((request, reply));
        while let Some((request, reply)) = job.take() {
            if !reply.is_closed() {
                let state = refresh.borrow().clone();
                let page = (|| {
                    let tx = conn.unchecked_transaction()?;
                    // Reading the publication identity pins the SQLite snapshot used below.
                    let version_key = tx
                        .prepare_cached(
                            "SELECT value FROM metadata WHERE key='generation'
                         UNION ALL SELECT value FROM metadata WHERE key='last_build' LIMIT 1",
                        )?
                        .query_row([], |row| row.get::<_, String>(0))
                        .optional()?;
                    let key_generation =
                        Sha256::digest(version_key.as_deref().unwrap_or("").as_bytes()).into();
                    let current =
                        tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
                    if version != Some(current) || generation != key_generation {
                        search = None;
                        if version.is_some() && generation == key_generation {
                            pages.clear();
                        }
                        version = Some(current);
                        generation = key_generation;
                    }
                    let key = page_key(&request)?;
                    if let Some(key) = key
                        && let Some(page) = pages.get(generation, key)
                    {
                        return Ok(page);
                    }
                    let is_search = matches!(request.method, Method::Search(_));
                    let page = render(
                        target,
                        &conn,
                        &redactor,
                        ReadInputs {
                            client: client.as_deref(),
                            cache: cache.as_ref(),
                            blobs: &mut blobs,
                        },
                        &mut search,
                        request,
                        &state,
                    )?;
                    if let Some(key) = key
                        && (!is_search
                            || search.as_ref().is_some_and(|session| !session.degraded()))
                    {
                        pages.put(generation, key, &page);
                    }
                    Ok(page)
                })();
                let _ = reply.send(page);
            }
            job = jobs.blocking_recv();
        }
    }
}

async fn refresh_worker(
    target: Arc<Target>,
    seconds: u64,
    mut signals: mpsc::Receiver<()>,
    status: watch::Sender<String>,
) {
    let mut timer = tokio::time::interval(Duration::from_secs(seconds));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer.tick().await;
    loop {
        let forced = tokio::select! {
            biased;
            message = signals.recv() => {
                if message.is_none() { break; }
                true
            },
            _ = timer.tick() => false,
        };
        let current = Arc::clone(&target);
        match tokio::task::spawn_blocking(move || refresh(&current, forced)).await {
            Ok(Ok(Some(message))) => {
                status.send_replace(message);
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                eprintln!(
                    "workspace {} refresh failed: {error:#}",
                    target.workspace.name
                );
                status.send_replace("refresh failed, previous committed index retained".into());
            }
            Err(error) => {
                eprintln!(
                    "workspace {} refresh worker stopped: {error}",
                    target.workspace.name
                );
                status.send_replace("refresh worker failed".into());
            }
        }
    }
}

/// Compare fetch-free source stamps before any paid embedding probe.
fn refresh(target: &Target, forced: bool) -> Result<Option<String>> {
    let (embedding, redactor) = target.context(true)?;
    let client = registry::embedder(&embedding.provider, &redactor, target.bm25);
    let sources = registry::sources(&target.workspace)?;
    if let Ok(conn) = store::readable(&target.workspace.db) {
        if !target.bm25
            && client.is_none()
            && store::meta(&conn, "embedding_fingerprint")?.is_some()
        {
            bail!("embedding credentials unavailable for an existing hybrid index");
        }
        if !forced
            && !build::needs_refresh(
                &conn,
                &target.workspace,
                &embedding.provider,
                client.is_some(),
                &sources,
            )?
        {
            return Ok(None);
        }
    }
    let report = build::build(
        &target.workspace,
        &redactor,
        &embedding.provider,
        client.as_deref(),
        &sources,
        true,
    )?;
    Ok(Some(format!(
        "{} refresh, {} chunks",
        report.mode, report.chunks
    )))
}

async fn listen(
    cli: &Cli,
    settings: &config::ResidentSettings,
    more: &[PathBuf],
    socket: &Path,
    seconds: u64,
) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        settings.socket_uid.is_none_or(|expected| expected == uid),
        "service.socket_uid must match the resident's effective UID"
    );
    ensure!(
        settings.socket_gid.is_none()
            || (more.is_empty() && cli.root.is_none() && cli.index_dir.is_none()),
        "shared residents take workspace roots from service.workspaces"
    );
    let workspaces = targets(cli, settings, more)?;
    if settings.socket_gid.is_some() {
        let parent = socket.parent().context("socket has no parent directory")?;
        let directory = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
        ensure!(
            workspaces.iter().all(|target| target
                .workspace
                .db
                .parent()
                .is_none_or(|state| !directory.starts_with(state))),
            "shared socket directory must be outside workspace index directories"
        );
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (listener, _socket) = Socket::bind(socket, settings)?;
    let access = Arc::new(Ingress {
        owner: uid,
        allowed_uids: settings.allowed_uids.clone(),
    });
    let mut connections = JoinSet::new();
    let mut workers = JoinSet::new();
    let mut entries = Vec::new();
    for target in workspaces {
        if !target.bm25 {
            let warm = Arc::clone(&target);
            connections.spawn_blocking(move || warm_provider(&warm));
        }
        let (status, state) = watch::channel("awaiting source check".to_owned());
        let pages = Arc::new(ResponseCache::default());
        let readers = std::array::from_fn(|_| {
            let (send, mut recv) = mpsc::channel(8);
            let current = Arc::clone(&target);
            let state = state.clone();
            let pages = Arc::clone(&pages);
            workers.spawn_blocking(move || read_worker(&current, &mut recv, &state, &pages));
            send
        });
        let (refresh, signals) = mpsc::channel(1);
        workers.spawn(refresh_worker(
            Arc::clone(&target),
            seconds,
            signals,
            status,
        ));
        entries.push(Resident {
            target,
            readers,
            next_reader: AtomicUsize::new(0),
            refresh,
        });
    }
    let entries = Arc::new(entries);
    let capacity = Arc::new(Semaphore::new(64));
    let result: Result<()> = loop {
        tokio::select! {
            _ = term.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            Some(joined) = workers.join_next() => {
                break joined.context("resident worker panicked").and_then(|()| Err(anyhow::anyhow!("resident worker stopped")));
            }
            Some(joined) = connections.join_next() => {
                if let Err(error) = joined { eprintln!("resident connection task: {error}"); }
            }
            stream = listener.accept() => match stream {
                Ok((stream, _)) => {
                    if let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() {
                        let entries = Arc::clone(&entries);
                        let access = Arc::clone(&access);
                        connections.spawn(async move {
                            let _permit = permit;
                            if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(30), handle(stream, &entries, &access)).await {
                                eprintln!("resident request: {error:#}");
                            }
                        });
                    }
                }
                Err(error) => break Err(error.into()),
            },
        }
    };
    drop(listener);
    connections.shutdown().await;
    drop(entries);
    while let Some(joined) = workers.join_next().await {
        if let Err(error) = joined {
            eprintln!("resident worker shutdown: {error}");
        }
    }
    result
}

/// Open the provider connection without delaying admission of read-only tools.
fn warm_provider(target: &Target) {
    let warm = || -> Result<()> {
        let conn = store::readable(&target.workspace.db)?;
        let Some(stored) = store::meta(&conn, "embedding_fingerprint")? else {
            return Ok(());
        };
        let stored: agent_memory_core::embedding::Fingerprint = serde_json::from_str(&stored)?;
        let (embedding, redactor) = target.context(false)?;
        if stored.provider == embedding.provider
            && let Some(client) = registry::embedder(&embedding.provider, &redactor, false)
        {
            let _ = agent_memory_core::embedding::Fingerprint::sample(client.as_ref());
        }
        Ok(())
    };
    let _ = warm();
}

struct Ingress {
    owner: u32,
    allowed_uids: BTreeSet<u32>,
}

impl Ingress {
    fn allows(&self, uid: u32) -> bool {
        uid == self.owner || self.allowed_uids.contains(&uid)
    }
}

async fn handle(mut stream: UnixStream, entries: &[Resident], access: &Ingress) -> Result<()> {
    let uid = stream.peer_cred()?.uid();
    if !access.allows(uid) {
        return reply(&mut stream, None, Some("unauthorized")).await;
    }
    let request: Request =
        serde_json::from_slice(&agent_memory_mcp::read_frame(&mut stream).await?)
            .map_err(|_| anyhow::anyhow!("invalid resident request"))?;
    if uid != access.owner && matches!(request.method, Method::Refresh) {
        return reply(&mut stream, None, Some("unauthorized")).await;
    }
    let result = async {
        ensure!(request.version == VERSION, "unsupported resident protocol");
        let index = select(entries, &request.selection, |entry| &entry.target)?;
        entries[index].dispatch(request).await
    }
    .await;
    let (result, error) = match result {
        Ok(page) => (Some(page), None),
        Err(error) => {
            eprintln!("resident method failed: {error:#}");
            (
                None,
                Some(
                    error
                        .downcast_ref::<ResidentError>()
                        .copied()
                        .unwrap_or(ResidentError::RequestFailed)
                        .code(),
                ),
            )
        }
    };
    reply(&mut stream, result, error).await
}

async fn reply(stream: &mut UnixStream, result: Option<Page>, error: Option<&str>) -> Result<()> {
    let mut output = serde_json::to_vec(&Response {
        version: VERSION,
        result,
        error: error.map(str::to_owned),
    })?;
    ensure!(
        output.len() < MAX_FRAME,
        "resident response exceeds frame limit"
    );
    output.push(b'\n');
    stream.write_all(&output).await?;
    Ok(())
}

struct Socket {
    path: PathBuf,
    inode: (u64, u64),
    _lease: fs::File,
}

impl Socket {
    /// Keep a private ownership lease across stale-socket inspection and service shutdown.
    fn bind(path: &Path, settings: &config::ResidentSettings) -> Result<(UnixListener, Self)> {
        let parent = path.parent().context("socket has no parent directory")?;
        if !parent.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let uid = rustix::process::geteuid().as_raw();
        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as i32,
            )
            .open(parent)?;
        let directory = dir.metadata()?;
        let forbidden = if settings.socket_gid.is_some() {
            0o7027
        } else {
            0o7077
        };
        ensure!(
            directory.uid() == uid && directory.mode() & forbidden == 0,
            "resident socket directory must be owner-controlled"
        );
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path.with_extension("lock"))?;
        let lock = lease.metadata()?;
        ensure!(
            lock.is_file() && lock.uid() == uid && lock.mode() & 0o077 == 0,
            "invalid resident lease"
        );
        fs2::FileExt::try_lock_exclusive(&lease)
            .context("resident socket lease is already held")?;
        match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.file_type().is_socket() && meta.uid() == uid,
                    "refusing to replace nonresident socket path"
                );
                match BlockingStream::connect(path) {
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?
                    }
                    _ => bail!("resident endpoint is already active"),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(path)?;
        let meta = path.symlink_metadata()?;
        let guard = Self {
            path: path.into(),
            inode: (meta.dev(), meta.ino()),
            _lease: lease,
        };
        if let Some(gid) = settings.socket_gid {
            lchown(path, None, Some(gid)).context("set resident socket group")?;
            rustix::fs::fchown(&dir, None, Some(rustix::process::Gid::from_raw(gid)))
                .context("set resident socket directory group")?;
            dir.set_permissions(fs::Permissions::from_mode(0o750))?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(settings.socket_mode()))?;
        Ok((listener, guard))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Cache only immutable evidence responses, scoped to this reader's pinned generation.
fn page_key(request: &Request) -> Result<Option<[u8; 32]>> {
    if matches!(request.method, Method::Status | Method::Refresh) {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&(&request.method, &request.cursor))?;
    Ok(Some(Sha256::digest(bytes).into()))
}

struct ReadInputs<'a, 'b> {
    client: Option<&'a dyn agent_memory_core::embedding::Embedder>,
    cache: Option<&'a QueryCache>,
    blobs: &'b mut crate::SourceCache,
}

/// Produce bounded pages from the same renderers as the one-shot CLI.
fn render<'a>(
    target: &Target,
    conn: &'a rusqlite::Connection,
    redactor: &'a Redactor,
    backend: ReadInputs<'a, '_>,
    search: &mut Option<Search<'a>>,
    request: Request,
    status: &str,
) -> Result<Page> {
    let workspace = &target.workspace;
    let mut text = Vec::new();
    match request.method {
        Method::Search(args) => {
            let k = args.k.unwrap_or(5);
            ensure!((1..=20).contains(&k), ResidentError::Limit);
            validate_query(&args.query, true)?;
            let requested = args.facets.unwrap_or_default();
            validate_facets(&requested)?;
            let facets: Vec<_> = requested
                .iter()
                .map(|facet| agent_memory_core::search::Facet {
                    query: facet.query.trim().to_owned(),
                    repo: facet
                        .repo
                        .as_deref()
                        .map(str::trim)
                        .filter(|repo| !repo.is_empty())
                        .map(str::to_owned),
                    symbol: facet
                        .symbol
                        .as_deref()
                        .map(str::trim)
                        .filter(|symbol| !symbol.is_empty())
                        .map(str::to_owned),
                })
                .collect();
            if search.is_none() {
                *search = Some(Search::with_query_cache(
                    conn,
                    backend.client,
                    redactor,
                    backend.cache,
                )?);
            }
            let search = search.as_mut().context("search session unavailable")?;
            let result = crate::run_faceted_query(
                search,
                &args.query,
                &facets,
                k as usize,
                args.graph.unwrap_or(true),
            )?;
            if search.degraded() {
                writeln!(
                    text,
                    "Lexical fallback. The query embedding was unavailable."
                )?;
            }
            let redacted: Vec<_> = facets
                .iter()
                .map(|facet| {
                    (
                        redactor.text(&facet.query),
                        facet.repo.as_deref().map(|repo| redactor.text(repo)),
                        facet.symbol.as_deref().map(|symbol| redactor.text(symbol)),
                    )
                })
                .collect();
            let views: Vec<_> = redacted
                .iter()
                .map(|(query, repo, symbol)| crate::presentation::FacetView {
                    query,
                    repo: repo.as_deref(),
                    symbol: symbol.as_deref(),
                })
                .collect();
            let blobs = backend.blobs;
            text.extend_from_slice(
                crate::presentation::evidence_search(
                    conn,
                    &result,
                    &views,
                    &redactor.text(&args.query),
                    search.labels(),
                    &mut |refs| crate::load_sources(workspace, conn, redactor, refs, blobs),
                )?
                .as_bytes(),
            );
        }
        Method::Show(args) => {
            validate_reference(&args.reference)?;
            if let Some(query) = args.query.as_deref() {
                validate_query(query, false)?;
            }
            let reference = agent_memory_core::reference::normalize_copy(&args.reference);
            let full = args.full.unwrap_or(false);
            let range = if full || args.query.is_none() {
                agent_memory_core::reference::FileRef::parse(&reference)
                    .ok()
                    .and_then(|file| file.lines)
            } else {
                None
            };
            let query = args
                .query
                .as_deref()
                .or((!full && range.is_none()).then_some(""));
            crate::render_show(
                &mut text,
                Some(conn),
                |r| backend.blobs.load(workspace, Some(conn), redactor, r),
                &reference,
                crate::ShowOptions {
                    query,
                    full,
                    range,
                    compact: !full,
                    links: if args.links.unwrap_or(false) {
                        crate::LinkMode::Listed
                    } else {
                        crate::LinkMode::Compact
                    },
                },
            )
            .context(ResidentError::Reference)?;
        }
        Method::Trace(args) => {
            let depth = args.depth.unwrap_or(4);
            ensure!((1..=6).contains(&depth), ResidentError::Depth);
            validate_reference(&args.reference)?;
            if let Some(query) = args.query.as_deref() {
                validate_query(query, false)?;
            }
            crate::render_trace(
                &mut text,
                workspace,
                conn,
                redactor,
                &args.reference,
                args.query.as_deref().unwrap_or(""),
                depth,
            )
            .context(ResidentError::Reference)?;
        }
        Method::Pack(args) => {
            ensure!(
                (1..=24).contains(&args.refs.len()),
                ResidentError::References
            );
            validate_query(&args.query, true)?;
            let seen = args.seen.unwrap_or_default();
            ensure!(
                seen.len() <= 48 && seen.iter().all(|span| span.len() <= 8192),
                ResidentError::References
            );
            let refs = crate::pack_reference_order(&args.refs);
            // A single-ref read starts smaller and continues on request.
            let default = if refs.len() == 1 {
                agent_memory_mcp::SINGLE_PACK_BYTES
            } else {
                agent_memory_mcp::DEFAULT_PACK_BYTES
            };
            let ceiling = MAX_TEXT as u64;
            let budget = args.budget.unwrap_or(default as u64).min(ceiling) as usize;
            ensure!(budget >= 128, ResidentError::Budget);
            ensure!(!refs.is_empty(), ResidentError::References);
            let refs: Vec<_> = refs
                .into_iter()
                .filter(|reference| agent_memory_core::reference::openable(reference))
                .collect();
            ensure!(!refs.is_empty(), ResidentError::References);
            let explicit = refs.len();
            let query = redactor.text(&args.query);
            let refs = crate::pack_sources(conn, refs, &query, true)?;
            let sources =
                crate::evidence_sources_cached(workspace, conn, redactor, &refs, backend.blobs)
                    .context(ResidentError::References)?;
            let page = graph::evidence_pack_with(
                conn,
                &sources,
                &query,
                graph::PackOptions {
                    budget,
                    explicit,
                    cursor: request.cursor.as_deref(),
                    seen: &seen,
                },
            )
            .map_err(|error| {
                if error.is::<graph::PackCursorError>() {
                    error.context(ResidentError::Cursor)
                } else {
                    error
                }
            })?;
            return Ok(Page {
                text: page.text,
                cursor: page.next,
            });
        }
        Method::Status => {
            writeln!(text, "Workspace {}\nService {status}", workspace.name)?;
            let report = store::meta(conn, "last_build")?.context(ResidentError::NotReady)?;
            crate::write_report(
                &mut text,
                serde_json::from_str(&report)?,
                fs::metadata(&workspace.db)?.len(),
            )?;
        }
        Method::Refresh => bail!("read-only backend cannot refresh"),
    }
    paginate(String::from_utf8(text)?, request.cursor.as_deref())
}

fn validate_reference(reference: &str) -> Result<()> {
    ensure!(
        !reference.trim().is_empty() && reference.len() <= 8192,
        ResidentError::Reference
    );
    Ok(())
}

/// Accept at most three short facets with bounded hints.
fn validate_facets(facets: &[agent_memory_mcp::Facet]) -> Result<()> {
    ensure!(
        facets.len() <= agent_memory_mcp::MAX_FACETS
            && facets.iter().all(|facet| {
                let query = facet.query.trim();
                !query.is_empty()
                    && query.len() <= 256
                    && facet.repo.as_deref().is_none_or(|repo| repo.len() <= 128)
                    && facet
                        .symbol
                        .as_deref()
                        .is_none_or(|symbol| symbol.len() <= 128)
            }),
        ResidentError::Facets
    );
    Ok(())
}

fn validate_query(query: &str, required: bool) -> Result<()> {
    ensure!(
        query.len() <= 4096 && (!required || !query.trim().is_empty()),
        ResidentError::Query
    );
    Ok(())
}

/// Bind continuation to the exact rendered content and only cut at UTF-8 boundaries.
pub(super) fn paginate(text: String, cursor: Option<&str>) -> Result<Page> {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let start = if let Some(cursor) = cursor {
        let (offset, id) = cursor.split_once(':').context(ResidentError::Cursor)?;
        ensure!(digest == id, ResidentError::Cursor);
        offset.parse::<usize>().context(ResidentError::Cursor)?
    } else {
        0
    };
    ensure!(text.is_char_boundary(start), ResidentError::Cursor);
    let tail = &text[start..];
    if tail.len() <= PAGE_BYTES {
        return Ok(Page {
            text: tail.into(),
            cursor: None,
        });
    }
    let prefix = agent_memory_core::chunk::prefix(tail, PAGE_BYTES);
    let end = prefix.rfind('\n').map_or(prefix.len(), |i| i + 1);
    Ok(Page {
        text: prefix[..end].into(),
        cursor: Some(format!("{}:{digest}", start + end)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Continuations bind the exact response and retain every byte of multibyte source.
    #[test]
    fn pages_round_trip() -> Result<()> {
        let text = format!("{}\n{}", "a".repeat(4_000), "é".repeat(4_500));
        let first = paginate(text.clone(), None)?;
        let cursor = first.cursor.clone().context("missing continuation")?;
        assert!(first.clone().render()?.len() <= MAX_TEXT);
        assert!(paginate(format!("{text}changed"), Some(&cursor)).is_err());
        let next = paginate(text.clone(), Some(&cursor))?;
        let last = paginate(text.clone(), next.cursor.as_deref())?;
        assert_eq!(format!("{}{}{}", first.text, next.text, last.text), text);
        assert!(last.cursor.is_none());
        Ok(())
    }

    /// Authenticate real peer credentials before reading requests and reserve refresh for the owner.
    #[tokio::test]
    async fn shared_peer_uid_admission() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let other = if uid == 42 { 43 } else { 42 };
        let mut policy = Ingress {
            owner: other,
            allowed_uids: BTreeSet::from([other]),
        };
        let (mut client, server) = UnixStream::pair()?;
        // A denied connection receives an error before it sends any request.
        handle(server, &[], &policy).await?;
        let denied: Response =
            serde_json::from_slice(&agent_memory_mcp::read_frame(&mut client).await?)?;
        assert_eq!(denied.error.as_deref(), Some("unauthorized"));

        policy.allowed_uids.insert(uid);
        for (method, code) in [
            (Method::Status, "invalid_workspace"),
            (Method::Refresh, "unauthorized"),
        ] {
            let (mut client, server) = UnixStream::pair()?;
            let mut request = serde_json::to_vec(&Request {
                version: VERSION,
                selection: Selection {
                    workspace: Some("absent-project".into()),
                    cwd: None,
                },
                cursor: None,
                method,
            })?;
            request.push(b'\n');
            client.write_all(&request).await?;
            handle(server, &[], &policy).await?;
            let response: Response =
                serde_json::from_slice(&agent_memory_mcp::read_frame(&mut client).await?)?;
            assert_eq!(response.error.as_deref(), Some(code));
        }
        let owner_only = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
        };
        assert!(owner_only.allows(uid));
        assert!(!owner_only.allows(other));
        Ok(())
    }

    /// Keep the group-visible runtime directory separate from the owner-only lease.
    #[tokio::test]
    async fn shared_socket_permissions() -> Result<()> {
        let dir = tempfile::Builder::new().prefix("g").tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let socket = dir.path().join("s");
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        let settings = config::ResidentSettings {
            socket_gid: Some(gid),
            socket_uid: Some(uid),
            ..config::ResidentSettings::default()
        };
        let (_listener, _guard) = Socket::bind(&socket, &settings)?;
        let directory = fs::metadata(dir.path())?;
        let endpoint = fs::symlink_metadata(&socket)?;
        let lease = fs::metadata(socket.with_extension("lock"))?;
        assert_eq!(
            (directory.uid(), directory.gid(), directory.mode() & 0o7777),
            (uid, gid, 0o750)
        );
        assert_eq!(
            (endpoint.uid(), endpoint.gid(), endpoint.mode() & 0o7777),
            (uid, gid, 0o660)
        );
        assert_eq!(lease.mode() & 0o7777, 0o600);
        Ok(())
    }

    /// Reject a competing owner, and remove only the bound endpoint at shutdown.
    #[tokio::test]
    async fn private_socket_lease() -> Result<()> {
        let dir = tempfile::Builder::new().prefix("s").tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let socket = dir.path().join("s");
        let (listener, guard) = Socket::bind(&socket, &config::ResidentSettings::default())?;
        assert!(Socket::bind(&socket, &config::ResidentSettings::default()).is_err());
        assert_eq!(fs::metadata(&socket)?.mode() & 0o777, 0o600);
        drop(listener);
        drop(guard);
        assert!(!socket.exists());
        let stale = std::os::unix::net::UnixListener::bind(&socket)?;
        drop(stale);
        let (_listener, _guard) = Socket::bind(&socket, &config::ResidentSettings::default())?;
        Ok(())
    }
}
