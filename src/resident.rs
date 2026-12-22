//! Owner-authenticated Unix service, project registration, and MCP client dispatch.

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
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_memory_core::{
    graph, notes,
    query_cache::QueryCache,
    redact::Redactor,
    search::{Search, SharedVectors},
    store,
};
use agent_memory_mcp::{
    ExchangeError, MAX_FRAME, MAX_TEXT, Method, Mismatch, NoteListArgs, NoteVacuumArgs, Notice,
    PACKAGE_VERSION, Page, Profile, RegisterArgs, Request, ResidentError, Response,
    ReviewDigestArgs, Selection, UnregisterArgs, VERSION,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};

use crate::{
    Cli, Embeddings, NotesCommand, NotesProfile, Operation, VacuumAction, build,
    config::{self, EmbeddingConfig, Workspace},
    follow, progress,
    registration::{self, Peer, Registration, Registry},
    registry,
};

mod fetch;
pub(super) mod mode;
mod show_batch;
mod spaces_v1;
mod vacuum;

const READERS: usize = 2;
const PAGE_BYTES: usize = MAX_TEXT - 160;

/// Launch transport modes and resident client commands without holding the terminal stdout
/// lock across MCP stdio.
pub(super) fn run(mut cli: Cli) -> Result<()> {
    // Keep an explicitly selected environment config on the served targets just like the
    // CLI flag. The implicit service default does not enable workspace settings.
    if cli.service_config.is_none() && matches!(cli.command, Operation::Serve { .. }) {
        cli.service_config = env::var_os("AGENT_MEMORY_CONFIG").map(PathBuf::from);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let settings = config::resident_settings(cli.service_config.as_deref())?;
            let socket_override = match &cli.command {
                Operation::Serve { socket, .. }
                | Operation::Mcp { socket, .. }
                | Operation::Refresh { socket }
                | Operation::Notes {
                    command:
                        NotesCommand::Vacuum { socket, .. } | NotesCommand::ReviewDigest { socket, .. },
                }
                | Operation::Init { socket, .. }
                | Operation::Status { socket, .. }
                | Operation::Mode { socket, .. }
                | Operation::Unregister { socket, .. } => socket.clone(),
                Operation::Notes { command } => command.write_socket(),
                _ => unreachable!(),
            };
            let socket = socket_override
                .or(settings.socket.clone())
                .unwrap_or_else(default_socket);
            ensure!(
                socket.is_absolute()
                    && !socket.components().any(|part| part == Component::ParentDir),
                "resident socket must be an absolute path without parent traversal"
            );
            match &cli.command {
                Operation::Init {
                    embeddings,
                    local,
                    no_follow,
                    ..
                } => {
                    let embeddings = embeddings.map(|choice| matches!(choice, Embeddings::On));
                    init(&cli, &settings, &socket, embeddings, *local, !*no_follow).await
                }
                Operation::Status { .. } => follow_status(&cli, &settings, &socket).await,
                Operation::Mode { action, .. } => mode::run(&cli, &settings, &socket, *action).await,
                Operation::Unregister {
                    delete_index,
                    include_notes,
                    ..
                } => unregister(&cli, &settings, &socket, *delete_index, *include_notes).await,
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
                            client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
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
                Operation::Notes { command } => {
                    ensure!(
                        cli.index_dir.is_none(),
                        "--index-dir does not apply to note writes and launcher commands, which \
                         go to the workspace the resident serves; nothing was written"
                    );
                    let method = match command {
                        NotesCommand::Vacuum { action, .. } => {
                            Method::NoteVacuum(match action {
                                VacuumAction::Plan { force } => NoteVacuumArgs {
                                    action: "plan".into(),
                                    force: *force,
                                    ..NoteVacuumArgs::default()
                                },
                                VacuumAction::Apply { force } => NoteVacuumArgs {
                                    action: "apply".into(),
                                    force: *force,
                                    ..NoteVacuumArgs::default()
                                },
                                VacuumAction::Close {
                                    batch,
                                    execution,
                                    reason,
                                } => NoteVacuumArgs {
                                    action: "close".into(),
                                    batch: Some(batch.clone()),
                                    execution: execution.clone(),
                                    reason: reason.clone(),
                                    ..NoteVacuumArgs::default()
                                },
                            })
                        }
                        NotesCommand::ReviewDigest { ack, .. } => {
                            Method::ReviewDigest(ReviewDigestArgs { ack: ack.clone(), notes_only: None })
                        }
                        _ => command
                            .write_method()?
                            .context("not a command of the resident")?,
                    };
                    let target = write_target(&cli, &settings, &socket).await?;
                    notes_call(&cli, &settings, &socket, method, target).await
                }
                _ => unreachable!(),
            }
        })
}

/// The workspace a CLI note write or launcher command goes to: the one `--workspace` names,
/// else the one the resident says serves this directory. A directory with its own config is
/// accepted only when that workspace has the very same root, so a note never lands in an
/// enclosing project or a namesake elsewhere.
async fn write_target(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
) -> Result<String> {
    if let Some(name) = &cli.workspace {
        return Ok(name.clone());
    }
    let cwd = cli.cwd()?;
    // The root of the directory's own config, with its name when this user can read it.
    let local = match config::discover(Some(&cwd), None, None) {
        Ok(workspace) => Some((Some(workspace.name), workspace.root)),
        Err(error) => match error.downcast_ref::<config::PrivateState>() {
            Some(config::PrivateState(state)) => {
                let root = state.parent().context("state directory has no parent")?;
                Some((None, root.to_owned()))
            }
            None if error.is::<config::NoWorkspace>() => None,
            None => return Err(error.context("nothing was written")),
        },
    };
    let (name, root) = match &local {
        Some((name, root)) => (name.clone(), Some(root.clone())),
        None => (None, None),
    };
    let status = |workspace, cwd| Request {
        version: VERSION,
        selection: Selection {
            workspace,
            cwd: Some(cwd),
        },
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        method: Method::Status,
    };
    let request = status(name, root.unwrap_or_else(|| cwd.clone()));
    let unserved = "the resident does not serve the workspace of this directory; nothing was \
                    written";
    let data = match call(settings, socket, &request).await {
        Ok(page) => page.data.unwrap_or_default(),
        Err(ExchangeError::Absent) => {
            bail!("agent-memory resident is not running; nothing was written")
        }
        Err(ExchangeError::Failed(error)) => match error.downcast_ref::<ResidentError>() {
            Some(ResidentError::Workspace | ResidentError::Cwd | ResidentError::Selection) => {
                if local.is_some() {
                    bail!(unserved);
                }
                return Err(unserved_at(cli, settings, socket).await);
            }
            _ => return Err(error.context("nothing was written")),
        },
    };
    let name = data["workspace"]
        .as_str()
        .context("the resident named no workspace; nothing was written")?;
    if local.is_some() {
        match data["root_match"].as_bool() {
            Some(true) => {}
            Some(false) => bail!(
                "the resident serves another directory as workspace `{name}`: {unserved}. \
                 Add `--workspace NAME` to write to a served workspace on purpose"
            ),
            None => bail!(
                "the running resident is older than this command and cannot confirm which \
                 workspace serves this directory; add `--workspace {name}` if that is the one. \
                 Nothing was written"
            ),
        }
        // A member's linked worktree can lie inside another workspace. Every other tool
        // follows the member there, so the nearest config alone does not settle the target.
        let page = match call(settings, socket, &status(None, cwd)).await {
            Ok(page) => page,
            // A directory the service account cannot open resolves to no member for any
            // tool; the root confirmed above stands.
            Err(ExchangeError::Failed(error))
                if matches!(error.downcast_ref(), Some(ResidentError::Cwd)) =>
            {
                return Ok(name.to_owned());
            }
            Err(ExchangeError::Absent) => {
                bail!("agent-memory resident is not running; nothing was written")
            }
            Err(ExchangeError::Failed(error)) => return Err(error.context("nothing was written")),
        };
        let data = page.data.unwrap_or_default();
        let served = data["workspace"]
            .as_str()
            .context("the resident named no workspace; nothing was written")?;
        ensure!(
            served == name,
            "this directory lies in workspace `{name}` but belongs to a repository of \
             `{served}`; add `--workspace NAME` to choose one. Nothing was written"
        );
    }
    Ok(name.to_owned())
}

/// Refuse an MCP write that names no workspace when the nearest workspace around its
/// directory is not the served one: the resident would write to the enclosing project. It
/// cannot see this itself, because it knows only the workspaces it serves. A member's linked
/// worktree passes wherever it lies, as for every other tool.
async fn check_mcp_write(
    settings: &config::ResidentSettings,
    socket: &Path,
    selection: &Selection,
) -> Result<()> {
    let Some(cwd) = selection
        .cwd
        .as_deref()
        .filter(|_| selection.workspace.is_none())
    else {
        return Ok(());
    };
    let Some(root) = config::nearest_root(cwd) else {
        return Ok(());
    };
    let Some(around) = serving(settings, socket, &root).await? else {
        return Ok(());
    };
    // A resident without `root_match` predates the check.
    if around["root_match"].as_bool() != Some(false) {
        return Ok(());
    }
    // Below the unserved root the resident may know something nearer: a member's worktree.
    let Some(target) = serving(settings, socket, cwd).await? else {
        return Ok(());
    };
    if target["workspace"] != around["workspace"] {
        return Ok(());
    }
    let name = target["workspace"].as_str().unwrap_or_default();
    Err(
        anyhow::Error::from(ResidentError::Selection).context(Notice(format!(
            "This directory has its own workspace, which the memory service does not serve; the \
             service would write to the enclosing workspace `{name}`. Nothing was written. Set \
             workspace to `{name}` to write there on purpose."
        ))),
    )
}

/// What the resident's status says about `cwd`; nothing when it is absent or serves no
/// workspace there, which the write itself reports.
async fn serving(
    settings: &config::ResidentSettings,
    socket: &Path,
    cwd: &Path,
) -> Result<Option<serde_json::Value>> {
    let request = Request {
        version: VERSION,
        selection: Selection {
            workspace: None,
            cwd: Some(cwd.to_path_buf()),
        },
        client: Some(PACKAGE_VERSION.into()),
        cursor: None,
        method: Method::Status,
    };
    match call(settings, socket, &request).await {
        Ok(page) => Ok(Some(page.data.unwrap_or_default())),
        Err(ExchangeError::Absent) => Ok(None),
        Err(ExchangeError::Failed(error)) => match error.downcast_ref() {
            Some(ResidentError::Workspace | ResidentError::Cwd | ResidentError::Selection) => {
                Ok(None)
            }
            _ => Err(error),
        },
    }
}

/// Send a notes method to the resident and print its page: the JSON result with `--json`,
/// else the text. The request names its `target` workspace and the reply repeats it. A
/// refused call (`data.error`) exits nonzero.
async fn notes_call(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
    method: Method,
    target: String,
) -> Result<()> {
    let writes = method.writes_notes();
    let page = call(
        settings,
        socket,
        &Request {
            version: VERSION,
            selection: Selection {
                workspace: Some(target.clone()),
                cwd: Some(cli.cwd()?),
            },
            client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
            cursor: None,
            method,
        },
    )
    .await;
    let page = match page {
        Ok(page) => page,
        Err(ExchangeError::Absent) => {
            bail!("agent-memory resident is not running; nothing was written")
        }
        Err(ExchangeError::Failed(error)) => match error.downcast_ref::<ResidentError>() {
            Some(ResidentError::Workspace | ResidentError::Cwd | ResidentError::Selection) => {
                return Err(unserved_at(cli, settings, socket).await);
            }
            // `request_unavailable` is also what a failure after the commit reports.
            None | Some(ResidentError::RequestFailed) if writes => {
                return Err(error.context(
                    "the resident did not confirm the write, which may have been saved; check \
                     `agent-memory notes list --state all` before repeating it",
                ));
            }
            _ => return Err(error),
        },
    };
    let error = page
        .data
        .as_ref()
        .and_then(|data| data.get("error"))
        .map(ToString::to_string);
    let written = error.is_none().then_some(target);
    let mut out = io::stdout().lock();
    if cli.json {
        let mut data = page.data.unwrap_or_default();
        if let Some(name) = written {
            data["workspace"] = name.into();
        }
        serde_json::to_writer_pretty(&mut out, &data)?;
        writeln!(out)?;
    } else {
        out.write_all(page.text.as_bytes())?;
        if let Some(name) = written {
            writeln!(out, "Workspace: {name}")?;
        }
    }
    if let Some(error) = error {
        bail!("refused: {error}");
    }
    Ok(())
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

/// Choose the root `init` works on: an explicit `--root`, else the nearest ancestor that
/// already holds workspace state (readable or not), else the working directory.
fn init_root(cli: &Cli) -> Result<PathBuf> {
    let start = cli.cwd()?;
    if cli.root.is_some() {
        return Ok(start);
    }
    Ok(start
        .ancestors()
        .find(|dir| dir.join(config::DIR).symlink_metadata().is_ok())
        .unwrap_or(&start)
        .to_owned())
}

/// Call the resident after authenticating it; an unreachable shared runtime directory
/// counts as an absent resident.
async fn call(
    settings: &config::ResidentSettings,
    socket: &Path,
    request: &Request,
) -> std::result::Result<Page, ExchangeError> {
    let owner = resident_uid(settings, socket).map_err(|error| {
        if matches!(
            error.downcast_ref::<ResidentError>(),
            Some(ResidentError::Unavailable)
        ) {
            ExchangeError::Absent
        } else {
            ExchangeError::Failed(error)
        }
    })?;
    agent_memory_mcp::exchange(socket, owner, request).await
}

/// Classify a failed `brief_read`. The resident's upgrade refusal becomes
/// [`WriteFreeRefusal::NotesUpgrade`](crate::brief::WriteFreeRefusal::NotesUpgrade), and any
/// other safe resident error stays as it is. A failure without a resident error, such as the
/// closed connection of a resident that cannot parse the method, means the resident offers
/// no write-free read: [`WriteFreeRefusal::Resident`](crate::brief::WriteFreeRefusal::Resident).
fn write_free_failure(error: anyhow::Error) -> anyhow::Error {
    use crate::brief::WriteFreeRefusal;

    match error.downcast_ref::<ResidentError>() {
        Some(ResidentError::NotesUpgrade) => WriteFreeRefusal::NotesUpgrade.into(),
        Some(_) => error,
        None => WriteFreeRefusal::Resident.into(),
    }
}

/// Turn a registration failure into an actionable message naming the project paths.
fn explain(error: ExchangeError, root: &Path, socket: &Path) -> anyhow::Error {
    let state = root.join(config::DIR);
    match error {
        ExchangeError::Absent => anyhow::anyhow!(
            "the agent-memory resident is not running at {}. Start the service, or run \
             `agent-memory init --local` for a private workspace owned by you",
            socket.display()
        ),
        ExchangeError::Failed(error) => match error.downcast_ref::<ResidentError>() {
            Some(ResidentError::StateConflict) => anyhow::anyhow!(
                "{} belongs to another user, so the memory service cannot use it. Remove it \
                 (rm -rf '{}') and run `agent-memory init` again",
                state.display(),
                state.display()
            ),
            Some(ResidentError::ServiceAccess) => anyhow::anyhow!(
                "the memory service user cannot create or read {}. Give the service's group \
                 read, write and search access to {} (for example a shared group and mode \
                 2775), then run `agent-memory init` again",
                state.display(),
                root.display()
            ),
            Some(ResidentError::RootDenied) => anyhow::anyhow!(
                "{} is neither owned nor writable by you; ask its owner to run this command",
                root.display()
            ),
            Some(ResidentError::RootOverlap) => anyhow::anyhow!(
                "{} contains or lies inside a workspace the service already serves; run \
                 `agent-memory init` in that workspace's root instead",
                root.display()
            ),
            Some(ResidentError::NotRegistered) => {
                anyhow::anyhow!("no registered workspace contains {}", root.display())
            }
            _ => error,
        },
    }
}

/// Register the project with the resident when it lies under a register root; otherwise
/// create local state owned by the caller.
async fn init(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
    embeddings: Option<bool>,
    local: bool,
    follow: bool,
) -> Result<()> {
    let root = init_root(cli)?;
    if local || cli.index_dir.is_some() || settings.registration_prefix(&root).is_none() {
        return local_init(cli, settings, &root, embeddings);
    }
    let request = Request {
        version: VERSION,
        selection: Selection::default(),
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        // Decided here as well so an older resident, which treats a missing choice as
        // "follow the service", still records a new registration as lexical. Service-owned
        // state the caller cannot inspect yields `None`, and the resident decides.
        method: Method::Register(RegisterArgs {
            root: root.clone(),
            name: cli.workspace.clone(),
            embeddings: init_embeddings(&root.join(config::DIR), embeddings),
        }),
    };
    let page = call(settings, socket, &request)
        .await
        .map_err(|error| explain(error, &root, socket))?;
    io::stdout().write_all(page.text.as_bytes())?;
    // The caller, not the service, owns the checkouts' Git metadata.
    #[cfg(feature = "source-git")]
    {
        let name = config::default_name(&root, cli.workspace.as_deref())
            .unwrap_or_else(|_| "workspace".into());
        let excluded = config::detect_members(&root, &name).and_then(|detected| {
            agent_memory_source_git::ensure_git_exclusions(
                &root,
                detected.repos.iter().map(|repo| root.join(&repo.path)),
            )
        });
        if let Err(error) = excluded {
            eprintln!("could not add /.agent-memory/ to Git info/exclude: {error:#}");
        }
    }
    if !follow || page.text.contains("already served from the service config") {
        return Ok(());
    }
    let poller = Poller {
        settings: settings.clone(),
        socket: socket.to_owned(),
        selection: Selection {
            workspace: cli.workspace.clone(),
            cwd: Some(root),
        },
    };
    match follow_build(&poller).await? {
        follow::Ended::Idle(page) => {
            // Nothing was running: the project was registered and built before.
            let snapshot = progress::Snapshot::find(&page).unwrap_or_default();
            follow::conclude(&mut io::stdout().lock(), &page, &snapshot)
        }
        follow::Ended::Finished | follow::Ended::NotStarted => Ok(()),
    }
}

/// Terminal facts for drawing: whether stdout is a terminal and its width in columns.
fn display_options() -> follow::Options {
    use std::io::IsTerminal;
    let tty = io::stdout().is_terminal();
    let columns = rustix::termios::tcgetwinsize(io::stdout())
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|columns| *columns > 0)
        .or_else(|| {
            env::var("COLUMNS")
                .ok()
                .and_then(|columns| columns.parse().ok())
        })
        .unwrap_or(80);
    follow::Options {
        tty,
        columns,
        poll: Duration::from_millis(if tty { 250 } else { 1000 }),
        plain_every: Duration::from_secs(15),
        start_wait: Duration::from_secs(30),
    }
}

/// Follow the build the poller's workspace is running, stopping on Ctrl-C without touching it.
async fn follow_build(poller: &Poller) -> Result<follow::Ended> {
    let mut out = io::stdout().lock();
    follow::follow(&mut out, &display_options(), || poller.page(), async {
        // If the signal handler cannot be installed, never interrupt.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    })
    .await
}

/// `status --follow`: follow a running build, or print the status page when none is running.
async fn follow_status(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
) -> Result<()> {
    let poller = Poller {
        settings: settings.clone(),
        socket: socket.to_owned(),
        selection: Selection {
            workspace: cli.workspace.clone(),
            cwd: Some(cli.cwd()?),
        },
    };
    match follow_build(&poller).await? {
        follow::Ended::Idle(page) => {
            io::stdout().write_all(progress::strip(&page).as_bytes())?;
            Ok(())
        }
        follow::Ended::Finished | follow::Ended::NotStarted => Ok(()),
    }
}

/// File name of the workspace config `config::init` creates inside a state directory.
const WORKSPACE_CONFIG: &str = "config.toml";

/// Decide the embedding choice `init` records for the state directory `data`.
///
/// A new workspace is private by default: when `data` holds no config yet and the caller
/// gave no explicit `--embeddings`, the choice is `Some(false)` (lexical: BM25 and graph,
/// no embedding requests). An explicit choice always wins. An existing config, or one whose
/// presence cannot be checked, gets `None` so `config::init` keeps what it already records;
/// repeated `init` therefore never changes a workspace's settings on its own.
fn init_embeddings(data: &Path, explicit: Option<bool>) -> Option<bool> {
    if explicit.is_some() {
        return explicit;
    }
    match data.join(WORKSPACE_CONFIG).symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

/// Create or revisit caller-owned workspace state and report what was found. A new
/// workspace starts lexical unless `embeddings` opts in; see [`init_embeddings`].
fn local_init(
    cli: &Cli,
    settings: &config::ResidentSettings,
    root: &Path,
    embeddings: Option<bool>,
) -> Result<()> {
    let data = cli
        .index_dir
        .clone()
        .unwrap_or_else(|| root.join(config::DIR));
    let report = config::init(
        Some(root),
        cli.index_dir.as_deref(),
        config::InitOptions {
            name: cli.workspace.as_deref(),
            embeddings: init_embeddings(&data, embeddings),
            exclude: true,
        },
    )?;
    let mut out = io::stdout().lock();
    writeln!(out, "Workspace config: {}", report.config.display())?;
    out.write_all(describe_members(&report).as_bytes())?;
    if report.embeddings == Some(false) || settings.bm25 {
        out.write_all(lexical_text(report.embeddings == Some(false) && !settings.bm25).as_bytes())?;
    } else if let Ok(embedding) = EmbeddingConfig::service_default(cli.service_config.as_deref()) {
        writeln!(
            out,
            "Embeddings: on. `agent-memory build` sends redacted code, documentation, \
             commit and note text to {} (model {}). Use `build --bm25` or `init --embeddings off` to \
             keep the project local.",
            embedding.provider.base_url, embedding.provider.model
        )?;
    }
    if report.created || report.changed {
        writeln!(out, "Next: run `agent-memory build`.")?;
    }
    Ok(())
}

/// Ask the resident to stop serving the registered project containing the root or cwd.
async fn unregister(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
    delete_index: bool,
    include_notes: bool,
) -> Result<()> {
    let root = cli.cwd()?;
    let request = Request {
        version: VERSION,
        selection: Selection::default(),
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        method: Method::Unregister(UnregisterArgs {
            root: root.clone(),
            delete_index,
            include_notes,
        }),
    };
    let page = call(settings, socket, &request)
        .await
        .map_err(|error| explain(error, &root, socket))?;
    io::stdout().write_all(page.text.as_bytes())?;
    Ok(())
}

/// The error for a directory outside every workspace, or an unknown `--workspace` name:
/// the workspaces this caller may list, and the option that selects one.
pub(super) fn unserved(cli: &Cli) -> anyhow::Error {
    let ask = || -> Result<anyhow::Error> {
        let settings = config::resident_settings(cli.service_config.as_deref())?;
        let socket = match &cli.command {
            Operation::Status {
                socket: Some(socket),
                ..
            } => socket.clone(),
            _ => settings.socket.clone().unwrap_or_else(default_socket),
        };
        Ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(unserved_at(cli, &settings, &socket)))
    };
    ask().unwrap_or_else(|error| error)
}

/// [`unserved`] on a running runtime. The names come from `workspace_list`, so the
/// resident alone decides who sees them.
async fn unserved_at(
    cli: &Cli,
    settings: &config::ResidentSettings,
    socket: &Path,
) -> anyhow::Error {
    let request = Request {
        version: VERSION,
        selection: Selection::default(),
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        method: Method::WorkspaceList,
    };
    let listed = match call(settings, socket, &request).await {
        Ok(page) => Ok(page
            .data
            .and_then(|mut data| serde_json::from_value(data["workspaces"].take()).ok())
            .unwrap_or_else(Vec::<String>::new)),
        Err(ExchangeError::Absent) => Err(format!(
            "the memory service is not answering at {}",
            socket.display()
        )),
        Err(ExchangeError::Failed(_)) => Err("this account may not list the served \
             workspaces; use the `name` from the project's .agent-memory/config.toml, by \
             default its directory name"
            .into()),
    };
    anyhow::anyhow!(unserved_text(cli.workspace.as_deref(), listed))
}

/// Text of [`unserved`]: `listed` holds the served names, or why they are not shown.
fn unserved_text(
    requested: Option<&str>,
    listed: std::result::Result<Vec<String>, String>,
) -> String {
    let mut text = match requested {
        Some(name) => format!("no workspace named `{name}` is available here"),
        None => format!(
            "no {}/{WORKSPACE_CONFIG} found from this directory upward",
            config::DIR
        ),
    };
    match listed {
        Ok(names) if !names.is_empty() => {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            if let Some(found) = requested.and_then(|name| config::closest(name, &names)) {
                text.push_str(&format!(". Did you mean `{found}`?"));
            } else {
                text.push('.');
            }
            text.push_str(&format!(
                " Add `--workspace NAME` with one of: {}",
                config::name_list(&names)
            ));
        }
        Ok(_) => text.push_str(". The memory service serves no workspace yet"),
        Err(why) => text.push_str(&format!(
            ". Add `--workspace NAME` to read a workspace the memory service serves; {why}"
        )),
    }
    text.push_str(". `agent-memory init` creates a workspace here.");
    text
}

/// Answer `search`, `show`, `trace` or `pack` through the resident, for a caller who cannot
/// read the index. The text is the resident's (the MCP evidence format). `--bm25`,
/// `--evidence` and the resident's embedding settings are the service's choice here.
pub(super) fn read(cli: &Cli, out: &mut impl Write) -> Result<()> {
    use agent_memory_mcp::{Facet, PackArgs, SearchArgs, ShowArgs, TraceArgs};
    let (method, cursor, all_pages) = match &cli.command {
        Operation::Search {
            query,
            limit,
            no_graph,
            facets,
            ..
        } => (
            Method::Search(SearchArgs {
                query: query.clone().context("missing search query")?,
                k: Some(*limit),
                graph: Some(!*no_graph),
                facets: (!facets.is_empty()).then(|| {
                    facets
                        .iter()
                        .map(|query| Facet {
                            query: query.clone(),
                            repo: None,
                            symbol: None,
                        })
                        .collect()
                }),
                scope: None,
            }),
            None,
            true,
        ),
        Operation::Show {
            reference,
            query,
            full,
            range,
        } => {
            let reference = match range {
                Some(range)
                    if reference
                        .rsplit(':')
                        .next()
                        .is_some_and(|tail| tail.contains('-')) =>
                {
                    bail!(
                        "put the line range in either the reference or the range argument, not both ({range})"
                    )
                }
                Some(range) => format!("{reference}:{range}"),
                None => reference.clone(),
            };
            (
                Method::Show(ShowArgs {
                    reference,
                    query: query.clone(),
                    full: Some(*full),
                    links: Some(true),
                }),
                None,
                true,
            )
        }
        Operation::Trace {
            reference,
            depth,
            query,
        } => (
            Method::Trace(TraceArgs {
                reference: reference.clone(),
                depth: Some(*depth),
                query: Some(query.clone()),
                scope: None,
            }),
            None,
            true,
        ),
        Operation::Pack {
            refs,
            query,
            budget,
            cursor,
        } => (
            Method::Pack(PackArgs {
                refs: refs.clone(),
                query: query.clone(),
                budget: Some(u64::from(*budget)),
                seen: None,
                scope: None,
            }),
            cursor.clone(),
            false,
        ),
        Operation::Duplicates {
            min_lines,
            cross_repo,
            mode,
            similarity,
            cursor,
        } => (
            Method::Duplicates(crate::duplicates::args(
                *min_lines,
                *cross_repo,
                *mode,
                *similarity,
            )),
            cursor.clone(),
            false,
        ),
        Operation::Notes {
            command:
                NotesCommand::List {
                    category,
                    state,
                    status,
                    label,
                    query,
                    sort,
                    limit,
                    cursor,
                },
        } => (
            Method::NoteList(NoteListArgs {
                category: category.clone(),
                state: state.clone(),
                status: status.clone(),
                label: label.clone(),
                query: query.clone(),
                sort: sort.clone(),
                limit: Some(*limit),
                ..NoteListArgs::default()
            }),
            cursor.clone(),
            false,
        ),
        _ => bail!("this command cannot run through the resident"),
    };
    let settings = config::resident_settings(cli.service_config.as_deref())?;
    let socket = settings.socket.clone().unwrap_or_else(default_socket);
    ensure!(
        socket.is_absolute() && !socket.components().any(|part| part == Component::ParentDir),
        "resident socket must be an absolute path without parent traversal"
    );
    let selection = Selection {
        workspace: cli.workspace.clone(),
        cwd: Some(cli.cwd()?),
    };
    let root = cli.cwd()?;
    let marked = crate::local_changes::requested(&method);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut cursor = cursor;
            let mut printed = String::new();
            for _ in 0..50 {
                let request = Request {
                    version: VERSION,
                    selection: selection.clone(),
                    client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
                    cursor: cursor.take(),
                    method: method.clone(),
                };
                let page = match call(&settings, &socket, &request).await {
                    Ok(page) => page,
                    Err(ExchangeError::Absent) => bail!(
                        "this workspace is read through the memory service and no resident \
                         answers at {}. Start the service, or run this as the service user",
                        socket.display()
                    ),
                    Err(ExchangeError::Failed(error))
                        if matches!(
                            error.downcast_ref::<ResidentError>(),
                            Some(ResidentError::Workspace)
                        ) =>
                    {
                        return Err(unserved_at(cli, &settings, &socket).await);
                    }
                    Err(other) => return Err(explain(other, &root, &socket)),
                };
                let refused = page
                    .data
                    .as_ref()
                    .is_some_and(|data| data.get("error").is_some());
                if !refused
                    && let Some(requested) = &marked
                    && let Ok(caller) = env::current_dir()
                {
                    let requested: Vec<&str> = requested.iter().map(String::as_str).collect();
                    if let Some(scan) =
                        crate::local_changes::Scan::new(&page.text, &requested, &caller)
                    {
                        let facts = Request {
                            selection: Selection {
                                workspace: selection.workspace.clone(),
                                cwd: Some(caller),
                            },
                            cursor: None,
                            method: Method::Status,
                            ..request.clone()
                        };
                        let facts = match scan.needs_facts() {
                            true => call(&settings, &socket, &facts)
                                .await
                                .ok()
                                .and_then(|page| page.data),
                            false => None,
                        };
                        let marker = scan.finish(facts.as_ref());
                        eprint!("{}", marker.lines(usize::MAX));
                    }
                }
                let listing = matches!(method, Method::NoteList(_));
                match &page.data {
                    Some(data) if cli.json && listing && !refused => {
                        serde_json::to_writer_pretty(&mut *out, data)?;
                        writeln!(out)?;
                    }
                    _ => printed.push_str(&page.text),
                }
                // A pointer block can span two pages, so translate the joined text.
                let last = refused || !(all_pages && page.cursor.is_some());
                if last {
                    out.write_all(shell_page(&method, &std::mem::take(&mut printed)).as_bytes())?;
                }
                if refused {
                    bail!("the request was refused");
                }
                match page.cursor {
                    Some(next) if all_pages => cursor = Some(next),
                    Some(next) => {
                        writeln!(out, "\nNext cursor {next}")?;
                        return Ok(());
                    }
                    None => return Ok(()),
                }
            }
            out.write_all(shell_page(&method, &printed).as_bytes())?;
            Ok(())
        })
}

/// A resident page as the shell prints it: evidence and note pages name CLI commands.
fn shell_page<'a>(method: &Method, text: &'a str) -> std::borrow::Cow<'a, str> {
    match method {
        Method::Show(args)
            if crate::is_note_ref(&agent_memory_core::reference::normalize_copy(
                &args.reference,
            )) =>
        {
            crate::presentation::cli_note_pointers(text)
        }
        Method::Search(_) | Method::Show(_) | Method::Pack(_) => {
            crate::presentation::cli_pointers(text).into()
        }
        _ => text.into(),
    }
}

/// Read the brief from the resident for a project whose notes are private to the service.
/// `None` means the resident does not serve the directory (no workspace to brief).
pub(super) fn brief(
    select: &crate::brief::Select,
    cwd: &Path,
    args: &agent_memory_mcp::BriefArgs,
) -> Result<Option<Page>> {
    ask_brief(select, cwd, Method::Brief(args.clone()))
}

/// [`brief`] through the resident's write-free `brief_read` method, never the possibly
/// writing `brief`. A notes store that only a write would upgrade fails with
/// [`WriteFreeRefusal::NotesUpgrade`](crate::brief::WriteFreeRefusal::NotesUpgrade). A
/// resident that predates the method closes the connection without a reply, which fails
/// with [`WriteFreeRefusal::Resident`](crate::brief::WriteFreeRefusal::Resident).
pub(super) fn brief_read(
    select: &crate::brief::Select,
    cwd: &Path,
    args: &agent_memory_mcp::BriefArgs,
) -> Result<Option<Page>> {
    ask_brief(select, cwd, Method::BriefRead(args.clone()))
}

/// Ask the resident for a brief page with `method`, [`Method::Brief`] or
/// [`Method::BriefRead`].
fn ask_brief(select: &crate::brief::Select, cwd: &Path, method: Method) -> Result<Option<Page>> {
    let write_free = matches!(method, Method::BriefRead(_));
    let settings = config::resident_settings(select.service_config.as_deref())?;
    let socket = settings.socket.clone().unwrap_or_else(default_socket);
    ensure!(
        socket.is_absolute() && !socket.components().any(|part| part == Component::ParentDir),
        "resident socket must be an absolute path without parent traversal"
    );
    let request = Request {
        version: VERSION,
        selection: Selection {
            workspace: select.workspace.clone(),
            cwd: Some(cwd.to_path_buf()),
        },
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        method,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match call(&settings, &socket, &request).await {
                Ok(page) => Ok(Some(page)),
                Err(ExchangeError::Failed(error))
                    if matches!(
                        error.downcast_ref::<ResidentError>(),
                        Some(
                            ResidentError::Workspace
                                | ResidentError::Cwd
                                | ResidentError::Selection
                        )
                    ) =>
                {
                    Ok(None)
                }
                Err(ExchangeError::Absent) => anyhow::bail!(
                    "the project's notes are private to the memory service and no resident \
                     answers at {}. Start the service, or run this as the service user",
                    socket.display()
                ),
                Err(ExchangeError::Failed(error)) if write_free => Err(write_free_failure(error)),
                Err(other) => Err(explain(other, cwd, &socket)),
            }
        })
}

/// Send a bounded checkpoint hook request. Neither a session capability nor a claimed execution
/// is forwarded from the host event. The resident derives the execution from the socket peer.
/// `None` means no answer, including from a resident that cannot parse the method; there is no
/// other attempt.
pub(super) fn checkpoint_hook(
    select: &crate::brief::Select,
    cwd: &Path,
    method: Method,
    budget: Duration,
) -> Option<String> {
    let settings = config::resident_settings(select.service_config.as_deref()).ok()?;
    let socket = settings.socket.clone().unwrap_or_else(default_socket);
    if !socket.is_absolute() || socket.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let request = Request {
        version: VERSION,
        selection: Selection {
            workspace: select.workspace.clone(),
            cwd: Some(cwd.to_owned()),
        },
        client: Some(PACKAGE_VERSION.into()),
        cursor: None,
        method,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(async {
            let page = tokio::time::timeout(budget, call(&settings, &socket, &request))
                .await
                .ok()?
                .ok()?;
            Some(page.text)
        })
}

/// The workspace the resident serves for `path`, and the member repository containing it.
/// For a caller who cannot read `.agent-memory`: the resident selects the directory as it
/// does for every read, so the answer tells whether memory indexes it. `None` means no
/// resident answers, it does not serve the directory, or the reply is unusable.
///
/// With `write_free`, asks through `locate`, never the possibly writing `status`. A resident
/// that predates `locate` closes the connection without a reply, which is an error.
pub(super) fn serves(
    select: &crate::brief::Select,
    path: &Path,
    write_free: bool,
) -> Result<Option<(String, Option<String>)>> {
    let settings = config::resident_settings(select.service_config.as_deref())?;
    let socket = settings.socket.clone().unwrap_or_else(default_socket);
    ensure!(
        socket.is_absolute() && !socket.components().any(|part| part == Component::ParentDir),
        "resident socket must be an absolute path without parent traversal"
    );
    let request = Request {
        version: VERSION,
        selection: Selection {
            workspace: select.workspace.clone(),
            cwd: Some(path.to_path_buf()),
        },
        client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        cursor: None,
        method: if write_free {
            Method::Locate
        } else {
            Method::Status
        },
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match call(&settings, &socket, &request).await {
                Ok(page) => Ok(page.data.and_then(|data| {
                    let workspace = data.get("workspace")?.as_str()?.to_owned();
                    let repo = data
                        .get("repo")
                        .and_then(serde_json::Value::as_str)
                        .filter(|repo| !repo.is_empty())
                        .map(str::to_owned);
                    Some((workspace, repo))
                })),
                Err(ExchangeError::Absent) => anyhow::bail!(
                    "the project's index is private to the memory service and no resident \
                     answers at {}. Start the service, or run this as the service user",
                    socket.display()
                ),
                Err(other) => Err(explain(other, path, &socket)),
            }
        })
}

/// Reads a workspace's status page from the resident.
struct Poller {
    settings: config::ResidentSettings,
    socket: PathBuf,
    selection: Selection,
}

impl Poller {
    /// The full status page, following continuation cursors. `None` means no resident is
    /// reachable or it does not serve this workspace.
    async fn page(&self) -> Result<Option<String>> {
        let mut text = String::new();
        let mut cursor = None;
        loop {
            let request = Request {
                version: VERSION,
                selection: self.selection.clone(),
                client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
                cursor: cursor.take(),
                method: Method::Status,
            };
            match call(&self.settings, &self.socket, &request).await {
                Ok(page) => {
                    text.push_str(&page.text);
                    match page.cursor {
                        Some(next) => cursor = Some(next),
                        None => return Ok(Some(text)),
                    }
                }
                Err(ExchangeError::Absent) => return Ok(None),
                Err(ExchangeError::Failed(error))
                    if matches!(
                        error.downcast_ref::<ResidentError>(),
                        Some(
                            ResidentError::Workspace
                                | ResidentError::Cwd
                                | ResidentError::Selection
                                | ResidentError::Unavailable
                        )
                    ) =>
                {
                    return Ok(None);
                }
                Err(ExchangeError::Failed(error)) => return Err(error),
            }
        }
    }
}

/// Read the status page for the selected workspace from the resident. `None` means no
/// resident is reachable or it does not serve this workspace.
pub(super) fn status(cli: &Cli) -> Result<Option<String>> {
    let settings = config::resident_settings(cli.service_config.as_deref())?;
    let socket = match &cli.command {
        Operation::Status {
            socket: Some(socket),
            ..
        } => socket.clone(),
        _ => settings.socket.clone().unwrap_or_else(default_socket),
    };
    if !socket.is_absolute() || socket.components().any(|part| part == Component::ParentDir) {
        return Ok(None);
    }
    let poller = Poller {
        settings,
        socket,
        selection: Selection {
            workspace: cli.workspace.clone(),
            cwd: Some(cli.cwd()?),
        },
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(poller.page())
}

fn default_socket() -> PathBuf {
    if config::hermetic() {
        return PathBuf::from("/nonexistent/agent-memory-hermetic/memory.sock");
    }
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
    /// Seconds between fetches of the members' remote bases; zero disables fetching.
    fetch_seconds: u64,
}

impl Target {
    /// Serve one workspace; it stays lexical when the service or the workspace opts out.
    fn new(
        workspace: Workspace,
        settings: &config::ResidentSettings,
        service_config: Option<PathBuf>,
    ) -> Self {
        Self {
            bm25: settings.bm25 || !workspace.embeddings,
            fetch_seconds: workspace.fetch_seconds.unwrap_or(settings.fetch_seconds),
            workspace,
            service_config,
        }
    }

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

/// Check the notes binding of a discovered workspace before any resident lane uses it.
pub(crate) fn verify_notes_workspace(workspace: &Workspace) -> Result<()> {
    registration::verify_notes_workspace(&notes::path_for(&workspace.db), &workspace.name)
}

/// Load the statically configured workspaces; a private resident without any configured
/// root or registration prefix serves the workspace around its working directory.
fn targets(
    cli: &Cli,
    settings: &config::ResidentSettings,
    extra: &[PathBuf],
) -> Result<Vec<Arc<Target>>> {
    let mut loaded = Vec::new();
    if settings.socket_gid.is_none()
        && (cli.root.is_some()
            || cli.index_dir.is_some()
            || (settings.workspaces.is_empty()
                && extra.is_empty()
                && settings.register_roots.is_empty()))
    {
        loaded.push(config::discover(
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
        loaded.push(workspace);
    }
    let mut list: Vec<Workspace> = Vec::new();
    for workspace in loaded {
        if let Err(error) = verify_notes_workspace(&workspace) {
            eprintln!(
                "workspace {} unavailable: {error:#}",
                workspace.root.display()
            );
            continue;
        }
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
        .map(|workspace| Arc::new(Target::new(workspace, settings, cli.service_config.clone())))
        .collect())
}

/// Load persisted registrations that are still under a register root and not already
/// served. A registration that cannot be loaded is logged and kept for a later restart.
fn registered_targets(
    settings: &config::ResidentSettings,
    service_config: Option<&Path>,
    records: &[Registration],
    served: &[Arc<Target>],
) -> Vec<Arc<Target>> {
    let mut list: Vec<Arc<Target>> = Vec::new();
    for record in records {
        let root = &record.root;
        if settings.registration_prefix(root).is_none() {
            eprintln!(
                "registered workspace {} is outside service.register_roots; not served",
                root.display()
            );
            continue;
        }
        let loaded = config::discover(Some(root), None, None).and_then(|workspace| {
            ensure!(
                workspace.root == *root,
                "registered root has no workspace state"
            );
            verify_notes_workspace(&workspace)?;
            Ok(workspace)
        });
        let workspace = match loaded {
            Ok(workspace) => workspace,
            Err(error) => {
                eprintln!(
                    "registered workspace {} unavailable: {error:#}",
                    root.display()
                );
                continue;
            }
        };
        let taken = served.iter().chain(&list).any(|target| {
            target.workspace.root == workspace.root || target.workspace.name == workspace.name
        });
        if taken {
            eprintln!(
                "registered workspace {} duplicates a served root or name; not served",
                root.display()
            );
            continue;
        }
        list.push(Arc::new(Target::new(
            workspace,
            settings,
            service_config.map(Path::to_owned),
        )));
    }
    list
}

/// Start the selected stdio profile. The v1 bridge routes notes and archive independently.
async fn mcp(cli: Cli, settings: config::ResidentSettings, socket: PathBuf) -> Result<()> {
    if let Operation::Mcp {
        api_v1: true,
        conversations_config,
        ..
    } = cli.command
    {
        return spaces_v1::serve(settings, socket, conversations_config, cli.workspace).await;
    }
    let cwd = cli.cwd()?;
    let structured = matches!(
        cli.command,
        Operation::Mcp {
            structured: true,
            ..
        }
    );
    let profile = match &cli.command {
        Operation::Mcp {
            notes_profile: NotesProfile::Vacuum,
            batch: Some(batch),
            ..
        } => Profile::Vacuum {
            batch: batch.clone(),
        },
        _ => Profile::Default,
    };
    let conversations = match &cli.command {
        Operation::Mcp {
            conversations_config,
            ..
        } if profile == Profile::Default => crate::consolidation::service::conversation_handler(
            conversations_config.as_deref(),
            &cwd,
            cli.workspace.as_deref(),
        )?,
        _ => None,
    };
    let configured = cli.root.is_some()
        || !settings.workspaces.is_empty()
        || !settings.register_roots.is_empty();
    // Discovery waits until fallback, so an MCP client can ask the resident for a
    // named workspace even when its startup cwd has no project.
    let cli = Arc::new(cli);
    let fallback_capacity = Arc::new(Semaphore::new(READERS));
    // The resident's package version from its latest reply: `None` until known, `Some(None)`
    // for a resident older than the version handshake.
    let service: Arc<Mutex<Option<Option<String>>>> = Arc::default();
    let caller = cwd.clone();
    let backend: agent_memory_mcp::Backend = Arc::new(move |mut request| {
        let caller = caller.clone();
        let socket = socket.clone();
        let cli = Arc::clone(&cli);
        let settings = settings.clone();
        let capacity = Arc::clone(&fallback_capacity);
        let service = Arc::clone(&service);
        Box::pin(async move {
            if request.selection.workspace.is_none() {
                request.selection.workspace.clone_from(&cli.workspace);
            }
            if request.method.writes_notes() || matches!(request.method, Method::CheckpointSave(_))
            {
                check_mcp_write(&settings, &socket, &request.selection).await?;
            }
            let status = matches!(request.method, Method::Status);
            // Reads that show files are compared with the caller's checkout afterwards.
            let marked = crate::local_changes::requested(&request.method).map(|requested| {
                let mut selection = request.selection.clone();
                selection.cwd.get_or_insert_with(|| caller.clone());
                (requested, selection)
            });
            let remember = |version: Option<Option<String>>| {
                if let Ok(mut known) = service.lock() {
                    *known = version;
                }
            };
            let (page, notice) = async {
                let owner = resident_uid(&settings, &socket)?;
                let local = rustix::process::geteuid().as_raw() == owner;
                match agent_memory_mcp::exchange_page(&socket, owner, &request).await {
                    Ok(result) => {
                        let mismatch = Mismatch::check(PACKAGE_VERSION, result.service.as_deref());
                        remember(Some(result.service));
                        Ok((result.page, mismatch.map(|m| m.to_string())))
                    }
                    Err(ExchangeError::Failed(error)) => {
                        if let Some(mismatch) = error.downcast_ref::<Mismatch>().cloned() {
                            // Another socket protocol: reads may still use the local index,
                            // saying why; writes are refused with the mismatch.
                            if local
                                && !request.method.writes_notes()
                                && !request.method.is_checkpoint_method()
                            {
                                let page =
                                    fallback(&cli, &settings, configured, &capacity, request)
                                        .await?;
                                return Ok((page, Some(format!("Read-only fallback: {mismatch}"))));
                            }
                            return Err(error);
                        }
                        let busy = matches!(
                            error.downcast_ref::<ResidentError>(),
                            Some(ResidentError::Busy)
                        );
                        let known = service.lock().ok().and_then(|known| known.clone());
                        let known = match known {
                            Some(known) => Some(known),
                            None if !busy => {
                                // Learn the version once with a status call, so a refused
                                // first call still names a mismatch.
                                let probe = Request {
                                    cursor: None,
                                    method: Method::Status,
                                    ..request.clone()
                                };
                                let learned =
                                    agent_memory_mcp::exchange_page(&socket, owner, &probe)
                                        .await
                                        .ok()
                                        .map(|result| result.service);
                                if learned.is_some() {
                                    remember(learned.clone());
                                }
                                learned
                            }
                            None => None,
                        };
                        Err(
                            match known.and_then(|v| Mismatch::check(PACKAGE_VERSION, v.as_deref()))
                            {
                                Some(mismatch) => error.context(mismatch),
                                None => error,
                            },
                        )
                    }
                    Err(ExchangeError::Absent) if !local => Err(ResidentError::Unavailable.into()),
                    // Note writes need the resident's projection lane and the owner's state.
                    Err(ExchangeError::Absent)
                        if request.method.writes_notes()
                            || request.method.is_checkpoint_method() =>
                    {
                        remember(None);
                        Err(anyhow::Error::from(ResidentError::NotesUnavailable)
                            .context(Notice(unreachable_notice(&socket))))
                    }
                    Err(ExchangeError::Absent) => {
                        remember(None);
                        let page =
                            fallback(&cli, &settings, configured, &capacity, request).await?;
                        Ok((page, Some(unreachable_notice(&socket))))
                    }
                }
            }
            .await?;
            let mut page = if status {
                crate::human::status_reply(page)
            } else {
                page
            };
            if let Some((requested, selection)) = marked {
                let checkout = selection.cwd.clone().unwrap_or_default();
                let facts = Request {
                    version: VERSION,
                    selection,
                    cursor: None,
                    client: Some(PACKAGE_VERSION.into()),
                    method: Method::Status,
                };
                let facts = async {
                    let answered = match resident_uid(&settings, &socket) {
                        Ok(owner) => agent_memory_mcp::exchange(&socket, owner, &facts).await,
                        Err(_) => Err(ExchangeError::Absent),
                    };
                    match answered {
                        Ok(page) => page.data,
                        Err(ExchangeError::Absent) => {
                            fallback(&cli, &settings, configured, &capacity, facts.clone())
                                .await
                                .ok()
                                .and_then(|page| page.data)
                        }
                        Err(ExchangeError::Failed(_)) => None,
                    }
                };
                let reserved = notice.as_ref().map_or(0, |notice| notice.len() + 1);
                crate::local_changes::mark_page(&mut page, requested, checkout, reserved, facts)
                    .await;
            }
            Ok(match notice {
                Some(notice) => page.with_notice(&notice),
                None => page,
            })
        })
    });
    let categories = agent_memory_core::notes::CATEGORIES
        .iter()
        .map(|category| category.name.to_owned())
        .collect();
    agent_memory_mcp::serve_with_conversations(
        backend,
        cwd,
        categories,
        profile,
        structured,
        conversations,
    )
    .await
}

/// Why a reply comes from the in-process read-only fallback: no resident listens.
fn unreachable_notice(socket: &Path) -> String {
    format!(
        "Read-only fallback: no agent-memory resident listens at {}; this reply comes from the local index and note writes are refused. Start the resident; if it is running, restart the MCP server or the session.",
        socket.display()
    )
}

/// Run a read on pinned evidence. Search pins the notes view with a real SELECT
/// before pinning the index. Retry if an index commit crossed that acquisition,
/// including when the notes store first appeared. Once pinned, the pair stays
/// coherent even if projection marks notes while the response renders.
fn read_snapshot<T>(
    index: &rusqlite::Connection,
    notes: &mut Option<rusqlite::Connection>,
    notes_path: &Path,
    is_search: bool,
    read: impl FnOnce(&rusqlite::Connection, Option<&rusqlite::Connection>, i64) -> Result<T>,
) -> Result<T> {
    let data_version = |conn: &rusqlite::Connection| {
        conn.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
    };
    for _ in 0..3 {
        let before = is_search.then(|| data_version(index)).transpose()?;
        // The notes store appears with the first note. Check again on each attempt.
        if notes.is_none() {
            *notes = notes::open_readable(notes_path).ok().flatten();
        }
        let notes_tx = notes
            .as_ref()
            .filter(|_| is_search)
            .map(rusqlite::Connection::unchecked_transaction)
            .transpose()?;
        if let Some(tx) = &notes_tx {
            notes::read::stamp(tx)?;
        }
        let index_tx = index.unchecked_transaction()?;
        let current = data_version(&index_tx)?;
        if before.is_some_and(|version| version != current) {
            continue;
        }
        return read(&index_tx, notes_tx.as_deref().or(notes.as_ref()), current);
    }
    Err(ResidentError::Busy.into())
}

/// Answer a read in-process from the owner's index, as the resident would.
async fn fallback(
    cli: &Arc<Cli>,
    settings: &config::ResidentSettings,
    configured: bool,
    capacity: &Arc<Semaphore>,
    request: Request,
) -> Result<Page> {
    let permit = Arc::clone(capacity)
        .try_acquire_owned()
        .context(ResidentError::Busy)?;
    let cli = Arc::clone(cli);
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let target = if configured {
            let mut entries = targets(&cli, &settings, &[])?;
            if let Ok(dir) = settings.state_dir() {
                let owner = rustix::process::geteuid().as_raw();
                let records = Registry::new(dir, owner).load().unwrap_or_default();
                let extra = registered_targets(
                    &settings,
                    cli.service_config.as_deref(),
                    &records,
                    &entries,
                );
                entries.extend(extra);
            }
            let i = select(&entries, &request.selection, |entry| entry)?;
            Arc::clone(&entries[i])
        } else {
            let workspace = config::discover(
                request.selection.cwd.as_deref(),
                None,
                request.selection.workspace.as_deref(),
            )
            .context(ResidentError::Selection)?;
            verify_notes_workspace(&workspace)?;
            Arc::new(Target::new(
                workspace,
                &settings,
                cli.service_config.clone(),
            ))
        };
        let (embedding, redactor) = target.context(false)?;
        let conn = store::readable(&target.workspace.db).context(ResidentError::NotReady)?;
        let client = registry::embedder(&embedding.provider, &redactor, target.bm25);
        read_snapshot(
            &conn,
            &mut None,
            &notes::path_for(&target.workspace.db),
            matches!(request.method, Method::Search(_)),
            |index, notes, _| {
                render(
                    &target,
                    index,
                    &redactor,
                    ReadInputs {
                        client: client.as_deref(),
                        cache: None,
                        vectors: None,
                        blobs: &mut crate::SourceCache::default(),
                        notes,
                    },
                    &mut None,
                    request,
                    // No scheduler runs in-process: the vacuum status is unavailable.
                    ("in-process read-only", None),
                )
            },
        )
    })
    .await?
}

type Reply = oneshot::Sender<Result<Page>>;
type Job = (Request, Reply);

/// The latest refresh outcome and any running build, shared by a workspace's workers.
struct WorkspaceState {
    /// Only serialize query-cache setup. Each reader then owns its own connection.
    query_cache_open: Mutex<()>,
    last: Mutex<String>,
    build: build::Progress,
    /// Refresh outcomes recorded, successes and failures, since the workspace was served.
    settled: AtomicU64,
    /// Whether the latest outcome was a failure.
    failed: AtomicBool,
    /// Last fetch result per remote-based member.
    fetches: Mutex<fetch::FetchBoard>,
    /// Wakes the refresh worker for an ordinary stamp-checked refresh after a fetch moved refs.
    wake: tokio::sync::Notify,
    /// Recomputes the cached duplicate summary after a refresh.
    summary: Arc<crate::dupes::SummaryJob>,
    /// Status lines of the daily vacuum scheduler; empty when it is off and never ran.
    vacuum: Mutex<Vec<String>>,
    /// The scheduler's structured status; `None` before its first step or after a failed one.
    vacuum_snapshot: Mutex<Option<vacuum::Snapshot>>,
}

impl WorkspaceState {
    fn new(target: &Target) -> Self {
        Self::with_board(fetch::FetchBoard::new(target))
    }

    /// A state with the given fetch board.
    fn with_board(board: fetch::FetchBoard) -> Self {
        Self {
            query_cache_open: Mutex::new(()),
            last: Mutex::new("awaiting source check".into()),
            build: build::Progress::default(),
            settled: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            fetches: Mutex::new(board),
            wake: tokio::sync::Notify::new(),
            summary: Arc::default(),
            vacuum: Mutex::new(Vec::new()),
            vacuum_snapshot: Mutex::new(None),
        }
    }

    /// Two readers switching a new database to WAL at once can fail with SQLITE_BUSY
    /// even with a busy timeout. Release the lock before either starts a query.
    fn open_query_cache(&self, index: &Path) -> Result<QueryCache> {
        let _setup = self
            .query_cache_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        QueryCache::open(&index.with_file_name("query-cache.sqlite"))
    }

    /// Record one member's fetch result and return the previous one.
    fn record_fetch(&self, name: &str, outcome: fetch::Outcome) -> Option<fetch::Outcome> {
        self.fetches.lock().ok()?.record(name, outcome)
    }

    /// The service line with the per-member fetch lines and the vacuum lines that follow it.
    fn report(&self) -> String {
        let mut text = self.describe_with_progress();
        if let Ok(board) = self.fetches.lock() {
            for line in board.describe() {
                text.push('\n');
                text.push_str(&line);
            }
        }
        if let Ok(lines) = self.vacuum.lock() {
            for line in lines.iter() {
                text.push('\n');
                text.push_str(line);
            }
        }
        text
    }

    /// Publish the vacuum scheduler's status lines and structured snapshot.
    fn set_vacuum(&self, lines: Vec<String>, snapshot: Option<vacuum::Snapshot>) {
        if let Ok(mut current) = self.vacuum.lock() {
            *current = lines;
        }
        if let Ok(mut current) = self.vacuum_snapshot.lock() {
            *current = snapshot;
        }
    }

    /// The vacuum scheduler's latest structured snapshot, if it published one.
    fn vacuum_snapshot(&self) -> Option<vacuum::Snapshot> {
        self.vacuum_snapshot.lock().ok()?.clone()
    }

    /// Record the outcome of the latest refresh.
    fn set(&self, text: String) {
        self.record(text, false);
    }

    /// Record a refresh that failed. The text is already redacted and bounded.
    fn fail(&self, text: String) {
        self.record(text, true);
    }

    fn record(&self, text: String, failed: bool) {
        if let Ok(mut last) = self.last.lock() {
            *last = text;
        }
        self.failed.store(failed, Ordering::Release);
        self.settled.fetch_add(1, Ordering::Release);
    }

    fn last(&self) -> String {
        self.last
            .lock()
            .map(|last| last.clone())
            .unwrap_or_default()
    }

    /// One status line: the running build's phase and counts, then the last outcome.
    fn describe(&self) -> String {
        let last = self.last();
        match self.build.describe() {
            Some(running) => format!("building: {running}; last result: {last}"),
            None => last,
        }
    }

    /// The structured progress reading, including the latest outcome.
    fn snapshot(&self) -> progress::Snapshot {
        // Read the outcome first: a build that settles between the reads then shows as
        // still running, never as finished without its outcome.
        let settled = self.settled.load(Ordering::Acquire);
        let failed = self.failed.load(Ordering::Acquire);
        let last = self.last();
        progress::Snapshot {
            settled,
            failed,
            last,
            ..self.build.snapshot()
        }
    }

    /// The text after "Service " on a status page: the 0.7.0 line, then the structured
    /// `Progress {json}` line the CLI follows.
    fn describe_with_progress(&self) -> String {
        format!("{}\n{}", self.describe(), self.snapshot().line())
    }

    /// True while a build is running.
    fn building(&self) -> bool {
        self.build.describe().is_some()
    }
}

/// One served workspace: its read lanes, refresh trigger and shared status.
struct Resident {
    target: Arc<Target>,
    readers: [mpsc::Sender<Job>; READERS],
    next_reader: AtomicUsize,
    refresh: mpsc::Sender<()>,
    /// Wakes the refresh worker to project notes written since its last pass.
    project: mpsc::Sender<()>,
    /// The single writer of this workspace's notes store.
    notes: Arc<crate::notes::Writer>,
    state: Arc<WorkspaceState>,
    /// Set before an unregistered entry is dropped so its workers' exit is expected.
    retired: Arc<AtomicBool>,
    /// Resolves once the refresh worker, and so any running build, has stopped.
    stopped: Mutex<Option<oneshot::Receiver<()>>>,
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
                data: None,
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

    /// Answer a note method on the blocking pool. Writes go to `notes.sqlite` only, so they
    /// never wait for a running build; the projection lane is woken afterwards.
    async fn notes(&self, request: Request, peer: Peer, owner: u32) -> Result<Page> {
        let writes = request.method.writes_notes();
        let target = Arc::clone(&self.target);
        let writer = Arc::clone(&self.notes);
        let page = tokio::task::spawn_blocking(move || {
            note_method(&target, &writer, request, peer, owner)
        })
        .await??;
        if writes
            && page.data.as_ref().is_some_and(|data| {
                data.get("error").is_none()
                    && data.get("dry_run").and_then(serde_json::Value::as_bool) != Some(true)
                    && data.get("replayed").and_then(serde_json::Value::as_bool) != Some(true)
            })
        {
            let _ = self.project.try_send(());
        }
        Ok(page)
    }

    /// Route a private archive request through the normal serialized notes writer.
    fn consolidate_notes(
        &self,
        scope: &crate::consolidation::Scope,
        owner_uid: u32,
        request: &crate::consolidation::application::OwnerRequest,
    ) -> Result<Option<crate::consolidation::application::NotesResult>> {
        let target = &self.target;
        let result = self.notes.owner_consolidation(
            &target.workspace,
            || {
                let (_, redactor) = target.context(false)?;
                let limits =
                    config::notes_limits(&target.workspace, target.service_config.as_deref())?;
                Ok((redactor, limits))
            },
            scope,
            owner_uid,
            request,
        )?;
        if result.is_some() {
            let _ = self.project.try_send(());
        }
        Ok(result)
    }

    /// Start the semantic duplicate check of this workspace.
    async fn duplicate_check_start(&self, request: Request) -> Result<Page> {
        let Method::DuplicateCheckStart(args) = request.method else {
            bail!("not a check start");
        };
        ensure!(
            request.cursor.is_none(),
            "duplicate_check_start does not accept a continuation"
        );
        crate::dupes::start(check_context(&self.target), args).await
    }

    /// Read the semantic check of this workspace for a peer; `may_start` is the peer's
    /// authorization to start one, which `data.can_start` reflects. Never starts a check.
    async fn duplicate_check(&self, request: Request, may_start: bool) -> Result<Page> {
        let Method::DuplicateCheck(args) = request.method else {
            bail!("not a check read");
        };
        let ctx = check_context(&self.target);
        let cursor = request.cursor;
        tokio::task::spawn_blocking(move || {
            crate::dupes::check_method_for(&ctx, may_start, &args, cursor.as_deref())
        })
        .await?
    }

    /// Stop serving: mark worker exits as expected and hand back the stop signal.
    fn retire(&self) -> Option<oneshot::Receiver<()>> {
        self.retired.store(true, Ordering::Relaxed);
        self.stopped.lock().ok()?.take()
    }
}

/// The workspaces currently served. Registration adds and removes entries at run time.
#[derive(Default)]
struct Served(RwLock<Vec<Arc<Resident>>>);

impl Served {
    /// Resolve a request's selection against the current entries.
    fn select(&self, selection: &Selection) -> Result<Arc<Resident>> {
        let entries = self
            .0
            .read()
            .map_err(|_| anyhow::anyhow!("served workspace list poisoned"))?;
        let index = select(&entries, selection, |entry| &entry.target)?;
        Ok(Arc::clone(&entries[index]))
    }

    /// Resolve only the exact root and workspace pinned in a private writer grant.
    fn select_consolidation(&self, workspace: &str, root: &Path) -> Result<Arc<Resident>> {
        let entries = self
            .0
            .read()
            .map_err(|_| anyhow::anyhow!("served workspace list poisoned"))?;
        let mut matching = entries.iter().filter(|entry| {
            let current = &entry.target.workspace;
            current.name == workspace
                && current.root == root
                && !entry.retired.load(Ordering::Relaxed)
        });
        let entry = matching.next().context(ResidentError::Workspace)?;
        ensure!(matching.next().is_none(), ResidentError::Selection);
        Ok(Arc::clone(entry))
    }

    /// Answer `locate`: the selected workspace and the member repository that contains the
    /// directory, chosen as for every read. Opens no store and queues no work.
    fn locate(&self, selection: &Selection) -> Result<Page> {
        let entry = self.select(selection)?;
        let workspace = &entry.target.workspace;
        let mut data = serde_json::json!({"workspace": workspace.name});
        if let Some(repo) = selection
            .cwd
            .as_deref()
            .and_then(|cwd| workspace.repo_of(cwd))
        {
            data["repo"] = repo.into();
        }
        Ok(Page {
            text: String::new(),
            cursor: None,
            data: Some(data),
        })
    }

    /// The brief of a directory above the served workspaces: counts lines for the workspaces
    /// under it. `None` when a workspace was named, a workspace contains the directory, or none
    /// lies below it. With `write_free`, a notes store of an older schema fails the overview
    /// with [`ResidentError::NotesUpgrade`] instead of being upgraded.
    async fn overview(
        &self,
        selection: &Selection,
        budget: Option<u64>,
        write_free: bool,
    ) -> Result<Option<Page>> {
        let Some(cwd) = selection
            .cwd
            .as_ref()
            .filter(|path| selection.workspace.is_none() && path.is_absolute())
            .and_then(|path| path.canonicalize().ok())
        else {
            return Ok(None);
        };
        let entries = self.snapshot();
        if entries
            .iter()
            .any(|entry| entry.target.workspace.selection_depth(&cwd).is_some())
        {
            return Ok(None);
        }
        let mut below: Vec<Arc<Target>> = entries
            .iter()
            .filter(|entry| {
                entry
                    .target
                    .workspace
                    .root
                    .canonicalize()
                    .is_ok_and(|root| root.starts_with(&cwd))
            })
            .map(|entry| Arc::clone(&entry.target))
            .collect();
        if below.is_empty() {
            return Ok(None);
        }
        below.sort_by(|a, b| a.workspace.name.cmp(&b.workspace.name));
        let page = tokio::task::spawn_blocking(move || {
            let mut enabled = Vec::new();
            for target in &below {
                let limits =
                    config::notes_limits(&target.workspace, target.service_config.as_deref())?;
                enabled.push((&target.workspace, limits.enabled));
            }
            if write_free {
                refuse_upgrade(crate::notes::overview_read_method(&enabled, budget))
            } else {
                crate::notes::overview_method(&enabled, budget)
            }
        })
        .await??;
        Ok(Some(page))
    }

    /// Answer `workspace_list`: the sorted, deduplicated names of every served workspace,
    /// configured or registered at run time, as page text and `data.workspaces`. Names
    /// only: roots, the caller's cwd and index paths never leave the resident. The list is
    /// one page, so a continuation is refused.
    fn workspace_list(&self, cursor: Option<&str>) -> Result<Page> {
        ensure!(cursor.is_none(), ResidentError::Cursor);
        let names: BTreeSet<String> = self
            .snapshot()
            .iter()
            .map(|entry| entry.target.workspace.name.clone())
            .collect();
        Ok(workspace_list_page(names.into_iter().collect()))
    }

    /// Resolve exactly one served name for a settings request, then run the store operation
    /// with the resident's explicit configuration. Filesystem work runs off the async lane.
    async fn workspace_settings(
        &self,
        selection: &Selection,
        cursor: Option<&str>,
        args: serde_json::Value,
    ) -> Result<Page> {
        ensure!(
            selection.cwd.is_none() && cursor.is_none(),
            ResidentError::InvalidSettings
        );
        let name = selection
            .workspace
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .context(ResidentError::InvalidSettings)?;
        let target = {
            let entries = self
                .0
                .read()
                .map_err(|_| ResidentError::SettingsUnavailable)?;
            let mut matching = entries
                .iter()
                .filter(|entry| entry.target.workspace.name == name);
            let entry = matching.next().context(ResidentError::Workspace)?;
            ensure!(matching.next().is_none(), ResidentError::Workspace);
            Arc::clone(&entry.target)
        };
        let data = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
            let config = target.service_config.as_deref();
            ensure!(
                config.is_some_and(Path::is_file),
                ResidentError::SettingsUnavailable
            );
            crate::limit_settings::handle(&target.workspace, config, &args).map_err(|error| {
                match crate::limit_settings::error_code(&error) {
                    "invalid_settings" => ResidentError::InvalidSettings,
                    "settings_conflict" => ResidentError::SettingsConflict,
                    _ => ResidentError::SettingsUnavailable,
                }
                .into()
            })
        })
        .await
        .map_err(|_| ResidentError::SettingsUnavailable)??;
        Ok(Page {
            text: "Workspace note limits".into(),
            cursor: None,
            data: Some(data),
        })
    }

    /// Clone the current entries without holding the lock.
    fn snapshot(&self) -> Vec<Arc<Resident>> {
        self.0
            .read()
            .map(|entries| entries.clone())
            .unwrap_or_default()
    }

    /// Insert an entry, retiring any entry for the same root and returning its stop signal.
    fn insert(&self, entry: Arc<Resident>) -> Option<oneshot::Receiver<()>> {
        let mut entries = self.0.write().ok()?;
        let mut previous = None;
        entries.retain(|old| {
            if old.target.workspace.root == entry.target.workspace.root {
                previous = old.retire();
                false
            } else {
                true
            }
        });
        entries.push(entry);
        previous
    }

    /// Remove and retire the entry for a root, returning it.
    fn remove(&self, root: &Path) -> Option<Arc<Resident>> {
        let mut entries = self.0.write().ok()?;
        let at = entries
            .iter()
            .position(|entry| entry.target.workspace.root == root)?;
        Some(entries.remove(at))
    }
}

/// The `workspace_list` page for already sorted names: a compact Markdown list, and the
/// same names in `data.workspaces` for the Hub.
fn workspace_list_page(names: Vec<String>) -> Page {
    let mut text = format!("Workspaces · {}", names.len());
    for name in &names {
        text.push_str("\n- ");
        text.push_str(name);
    }
    Page {
        text,
        cursor: None,
        data: Some(serde_json::json!({ "workspaces": names })),
    }
}

/// Worker tasks report whether they stopped because their workspace was unregistered.
type Workers = JoinSet<bool>;

/// Keep a read session warm across bursts of evidence requests.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Start a workspace's readers and refresh worker. `after` delays the first refresh until a
/// replaced entry's build has stopped, so two builds never write one index at once.
fn spawn_resident(
    target: Arc<Target>,
    seconds: u64,
    after: Option<oneshot::Receiver<()>>,
    workers: &mut Workers,
    side: &mut JoinSet<()>,
) -> Arc<Resident> {
    if !target.bm25 {
        let warm = Arc::clone(&target);
        side.spawn_blocking(move || warm_provider(&warm));
    }
    let state = Arc::new(WorkspaceState::new(&target));
    if has_build(&target) {
        // A summary missing for the current code is computed once at start.
        state
            .summary
            .schedule(target.workspace.db.clone(), target.workspace.name.clone());
        crate::dupes::resume(check_context(&target));
    }
    let retired = Arc::new(AtomicBool::new(false));
    let pages = Arc::new(ResponseCache::default());
    // The readers hold one copy of the workspace's vector matrix instead of one each.
    let vectors = Arc::new(SharedVectors::default());
    let readers = std::array::from_fn(|_| {
        let (send, mut recv) = mpsc::channel(8);
        let current = Arc::clone(&target);
        let state = Arc::clone(&state);
        let pages = Arc::clone(&pages);
        let vectors = Arc::clone(&vectors);
        let retired = Arc::clone(&retired);
        workers.spawn_blocking(move || {
            read_worker(
                &current,
                &mut recv,
                &state,
                &pages,
                &vectors,
                READ_IDLE_TIMEOUT,
            );
            retired.load(Ordering::Relaxed)
        });
        send
    });
    let (refresh, signals) = mpsc::channel(1);
    let (project, projections) = mpsc::channel(1);
    let (done, stopped) = oneshot::channel::<()>();
    let worker_state = Arc::clone(&state);
    let worker_retired = Arc::clone(&retired);
    let worker_target = Arc::clone(&target);
    let notes: Arc<crate::notes::Writer> = Arc::default();
    let scheduler_notes = Arc::clone(&notes);
    workers.spawn(async move {
        if let Some(previous) = after {
            let _ = previous.await;
        }
        // The fetch and vacuum loops never end on their own; they stop with the refresh
        // worker.
        tokio::select! {
            () = refresh_worker(
                Arc::clone(&worker_target),
                seconds,
                signals,
                projections,
                Arc::clone(&worker_state),
            ) => {}
            () = fetch::fetch_worker(Arc::clone(&worker_target), Arc::clone(&worker_state)) => {}
            () = vacuum::vacuum_worker(worker_target, worker_state, scheduler_notes) => {}
        }
        drop(done);
        worker_retired.load(Ordering::Relaxed)
    });
    Arc::new(Resident {
        target,
        readers,
        next_reader: AtomicUsize::new(0),
        refresh,
        project,
        notes,
        state,
        retired,
        stopped: Mutex::new(Some(stopped)),
    })
}

/// What the semantic check of a workspace needs: its index, root, `[agents]` section and
/// Agent Run client.
fn check_context(target: &Target) -> crate::dupes::CheckContext {
    workspace_check_context(&target.workspace)
}

/// Construct the client and admission policy from the same workspace snapshot.
fn workspace_check_context(workspace: &config::Workspace) -> crate::dupes::CheckContext {
    #[cfg(feature = "source-run")]
    let run: Option<Arc<dyn crate::dupes::RunClient>> = Some(Arc::new(crate::agents::RunCli {
        binary: workspace.run.binary.clone(),
        home: workspace.run.home.clone(),
        broker_socket: workspace.run.broker_socket.clone(),
    }));
    #[cfg(not(feature = "source-run"))]
    let run = None;
    crate::dupes::CheckContext {
        db: workspace.db.clone(),
        workspace: workspace.name.clone(),
        root: workspace.root.clone(),
        agents: workspace.agents.clone(),
        run,
        pace: crate::dupes::Pace::default(),
    }
}

/// True when the workspace index holds a completed build.
fn has_build(target: &Target) -> bool {
    store::readable(&target.workspace.db)
        .and_then(|conn| store::meta(&conn, "last_build"))
        .is_ok_and(|report| report.is_some())
}

type PageKey = ([u8; 32], [u8; 32]);

/// Estimated byte budget for cached pages, including structured data, per workspace.
const RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Pages one resident retains.
const RESPONSE_ENTRIES: usize = 256;

/// Immutable pages shared by the workspace's SQLite readers.
#[derive(Default)]
struct ResponseCache(RwLock<ResponsePages>);

/// Cached pages in insertion order, oldest first, with their retained bytes.
#[derive(Default)]
struct ResponsePages {
    entries: VecDeque<(PageKey, Page, usize)>,
    bytes: usize,
}

impl ResponseCache {
    fn get(&self, generation: [u8; 32], query: [u8; 32]) -> Option<Page> {
        self.0
            .read()
            .ok()?
            .entries
            .iter()
            .find(|(key, _, _)| *key == (generation, query))
            .map(|(_, page, _)| page.clone())
    }

    /// Retain a page whose text, cursor and data fit the estimated byte budget,
    /// evicting the oldest pages first. An oversized page is not retained; its
    /// caller still returns it.
    fn put(&self, generation: [u8; 32], query: [u8; 32], page: &Page) {
        let weight = response_bytes(page);
        if weight > RESPONSE_BYTES {
            return;
        }
        if let Ok(mut pages) = self.0.write() {
            if pages
                .entries
                .iter()
                .any(|(key, _, _)| *key == (generation, query))
            {
                return;
            }
            while pages.bytes + weight > RESPONSE_BYTES || pages.entries.len() >= RESPONSE_ENTRIES {
                let Some((_, _, old)) = pages.entries.pop_front() else {
                    break;
                };
                pages.bytes -= old;
            }
            pages.bytes += weight;
            pages
                .entries
                .push_back(((generation, query), page.clone(), weight));
        }
    }

    fn clear(&self) {
        if let Ok(mut pages) = self.0.write() {
            pages.entries.clear();
            pages.bytes = 0;
        }
    }
}

/// The bytes a page retains: its text and cursor, and its structured data.
fn response_bytes(page: &Page) -> usize {
    let data = page.data.as_ref().map_or(0, value_bytes);
    page.text.len() + page.cursor.as_ref().map_or(0, String::len) + data
}

/// Bounded estimate of the memory a JSON value holds, without serializing it: one slot per
/// value plus the heap bytes of strings, object keys and array capacities.
fn value_bytes(value: &serde_json::Value) -> usize {
    let slot = std::mem::size_of::<serde_json::Value>();
    match value {
        serde_json::Value::String(text) => slot + text.capacity(),
        serde_json::Value::Array(items) => {
            slot + (items.capacity() - items.len()) * slot
                + items.iter().map(value_bytes).sum::<usize>()
        }
        serde_json::Value::Object(fields) => {
            slot + fields.iter().fold(0, |sum, (key, item)| {
                sum + std::mem::size_of::<String>() + key.capacity() + value_bytes(item)
            })
        }
        _ => slot,
    }
}

/// Reuse the read session until evidence requests go idle. Status polls neither extend
/// the deadline nor open a warm session. Before the first completed build only status
/// answers, with build progress; other reads fail with an index-building or not-ready error.
fn read_worker(
    target: &Target,
    jobs: &mut mpsc::Receiver<Job>,
    refresh: &WorkspaceState,
    pages: &ResponseCache,
    vectors: &SharedVectors,
    idle_timeout: Duration,
) {
    static STATUS_REDACTOR: std::sync::LazyLock<Result<Redactor>> =
        std::sync::LazyLock::new(|| Redactor::with_key(None));
    let runtime = tokio::runtime::Handle::current();
    let mut reopened = false;
    while let Some((request, reply)) = jobs.blocking_recv() {
        if reply.is_closed() {
            continue;
        }
        let ready = (|| -> Result<_> {
            let conn = store::readable(&target.workspace.db)?;
            let context = (!matches!(request.method, Method::Status))
                .then(|| target.context(false))
                .transpose()?;
            Ok((conn, context))
        })();
        let (conn, context) = match ready {
            Ok(ready) => ready,
            // Before the first build only status can answer, with the build's progress.
            Err(_) if matches!(request.method, Method::Status) => {
                let _ = reply.send(unbuilt_status(
                    target,
                    refresh,
                    request.selection.cwd.as_deref(),
                ));
                continue;
            }
            Err(error) => {
                let code = if refresh.building() {
                    ResidentError::Building
                } else {
                    ResidentError::NotReady
                };
                let _ = reply.send(Err(error.context(code)));
                continue;
            }
        };
        // A page hit still validates the workspace configuration above, but only
        // a search miss needs an embedding client and its writable query cache.
        let hybrid = std::cell::LazyCell::new(|| {
            let client = context.as_ref().and_then(|(embedding, redactor)| {
                registry::embedder(&embedding.provider, redactor, target.bm25)
            });
            let cache = client.as_ref().and_then(|_| {
                refresh
                    .open_query_cache(&target.workspace.db)
                    .map_err(|error| eprintln!("query embedding cache unavailable: {error:#}"))
                    .ok()
            });
            (client, cache)
        });
        let mut search = None;
        let mut blobs = crate::SourceCache::default();
        let notes_path = agent_memory_core::notes::path_for(&target.workspace.db);
        let mut notes = None;
        let mut version = None;
        let mut generation = [0; 32];
        let mut deadline = None;
        let mut job = Some((request, reply));
        while let Some((request, reply)) = job.take() {
            if !reply.is_closed() {
                let keep_warm = !matches!(request.method, Method::Status);
                let state = refresh.report();
                let scheduler = refresh.vacuum_snapshot();
                let page = (|| {
                    let is_search = matches!(request.method, Method::Search(_));
                    // A search ranks the caller's own branch first, so its page is
                    // cached for that branch only.
                    let own = request
                        .selection
                        .cwd
                        .as_deref()
                        .filter(|_| is_search)
                        .and_then(|cwd| target.workspace.linked_branch(cwd));
                    let request_key = page_key(&request)?.map(|key| match &own {
                        Some(own) => {
                            let mut hasher = Sha256::new();
                            hasher.update(key);
                            hasher.update(format!("{own:?}"));
                            hasher.finalize().into()
                        }
                        None => key,
                    });
                    let (page, insert_key) = read_snapshot(
                        &conn,
                        &mut notes,
                        &notes_path,
                        is_search,
                        |tx, note_view, current| {
                            let version_key = tx
                                .prepare_cached(
                                    "SELECT key,value FROM metadata WHERE key='generation'
                         UNION ALL SELECT key,value FROM metadata WHERE key='last_build' LIMIT 1",
                                )?
                                .query_row([], |row| {
                                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                                })
                                .optional()?;
                            // A schema without any published build, e.g. after a failed first build.
                            if version_key.is_none() && !matches!(request.method, Method::Status) {
                                bail!(if refresh.building() {
                                    ResidentError::Building
                                } else {
                                    ResidentError::NotReady
                                });
                            }
                            let publication = version_key.as_ref().map(|(_, value)| value.as_str());
                            let key_generation =
                                Sha256::digest(publication.unwrap_or("").as_bytes()).into();
                            if version != Some(current) || generation != key_generation {
                                search = None;
                                if version.is_some() && generation == key_generation {
                                    pages.clear();
                                }
                                version = Some(current);
                                generation = key_generation;
                            }
                            // Across connections a durable generation and notes stamp identify pages.
                            // A legacy last_build value cannot replace the old connection's data_version.
                            if keep_warm
                                && std::mem::take(&mut reopened)
                                && !version_key
                                    .as_ref()
                                    .is_some_and(|(key, _)| key == "generation")
                            {
                                pages.clear();
                            }
                            let key = notes_page_key(request_key, note_view, is_search)?;
                            if let Some(key) = key
                                && let Some(page) = pages.get(generation, key)
                            {
                                return Ok((page, None));
                            }
                            let redactor = match &context {
                                Some((_, redactor)) => redactor,
                                None => STATUS_REDACTOR
                                    .as_ref()
                                    .map_err(|error| anyhow::anyhow!("{error:#}"))?,
                            };
                            let (client, cache) = if is_search {
                                let (client, cache) = &*hybrid;
                                (client.as_deref(), cache.as_ref())
                            } else {
                                (None, None)
                            };
                            let page = render(
                                target,
                                &conn,
                                redactor,
                                ReadInputs {
                                    client,
                                    cache,
                                    vectors: Some(vectors),
                                    blobs: &mut blobs,
                                    notes: note_view,
                                },
                                &mut search,
                                request,
                                (&state, scheduler.as_ref()),
                            )?;
                            let insert_key = key.filter(|_| {
                                !is_search
                                    || search.as_ref().is_some_and(|session| !session.degraded())
                            });
                            Ok((page, insert_key))
                        },
                    )?;
                    // Recheck the initial key after rendering. A render that started
                    // with a fresh overlay has no key even if marking finished during it.
                    if let Some(key) = insert_key
                        && matches!(
                            notes_page_key(request_key, notes.as_ref(), is_search),
                            Ok(Some(current)) if current == key
                        )
                    {
                        pages.put(generation, key, &page);
                    }
                    Ok(page)
                })();
                if keep_warm {
                    deadline = Some(tokio::time::Instant::now() + idle_timeout);
                }
                let _ = reply.send(page);
            }
            let Some(deadline) = deadline else {
                break;
            };
            // Prioritize expiration even when status polls are already queued.
            match runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline) => Err(()),
                    job = jobs.recv() => Ok(job),
                }
            }) {
                Ok(Some(next)) => job = Some(next),
                Ok(None) => return,
                Err(()) => {
                    // Drop the borrowed session before its SQLite connections and caches.
                    drop(search);
                    drop((blobs, notes, hybrid, conn));
                    crate::reclaim::after_heavy_work();
                    reopened = true;
                    break;
                }
            }
        }
    }
}

/// Whether `directory` is the root of `workspace`, not merely inside it.
fn is_root(workspace: &Workspace, directory: &Path) -> bool {
    directory
        .canonicalize()
        .is_ok_and(|directory| directory == workspace.root)
}

/// Status page for a workspace whose index has no completed build yet.
fn unbuilt_status(target: &Target, state: &WorkspaceState, cwd: Option<&Path>) -> Result<Page> {
    let service = state.report();
    let mut page = paginate(
        format!(
            "Workspace {}\nService {}\nNo completed build yet.\n",
            target.workspace.name, service
        ),
        None,
    )?;
    let mut data = serde_json::json!({"workspace": target.workspace.name, "service": service});
    if let Some(repo) = cwd.and_then(|cwd| target.workspace.repo_of(cwd)) {
        data["repo"] = repo.into();
    }
    if let Some(cwd) = cwd {
        data["root_match"] = is_root(&target.workspace, cwd).into();
    }
    let notes = agent_memory_core::notes::open_readable(&agent_memory_core::notes::path_for(
        &target.workspace.db,
    ));
    match &notes {
        Ok(Some(conn)) => {
            if let Ok((_, summary)) = agent_memory_core::notes::read::status(conn) {
                data["notes_summary"] = summary;
            }
        }
        Ok(None) => data["notes_summary"] = serde_json::Value::Null,
        Err(_) => {}
    }
    if let Some(snapshot) = state.vacuum_snapshot() {
        data["vacuum"] = vacuum::data(&snapshot, notes.as_ref().ok().and_then(Option::as_ref));
    }
    page.data = Some(data);
    Ok(page)
}

/// Refresh on each queued signal and every `seconds`, recording outcomes and progress in
/// `status`. Returns once the workspace's refresh sender is dropped.
async fn refresh_worker(
    target: Arc<Target>,
    seconds: u64,
    mut signals: mpsc::Receiver<()>,
    mut projections: mpsc::Receiver<()>,
    status: Arc<WorkspaceState>,
) {
    let mut timer = tokio::time::interval(Duration::from_secs(seconds));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer.tick().await;
    loop {
        let forced = tokio::select! {
            biased;
            message = signals.recv() => {
                if message.is_none() { break; }
                Some(true)
            },
            message = projections.recv() => {
                if message.is_none() { break; }
                None
            },
            () = status.wake.notified() => Some(false),
            _ = timer.tick() => Some(false),
        };
        if let Some(forced) = forced {
            build_pass(&target, forced, &status).await;
        }
        // Notes written since the last pass, including during a build, are projected in
        // one short index transaction.
        let current = Arc::clone(&target);
        match tokio::task::spawn_blocking(move || project_notes(&current)).await {
            Ok(Ok(true)) => build_pass(&target, false, &status).await,
            Ok(Ok(false)) => {}
            Ok(Err(error)) => eprintln!(
                "workspace {} note projection failed: {error:#}",
                target.workspace.name
            ),
            Err(error) => eprintln!(
                "workspace {} note projection stopped: {error}",
                target.workspace.name
            ),
        }
    }
}

/// Project dirty notes into a built index. Before the first build the build projects them.
fn project_notes(target: &Target) -> Result<bool> {
    use agent_memory_core::notes;
    let path = notes::path_for(&target.workspace.db);
    if !path.exists() || !has_build(target) {
        return Ok(false);
    }
    if let Ok(index) = store::readable(&target.workspace.db) {
        let enabled =
            config::notes_limits(&target.workspace, target.service_config.as_deref())?.enabled;
        if build::coverage_needs_refresh(&index, &target.workspace, enabled)? {
            return Ok(true);
        }
    }
    // Opening the writer applies any pending notes schema migration before querying the slot.
    let notes_conn = notes::open_writable(&path)?;
    let dirty: bool = notes_conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM notes WHERE space_slot=1 AND projected_seq<seq)",
        [],
        |row| row.get(0),
    )?;
    if !dirty {
        return Ok(false);
    }
    let (embedding, redactor) = target.context(false)?;
    let client = registry::embedder(&embedding.provider, &redactor, target.bm25);
    let mut index = store::writable(&target.workspace.db)?;
    notes::project::fast_path(&mut index, &notes_conn, client.as_deref())?;
    Ok(false)
}

/// One source check or forced build, recording its outcome in `status`.
async fn build_pass(target: &Arc<Target>, forced: bool, status: &Arc<WorkspaceState>) {
    {
        let current = Arc::clone(target);
        let state = Arc::clone(status);
        match tokio::task::spawn_blocking(move || {
            let result = refresh(&current, forced, &state.build);
            if !matches!(result, Ok(None)) {
                crate::reclaim::after_heavy_work();
            }
            result
        })
        .await
        {
            Ok(Ok(Some(message))) => {
                status.set(message);
                // The duplicate counts follow the new index off this worker.
                status
                    .summary
                    .schedule(target.workspace.db.clone(), target.workspace.name.clone());
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                eprintln!(
                    "workspace {} refresh failed: {error:#}",
                    target.workspace.name
                );
                status.fail(failure(target, &error));
            }
            Err(error) => {
                eprintln!(
                    "workspace {} refresh worker stopped: {error}",
                    target.workspace.name
                );
                status.fail("refresh worker failed".into());
            }
        }
    }
}

/// Describe a failed refresh for status pages, redacted and bounded.
fn failure(target: &Target, error: &anyhow::Error) -> String {
    let prefix = if has_build(target) {
        "refresh failed, previous committed index retained"
    } else {
        "first build failed, retrying at the next source check"
    };
    let detail = target
        .context(false)
        .map(|(_, redactor)| redactor.text(&format!("{error:#}")))
        .unwrap_or_default();
    let detail = agent_memory_core::chunk::prefix(detail.trim(), 300);
    if detail.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}: {detail}")
    }
}

/// Marks a build finished however it ends.
struct Running<'a>(&'a build::Progress);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Read the workspace's config again from its state directory.
pub(crate) fn reloaded(workspace: &config::Workspace) -> Result<config::Workspace> {
    let data = workspace
        .db
        .parent()
        .context("workspace index has no state directory")?;
    config::discover(Some(&workspace.root), Some(data), Some(&workspace.name))
        .with_context(|| format!("reload config of workspace {}", workspace.name))
}

/// Compare fetch-free source stamps before any paid embedding probe. A lexical workspace
/// never needs the embedding credential.
fn refresh(target: &Target, forced: bool, progress: &build::Progress) -> Result<Option<String>> {
    let (embedding, redactor) = target.context(!target.bm25)?;
    let client = registry::embedder(&embedding.provider, &redactor, target.bm25);
    // Members, worktrees and Run directories come from the config as it is now, so removing
    // a worktree from `worktrees = [...]` takes effect without restarting the service.
    let workspace = reloaded(&target.workspace)?;
    let sources = registry::sources(&workspace)?;
    // Bad note settings must not stop indexing; writes report them.
    let limits = config::notes_limits(&workspace, target.service_config.as_deref()).unwrap_or_else(
        |error| {
            eprintln!(
                "workspace {} uses default note settings: {error:#}",
                workspace.name
            );
            agent_memory_core::notes::Limits::default()
        },
    );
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
                &workspace,
                &embedding.provider,
                client.is_some(),
                &sources,
                limits.enabled,
            )?
        {
            return Ok(None);
        }
    }
    progress.start(client.is_some());
    let _running = Running(progress);
    let report = build::build(
        &workspace,
        &redactor,
        &embedding.provider,
        client.as_deref(),
        &sources,
        build::Options {
            preserve_vectors: true,
            progress: Some(progress),
            notes: &limits,
        },
    )?;
    Ok(Some(format!(
        "{} refresh, {} chunks",
        report.mode, report.chunks
    )))
}

/// A request to the main loop to start serving a workspace.
struct Install {
    target: Arc<Target>,
    refresh_now: bool,
    reply: oneshot::Sender<Arc<Resident>>,
}

/// Serve static and registered workspaces on the socket until a termination signal or a
/// worker failure. Registration requests start and retire workspaces through the main loop.
async fn listen(
    cli: &Cli,
    settings: &config::ResidentSettings,
    more: &[PathBuf],
    socket: &Path,
    seconds: u64,
) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        settings.checkpoint_owner_uid != Some(uid),
        "service.checkpoint_owner_uid must differ from the resident UID"
    );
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
    // Registrations are only honored while their root stays under a register root. A
    // registry that cannot be read is left untouched and registration is refused.
    let registry = match settings.state_dir() {
        Ok(dir) => Some(Registry::new(dir, uid)),
        Err(error) => {
            if !settings.register_roots.is_empty() {
                eprintln!("project registration unavailable: {error:#}");
            }
            None
        }
    };
    let (registry, records) = match registry.as_ref().map(Registry::load).transpose() {
        Ok(records) => (registry, records.unwrap_or_default()),
        Err(error) => {
            eprintln!("project registration unavailable: {error:#}");
            (None, Vec::new())
        }
    };
    let registered = registered_targets(
        settings,
        cli.service_config.as_deref(),
        &records,
        &workspaces,
    );
    if settings.socket_gid.is_some() {
        let parent = socket.parent().context("socket has no parent directory")?;
        let directory = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
        ensure!(
            workspaces.iter().chain(&registered).all(|target| target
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
    eprintln!(
        "agent-memory {} resident listening on {}\nWorkspaces: {} configured, {} registered; \
         source check every {} s; project registration {}",
        env!("CARGO_PKG_VERSION"),
        socket.display(),
        workspaces.len(),
        registered.len(),
        seconds,
        if settings.register_roots.is_empty() {
            "off".to_owned()
        } else {
            format!(
                "allowed under {}",
                settings
                    .register_roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    );
    let access = Arc::new(Ingress {
        owner: uid,
        allowed_uids: settings.allowed_uids.clone(),
        check_uid: settings.duplicate_check_uid,
        checkpoint_owner: settings.checkpoint_owner_uid,
    });
    let mut connections = JoinSet::new();
    let mut workers = Workers::new();
    let served = Arc::new(Served::default());
    let mut consolidation_writer = JoinSet::new();
    let _writer_socket = settings
        .consolidation_writer_config
        .as_ref()
        .map(|config| {
            start_consolidation_writer(config, socket, &served, &mut consolidation_writer)
        })
        .transpose()?;
    let statics: BTreeSet<PathBuf> = workspaces
        .iter()
        .map(|target| target.workspace.root.clone())
        .collect();
    for (target, registered) in workspaces
        .into_iter()
        .map(|target| (target, false))
        .chain(registered.into_iter().map(|target| (target, true)))
    {
        // A registration whose first build never completed resumes it immediately.
        let refresh_now = registered && !has_build(&target);
        let entry = spawn_resident(target, seconds, None, &mut workers, &mut connections);
        if refresh_now {
            let _ = entry.refresh.try_send(());
        }
        served.insert(entry);
    }
    let (install, mut installs) = mpsc::channel::<Install>(8);
    let registrar = Arc::new(Registrar {
        settings: settings.clone(),
        service_config: cli.service_config.clone(),
        owner: uid,
        registry,
        records: tokio::sync::Mutex::new(records),
        statics,
        install,
    });
    let capacity = Arc::new(Semaphore::new(64));
    let result: Result<()> = loop {
        tokio::select! {
            _ = term.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            Some(joined) = workers.join_next() => {
                match joined {
                    // An unregistered workspace's workers stop as expected.
                    Ok(true) => {}
                    Ok(false) => break Err(anyhow::anyhow!("resident worker stopped")),
                    Err(error) => break Err(anyhow::Error::new(error).context("resident worker panicked")),
                }
            }
            Some(joined) = consolidation_writer.join_next() => {
                break joined
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .and_then(|()| Err(anyhow::anyhow!("protected notes writer stopped")));
            }
            Some(joined) = connections.join_next() => {
                if let Err(error) = joined { eprintln!("resident connection task: {error}"); }
            }
            Some(request) = installs.recv() => {
                let Install { target, refresh_now, reply } = request;
                let previous = served
                    .snapshot()
                    .into_iter()
                    .find(|entry| entry.target.workspace.root == target.workspace.root)
                    .and_then(|entry| entry.retire());
                let entry = spawn_resident(target, seconds, previous, &mut workers, &mut connections);
                if refresh_now {
                    let _ = entry.refresh.try_send(());
                }
                served.insert(Arc::clone(&entry));
                let _ = reply.send(entry);
            }
            stream = listener.accept() => match stream {
                Ok((stream, _)) => {
                    if let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() {
                        let served = Arc::clone(&served);
                        let access = Arc::clone(&access);
                        let registrar = Arc::clone(&registrar);
                        connections.spawn(async move {
                            let _permit = permit;
                            if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(30), handle(stream, &served, &access, Some(&registrar))).await {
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
    // Tell workspace workers to stop at their next check before the runtime shuts down.
    for entry in served.snapshot() {
        entry.retired.store(true, Ordering::Release);
    }
    consolidation_writer.shutdown().await;
    connections.shutdown().await;
    drop(registrar);
    drop(served);
    while let Some(joined) = workers.join_next().await {
        if let Err(error) = joined {
            eprintln!("resident worker shutdown: {error}");
        }
    }
    result
}

/// Bind a private notes endpoint independently from the ordinary resident socket.
fn start_consolidation_writer(
    config: &Path,
    public_socket: &Path,
    served: &Arc<Served>,
    listeners: &mut JoinSet<Result<()>>,
) -> Result<Socket> {
    use crate::consolidation::{owner::WriterConfig, transport};

    let settings = WriterConfig::load(config)?;
    ensure!(
        settings.socket.parent() != public_socket.parent(),
        "the protected notes writer requires a separate socket directory"
    );
    let (listener, socket) = Socket::bind(
        &settings.socket,
        &config::ResidentSettings {
            socket_gid: Some(settings.socket_gid),
            ..config::ResidentSettings::default()
        },
    )?;
    let config = config.to_owned();
    let served = Arc::clone(served);
    listeners.spawn(transport::serve_leased_listener(
        listener,
        move |uid, value, lease| {
            let current = WriterConfig::load(&config)?;
            ensure!(
                current.socket == settings.socket && current.socket_gid == settings.socket_gid,
                "protected notes writer endpoint changed; restart the resident"
            );
            current.dispatch(uid, value, lease, |scope, root, owner_uid, request| {
                served
                    .select_consolidation(&scope.workspace, root)?
                    .consolidate_notes(scope, owner_uid, request)
            })
        },
    ));
    Ok(socket)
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
    /// `service.duplicate_check_uid`: the one delegated UID that may start a semantic check.
    check_uid: Option<u32>,
    checkpoint_owner: Option<u32>,
}

#[test]
fn shared_checkpoint_owner_does_not_inherit_service_or_hub_access() {
    let mut access = Ingress {
        owner: 1003,
        allowed_uids: BTreeSet::from([1001, 1003, 1000]),
        check_uid: Some(1000),
        checkpoint_owner: None,
    };
    assert!(!access.owns_checkpoints(1003));
    access.checkpoint_owner = Some(1001);
    assert!(access.owns_checkpoints(1001));
    assert!(!access.owns_checkpoints(1003));
    assert!(!access.owns_checkpoints(1000));
    access.allowed_uids.remove(&1001);
    assert!(!access.owns_checkpoints(1001));
    access.checkpoint_owner = None;
    access.allowed_uids.clear();
    assert!(access.owns_checkpoints(1003));
}

impl Ingress {
    /// Shared deployments must not treat a worker running under the service UID
    /// as the orchestrator when the caller omits its execution selector.
    fn owns_checkpoints(&self, uid: u32) -> bool {
        match self.checkpoint_owner {
            Some(owner) => uid == owner && uid != self.owner && self.allowed_uids.contains(&uid),
            None => self.allowed_uids.is_empty() && uid == self.owner,
        }
    }

    fn allows(&self, uid: u32) -> bool {
        uid == self.owner || self.allowed_uids.contains(&uid)
    }

    /// Whether an admitted peer may start the semantic duplicate check: the service UID,
    /// or the delegated UID while it stays an allowed peer. Other readers may not.
    fn may_start_check(&self, uid: u32) -> bool {
        self.is_owner_or_delegate(uid)
    }

    /// Whether an admitted peer may list the served workspace names: the same service UID
    /// or delegated Hub UID that may start a check, so a reader cannot enumerate projects.
    fn may_list_workspaces(&self, uid: u32) -> bool {
        self.is_owner_or_delegate(uid)
    }

    /// The service UID, or the delegated Hub UID (`service.duplicate_check_uid`) while it
    /// stays an allowed peer.
    fn is_owner_or_delegate(&self, uid: u32) -> bool {
        uid == self.owner || (self.check_uid == Some(uid) && self.allowed_uids.contains(&uid))
    }
}

/// Registers and unregisters project roots for allowed callers. Operations are serialized
/// by the registration list lock; the main loop starts and stops the workers.
struct Registrar {
    settings: config::ResidentSettings,
    service_config: Option<PathBuf>,
    owner: u32,
    registry: Option<Registry>,
    records: tokio::sync::Mutex<Vec<Registration>>,
    statics: BTreeSet<PathBuf>,
    install: mpsc::Sender<Install>,
}

/// What a validated registration found on disk.
enum Prepared {
    /// The root is served from the service config and is left as configured.
    Static(PathBuf),
    /// Service-owned state now exists for the root.
    Ready(Box<(Workspace, config::Initialized)>),
}

impl Registrar {
    /// Validate the caller and root, create or revisit the service-owned state, persist the
    /// registration and start serving with an immediate background build.
    async fn register(&self, peer: Peer, args: RegisterArgs, served: &Served) -> Result<Page> {
        let mut records = self.records.lock().await;
        ensure!(
            !self.settings.register_roots.is_empty(),
            ResidentError::RegistrationDisabled
        );
        let registry = self
            .registry
            .as_ref()
            .context("resident registrations are unavailable; check the service state directory")?;
        let taken: Vec<_> = served
            .snapshot()
            .iter()
            .map(|entry| {
                (
                    entry.target.workspace.name.clone(),
                    entry.target.workspace.root.clone(),
                )
            })
            .collect();
        let settings = self.settings.clone();
        let owner = self.owner;
        let statics = self.statics.clone();
        let prepared = tokio::task::spawn_blocking(move || -> Result<Prepared> {
            let (root, exists) = registration::admit(&settings, owner, peer, &args.root)?;
            if statics.contains(&root) {
                return Ok(Prepared::Static(root));
            }
            // Nested workspaces would capture each other's working directories.
            ensure!(
                !taken.iter().any(|(_, other)| *other != root
                    && (other.starts_with(&root) || root.starts_with(other))),
                ResidentError::RootOverlap
            );
            let conflict = |name: &str| {
                taken
                    .iter()
                    .any(|(other, other_root)| other == name && *other_root != root)
            };
            let data = root.join(config::DIR);
            let name = if exists && data.join(WORKSPACE_CONFIG).try_exists()? {
                config::discover(Some(&root), Some(&data), args.name.as_deref())?.name
            } else {
                config::default_name(&root, args.name.as_deref())?
            };
            ensure!(!conflict(&name), ResidentError::NameConflict);
            registration::verify_notes_workspace(&data.join("notes.sqlite"), &name)?;
            // A new registration starts lexical unless the client opted in; an existing
            // config keeps its recorded choice.
            let options = config::InitOptions {
                name: args.name.as_deref(),
                embeddings: init_embeddings(&data, args.embeddings),
                exclude: false,
            };
            let report =
                config::init(Some(&root), None, options).map_err(registration::service_access)?;
            ensure!(!conflict(&report.name), ResidentError::NameConflict);
            let workspace = config::discover(Some(&root), None, None)?;
            ensure!(
                workspace.root == root,
                "registered root has no workspace state"
            );
            verify_notes_workspace(&workspace)?;
            Ok(Prepared::Ready(Box::new((workspace, report))))
        })
        .await??;
        let (workspace, report) = match prepared {
            Prepared::Static(root) => {
                return Ok(Page {
                    text: format!(
                        "{} is already served from the service config. Nothing changed.\n",
                        root.display()
                    ),
                    cursor: None,
                    data: None,
                });
            }
            Prepared::Ready(ready) => *ready,
        };
        let root = workspace.root.clone();
        let existing = served
            .snapshot()
            .into_iter()
            .find(|entry| entry.target.workspace.root == root);
        if let Some(entry) = &existing
            && !report.created
            && !report.changed
        {
            return Ok(Page {
                text: format!(
                    "{}Already registered. Service {}\n",
                    describe_registration(&report, &entry.target),
                    entry.state.describe()
                ),
                cursor: None,
                data: None,
            });
        }
        if !records.iter().any(|record| record.root == root) {
            records.push(Registration {
                root: root.clone(),
                uid: peer.uid,
                registered_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            });
            let snapshot = records.clone();
            let saved = tokio::task::spawn_blocking({
                let registry = registry.clone();
                move || registry.save(&snapshot)
            })
            .await?;
            if let Err(error) = saved {
                records.retain(|record| record.root != root);
                return Err(error.context("persist registration"));
            }
        }
        let target = Arc::new(Target::new(
            workspace,
            &self.settings,
            self.service_config.clone(),
        ));
        let (reply, installed) = oneshot::channel();
        self.install
            .send(Install {
                target: Arc::clone(&target),
                refresh_now: true,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("resident is shutting down"))?;
        installed.await.context("resident is shutting down")?;
        let (verb, build) = if existing.is_some() {
            ("Updated", "A refresh")
        } else {
            ("Registered", "The first build")
        };
        Ok(Page {
            text: format!(
                "{verb} workspace {} at {}.\n{}{build} runs in the background. Follow it with \
                 `agent-memory status --follow` inside the project or the memory_status tool.\n",
                report.name,
                root.display(),
                describe_registration(&report, &target),
            ),
            cursor: None,
            data: None,
        })
    }

    /// Stop serving the registered workspace containing `args.root`, optionally deleting its
    /// service-owned state once its workers stop.
    async fn unregister(&self, peer: Peer, args: UnregisterArgs, served: &Served) -> Result<Page> {
        let mut records = self.records.lock().await;
        let registry = self
            .registry
            .as_ref()
            .context("resident registrations are unavailable; check the service state directory")?;
        ensure!(args.root.is_absolute(), ResidentError::NotRegistered);
        let path = args
            .root
            .canonicalize()
            .unwrap_or_else(|_| args.root.clone());
        let deepest = |roots: &mut dyn Iterator<Item = &PathBuf>| {
            roots
                .filter(|root| path.starts_with(root))
                .max_by_key(|root| root.components().count())
                .cloned()
        };
        let record = deepest(&mut records.iter().map(|record| &record.root));
        let fixed = deepest(&mut self.statics.iter());
        let root = match (record, fixed) {
            (Some(root), Some(fixed)) if fixed.starts_with(&root) && fixed != root => {
                bail!(ResidentError::StaticWorkspace)
            }
            (Some(root), _) => root,
            (None, Some(_)) => bail!(ResidentError::StaticWorkspace),
            (None, None) => bail!(ResidentError::NotRegistered),
        };
        let registered_by = records
            .iter()
            .find(|record| record.root == root)
            .map(|record| record.uid);
        let allowed = peer.uid == self.owner
            || registered_by == Some(peer.uid)
            || fs::metadata(&root).is_ok_and(|meta| registration::may_manage(peer, &meta));
        ensure!(allowed, ResidentError::RootDenied);
        let remaining: Vec<_> = records
            .iter()
            .filter(|record| record.root != root)
            .cloned()
            .collect();
        let registry = registry.clone();
        let snapshot = remaining.clone();
        tokio::task::spawn_blocking(move || registry.save(&snapshot)).await??;
        *records = remaining;
        let stopped = served.remove(&root).and_then(|entry| entry.retire());
        let mut text = format!("Stopped serving {}.\n", root.display());
        if args.delete_index {
            let owner = self.owner;
            let target = root.clone();
            let include_notes = args.include_notes;
            tokio::spawn(async move {
                if let Some(stopped) = stopped {
                    let _ = stopped.await;
                }
                let removed = tokio::task::spawn_blocking(move || -> Result<()> {
                    if registration::service_state(&target, owner)? {
                        remove_state(&target.join(config::DIR), include_notes)?;
                    }
                    Ok(())
                })
                .await;
                if let Ok(Err(error)) | Err(error) = removed.map_err(anyhow::Error::from) {
                    eprintln!("delete unregistered index: {error:#}");
                }
            });
            let state = root.join(config::DIR);
            let retains_handoff = std::iter::once("notes.sqlite")
                .chain(crate::checkpoint::STORE_FILES.iter().copied())
                .any(|file| state.join(file).exists());
            if include_notes || !retains_handoff {
                text.push_str(&format!(
                    "Deleting {}/{} once its workers stop.\n",
                    root.display(),
                    config::DIR
                ));
            } else {
                text.push_str(&format!(
                    "Deleting {}/{} once its workers stop. Agent notes and task checkpoints \
                     are kept unless `--include-notes` is used.\n",
                    root.display(),
                    config::DIR
                ));
            }
        } else {
            text.push_str(&format!(
                "The index in {}/{} is kept for a later `agent-memory init`; use \
                 `agent-memory unregister --delete-index` to remove it.\n",
                root.display(),
                config::DIR
            ));
        }
        Ok(Page {
            text,
            cursor: None,
            data: None,
        })
    }
}

/// Delete rebuildable workspace state. Preserve agent notes and checkpoints unless
/// `include_notes` is set.
fn remove_state(dir: &Path, include_notes: bool) -> Result<()> {
    const NOTES: [&str; 3] = ["notes.sqlite", "notes.sqlite-wal", "notes.sqlite-shm"];
    if include_notes {
        fs::remove_dir_all(dir)?;
        return Ok(());
    }
    let mut kept = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if NOTES
            .iter()
            .chain(crate::checkpoint::STORE_FILES)
            .any(|name| entry.file_name() == *name)
        {
            kept = true;
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    if !kept {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

/// The `init` line for a lexical workspace. `opt_in` adds how to turn embeddings on; it is
/// set when the workspace itself records `embeddings = false` (the default for a new
/// workspace), not when the service forces lexical builds for everyone.
fn lexical_text(opt_in: bool) -> String {
    let mut text = String::from("Embeddings: off. Builds stay local (BM25 and graph only).\n");
    if opt_in {
        text.push_str(
            "To opt in to semantic search, run `agent-memory init --embeddings on`; builds then \
             send redacted code, documentation, commit and note text to the configured embedding \
             provider.\n",
        );
    }
    text
}

/// Summarize members, skipped directories and the embedding mode of a registration.
fn describe_registration(report: &config::Initialized, target: &Target) -> String {
    use std::fmt::Write as _;
    let mut text = describe_members(report);
    if target.bm25 {
        text.push_str(&lexical_text(!target.workspace.embeddings));
    } else if let Ok(embedding) =
        EmbeddingConfig::resolve(&target.workspace, target.service_config.as_deref())
    {
        let _ = writeln!(
            text,
            "Embeddings: on. Builds send redacted code, documentation, commit and note text to {} \
             (model {}). Run `agent-memory init --embeddings off` to keep the project local.",
            embedding.provider.base_url, embedding.provider.model
        );
    }
    text
}

/// List members with their bases, members added by this call and skipped directories.
fn describe_members(report: &config::Initialized) -> String {
    use std::fmt::Write as _;
    let mut text = String::from("Members:\n");
    for repo in &report.repos {
        let note = if repo.base() == "HEAD" {
            " (local HEAD; no origin/HEAD, origin/main or origin/master)"
        } else {
            ""
        };
        let _ = writeln!(
            text,
            "  {}  {}  base {}{note}",
            repo.name,
            repo.path.display(),
            repo.base()
        );
    }
    if report.repos.is_empty() {
        text.push_str("  (none found; add Git repositories under the root and run init again)\n");
    }
    if !report.added.is_empty() {
        let _ = writeln!(text, "Added: {}", report.added.join(", "));
    }
    if !report.skipped.is_empty() {
        let skipped: Vec<_> = report
            .skipped
            .iter()
            .map(|(name, reason)| format!("{name} ({reason})"))
            .collect();
        let _ = writeln!(text, "Skipped: {}", skipped.join(", "));
    }
    text
}

/// Authenticate one connection by peer UID, then answer its single request. Integration calls
/// take the strict v1 route before legacy dispatch or fallback can apply.
async fn handle(
    mut stream: UnixStream,
    served: &Served,
    access: &Ingress,
    registrar: Option<&Registrar>,
) -> Result<()> {
    let credentials = stream.peer_cred()?;
    let uid = credentials.uid();
    if !access.allows(uid) {
        return reply(&mut stream, None, Some("unauthorized"), MAX_FRAME).await;
    }
    let peer = Peer {
        uid,
        gid: credentials.gid(),
        pid: credentials.pid(),
    };
    let frame = agent_memory_mcp::read_frame(&mut stream).await?;
    if spaces_v1::is_request(&frame)? {
        let page = spaces_v1::dispatch(&frame, served, peer, access).await?;
        return reply(
            &mut stream,
            Some(page),
            None,
            agent_memory_mcp::MAX_DOCUMENT_FRAME,
        )
        .await;
    }
    if spaces_v1::legacy_has_selection(&frame)? {
        return reply(
            &mut stream,
            None,
            Some(ResidentError::LegacySpaceSelection.code()),
            MAX_FRAME,
        )
        .await;
    }
    let request: Request =
        serde_json::from_slice(&frame).map_err(|_| anyhow::anyhow!("invalid resident request"))?;
    if uid != access.owner && matches!(request.method, Method::Refresh) {
        return reply(&mut stream, None, Some("unauthorized"), MAX_FRAME).await;
    }
    // Starting a semantic check sends code to a model provider: only the service UID and
    // the delegated Hub UID may, and the refusal comes before any state is touched.
    let may_start_check = access.may_start_check(uid);
    if !may_start_check && matches!(request.method, Method::DuplicateCheckStart(_)) {
        return reply(&mut stream, None, Some("unauthorized"), MAX_FRAME).await;
    }
    // The served workspace names are the Hub's to enumerate, not every reader's.
    if !access.may_list_workspaces(uid) && matches!(request.method, Method::WorkspaceList) {
        return reply(&mut stream, None, Some("unauthorized"), MAX_FRAME).await;
    }
    // Note limits are administrative settings. Refuse other readers before selection.
    if matches!(request.method, Method::WorkspaceSettings(_)) && !access.is_owner_or_delegate(uid) {
        return reply(&mut stream, None, Some("unauthorized"), MAX_FRAME).await;
    }
    let outdated = outdated_mcp(&request);
    let limit = request.method.reply_limit();
    let result = async {
        ensure!(request.version == VERSION, "unsupported resident protocol");
        if request.method.is_checkpoint_method() {
            ensure!(
                request.cursor.is_none(),
                "checkpoints do not accept a continuation"
            );
            static CHECKPOINT_LANES: Semaphore = Semaphore::const_new(4);
            let permit = CHECKPOINT_LANES
                .try_acquire()
                .context(ResidentError::Busy)?;
            let entries = served.snapshot();
            let selected = select(&entries, &request.selection, |entry| &entry.target)?;
            let caller = crate::checkpoint::Caller::new(peer, access.owns_checkpoints(peer.uid));
            return tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let target = &entries[selected].target;
                let workspaces: Vec<_> = entries
                    .iter()
                    .map(|entry| &entry.target.workspace)
                    .collect();
                let limits = config::notes_limits_defaults(
                    &target.workspace,
                    target.service_config.as_deref(),
                )?
                .0;
                ensure!(limits.enabled, ResidentError::Unauthorized);
                let (_, redactor) = target.context(false)?;
                crate::checkpoint::method(
                    &target.workspace,
                    &workspaces,
                    &redactor,
                    request.method,
                    &caller,
                )
            })
            .await?;
        }
        if request.method.is_note_method() {
            let brief = match &request.method {
                Method::Brief(args) => Some((args.budget, false)),
                Method::BriefRead(args) => Some((args.budget, true)),
                _ => None,
            };
            if let Some((budget, write_free)) = brief
                && let Some(page) = served
                    .overview(&request.selection, budget, write_free)
                    .await?
            {
                return Ok(page);
            }
            return served
                .select(&request.selection)?
                .notes(request, peer, access.owner)
                .await;
        }
        match request.method {
            Method::Register(args) => {
                registrar
                    .context(ResidentError::RegistrationDisabled)?
                    .register(peer, args, served)
                    .await
            }
            Method::Unregister(args) => {
                // A full purge removes assigned checkpoints along with notes.
                // Keep the existing registration checks in addition to this boundary.
                if args.include_notes && access.checkpoint_owner.is_some() {
                    ensure!(access.owns_checkpoints(peer.uid), ResidentError::RootDenied);
                }
                registrar
                    .context(ResidentError::RegistrationDisabled)?
                    .unregister(peer, args, served)
                    .await
            }
            Method::DuplicateCheckStart(_) => {
                served
                    .select(&request.selection)?
                    .duplicate_check_start(request)
                    .await
            }
            Method::DuplicateCheck(_) => {
                served
                    .select(&request.selection)?
                    .duplicate_check(request, may_start_check)
                    .await
            }
            // Answered from the served list: no reader, so no store is opened.
            Method::Locate => served.locate(&request.selection),
            // Spans every served workspace, so the selection is not resolved.
            Method::WorkspaceList => served.workspace_list(request.cursor.as_deref()),
            Method::WorkspaceSettings(args) => {
                served
                    .workspace_settings(&request.selection, request.cursor.as_deref(), args)
                    .await
            }
            _ => served.select(&request.selection)?.dispatch(request).await,
        }
    }
    .await;
    let (result, error) = match result {
        Ok(page) => (
            Some(match outdated {
                Some(notice) => page.with_notice(&notice),
                None => page,
            }),
            None,
        ),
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
    reply(&mut stream, result, error, limit).await
}

/// The notice for an MCP front end older than the version handshake (0.8.10 and before),
/// which cannot compare versions itself: it sends no `client` version but attaches an author
/// hint to note writes. Released clients print page text as is, so the notice reaches the
/// agent; error replies have no room for it.
fn outdated_mcp(request: &Request) -> Option<String> {
    let mcp_write = match &request.method {
        Method::NoteAdd(args) => args.author.is_some(),
        Method::NoteUpdate(args) => args.author.is_some(),
        Method::NoteAddBatch(args) => args.author.is_some(),
        Method::NoteUpdateBatch(args) => args.author.is_some(),
        Method::NoteSupersede(args) => args.note.author.is_some(),
        Method::NoteForget(args) => args.author.is_some(),
        Method::NoteReview(args) => args.author.is_some(),
        Method::NoteUndo(args) => args.author.is_some(),
        _ => false,
    };
    (request.client.is_none() && mcp_write).then(|| {
        format!(
            "agent-memory MCP is outdated (client older than 0.8.11, service {}): restart the MCP server or the session",
            agent_memory_mcp::PACKAGE_VERSION
        )
    })
}

/// Write the single response; a result page carries this resident's package version.
async fn reply(
    stream: &mut UnixStream,
    result: Option<Page>,
    error: Option<&str>,
    limit: usize,
) -> Result<()> {
    let mut output = serde_json::to_vec(&Response {
        version: VERSION,
        result: result.map(|page| agent_memory_mcp::ResultPage {
            page,
            service: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
        }),
        error: error.map(str::to_owned),
    })?;
    ensure!(
        output.len() < limit,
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
    // The duplicate views change without a new index generation.
    if matches!(
        request.method,
        Method::Status
            | Method::Refresh
            | Method::Register(_)
            | Method::Unregister(_)
            | Method::DuplicateSummary(_)
            | Method::DuplicateCandidates(_)
            | Method::DuplicateCheckStart(_)
            | Method::DuplicateCheck(_)
            | Method::WorkspaceList
            | Method::WorkspaceSettings(_)
            | Method::SpacesV1(_)
            | Method::ShowBatch(_)
    ) {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&(&request.method, &request.cursor))?;
    Ok(Some(Sha256::digest(bytes).into()))
}

/// Bind evidence pages to the notes mutation stamp. Search with a fresh overlay
/// bypasses the cache because projection can replace it without changing the stamp.
fn notes_page_key(
    request_key: Option<[u8; 32]>,
    notes: Option<&rusqlite::Connection>,
    is_search: bool,
) -> Result<Option<[u8; 32]>> {
    let Some(request_key) = request_key else {
        return Ok(None);
    };
    let stamp = match notes {
        Some(notes) if is_search => {
            let (stamp, dirty): (i64, bool) = notes
                .prepare_cached(
                    "SELECT COALESCE((SELECT value FROM note_counter WHERE id=1),0),
                            EXISTS(SELECT 1 FROM notes WHERE space_slot=1 AND projected_seq<seq)",
                )?
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            if dirty {
                return Ok(None);
            }
            stamp
        }
        Some(notes) => agent_memory_core::notes::read::stamp(notes)?,
        None => 0,
    };
    let mut hasher = Sha256::new();
    hasher.update(request_key);
    hasher.update(stamp.to_le_bytes());
    Ok(Some(hasher.finalize().into()))
}

struct ReadInputs<'a, 'b> {
    client: Option<&'a dyn agent_memory_core::embedding::Embedder>,
    cache: Option<&'a QueryCache>,
    /// The workspace's decoded vector matrix, shared by its readers.
    vectors: Option<&'a SharedVectors>,
    blobs: &'b mut crate::SourceCache,
    /// The private notes store, absent until the first note.
    notes: Option<&'b rusqlite::Connection>,
}

/// Report a write-free read of a notes store that only a write would upgrade with the safe
/// [`ResidentError::NotesUpgrade`] code.
fn refuse_upgrade(page: Result<Page>) -> Result<Page> {
    page.map_err(|error| {
        if error
            .downcast_ref::<agent_memory_core::notes::UpgradeRequired>()
            .is_some()
        {
            ResidentError::NotesUpgrade.into()
        } else {
            error
        }
    })
}

/// Run one note method for a peer: writes as the attributed author, lists read-only.
fn note_method(
    target: &Target,
    writer: &crate::notes::Writer,
    request: Request,
    peer: Peer,
    owner: u32,
) -> Result<Page> {
    ensure!(request.version == VERSION, "unsupported resident protocol");
    if let Method::Brief(args) = &request.method {
        let limits = config::notes_limits(&target.workspace, target.service_config.as_deref())?;
        return crate::notes::brief_method(
            args,
            request.selection.cwd.as_deref(),
            &target.workspace,
            limits.enabled,
        );
    }
    if let Method::BriefRead(args) = &request.method {
        let limits = config::notes_limits(&target.workspace, target.service_config.as_deref())?;
        return refuse_upgrade(crate::notes::brief_read_method(
            args,
            request.selection.cwd.as_deref(),
            &target.workspace,
            limits.enabled,
        ));
    }
    if let Method::NoteList(args) = request.method {
        return crate::notes::list_method(args, request.cursor.as_deref(), &target.workspace);
    }
    if let Method::ReviewDigest(args) = &request.method
        && args.notes_only == Some(true)
    {
        return crate::notes::notes_review_digest(
            args,
            request.cursor.as_deref(),
            &target.workspace,
        );
    }
    if matches!(
        request.method,
        Method::DocumentList(_) | Method::DocumentGet(_) | Method::DocumentRevision(_)
    ) {
        return crate::notes::document_method(
            request.method,
            request.cursor.as_deref(),
            &target.workspace,
        );
    }
    ensure!(
        request.cursor.is_none(),
        "note writes do not accept a continuation"
    );
    #[cfg(feature = "source-run")]
    let run_home = target
        .workspace
        .run
        .enabled
        .then_some(target.workspace.run.home.as_path());
    #[cfg(not(feature = "source-run"))]
    let run_home = None;
    writer.write(
        &target.workspace,
        || {
            let (_, redactor) = target.context(false)?;
            let limits = config::notes_limits(&target.workspace, target.service_config.as_deref())?;
            Ok((redactor, limits))
        },
        request.method,
        crate::notes::Caller {
            scheduler: false,
            uid: peer.uid,
            #[cfg(target_os = "linux")]
            peer: peer
                .pid
                .and_then(|pid| crate::notes::launch::Process::read(pid).ok()),
            owner,
            run_home,
        },
    )
}

/// What to say instead of `invalid_scope` or `invalid_reference` when the request names a
/// repository the workspace does not have: the stable code and the hint.
fn repository_hint(workspace: &Workspace, method: &Method) -> Option<(ResidentError, String)> {
    let scope = match method {
        Method::Search(args) => args.scope.as_ref(),
        Method::Pack(args) => args.scope.as_ref(),
        Method::Trace(args) => args.scope.as_ref(),
        _ => None,
    };
    if let Some(hint) = scope
        .and_then(|scope| scope.repo.as_deref())
        .and_then(|repo| workspace.unknown_repo(repo))
    {
        return Some((ResidentError::Scope, hint));
    }
    let references = match method {
        Method::Show(args) => vec![args.reference.clone()],
        Method::Trace(args) => vec![args.reference.clone()],
        Method::Pack(args) => args.refs.clone(),
        _ => return None,
    };
    let references = crate::pack_reference_order(&references);
    workspace
        .unknown_ref_repo(references.iter().map(String::as_str))
        .map(|hint| (ResidentError::Reference, hint))
}

/// Produce bounded evidence pages. A request refused because it names an unknown repository
/// gets a page with the reason and `data.error`, which clients report as a failed call.
/// The socket envelope cannot carry a reason: released clients refuse new fields in it.
fn render<'a>(
    target: &Target,
    conn: &'a rusqlite::Connection,
    redactor: &'a Redactor,
    backend: ReadInputs<'a, '_>,
    search: &mut Option<Search<'a>>,
    request: Request,
    state: (&str, Option<&vacuum::Snapshot>),
) -> Result<Page> {
    let hint = repository_hint(&target.workspace, &request.method);
    let page = render_method(target, conn, redactor, backend, search, request, state);
    let (Some((kind, reason)), Err(error)) = (hint, &page) else {
        return page;
    };
    let matches = match error.downcast_ref::<ResidentError>() {
        Some(ResidentError::Scope) => matches!(kind, ResidentError::Scope),
        Some(ResidentError::Reference | ResidentError::References) => {
            matches!(kind, ResidentError::Reference)
        }
        _ => false,
    };
    if !matches {
        return page;
    }
    let reason = redactor.text(&reason);
    Ok(Page {
        text: format!("{}: {reason}\n", kind.code()),
        cursor: None,
        data: Some(serde_json::json!({
            "error": { "code": kind.code(), "reason": reason }
        })),
    })
}

/// Produce bounded evidence pages, validating any requested ranking scope against the workspace.
fn render_method<'a>(
    target: &Target,
    conn: &'a rusqlite::Connection,
    redactor: &'a Redactor,
    backend: ReadInputs<'a, '_>,
    search: &mut Option<Search<'a>>,
    request: Request,
    (status, scheduler): (&str, Option<&vacuum::Snapshot>),
) -> Result<Page> {
    let workspace = &target.workspace;
    let scope = match &request.method {
        Method::Search(args) => args.scope.as_ref(),
        Method::Pack(args) => args.scope.as_ref(),
        Method::Trace(args) => args.scope.as_ref(),
        _ => None,
    }
    .map(|args| compile_scope(workspace, args))
    .transpose()?;
    let scope = scope.as_ref();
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
            // A hint naming no member repository of this workspace is probably a typo or a
            // hint for another workspace; say so before any results.
            let mut unknown: Vec<&str> = Vec::new();
            for repo in facets.iter().filter_map(|facet| facet.repo.as_deref()) {
                if !workspace.repos.iter().any(|member| member.name == repo)
                    && !unknown.contains(&repo)
                {
                    unknown.push(repo);
                }
            }
            for hint in unknown
                .iter()
                .filter_map(|repo| workspace.unknown_repo(repo))
            {
                writeln!(text, "{}", redactor.text(&hint))?;
            }
            // A query that is exactly a tracker id names the live notes holding it first.
            if let Some(notes) = backend.notes {
                for item in agent_memory_core::notes::read::by_external_id(
                    notes,
                    &workspace.name,
                    &args.query,
                )? {
                    let status = item
                        .status
                        .as_deref()
                        .map(|status| format!(" · {status}"))
                        .unwrap_or_default();
                    writeln!(
                        text,
                        "External id {}: {} {}{status} · {} (memory_show {})",
                        redactor.text(args.query.trim()),
                        item.id,
                        item.category,
                        item.title,
                        item.id
                    )?;
                    for warning in item.dependency_warnings {
                        writeln!(text, "  {}", warning.line())?;
                    }
                }
            }
            if search.is_none() {
                let mut session = Search::with_shared(
                    conn,
                    backend.client,
                    redactor,
                    backend.cache,
                    backend.vectors,
                )?;
                if let Ok(limits) =
                    config::notes_limits(workspace, target.service_config.as_deref())
                {
                    session.set_max_note_seeds(limits.max_note_seeds);
                }
                *search = Some(session);
            }
            let search = search.as_mut().context("search session unavailable")?;
            // Read-your-writes: notes not yet projected are matched lexically in the store.
            let fresh = match backend.notes {
                Some(notes) => agent_memory_core::notes::read::fresh(
                    notes,
                    &agent_memory_core::search::lexical_expression(redactor, &args.query),
                )?,
                None => agent_memory_core::notes::read::Fresh::default(),
            };
            search.set_fresh_notes(fresh);
            let own = request
                .selection
                .cwd
                .as_deref()
                .and_then(|cwd| workspace.linked_branch(cwd));
            search.prefer_branch(own.as_ref().map(|(repo, names)| (*repo, names.as_slice())));
            let mut result = crate::run_faceted_query(
                search,
                &args.query,
                &facets,
                k as usize,
                args.graph.unwrap_or(true),
                scope,
                &|reference| notes::read::recommendable(backend.notes, reference, true),
            )?;
            result.annotate_dependencies(backend.notes)?;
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
            let mut evidence = crate::presentation::evidence_search(
                conn,
                &result,
                &views,
                &redactor.text(&args.query),
                search.labels(),
                &mut |refs| crate::load_sources(workspace, conn, redactor, refs, blobs),
            )?;
            crate::outdated::Warnings::find(backend.notes, Some(conn), result.references())
                .insert(&mut evidence);
            text.extend_from_slice(evidence.as_bytes());
            let shown: Vec<String> = result
                .hits
                .iter()
                .map(|seed| seed.hit.reference.clone())
                .collect();
            let mut listed: BTreeSet<String> = shown
                .iter()
                .filter(|reference| agent_memory_core::notes::parse_ref(reference).is_some())
                .cloned()
                .collect();
            if let Some(notes) = backend.notes {
                listed.extend(agent_memory_core::notes::dependencies::affected_refs(
                    notes,
                    &workspace.name,
                )?);
            }
            if let Some(footer) = agent_memory_core::notes::project::attached_live(
                conn,
                backend.notes,
                &shown,
                &listed,
            )? {
                if !text.ends_with(b"\n") {
                    text.push(b'\n');
                }
                writeln!(text, "{}", footer.trim_end())?;
            }
        }
        Method::ShowBatch(args) => {
            return show_batch::render(
                workspace,
                conn,
                redactor,
                backend,
                args,
                request.cursor.as_deref(),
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
                crate::TraceOptions {
                    query: args.query.as_deref().unwrap_or(""),
                    depth,
                    scope,
                },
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
            // Warnings share the reply bound, so the pack gets correspondingly less room.
            let warnings = crate::outdated::Warnings::find(
                backend.notes,
                Some(conn),
                refs.iter().map(String::as_str),
            );
            let budget = budget.min(PAGE_BYTES - warnings.bytes()).max(128);
            let query = redactor.text(&args.query);
            let refs = crate::pack_sources(conn, refs, &query, true)?;
            crate::check_pack_notes(backend.notes, &refs).context(ResidentError::References)?;
            let sources =
                crate::evidence_sources_cached(workspace, conn, redactor, &refs, backend.blobs)
                    .context(ResidentError::References)?;
            let page = graph::evidence_pack_scoped(
                conn,
                &sources,
                &query,
                graph::PackOptions {
                    budget,
                    explicit,
                    cursor: request.cursor.as_deref(),
                    seen: &seen,
                },
                scope,
            )
            .map_err(|error| {
                if error.is::<graph::PackCursorError>() {
                    error.context(ResidentError::Cursor)
                } else {
                    error
                }
            })?;
            let mut text = page.text;
            warnings.insert(&mut text);
            return Ok(Page {
                text,
                cursor: page.next,
                data: None,
            });
        }
        Method::Status => {
            writeln!(text, "Workspace {}\nService {status}", workspace.name)?;
            let mut data = serde_json::json!({"workspace": workspace.name, "service": status});
            // The member repository of the selected directory, for callers who cannot read
            // the workspace configuration.
            if let Some(cwd) = request.selection.cwd.as_deref()
                && let Some(repo) = workspace.repo_of(cwd)
            {
                data["repo"] = repo.into();
            }
            // Lets a CLI write confirm its target without the reply naming any path.
            if let Some(cwd) = request.selection.cwd.as_deref() {
                data["root_match"] = is_root(workspace, cwd).into();
            }
            match store::meta(conn, "last_build")? {
                Some(report) => {
                    let mut report: serde_json::Value = serde_json::from_str(&report)?;
                    let size = fs::metadata(&workspace.db)?.len();
                    report["database_bytes"] = serde_json::Value::from(size);
                    serde_json::to_writer_pretty(&mut text, &report)?;
                    writeln!(text)?;
                    // The structured result is the report itself plus the live state.
                    if let (Some(extra), Some(report)) = (data.as_object(), report.as_object_mut())
                    {
                        for (key, value) in extra {
                            report.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                    }
                    data = report;
                }
                None => writeln!(text, "No completed build yet.")?,
            }
            data["notes_summary"] = serde_json::Value::Null;
            if let Some(notes) = backend.notes {
                let (line, summary) = agent_memory_core::notes::read::status(notes)?;
                writeln!(text, "{line}")?;
                data["notes"] = line.into();
                data["notes_summary"] = summary;
            }
            if let Some(snapshot) = scheduler {
                data["vacuum"] = vacuum::data(snapshot, backend.notes);
            }
            let mut page = paginate(String::from_utf8(text)?, request.cursor.as_deref())?;
            if request.cursor.is_none() {
                page.data = Some(data);
            }
            return Ok(page);
        }
        Method::Duplicates(args) => {
            let page =
                crate::duplicates::method(&args, request.cursor.as_deref(), conn, &workspace.name);
            crate::reclaim::after_heavy_work();
            return page;
        }
        Method::DuplicateSummary(args) => {
            ensure!(
                request.cursor.is_none(),
                "duplicate_summary does not accept a continuation"
            );
            return crate::dupes::summary_method(&workspace.db, &args, &workspace.name);
        }
        Method::DuplicateCandidates(args) => {
            return crate::dupes::candidates_method(
                conn,
                &workspace.db,
                &args,
                request.cursor.as_deref(),
                &workspace.name,
            );
        }
        Method::DuplicateCheck(args) => {
            return crate::dupes::check_method(
                &workspace.db,
                &args,
                request.cursor.as_deref(),
                &workspace.name,
            );
        }
        Method::DuplicateCheckStart(_) => bail!("duplicate_check_start is not a read method"),
        Method::NoteList(args) => {
            return crate::notes::list_method(args, request.cursor.as_deref(), workspace);
        }
        method @ (Method::DocumentList(_)
        | Method::DocumentGet(_)
        | Method::DocumentRevision(_)) => {
            return crate::notes::document_method(method, request.cursor.as_deref(), workspace);
        }
        Method::Brief(args) => {
            let limits = config::notes_limits(workspace, target.service_config.as_deref())?;
            return crate::notes::brief_method(
                &args,
                request.selection.cwd.as_deref(),
                workspace,
                limits.enabled,
            );
        }
        Method::BriefRead(args) => {
            let limits = config::notes_limits(workspace, target.service_config.as_deref())?;
            return refuse_upgrade(crate::notes::brief_read_method(
                &args,
                request.selection.cwd.as_deref(),
                workspace,
                limits.enabled,
            ));
        }
        Method::NoteAdd(_)
        | Method::NoteUpdate(_)
        | Method::NoteAddBatch(_)
        | Method::NoteUpdateBatch(_)
        | Method::NoteSupersede(_)
        | Method::NoteForget(_)
        | Method::NoteMerge(_)
        | Method::NoteTriage(_)
        | Method::NoteReview(_)
        | Method::NoteUndo(_)
        | Method::NoteVacuum(_)
        | Method::ReviewDigest(_) => bail!(ResidentError::NotesUnavailable),
        Method::CheckpointGet(_)
        | Method::CheckpointSave(_)
        | Method::CheckpointLifecycle(_)
        | Method::CheckpointRestore => {
            bail!(ResidentError::NotesUnavailable)
        }
        Method::Refresh => bail!("read-only backend cannot refresh"),
        Method::Register(_) | Method::Unregister(_) => {
            bail!("read-only backend cannot change registrations")
        }
        // The socket handler answers it from the served list, never a workspace reader.
        Method::Locate => bail!("locate is not a workspace read"),
        Method::WorkspaceList => bail!("workspace_list is not a workspace read"),
        Method::WorkspaceSettings(_) => bail!(ResidentError::SettingsUnavailable),
        Method::SpacesV1(_) => bail!(ResidentError::Unavailable),
    }
    let text = String::from_utf8(text)?;
    if scope.is_none() {
        return paginate(text, request.cursor.as_deref());
    }
    let (start, digest) = offset(&text, request.cursor.as_deref(), scope)?;
    Ok(cut(&text, start, digest, &text[start..]).0)
}

/// Compile the location hint and reject unknown repository names before ranking.
fn compile_scope(
    workspace: &config::Workspace,
    args: &agent_memory_mcp::ScopeArgs,
) -> Result<agent_memory_core::scope::Scope> {
    let repo = args.repo.as_deref();
    let scope = agent_memory_core::scope::Scope::compile(repo, args.path.as_deref())
        .context(ResidentError::Scope)?;
    ensure!(
        repo.is_none_or(|name| workspace.repos.iter().any(|member| member.name == name)),
        ResidentError::Scope
    );
    Ok(scope)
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
    let (start, digest) = offset(&text, cursor, None)?;
    Ok(cut(&text, start, digest, &text[start..]).0)
}

/// Resolve the cursor's UTF-8 byte position and bind it to the full text and scope.
fn offset(
    text: &str,
    cursor: Option<&str>,
    scope: Option<&agent_memory_core::scope::Scope>,
) -> Result<(usize, String)> {
    let mut digest = Sha256::new();
    if let Some(scope) = scope {
        scope.update_digest(&mut digest);
        digest.update([0]);
    }
    digest.update(text.as_bytes());
    let digest = format!("{:x}", digest.finalize());
    let start = if let Some(cursor) = cursor {
        let (offset, id) = cursor.split_once(':').context(ResidentError::Cursor)?;
        ensure!(digest == id, ResidentError::Cursor);
        offset.parse::<usize>().context(ResidentError::Cursor)?
    } else {
        0
    };
    ensure!(text.is_char_boundary(start), ResidentError::Cursor);
    Ok((start, digest))
}

/// The page that starts at `start`; the rest is cut at its last line that fits.
fn cut(text: &str, start: usize, digest: String, tail: &str) -> (Page, usize) {
    let (end, whole) = if tail.len() <= PAGE_BYTES {
        (start + tail.len(), true)
    } else {
        let prefix = agent_memory_core::chunk::prefix(tail, PAGE_BYTES);
        (
            start + prefix.rfind('\n').map_or(prefix.len(), |i| i + 1),
            false,
        )
    };
    (
        Page {
            text: text[start..end].into(),
            cursor: (!whole).then(|| format!("{end}:{digest}")),
            data: None,
        },
        end,
    )
}

/// Like `paginate`, but the page ends at the last of the sorted `ends` (byte offsets into
/// `text`) that fits, so a unit such as a group is never split; a unit longer than a page
/// is cut at a line. Also returns the offset the page ends at.
pub(super) fn paginate_between(
    text: &str,
    cursor: Option<&str>,
    ends: &[usize],
) -> Result<(Page, usize)> {
    let (start, digest) = offset(text, cursor, None)?;
    let tail = &text[start..];
    if tail.len() > PAGE_BYTES
        && let Some(end) = ends
            .iter()
            .rev()
            .find(|end| **end > start && **end <= start + PAGE_BYTES)
    {
        return Ok((
            Page {
                text: text[start..*end].into(),
                cursor: Some(format!("{}:{digest}", *end)),
                data: None,
            },
            *end,
        ));
    }
    Ok(cut(text, start, digest, tail))
}

#[cfg(test)]
mod tests {
    use super::WorkspaceState;

    /// `unregister --delete-index` keeps the agent notes unless `--include-notes`.
    #[test]
    fn deleting_state_keeps_notes_unless_included() -> anyhow::Result<()> {
        use std::fs;
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join(".agent-memory");
        let fill = || -> anyhow::Result<()> {
            fs::create_dir_all(dir.join("spool"))?;
            for name in [
                "index.sqlite",
                "config.toml",
                "notes.sqlite",
                "notes.sqlite-wal",
                "checkpoints.sqlite",
                "checkpoints.sqlite-journal",
            ] {
                fs::write(dir.join(name), name)?;
            }
            fs::write(dir.join("spool/part"), "x")?;
            Ok(())
        };
        fill()?;
        super::remove_state(&dir, false)?;
        let mut left: Vec<_> = fs::read_dir(&dir)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?;
        left.sort();
        assert_eq!(
            left,
            [
                "checkpoints.sqlite",
                "checkpoints.sqlite-journal",
                "notes.sqlite",
                "notes.sqlite-wal"
            ]
        );
        super::remove_state(&dir, true)?;
        assert!(!dir.exists());
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("index.sqlite"), "")?;
        super::remove_state(&dir, false)?;
        assert!(!dir.exists(), "without notes the directory goes");
        Ok(())
    }

    /// Status text keeps the 0.7.0 `Service` line and adds one parseable progress line that
    /// records the latest outcome.
    #[test]
    fn status_text_adds_a_progress_line() {
        let state = WorkspaceState::with_board(super::fetch::FetchBoard::empty());
        let idle = state.describe_with_progress();
        assert!(
            idle.starts_with("awaiting source check\nProgress {"),
            "{idle}"
        );
        state.build.start(false);
        let running = state.describe_with_progress();
        let (legacy, line) = running.split_once('\n').unwrap_or_default();
        assert!(
            legacy.starts_with("building: checking sources, "),
            "{legacy}"
        );
        assert!(
            legacy.ends_with("last result: awaiting source check"),
            "{legacy}"
        );
        let snapshot = crate::progress::Snapshot::find(line);
        assert!(snapshot.is_some_and(|s| s.running && s.phase == "check" && s.settled == 0));
        state.build.finish();
        state.fail("first build failed, retrying at the next source check: boom".into());
        let failed = crate::progress::Snapshot::find(&state.describe_with_progress());
        assert!(
            failed.is_some_and(|s| !s.running
                && s.failed
                && s.settled == 1
                && s.last.ends_with("boom"))
        );
        state.set("full refresh, 3 chunks".into());
        let ok = state.snapshot();
        assert!(!ok.failed && ok.settled == 2 && ok.last == "full refresh, 3 chunks");
    }

    use super::*;

    /// Cold readers must both acquire a cache on the first concurrent searches.
    #[test]
    fn concurrent_query_cache_setup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = WorkspaceState::with_board(fetch::FetchBoard::empty());
        let start = std::sync::Barrier::new(2);
        for n in 0..16 {
            let root = dir.path().join(n.to_string());
            fs::create_dir(&root)?;
            let index = root.join("index.sqlite");
            std::thread::scope(|scope| -> Result<()> {
                let open = || {
                    start.wait();
                    state.open_query_cache(&index)
                };
                let peer = scope.spawn(open);
                let _first = open()?;
                let _second = peer
                    .join()
                    .map_err(|_| anyhow::anyhow!("reader panicked"))??;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Status polling allows the session to expire while published pages remain reusable.
    #[tokio::test]
    async fn read_worker_expires_during_status_polling() -> Result<()> {
        let dir = tempfile::tempdir()?;
        config::init(
            Some(dir.path()),
            None,
            config::InitOptions {
                name: Some("idle-reader"),
                embeddings: Some(true),
                exclude: false,
            },
        )?;
        let service = dir.path().join("service.toml");
        // A usable local credential makes eager query-cache creation observable.
        fs::write(dir.path().join("test-key"), "fixture")?;
        let settings = "[embedding]\napi_key_file='test-key'\nbase_url='http://127.0.0.1:1/v1'\n";
        fs::write(&service, settings)?;
        let target = Target::new(
            config::discover(Some(dir.path()), None, None)?,
            &config::ResidentSettings::default(),
            Some(service.clone()),
        );
        let db = target.workspace.db.clone();
        let version = {
            let mut conn = store::writable(&db)?;
            let tx = conn.transaction()?;
            store::set_meta(&tx, "last_build", "{}")?;
            store::mark_generation(&tx)?;
            tx.commit()?;
            store::meta(&conn, "generation")?.context("missing generation")?
        };
        let request = |method| Request {
            version: VERSION,
            selection: Selection {
                workspace: None,
                cwd: None,
            },
            client: None,
            cursor: None,
            method,
        };
        let evidence = || {
            request(Method::Show(agent_memory_mcp::ShowArgs {
                reference: String::new(),
                query: None,
                full: None,
                links: None,
            }))
        };
        let pages = Arc::new(ResponseCache::default());
        let generation = Sha256::digest(version.as_bytes()).into();
        let mut hasher = Sha256::new();
        hasher.update(page_key(&evidence())?.context("expected cache key")?);
        hasher.update(0_i64.to_le_bytes());
        let key = hasher.finalize().into();
        pages.put(generation, key, &paginate("warm page".into(), None)?);
        let (send, mut recv) = mpsc::channel(8);
        let idle = Duration::from_millis(100);
        let worker_pages = Arc::clone(&pages);
        let worker = tokio::task::spawn_blocking(move || {
            read_worker(
                &target,
                &mut recv,
                &WorkspaceState::with_board(fetch::FetchBoard::empty()),
                &worker_pages,
                &SharedVectors::default(),
                idle,
            );
        });
        async fn read(send: &mpsc::Sender<Job>, request: Request) -> Result<Page> {
            let (reply, result) = oneshot::channel();
            send.send((request, reply))
                .await
                .map_err(|_| anyhow::anyhow!("reader stopped"))?;
            tokio::time::timeout(Duration::from_secs(5), result).await??
        }
        let result = async {
            read(&send, request(Method::Status)).await?;
            ensure!(read(&send, evidence()).await?.text == "warm page");
            // A warm batch already loaded its context. With the service file now invalid,
            // a new evidence batch fails to open, while Status still reports the build.
            fs::write(&service, "[invalid")?;
            let until = tokio::time::Instant::now() + 2 * idle;
            while tokio::time::Instant::now() < until {
                let status = read(&send, request(Method::Status)).await?;
                ensure!(
                    status
                        .data
                        .as_ref()
                        .is_some_and(|data| data["database_bytes"].is_u64())
                );
                tokio::time::sleep(idle / 10).await;
            }
            let expired = read(&send, evidence())
                .await
                .err()
                .context("session stayed warm")?;
            ensure!(matches!(
                expired.downcast_ref::<ResidentError>(),
                Some(ResidentError::NotReady)
            ));
            fs::write(&service, settings)?;
            ensure!(read(&send, evidence()).await?.text == "warm page");
            ensure!(!db.with_file_name("query-cache.sqlite").exists());
            store::mark_generation(&store::writable(&db)?)?;
            // Republishing makes the old page unreachable, even with the same last_build.
            let error = read(&send, evidence())
                .await
                .err()
                .context("stale page reused")?;
            ensure!(
                matches!(
                    error.downcast_ref::<ResidentError>(),
                    Some(ResidentError::Reference)
                ),
                "{error:#}"
            );
            ensure!(pages.get(generation, key).is_some());
            Ok(())
        }
        .await;
        drop(send);
        tokio::time::timeout(Duration::from_secs(5), worker).await??;
        result
    }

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

    /// A cursor requires the original scope even if changing it would return identical text.
    #[test]
    fn scoped_cursor_binds_unchanged_response_text() -> Result<()> {
        use agent_memory_core::scope::Scope;
        let text = "é".repeat(PAGE_BYTES);
        let first = Scope::compile(None, Some("src"))?;
        let changed = Scope::compile(None, Some("docs"))?;
        let (start, digest) = offset(&text, None, Some(&first))?;
        let page = cut(&text, start, digest, &text);
        let cursor = page.0.cursor.as_deref().context("missing continuation")?;
        let (start, _) = offset(&text, Some(cursor), Some(&first))?;
        assert_eq!(start, page.0.text.len());
        assert!(offset(&text, Some(cursor), Some(&changed)).is_err());
        assert!(offset(&text, Some(cursor), None).is_err());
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
            checkpoint_owner: None,
            check_uid: None,
        };
        let (mut client, server) = UnixStream::pair()?;
        // A denied connection receives an error before it sends any request.
        handle(server, &Served::default(), &policy, None).await?;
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
                client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
                cursor: None,
                method,
            })?;
            request.push(b'\n');
            client.write_all(&request).await?;
            handle(server, &Served::default(), &policy, None).await?;
            let response: Response =
                serde_json::from_slice(&agent_memory_mcp::read_frame(&mut client).await?)?;
            assert_eq!(response.error.as_deref(), Some(code));
        }
        let owner_only = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        assert!(owner_only.allows(uid));
        assert!(!owner_only.allows(other));
        Ok(())
    }

    /// Send one request for an absent workspace as this process's UID and return the error
    /// code: `invalid_workspace` means the peer passed the authorization gate.
    async fn gated(policy: &Ingress, method: Method) -> Result<Option<String>> {
        let (mut client, server) = UnixStream::pair()?;
        let mut request = serde_json::to_vec(&Request {
            version: VERSION,
            selection: Selection {
                workspace: Some("absent-project".into()),
                cwd: None,
            },
            client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
            cursor: None,
            method,
        })?;
        request.push(b'\n');
        client.write_all(&request).await?;
        handle(server, &Served::default(), policy, None).await?;
        let response: Response =
            serde_json::from_slice(&agent_memory_mcp::read_frame(&mut client).await?)?;
        Ok(response.error)
    }

    /// Only the service UID and the one delegated Hub UID may start a semantic check; any
    /// other admitted reader is refused before selection, and reads stay open to all.
    #[tokio::test]
    async fn duplicate_check_start_needs_owner_or_delegate() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let other = if uid == 42 { 43 } else { 42 };
        let start =
            || Method::DuplicateCheckStart(agent_memory_mcp::DuplicateCheckStartArgs::default());
        let read = || Method::DuplicateCheck(agent_memory_mcp::DuplicateCheckArgs::default());
        // A reader: allowed to connect, not the owner, not delegated.
        let reader = Ingress {
            owner: other,
            allowed_uids: BTreeSet::from([other, uid]),
            checkpoint_owner: None,
            check_uid: None,
        };
        assert!(!reader.may_start_check(uid));
        assert_eq!(
            gated(&reader, start()).await?.as_deref(),
            Some("unauthorized")
        );
        assert_eq!(
            gated(&reader, read()).await?.as_deref(),
            Some("invalid_workspace")
        );
        // Delegating another UID does not admit this reader.
        let elsewhere = Ingress {
            checkpoint_owner: None,
            check_uid: Some(other.wrapping_add(7)),
            ..reader
        };
        assert_eq!(
            gated(&elsewhere, start()).await?.as_deref(),
            Some("unauthorized")
        );
        // The delegated Hub UID passes the gate.
        let delegate = Ingress {
            owner: other,
            allowed_uids: BTreeSet::from([other, uid]),
            checkpoint_owner: None,
            check_uid: Some(uid),
        };
        assert!(delegate.may_start_check(uid));
        assert_eq!(
            gated(&delegate, start()).await?.as_deref(),
            Some("invalid_workspace")
        );
        // A delegate removed from allowed_uids is no longer admitted at all.
        let revoked = Ingress {
            owner: other,
            allowed_uids: BTreeSet::from([other]),
            checkpoint_owner: None,
            check_uid: Some(uid),
        };
        assert!(!revoked.may_start_check(uid));
        assert_eq!(
            gated(&revoked, start()).await?.as_deref(),
            Some("unauthorized")
        );
        // The service UID always may.
        let owner = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        assert!(owner.may_start_check(uid));
        assert_eq!(
            gated(&owner, start()).await?.as_deref(),
            Some("invalid_workspace")
        );
        Ok(())
    }

    /// Send one raw request frame as this process's UID and return the response.
    async fn raw_exchange(policy: &Ingress, served: &Served, wire: &str) -> Result<Response> {
        let (mut client, server) = UnixStream::pair()?;
        client.write_all(format!("{wire}\n").as_bytes()).await?;
        handle(server, served, policy, None).await?;
        Ok(serde_json::from_slice(
            &agent_memory_mcp::read_frame(&mut client).await?,
        )?)
    }

    /// Refuse legacy space selectors before parsing typed arguments or resolving the
    /// index. This checks both note methods and discovery through the evidence index.
    #[tokio::test]
    async fn legacy_space_selection_resident_wire() -> Result<()> {
        use serde_json::json;

        let policy = Ingress {
            owner: rustix::process::geteuid().as_raw(),
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let temp = tempfile::tempdir()?;
        let served = Served::default();
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let path = notes::path_for(&entry.target.workspace.db);
        served.insert(entry);
        let seed = r#"{"version":1,"method":"note_add","selection":{"workspace":"demo"},"arguments":{"category":"fact","title":"Seed","body":"General note."}}"#;
        let seed = raw_exchange(&policy, &served, seed).await?;
        assert!(seed.error.is_none());
        let conn = notes::open_readable(&path)?.context("missing notes store")?;
        let counts = || -> rusqlite::Result<(i64, i64, i64)> {
            conn.query_row(
                "SELECT (SELECT count(*) FROM notes), (SELECT count(*) FROM note_journal),
                        (SELECT count(*) FROM note_write_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        };
        let before = counts()?;
        assert_eq!(before, (1, 1, 0));
        for (method, arguments) in [
            ("note_list", json!({"space":"general"})),
            (
                "show",
                json!({"reference":"note-1","source_spaces":["work"]}),
            ),
            (
                "note_add",
                json!({"category":"fact","title":"Claim","body":"Evidence",
                              "source":{"space_id":"work","note_id":"note-1","expect_revision":1}}),
            ),
            (
                "note_add_batch",
                json!({"idempotency_key":"old","items":[{"key":"1","note":{
                    "category":"fact", "title":"Claim", "body":"Evidence", "space":"general"
                }}]}),
            ),
            (
                "note_update_batch",
                json!({"idempotency_key":"old","items":[{"key":"1",
                    "note":{"id":"note-1","expect_revision":1,"title":"Updated"}, "space":"general"
                }]}),
            ),
            (
                "note_add_batch",
                json!({"idempotency_key":"old","items":[["1",{
                    "category":"fact","title":"Claim","body":"Evidence","space_id":"general"
                }]]}),
            ),
            (
                "note_update_batch",
                json!({"idempotency_key":"old","items":[["1",{
                    "id":"note-1","expect_revision":1,"title":"Updated","space_id":"general"
                }]]}),
            ),
            (
                "note_add",
                json!({"category":"fact","title":"Claim","body":"Evidence",
                       "links":[{"kind":"see","target":"note-1","space_id":"general"}]}),
            ),
            (
                "note_update",
                json!({"id":"note-1","links":[{"kind":"see","target":"note-1","spaces":["general"]}]}),
            ),
            (
                "note_update",
                json!({"id":"note-1","add_links":[{"kind":"see","target":"note-1",
                                                   "target_space_id":"general"}]}),
            ),
            ("brief", json!({"space":"general"})),
            ("search", json!({"query":"claim","space":"general"})),
            (
                "pack",
                json!({"query":"claim","refs":["note-1"],"space":"general"}),
            ),
        ] {
            let wire = json!({
                "version":VERSION,"method":method,"selection":{"workspace":"demo"},"arguments":arguments
            });
            let response = raw_exchange(&policy, &served, &wire.to_string()).await?;
            assert_eq!(
                response.error.as_deref(),
                Some("invalid_space_selection"),
                "{method}"
            );
            assert!(response.result.is_none());
        }
        let wire = r#"{"version":1,"method":"search","selection":{"workspace":"demo","space":"general"},
            "arguments":{"query":"claim"}}"#;
        let response = raw_exchange(&policy, &served, &wire.replace('\n', "")).await?;
        assert_eq!(response.error.as_deref(), Some("invalid_space_selection"));
        assert_eq!(counts()?, before);
        Ok(())
    }

    /// Checkpoint discovery provisions only under checkpoint-owner authority.
    /// Kernel peer admission and notes-space ownership don't grant that authority.
    #[tokio::test]
    async fn spaces_v1_checkpoint_scope_and_ingress() -> Result<()> {
        use agent_memory_mcp::spaces_v1::{Operation, failure};
        use serde_json::{Value, json};

        let uid = rustix::process::geteuid().as_raw();
        let other_uid = if uid == 42 { 43 } else { 42 };
        let private = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            check_uid: None,
            checkpoint_owner: None,
        };
        let shared = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::from([other_uid]),
            check_uid: None,
            checkpoint_owner: None,
        };
        let checkpoint_owner = Ingress {
            owner: other_uid,
            allowed_uids: BTreeSet::from([uid]),
            check_uid: None,
            checkpoint_owner: Some(uid),
        };
        let temp = tempfile::tempdir()?;
        let served = Served::default();
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let checkpoint_path = entry
            .target
            .workspace
            .db
            .with_file_name(crate::checkpoint::STORE_FILES[0]);
        let notes_path = notes::path_for(&entry.target.workspace.db);
        served.insert(entry);

        let wire = |operation: Operation, arguments: &Value| {
            json!({
                "version":VERSION,"method":"spaces_v1","selection":{"workspace":arguments["workspace"]},
                "arguments":{"operation":operation.name(),"arguments":arguments}
            })
            .to_string()
        };
        let call =
            async |policy: &Ingress, operation: Operation, arguments: &Value| -> Result<Value> {
                let response = raw_exchange(policy, &served, &wire(operation, arguments)).await?;
                ensure!(response.error.is_none(), "{:?}", response.error);
                response
                    .result
                    .context("missing result")?
                    .page
                    .data
                    .context("missing data")
            };
        let caps = json!({"workspace":"demo"});
        let notes_caps = call(&shared, Operation::Capabilities, &caps).await?;
        assert_eq!(notes_caps["ok"], true);
        assert_eq!(notes_caps["data"]["can_manage_spaces"], true);
        assert_eq!(
            notes_caps["data"]["methods"],
            json!(Operation::NOTES.map(Operation::name))
        );
        assert_eq!(
            call(
                &shared,
                Operation::Capabilities,
                &json!({"workspace":"demo","scope":"notes"})
            )
            .await?,
            notes_caps
        );
        assert_eq!(
            call(
                &shared,
                Operation::Capabilities,
                &json!({"workspace":"demo","scope":"archive"})
            )
            .await?,
            failure("unsupported_feature", false)
        );
        let store_id = &notes_caps["data"]["store_id"];
        let scoped = json!({"workspace":"demo","scope":"checkpoints","store_id":store_id});
        let mut get = json!({
            "workspace":"demo","store_id":store_id,"task":"handoff",
            "checkpoint_store_id":"cp_00000000000000000000000000000001"
        });
        for field in ["checkpoint_store_id", "store_id", "task"] {
            let mut invalid = get.clone();
            invalid
                .as_object_mut()
                .context("missing arguments")?
                .remove(field);
            assert_eq!(
                call(&private, Operation::CheckpointGet, &invalid).await?,
                failure("invalid_arguments", false)
            );
        }
        for (field, value) in [
            ("execution", Value::Null),
            ("execution", json!("other")),
            ("owner", json!(true)),
        ] {
            let mut invalid = get.clone();
            invalid[field] = value;
            assert_eq!(
                call(&private, Operation::CheckpointGet, &invalid).await?,
                failure("invalid_arguments", false)
            );
        }
        let mut save = get.clone();
        save["expect_revision"] = json!(0);
        save["idempotency_key"] = json!("c8a4044b-94ca-4b13-8326-d67dd4e8688b");
        save["draft"] = json!({"goal":"Verify evidence","stage":"Review","assignee":"ag-fixture"});
        for (operation, mut arguments) in [
            (Operation::Capabilities, scoped.clone()),
            (Operation::CheckpointGet, get.clone()),
            (Operation::CheckpointSave, save.clone()),
        ] {
            arguments["store_id"] = json!("db_0000000000000000000000000000000A");
            assert_eq!(
                call(&private, operation, &arguments).await?,
                failure("invalid_arguments", false),
                "{}",
                operation.name()
            );
        }
        save["draft"] = json!({"goal":"Verify evidence","stage":"Review","assignee":"ag-fixture",
                               "links":[["note","note-1"]]});
        assert_eq!(
            call(&private, Operation::CheckpointSave, &save).await?,
            failure("invalid_arguments", false)
        );
        let duplicated = wire(Operation::CheckpointGet, &get)
            .replace(r#""task":"handoff""#, r#""task":"handoff","task":"other""#);
        let positional = json!({
            "version":VERSION,"method":"spaces_v1","selection":{"workspace":"demo"},
            "arguments":[Operation::CheckpointGet.name(),get]
        });
        for invalid in [duplicated, positional.to_string()] {
            let response = raw_exchange(&private, &served, &invalid).await?;
            assert_eq!(
                response
                    .result
                    .context("missing shape rejection")?
                    .page
                    .data,
                Some(failure("invalid_arguments", false))
            );
        }
        let legacy = json!({
            "version":VERSION,"method":"checkpoint_get","selection":{"workspace":"demo"},
            "arguments":{"task":"handoff","checkpoint_store_id":get["checkpoint_store_id"]}
        });
        assert_eq!(
            raw_exchange(&private, &served, &legacy.to_string())
                .await?
                .error
                .as_deref(),
            Some("invalid_space_selection")
        );

        assert_eq!(
            call(&private, Operation::CheckpointGet, &get).await?["error"]["code"],
            "result_unavailable"
        );
        assert_eq!(
            call(&shared, Operation::CheckpointGet, &get).await?,
            failure("forbidden", false)
        );
        assert_eq!(
            call(&shared, Operation::Capabilities, &scoped).await?,
            failure("forbidden", false)
        );
        assert!(!checkpoint_path.exists());
        assert!(notes_path.exists());

        let checkpoint_caps = call(&checkpoint_owner, Operation::Capabilities, &scoped).await?;
        assert_eq!(checkpoint_caps["ok"], true, "{checkpoint_caps}");
        let data = &checkpoint_caps["data"];
        assert_eq!(data["scope"], "checkpoints");
        assert_eq!(data["store_id"], *store_id);
        assert_eq!(
            data["methods"],
            json!(Operation::CHECKPOINTS.map(Operation::name))
        );
        assert_eq!(data["can_manage_checkpoints"], true);
        let generation = data["checkpoint_store_id"]
            .as_str()
            .context("missing checkpoint generation")?;
        assert_eq!(generation.len(), 35);
        assert!(generation.strip_prefix("cp_").is_some_and(|suffix| {
            suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        }));
        let prior = fs::read(&checkpoint_path)?;

        let wrong_store = if *store_id == "db_00000000000000000000000000000001" {
            "db_00000000000000000000000000000002"
        } else {
            "db_00000000000000000000000000000001"
        };
        let mut stale_notes = get.clone();
        stale_notes["store_id"] = wrong_store.into();
        stale_notes["checkpoint_store_id"] = generation.into();
        assert_eq!(
            call(&checkpoint_owner, Operation::CheckpointGet, &stale_notes).await?["error"]["code"],
            "store_mismatch"
        );

        let other_generation = if generation == get["checkpoint_store_id"] {
            "cp_00000000000000000000000000000002"
        } else {
            "cp_00000000000000000000000000000001"
        };
        get["checkpoint_store_id"] = other_generation.into();
        assert_eq!(
            call(&checkpoint_owner, Operation::CheckpointGet, &get).await?["error"]["code"],
            "store_mismatch"
        );
        get["checkpoint_store_id"] = generation.into();
        assert_eq!(
            call(&checkpoint_owner, Operation::CheckpointGet, &get).await?["error"]["code"],
            "not_found"
        );
        let peer_caps = call(&shared, Operation::Capabilities, &scoped).await?;
        assert_eq!(peer_caps["data"]["checkpoint_store_id"], generation);
        assert_eq!(peer_caps["data"]["can_manage_checkpoints"], false);
        get["execution"] = json!("self");
        assert_eq!(
            call(&shared, Operation::CheckpointGet, &get).await?,
            failure("forbidden", false)
        );
        assert_eq!(fs::read(&checkpoint_path)?, prior);
        assert_eq!(
            call(&shared, Operation::Capabilities, &caps).await?,
            notes_caps
        );

        let state_dir = serde_json::to_string(&temp.path().join("disabled-state"))?;
        let settings = temp.path().join("disabled.toml");
        fs::write(
            &settings,
            format!("[service]\nstate_dir = {state_dir}\n[notes]\nenabled = false\n"),
        )?;
        let disabled = test_entry(&temp.path().join("disabled"), "disabled", Some(settings))?;
        let disabled_checkpoints = disabled
            .target
            .workspace
            .db
            .with_file_name(crate::checkpoint::STORE_FILES[0]);
        served.insert(disabled);
        let mut disabled_scope = scoped;
        disabled_scope["workspace"] = json!("disabled");
        assert_eq!(
            call(&checkpoint_owner, Operation::Capabilities, &disabled_scope).await?,
            failure("forbidden", false)
        );
        assert!(!disabled_checkpoints.exists());
        Ok(())
    }

    /// The public ingress resolves one workspace, rejects forged identity and selection before
    /// opening its store, then preserves both structured v1 results and ordinary legacy reads.
    #[tokio::test]
    async fn spaces_v1_socket_contract() -> Result<()> {
        use serde_json::{Value, json};

        let uid = rustix::process::geteuid().as_raw();
        let mut policy = Ingress {
            owner: if uid == 42 { 43 } else { 42 },
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let temp = tempfile::tempdir()?;
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let path = agent_memory_core::notes::path_for(&entry.target.workspace.db);
        let served = Served::default();
        served.insert(entry);
        let capability = json!({
            "version": VERSION,
            "method": "spaces_v1",
            "selection": {"workspace": "demo"},
            "arguments": {
                "operation": "memory_v1_capabilities",
                "arguments": {"workspace": "demo"}
            }
        });
        let denied = raw_exchange(&policy, &served, &capability.to_string()).await?;
        assert_eq!(denied.error.as_deref(), Some("unauthorized"));
        policy.allowed_uids.insert(uid);

        let page_data = |response: Response| -> Result<Value> {
            assert_eq!(response.version, VERSION);
            assert!(response.error.is_none(), "{:?}", response.error);
            response
                .result
                .context("missing result")?
                .page
                .data
                .context("missing data")
        };
        let wire = capability.to_string();
        let duplicate = wire.replacen(
            r#""workspace":"demo""#,
            r#""workspace":"bad","workspace":"demo""#,
            1,
        );
        for bad in [
            duplicate,
            wire.replace(r#""workspace":"demo""#, r#""workspace":"demo","uid":0"#),
        ] {
            let response = page_data(raw_exchange(&policy, &served, &bad).await?)?;
            assert_eq!(response["error"]["code"], "invalid_arguments");
        }
        for number in [
            "18446744073709551616",
            "18446744073709551617",
            "-9223372036854775809",
        ] {
            let outer = json!({
                "version":VERSION, "method":"spaces_v1", "selection":{"workspace":"demo"},
                "arguments":{"operation":"memory_v1_note_update_batch", "arguments":{
                    "workspace":"demo","store_id":"db_00000000000000000000000000000001",
                    "space_id":"sp_00000000000000000000000000000001",
                    "idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9",
                    "items":[{"key":"1","note_id":"note-1","expect_revision":1,
                              "fields":{"parameters":{"seed":"RAW_NUMBER"}}}]
                }}
            });
            let wire = outer.to_string().replace(r#""RAW_NUMBER""#, number);
            let refused = page_data(raw_exchange(&policy, &served, &wire).await?)?;
            assert_eq!(refused["error"]["code"], "invalid_arguments", "{number}");
            assert!(!path.exists());
        }
        let mut spoofed = capability.clone();
        spoofed["arguments"]["arguments"]["author"] = json!({"uid":0});
        let response = page_data(raw_exchange(&policy, &served, &spoofed.to_string()).await?)?;
        assert_eq!(response["error"]["code"], "invalid_arguments");
        assert!(!path.exists());

        let result = page_data(raw_exchange(&policy, &served, &wire).await?)?;
        assert_eq!(result["ok"], true);
        let capabilities = &result["data"];
        assert_eq!(capabilities["api_version"], 1);
        assert_eq!(capabilities["can_manage_spaces"], false);
        assert_eq!(
            capabilities["methods"],
            json!(agent_memory_mcp::spaces_v1::Operation::NOTES.map(|operation| operation.name()))
        );

        let mut add = capability.clone();
        add["arguments"] = json!({
            "operation":"memory_v1_note_add_batch",
            "arguments":{
                "workspace":"demo", "space_id":capabilities["general_space_id"],
                "store_id":capabilities["store_id"],
                "idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9",
                "items":[{"key":"t1","on_duplicate":"create","note":{
                    "category":"task", "title":"Verify the source", "body":"Compare input and journal.",
                    "fields":{"status":"open", "priority":"p1"}
                }}]
            }
        });
        let mut forged = add.clone();
        forged["arguments"]["arguments"]["uid"] = json!(0);
        let refused = page_data(raw_exchange(&policy, &served, &forged.to_string()).await?)?;
        assert_eq!(refused["error"]["code"], "invalid_arguments");
        let added = page_data(raw_exchange(&policy, &served, &add.to_string()).await?)?;
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["replayed"], false);
        let item = &added["data"]["items"][0];
        let note_id = item["note_id"].as_str().context("missing note ID")?;
        assert!(note_id.starts_with("note-"));
        assert_eq!(item["revision"], 1);

        let mut get = capability.clone();
        get["arguments"] = json!({
            "operation":"memory_v1_note_get",
            "arguments":{
                "workspace":"demo", "space_id":capabilities["general_space_id"],
                "store_id":capabilities["store_id"], "note_id":note_id, "revision":1
            }
        });
        let note = page_data(raw_exchange(&policy, &served, &get.to_string()).await?)?;
        assert_eq!(note["ok"], true, "{note}");
        assert_eq!(note["data"]["current_state"], "active");
        let mut unknown_space = get.clone();
        unknown_space["arguments"]["arguments"]["space_id"] =
            json!("sp_00000000000000000000000000000000");
        let refused = page_data(raw_exchange(&policy, &served, &unknown_space.to_string()).await?)?;
        assert_eq!(refused["error"]["code"], "invalid_selection");
        assert!(refused.get("data").is_none());
        get["arguments"]["arguments"]["store_id"] = json!("previous-store");
        let refused = page_data(raw_exchange(&policy, &served, &get.to_string()).await?)?;
        assert_eq!(refused["error"]["code"], "store_mismatch");
        assert!(refused.get("data").is_none());
        get["arguments"]["arguments"]
            .as_object_mut()
            .context("missing note_get arguments")?
            .remove("store_id");
        let refused = page_data(raw_exchange(&policy, &served, &get.to_string()).await?)?;
        assert_eq!(refused["error"]["code"], "invalid_arguments");

        let ordinary =
            r#"{"version":1,"method":"note_list","selection":{"workspace":"demo"},"arguments":{}}"#;
        let ordinary_page = raw_exchange(&policy, &served, ordinary).await?;
        assert!(ordinary_page.error.is_none());
        assert!(
            ordinary_page
                .result
                .context("legacy page")?
                .page
                .text
                .contains("Verify the source")
        );
        let selected = ordinary.replace(r#""arguments":{}"#, r#""arguments":{"spaces":[]}"#);
        let selected = raw_exchange(&policy, &served, &selected).await?;
        assert_eq!(selected.error.as_deref(), Some("invalid_space_selection"));
        let batch = r#"{"version":1,"method":"note_add_batch","selection":{"workspace":"demo"},
            "arguments":{"idempotency_key":"old","items":[{"key":"1","note":{
                "category":"fact","title":"Unexpected change","body":"Ignored selection","space_id":"general"
            }}]}}"#;
        let selected = raw_exchange(&policy, &served, &batch.replace('\n', "")).await?;
        assert_eq!(selected.error.as_deref(), Some("invalid_space_selection"));
        Ok(())
    }

    /// File navigation and evidence packs can see an old projection after
    /// withdrawal. Direct note and section reads still serve the history.
    #[test]
    fn withdrawn_document_leaves_navigation_and_packs_before_projection() -> Result<()> {
        use notes::write;
        use rusqlite::{Connection, params};
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let workspace = &entry.target.workspace;
        let redactor = Redactor::with_key(None)?;
        let mut index = store::writable(&workspace.db)?;
        let rev = "0123456789012345678901234567890123456789";
        let file = format!("demo@{rev}:src/lib.rs");
        let tx = index.transaction()?;
        agent_memory_core::refresh::stage_sources(
            &tx,
            &[agent_memory_core::source::SnapshotFile {
                repo: "demo".into(),
                rev: rev.into(),
                path: "src/lib.rs".into(),
                kind: agent_memory_core::classify::FileKind::Code,
                body: "pub fn survivor() {}".into(),
            }],
            &redactor,
        )?;
        tx.execute(
            "INSERT INTO nodes(ref,kind,repo,rev,path,title)
             VALUES(?,'file','demo',?,'src/lib.rs','Library')",
            params![file, rev],
        )?;
        tx.commit()?;
        let mut db = notes::open_writable(&notes::path_for(&workspace.db))?;
        let author = notes::Author::cli(123);
        let ctx = write::Context {
            redactor: &redactor,
            index: None,
            limits: &notes::Limits::default(),
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        let drafts = crate::notes::add_work_drafts(
            &mut db,
            &ctx,
            &author,
            json!([{"key":"d","note":{"category":"fact","title":"Draft","body":"Scratch evidence."}}]),
        )?;
        let work: String = db.query_row(
            "SELECT space_id FROM note_spaces WHERE client_key='scratch'",
            [],
            |r| r.get(0),
        )?;
        let caps = json!(notes::spaces_v1::execute(
            &mut db,
            &ctx,
            &author,
            "memory_v1_capabilities",
            json!({"workspace":"demo"})
        ));
        let publish = notes::spaces_v1::execute(
            &mut db,
            &write::Context {
                index: Some(&index),
                ..ctx
            },
            &author,
            "memory_v1_note_publish",
            json!({"workspace":"demo","store_id":caps["data"]["store_id"],
                "source":{"space_id":work,"note_id":format!("note-{}",drafts[0]),"expect_revision":1},
                "target_space_id":caps["data"]["general_space_id"],
                "content":{"category":"document","title":"Release notes",
                    "body":format!("# Details\nSectionmarker [library](mem:{file})"),
                    "fields":{"doc_kind":"plan","summary":"Summarymarker"}},
                "idempotency_key":"00000000-0000-4000-8000-000000000003"}),
        );
        assert!(publish.ok(), "{publish:?}");
        let note = json!(publish)["data"]["note_id"]
            .as_str()
            .context("missing note")?
            .to_owned();
        let section = format!("{note}#details");
        notes::project::fast_path(&mut index, &db, None)?;

        let check = |index: &Connection, db: &Connection, live: bool| -> Result<()> {
            let read = |method| {
                render(
                    &entry.target,
                    index,
                    &redactor,
                    ReadInputs {
                        client: None,
                        cache: None,
                        vectors: None,
                        blobs: &mut crate::SourceCache::default(),
                        notes: Some(db),
                    },
                    &mut None,
                    Request {
                        version: VERSION,
                        selection: Selection {
                            workspace: Some("demo".into()),
                            cwd: None,
                        },
                        client: None,
                        cursor: None,
                        method,
                    },
                    ("fixture", None),
                )
            };
            let show = |reference: &str, links| -> Result<String> {
                Ok(read(Method::Show(serde_json::from_value(
                    json!({"reference":reference,"links":links}),
                )?))?
                .text)
            };
            for listed in [false, true] {
                let page = show(&file, listed)?;
                assert!(page.contains("survivor"), "{page}");
                assert_eq!(page.contains(&note), live, "{page}");
            }
            for (reference, marker) in [(&note, "Summarymarker"), (&section, "Sectionmarker")] {
                assert!(show(reference, false)?.contains(marker));
                let pack = read(Method::Pack(serde_json::from_value(json!({
                    "refs":[reference],"query":marker
                }))?));
                if live {
                    let page = pack?;
                    assert!(page.text.contains(marker), "{}", page.text);
                } else {
                    let err = pack.err().context("packed inactive note")?;
                    assert!(matches!(
                        err.downcast_ref::<ResidentError>(),
                        Some(ResidentError::References)
                    ));
                }
            }
            Ok(())
        };
        check(&index, &db, true)?;
        let withdrawal = notes::spaces_v1::execute(
            &mut db,
            &ctx,
            &author,
            "memory_v1_note_withdraw",
            json!({"workspace":"demo","store_id":caps["data"]["store_id"],
                "space_id":caps["data"]["general_space_id"],"note_id":note,"expect_revision":1,
                "idempotency_key":"00000000-0000-4000-8000-000000000004"}),
        );
        assert!(withdrawal.ok(), "{withdrawal:?}");
        assert!(store::by_ref(&index, &section)?.is_some());
        check(&index, &db, false)?;
        notes::project::fast_path(&mut index, &db, None)?;
        assert!(store::by_ref(&index, &section)?.is_none());
        check(&index, &db, false)
    }

    /// Legacy reads stay in General on cache hits and while a projection is pending.
    /// Batch show keeps its uncached pinned read and refuses a guessed work note ID.
    #[tokio::test]
    async fn legacy_space_scope_survives_page_cache_hit() -> Result<()> {
        use serde_json::{Value, json};

        let temp = tempfile::tempdir()?;
        let mut entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let target = Arc::clone(&entry.target);
        let workspace = &target.workspace;
        let uid = rustix::process::geteuid().as_raw();
        let redactor = Redactor::with_key(None)?;
        let limits = notes::Limits::default();
        let context = notes::write::Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        let author = notes::Author::cli(uid);
        let notes_path = notes::path_for(&workspace.db);
        let mut notes_conn = notes::open_writable(&notes_path)?;
        let execute = |conn: &mut rusqlite::Connection, method, arguments| -> Result<Value> {
            let response = json!(notes::spaces_v1::execute_with_access(
                conn, &context, &author, true, method, arguments,
            ));
            ensure!(response["ok"] == true, "{response}");
            Ok(response["data"].clone())
        };
        let caps = execute(
            &mut notes_conn,
            "memory_v1_capabilities",
            json!({"workspace":"demo"}),
        )?;
        let work = execute(
            &mut notes_conn,
            "memory_v1_space_create",
            json!({
                "workspace":"demo","store_id":caps["store_id"],
                "kind":"work","client_key":"work","name":"Work",
                "idempotency_key":"30000000-0000-4000-8000-000000000001"
            }),
        )?;
        let add = |conn: &mut rusqlite::Connection,
                   title: &str,
                   space_id: &Value,
                   suffix: u8|
         -> Result<String> {
            let response = execute(
                conn,
                "memory_v1_note_add_batch",
                json!({
                    "workspace":"demo","store_id":caps["store_id"],"space_id":space_id,
                    "idempotency_key":format!("30000000-0000-4000-8000-{suffix:012}"),
                    "items":[{"key":"1","note":{
                        "category":"fact","title":title,"body":format!("cacheproof {title}")
                    }}]
                }),
            )?;
            Ok(response["items"][0]["note_id"]
                .as_str()
                .context("missing note ID")?
                .into())
        };
        let general_id = add(
            &mut notes_conn,
            "GeneralCacheMarker",
            &caps["general_space_id"],
            2,
        )?;
        let work_id = add(&mut notes_conn, "WorkCacheMarker", &work["space_id"], 3)?;
        let (embedding, _) = target.context(false)?;
        build::build(
            workspace,
            &redactor,
            &embedding.provider,
            None,
            &[],
            build::Options {
                preserve_vectors: false,
                progress: None,
                notes: &limits,
            },
        )?;

        let pages = Arc::new(ResponseCache::default());
        let vectors = Arc::new(SharedVectors::default());
        let state = Arc::clone(&entry.state);
        let mut workers = JoinSet::new();
        Arc::get_mut(&mut entry)
            .context("fixture unexpectedly shared")?
            .readers = std::array::from_fn(|_| {
            let (send, mut recv) = mpsc::channel(8);
            let target = Arc::clone(&target);
            let state = Arc::clone(&state);
            let pages = Arc::clone(&pages);
            let vectors = Arc::clone(&vectors);
            workers.spawn_blocking(move || {
                read_worker(
                    &target,
                    &mut recv,
                    &state,
                    &pages,
                    &vectors,
                    READ_IDLE_TIMEOUT,
                )
            });
            send
        });
        let served = Served::default();
        served.insert(entry);
        let policy = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let read = async |method: &str, arguments: &Value| {
            let wire = json!({
                "version":VERSION,"method":method,"selection":{"workspace":"demo"},"arguments":arguments
            });
            raw_exchange(&policy, &served, &wire.to_string()).await
        };
        let page = |response: Response| -> Result<Page> {
            ensure!(response.error.is_none(), "{:?}", response.error);
            Ok(response.result.context("missing evidence page")?.page)
        };
        const CACHE_MARKER: &str = "\n[cache fixture]";
        let mark_cached = |cold: &Page, count: usize| -> Result<()> {
            let (generation, key) = {
                let state = pages
                    .0
                    .read()
                    .map_err(|_| anyhow::anyhow!("cache fixture poisoned"))?;
                assert_eq!(state.entries.len(), count, "cold page was not retained");
                state.entries.back().context("missing cold cache entry")?.0
            };
            // Mark only the stored response, so a warm render cannot masquerade as a hit.
            let mut marked = pages
                .get(generation, key)
                .context("missing cold cache entry")?;
            assert_eq!(marked.text, cold.text);
            marked.text.push_str(CACHE_MARKER);
            pages.clear();
            pages.put(generation, key, &marked);
            Ok(())
        };
        let query = json!({"query":"cacheproof"});
        for (method, arguments, positive) in [
            (
                "pack",
                json!({"refs":[general_id],"query":"cacheproof"}),
                "GeneralCacheMarker",
            ),
            // Trace renders graph refs, not note bodies.
            (
                "trace",
                json!({"reference":general_id}),
                general_id.as_str(),
            ),
            ("search", query.clone(), "GeneralCacheMarker"),
        ] {
            pages.clear();
            let cold = page(read(method, &arguments).await?)?;
            assert!(cold.text.contains(positive), "{method}: {}", cold.text);
            assert!(!cold.text.contains("WorkCacheMarker") && !cold.text.contains(&work_id));
            mark_cached(&cold, 1)?;
            let warm = page(read(method, &arguments).await?)?;
            assert_eq!(
                warm.text.strip_suffix(CACHE_MARKER),
                Some(cold.text.as_str()),
                "{method}"
            );
            assert!(!warm.text.contains("WorkCacheMarker") && !warm.text.contains(&work_id));
        }

        let found = |page: &Page, position: usize| {
            page.data
                .as_ref()
                .and_then(|data| data["items"][position]["found"].as_bool())
        };
        let refs = json!({"refs":[general_id,work_id]});
        for _ in 0..2 {
            let shown = page(read("show_batch", &refs).await?)?;
            assert!(shown.text.contains("GeneralCacheMarker"));
            assert!(!shown.text.contains("WorkCacheMarker"));
            assert_eq!(found(&shown, 0), Some(true));
            assert_eq!(found(&shown, 1), Some(false));
        }
        let hidden_pack = read("pack", &json!({"refs":[work_id],"query":"cacheproof"})).await?;
        assert_eq!(hidden_pack.error.as_deref(), Some("invalid_references"));
        let hidden_trace = read("trace", &json!({"reference":work_id})).await?;
        assert_eq!(hidden_trace.error.as_deref(), Some("invalid_reference"));

        let fresh_general = add(
            &mut notes_conn,
            "FreshGeneralMarker",
            &caps["general_space_id"],
            4,
        )?;
        let fresh_work = add(&mut notes_conn, "FreshWorkMarker", &work["space_id"], 5)?;
        let assert_fresh_scope = |page: &Page| {
            assert!(page.text.contains("FreshGeneralMarker"), "{}", page.text);
            for private in ["WorkCacheMarker", "FreshWorkMarker", &work_id, &fresh_work] {
                assert!(!page.text.contains(private), "{}", page.text);
            }
        };
        let indexed = store::readable(&workspace.db)?;
        assert!(store::by_ref(&indexed, &fresh_general)?.is_none());
        assert!(store::by_ref(&indexed, &fresh_work)?.is_none());
        let generation = |index: &rusqlite::Connection| -> Result<String> {
            store::meta(index, "generation")?.context("missing index generation")
        };
        let old_generation = generation(&indexed)?;
        drop(indexed);
        let cache_len = || -> Result<usize> {
            Ok(pages
                .0
                .read()
                .map_err(|_| anyhow::anyhow!("cache fixture poisoned"))?
                .entries
                .len())
        };
        assert_eq!(cache_len()?, 1, "expected the marked pre-write search page");
        for _ in 0..2 {
            let fresh = page(read("search", &query).await?)?;
            assert_fresh_scope(&fresh);
            assert!(!fresh.text.contains(CACHE_MARKER));
            assert_eq!(cache_len()?, 1, "fresh search populated the page cache");
        }

        // Hold the notes writer slot while the real projector publishes the index. The
        // new generation is visible to the resident before the projector can mark notes.
        let mut projection_index = store::writable(&workspace.db)?;
        let projection_notes = notes::open_writable(&notes_path)?;
        projection_notes.busy_timeout(Duration::from_secs(10))?;
        let stamp = notes::read::stamp(&notes_conn)?;
        let lock = notes::write::begin(&mut notes_conn)?;
        let projection = tokio::task::spawn_blocking(move || {
            notes::project::fast_path(&mut projection_index, &projection_notes, None)
        });
        let between = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let index = store::readable(&workspace.db)?;
                if generation(&index)? != old_generation {
                    assert!(store::by_ref(&index, &fresh_general)?.is_some());
                    assert!(store::by_ref(&index, &fresh_work)?.is_none());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                !projection.is_finished(),
                "projector already marked the notes"
            );
            let in_flight = page(read("search", &query).await?)?;
            assert_fresh_scope(&in_flight);
            assert_eq!(cache_len()?, 1, "search cached the unmarked generation");
            Ok::<_, anyhow::Error>(())
        })
        .await;
        drop(lock);
        assert_eq!(projection.await??.projected, 1);
        between.context("projection did not reach the mark boundary")??;
        assert_eq!(notes::read::stamp(&notes_conn)?, stamp);

        let projected = page(read("search", &query).await?)?;
        assert_fresh_scope(&projected);
        assert!(!projected.text.contains(CACHE_MARKER));
        mark_cached(&projected, 2)?;
        let cached = page(read("search", &query).await?)?;
        assert_fresh_scope(&cached);
        assert_eq!(
            cached.text.strip_suffix(CACHE_MARKER),
            Some(projected.text.as_str())
        );

        // Complete publication and marking after this reader pins the old index.
        // Its notes snapshot must still supply the new note and hide the forgotten one.
        let crossed = add(
            &mut notes_conn,
            "CrossedProjectionMarker",
            &caps["general_space_id"],
            6,
        )?;
        let forgotten = notes::parse_ref(&general_id).context("invalid fixture note ID")?;
        let forget = notes::write::begin(&mut notes_conn)?;
        notes::write::forget(&forget, &context, &author, forgotten, "fixture forget")?;
        forget.commit()?;
        let index = store::readable(&workspace.db)?;
        let mut pinned_notes = notes::open_readable(&notes_path)?;
        let mut projection_index = store::writable(&workspace.db)?;
        let projection_notes = notes::open_writable(&notes_path)?;
        let crossed_page = read_snapshot(
            &index,
            &mut pinned_notes,
            &notes_path,
            true,
            |tx, note_view, _| {
                let report =
                    notes::project::fast_path(&mut projection_index, &projection_notes, None)?;
                assert_eq!(report.projected, 1);
                assert!(store::by_ref(&projection_index, &crossed)?.is_some());
                assert!(store::by_ref(tx, &crossed)?.is_none());
                assert!(store::by_ref(&projection_index, &general_id)?.is_none());
                assert!(store::by_ref(tx, &general_id)?.is_some());
                render(
                    &target,
                    tx,
                    &redactor,
                    ReadInputs {
                        client: None,
                        cache: None,
                        vectors: None,
                        blobs: &mut crate::SourceCache::default(),
                        notes: note_view,
                    },
                    &mut None,
                    Request {
                        version: VERSION,
                        selection: Selection {
                            workspace: Some("demo".into()),
                            cwd: None,
                        },
                        client: None,
                        cursor: None,
                        method: Method::Search(serde_json::from_value(query.clone())?),
                    },
                    ("fixture", None),
                )
            },
        )?;
        assert!(
            crossed_page.text.contains("CrossedProjectionMarker"),
            "{}",
            crossed_page.text
        );
        assert!(
            !crossed_page.text.contains("GeneralCacheMarker"),
            "{}",
            crossed_page.text
        );
        assert_fresh_scope(&crossed_page);

        drop(served);
        while let Some(worker) = workers.join_next().await {
            worker?;
        }
        Ok(())
    }

    /// The socket verifies publication authority on fresh requests and receipt replay.
    /// An admitted delegate can publish unverified content and withdraw it.
    #[tokio::test]
    async fn spaces_v1_publication_owner_and_replay() -> Result<()> {
        use serde_json::{Value, json};

        let uid = rustix::process::geteuid().as_raw();
        let owner = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let delegated = Ingress {
            owner: if uid == 42 { 43 } else { 42 },
            allowed_uids: BTreeSet::from([uid]),
            checkpoint_owner: Some(uid),
            check_uid: Some(uid),
        };
        let temp = tempfile::tempdir()?;
        let served = Served::default();
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let notes_path = notes::path_for(&entry.target.workspace.db);
        served.insert(entry);
        let call =
            async |policy: &Ingress, operation: &str, mut arguments: Value| -> Result<Value> {
                arguments["workspace"] = json!("demo");
                let wire = json!({
                    "version":VERSION, "method":"spaces_v1", "selection":{"workspace":"demo"},
                    "arguments":{"operation":format!("memory_v1_{operation}"),"arguments":arguments}
                });
                let response = raw_exchange(policy, &served, &wire.to_string()).await?;
                ensure!(response.error.is_none(), "{:?}", response.error);
                response
                    .result
                    .context("missing result")?
                    .page
                    .data
                    .context("missing data")
            };
        let caps = call(&owner, "capabilities", json!({})).await?;
        assert_eq!(
            caps["data"]["methods"]
                .as_array()
                .context("missing catalog")?
                .len(),
            12
        );
        let store_id = &caps["data"]["store_id"];
        let general = &caps["data"]["general_space_id"];
        let work = call(
            &owner,
            "space_create",
            json!({
                "store_id":store_id,"client_key":"draft","kind":"work","name":"Draft",
                "idempotency_key":"50000000-0000-4000-8000-000000000001"
            }),
        )
        .await?;
        assert_eq!(work["ok"], true, "{work}");
        let work_id = &work["data"]["space_id"];
        let draft = call(&delegated, "note_add_batch", json!({
            "store_id":store_id,"space_id":work_id,
            "idempotency_key":"50000000-0000-4000-8000-000000000002",
            "items":[{"key":"1","note":{"category":"fact","title":"Private draft","body":"Source evidence."}}]
        })).await?;
        assert_eq!(draft["ok"], true, "{draft}");
        let source = &draft["data"]["items"][0];
        let mut publish = json!({
            "store_id":store_id,"source":{"space_id":work_id,"note_id":source["note_id"],
                                         "expect_revision":source["revision"]},
            "target_space_id":general,"content":{"category":"fact","title":"Verified finding","body":"Explicit finding."},
            "verified":true,"idempotency_key":"50000000-0000-4000-8000-000000000003"
        });
        for field in [
            "store_id",
            "source",
            "target_space_id",
            "content",
            "idempotency_key",
        ] {
            let mut invalid = publish.clone();
            invalid
                .as_object_mut()
                .context("missing arguments")?
                .remove(field);
            let refused = call(&owner, "note_publish", invalid).await?;
            assert_eq!(
                refused["error"]["code"], "invalid_arguments",
                "omitted {field}: {refused}"
            );
        }
        for (field, value) in [
            ("verified", json!(null)),
            ("owner", json!(true)),
            ("on_duplicate", json!("return_existing")),
            ("target_note_id", json!("note-2")),
            (
                "source",
                json!({"space_id":work_id,"note_id":source["note_id"]}),
            ),
        ] {
            let mut invalid = publish.clone();
            invalid[field] = value;
            let refused = call(&owner, "note_publish", invalid).await?;
            assert_eq!(
                refused["error"]["code"], "invalid_arguments",
                "{field}: {refused}"
            );
        }
        let denied = call(&delegated, "note_publish", publish.clone()).await?;
        assert_eq!(
            denied,
            agent_memory_mcp::spaces_v1::failure("forbidden", false)
        );
        let counts = notes::open_readable(&notes_path)?.context("missing notes store")?;
        assert_eq!(
            counts.query_row(
                "SELECT (SELECT count(*) FROM notes), (SELECT count(*) FROM note_write_receipts)",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?,
            (1, 2)
        );
        let verified = call(&owner, "note_publish", publish.clone()).await?;
        assert_eq!(verified["ok"], true, "{verified}");
        assert_eq!(verified["replayed"], false);
        let denied = call(&delegated, "note_publish", publish.clone()).await?;
        assert_eq!(
            denied,
            agent_memory_mcp::spaces_v1::failure("forbidden", false)
        );
        let replayed = call(&owner, "note_publish", publish.clone()).await?;
        assert_eq!(replayed["replayed"], true, "{replayed}");
        assert_eq!(replayed["data"], verified["data"]);

        publish
            .as_object_mut()
            .context("missing arguments")?
            .remove("verified");
        publish["idempotency_key"] = json!("50000000-0000-4000-8000-000000000004");
        publish["content"]["title"] = json!("Unverified finding");
        let published = call(&delegated, "note_publish", publish.clone()).await?;
        assert_eq!(published["ok"], true, "{published}");
        assert_eq!(
            published["data"]["published_from"],
            json!([{
                "space_id":work_id,"note_id":source["note_id"],"revision":source["revision"]
            }])
        );
        publish["verified"] = json!(false);
        let replayed_default = call(&delegated, "note_publish", publish).await?;
        assert_eq!(replayed_default["replayed"], true, "{replayed_default}");
        assert_eq!(replayed_default["data"], published["data"]);

        let get =
            json!({"store_id":store_id,"space_id":general,"note_id":published["data"]["note_id"]});
        let implicit = call(&delegated, "note_get", get.clone()).await?;
        assert_eq!(implicit["data"]["current_state"], "unverified");
        assert_eq!(
            implicit["data"]["published_from"],
            json!([{"outside_selection":true}])
        );
        let mut explicit = get.clone();
        explicit["source_spaces"] = json!([work_id]);
        let visible = call(&delegated, "note_get", explicit).await?;
        let edge = &visible["data"]["published_from"][0];
        assert_eq!(edge["space_id"], *work_id);
        assert_eq!(edge["note_id"], source["note_id"]);
        assert_eq!(edge["target_revision"], published["data"]["revision"]);
        assert_eq!(edge["needs_recheck"], false);
        let mut withdraw = get;
        withdraw["idempotency_key"] = json!("50000000-0000-4000-8000-000000000005");
        let unpinned = call(&delegated, "note_withdraw", withdraw.clone()).await?;
        assert_eq!(unpinned["error"]["code"], "invalid_arguments", "{unpinned}");
        withdraw["expect_revision"] = published["data"]["revision"].clone();
        let withdrawn = call(&delegated, "note_withdraw", withdraw.clone()).await?;
        assert_eq!(
            withdrawn["data"]["current_state"], "withdrawn",
            "{withdrawn}"
        );
        let replayed = call(&delegated, "note_withdraw", withdraw).await?;
        assert_eq!(replayed["replayed"], true);
        assert_eq!(replayed["data"], withdrawn["data"]);
        Ok(())
    }

    /// Only the socket owner manages spaces. Fresh and reused writer connections
    /// return the same explicitly selected markers, and legacy reads stay in general.
    #[tokio::test]
    async fn spaces_v1_owner_and_scoped_reads() -> Result<()> {
        use serde_json::{Value, json};

        let uid = rustix::process::geteuid().as_raw();
        let other_uid = if uid == 42 { 43 } else { 42 };
        let owner = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let delegated = Ingress {
            owner: other_uid,
            allowed_uids: BTreeSet::from([uid]),
            checkpoint_owner: Some(uid),
            check_uid: Some(uid),
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("demo");
        let served = Served::default();
        served.insert(listed_entry(&root, "demo")?);
        let call = async |served: &Served,
                          policy: &Ingress,
                          operation: &str,
                          mut arguments: Value|
               -> Result<Value> {
            arguments["workspace"] = json!("demo");
            let wire = json!({
                "version":VERSION, "method":"spaces_v1", "selection":{"workspace":"demo"},
                "arguments":{"operation":format!("memory_v1_{operation}"),"arguments":arguments}
            });
            let response = raw_exchange(policy, served, &wire.to_string()).await?;
            ensure!(response.error.is_none(), "{:?}", response.error);
            response
                .result
                .context("missing result")?
                .page
                .data
                .context("missing data")
        };
        let success = |mut reply: Value| -> Result<Value> {
            ensure!(reply["ok"] == true, "{reply}");
            Ok(reply["data"].take())
        };
        let caps = success(call(&served, &owner, "capabilities", json!({})).await?)?;
        assert_eq!(caps["can_manage_spaces"], true);
        assert_eq!(caps["limits"]["max_open_spaces"], 1024);
        assert_eq!(caps["open_spaces_remaining"], 1024);
        let peer_caps = success(call(&served, &delegated, "capabilities", json!({})).await?)?;
        assert_eq!(peer_caps["can_manage_spaces"], false);
        assert_eq!(peer_caps["methods"], caps["methods"]);
        let forged = call(
            &served,
            &delegated,
            "capabilities",
            json!({"can_manage_spaces":true,"uid":other_uid}),
        )
        .await?;
        assert_eq!(forged["error"]["code"], "invalid_arguments");
        let store_id = &caps["store_id"];
        let general = &caps["general_space_id"];
        let create = |key: &str, kind: &str, sequence: u32| {
            json!({
                "store_id":store_id,"client_key":key,"kind":kind,"name":key,
                "idempotency_key":format!("00000000-0000-4000-8000-{sequence:012}")
            })
        };
        let first = create("first", "work", 1);
        let denied = call(&served, &delegated, "space_create", first.clone()).await?;
        assert_eq!(denied["error"]["code"], "forbidden");
        let a = success(call(&served, &owner, "space_create", first.clone()).await?)?;
        let b = success(
            call(
                &served,
                &owner,
                "space_create",
                create("second", "durable", 2),
            )
            .await?,
        )?;
        let a_id = &a["space_id"];
        let b_id = &b["space_id"];

        let catalog = success(
            call(
                &served,
                &delegated,
                "space_list",
                json!({
                    "store_id":store_id,"client_key":"first"
                }),
            )
            .await?,
        )?;
        assert_eq!(catalog["items"], json!([a]));
        for (index, (space, marker)) in [
            (general, "GeneralMarker"),
            (a_id, "FirstMarker"),
            (b_id, "SecondMarker"),
        ]
        .into_iter()
        .enumerate()
        {
            let item = json!({
                "store_id":store_id,"space_id":space,
                "idempotency_key":format!("10000000-0000-4000-8000-{index:012}"),
                "items":[{"key":"1","note":{"category":"fact","title":marker,"body":format!("sharedtoken {marker}")}}]
            });
            success(call(&served, &delegated, "note_add_batch", item).await?)?;
        }

        // Recreate the target to drop its cached notes connection before the first read.
        let cold = Served::default();
        cold.insert(listed_entry(&root, "demo")?);
        let mut first_note = Value::Null;
        for operation in ["note_list", "search", "brief"] {
            let args = |spaces| {
                let mut args = json!({"store_id":store_id,"spaces":spaces});
                if operation == "search" {
                    args["query"] = json!("sharedtoken");
                }
                args
            };
            for _ in 0..2 {
                let result =
                    success(call(&cold, &delegated, operation, args(json!([a_id]))).await?)?;
                let sections = result["sections"].as_array().context("missing sections")?;
                assert_eq!(sections.len(), 1);
                assert_eq!(sections[0]["space_id"], *a_id);
                assert_eq!(sections[0]["items"][0]["title"], "FirstMarker");
                let text = result.to_string();
                assert!(!text.contains("SecondMarker") && !text.contains("GeneralMarker"));
                if operation == "search" {
                    assert_eq!(sections[0]["mode"], "lexical");
                    assert_eq!(sections[0]["lag"], "current");
                }
                first_note = sections[0]["items"][0]["note_id"].clone();
            }
            let both =
                success(call(&cold, &delegated, operation, args(json!([b_id, a_id]))).await?)?;
            assert_eq!(both["sections"][0]["space_id"], *b_id);
            assert_eq!(both["sections"][0]["items"][0]["title"], "SecondMarker");
            assert_eq!(both["sections"][1]["space_id"], *a_id);
            let invalid = call(
                &cold,
                &delegated,
                operation,
                args(json!([a_id, "sp_00000000000000000000000000000000"])),
            )
            .await?;
            assert_eq!(invalid["error"]["code"], "invalid_selection");
            assert!(invalid.get("data").is_none());
        }
        let wrong_note = call(
            &cold,
            &delegated,
            "note_get",
            json!({
                "store_id":store_id,"space_id":b_id,"note_id":first_note
            }),
        )
        .await?;
        assert_eq!(wrong_note["error"]["code"], "not_found");

        let legacy = raw_exchange(
            &delegated,
            &cold,
            r#"{"version":1,"method":"note_list","selection":{"workspace":"demo"},"arguments":{}}"#,
        )
        .await?
        .result
        .context("missing legacy list")?
        .page
        .text;
        assert!(legacy.contains("GeneralMarker"));
        assert!(!legacy.contains("FirstMarker") && !legacy.contains("SecondMarker"));
        let legacy_write = json!({
            "version":VERSION,"method":"note_update","selection":{"workspace":"demo"},
            "arguments":{"id":first_note,"title":"Escaped legacy update"}
        });
        let response = raw_exchange(&delegated, &cold, &legacy_write.to_string()).await?;
        let rejected = response
            .result
            .context("missing legacy refusal")?
            .page
            .data
            .context("missing legacy error")?;
        assert_eq!(rejected["error"]["code"], "note_not_found");

        let extra = json!({
            "store_id":store_id,"space_id":a_id,
            "idempotency_key":"10000000-0000-4000-8000-000000000010",
            "items":[{"key":"1","note":{"category":"fact","title":"LaterMarker","body":"One more note."}}]
        });
        success(call(&cold, &delegated, "note_add_batch", extra).await?)?;
        let mut selection = json!({"store_id":store_id,"spaces":[b_id,a_id],"limit_per_space":1});
        let initial = success(call(&cold, &delegated, "note_list", selection.clone()).await?)?;
        let page = &initial["sections"][1];
        assert_eq!(page["space_id"], *a_id);
        assert!(page["next_cursor"].is_string());
        selection["cursor"] = page["next_cursor"].clone();
        selection["space_id"] = a_id.clone();
        let continued = success(call(&cold, &delegated, "note_list", selection.clone()).await?)?;
        let sections = continued["sections"]
            .as_array()
            .context("missing continuation section")?;
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["space_id"], *a_id);
        assert_ne!(
            sections[0]["items"][0]["note_id"],
            page["items"][0]["note_id"]
        );
        assert!(sections[0]["next_cursor"].is_null());
        selection["spaces"] = json!([a_id, b_id]);
        let stale_selection = call(&cold, &delegated, "note_list", selection).await?;
        assert_eq!(stale_selection["error"]["code"], "invalid_arguments");
        assert!(stale_selection.get("data").is_none());
        let insufficient_budget = call(
            &cold,
            &delegated,
            "brief",
            json!({
                "store_id":store_id,"spaces":[a_id,b_id],"budget_bytes":1024
            }),
        )
        .await?;
        assert_eq!(insufficient_budget["error"]["code"], "invalid_arguments");

        let close = json!({
            "store_id":store_id,"space_id":a_id,"expect_revision":1,
            "idempotency_key":"20000000-0000-4000-8000-000000000001"
        });
        let denied = call(&cold, &delegated, "space_close", close.clone()).await?;
        assert_eq!(denied["error"]["code"], "forbidden");
        let closed = success(call(&cold, &owner, "space_close", close).await?)?;
        assert_eq!(closed["state"], "closed");
        let replay = call(&cold, &owner, "space_create", first).await?;
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["data"]["state"], "open");
        let resolved =
            success(call(&cold, &owner, "space_create", create("first", "work", 3)).await?)?;
        assert_eq!(resolved, closed);

        let mut point = json!({"store_id":store_id,"space_id":a_id,"note_id":first_note});
        let denied = call(&cold, &delegated, "note_get", point.clone()).await?;
        assert_eq!(denied["error"]["code"], "space_closed");
        point["include_closed"] = true.into();
        let note = success(call(&cold, &delegated, "note_get", point).await?)?;
        assert_eq!(note["title"], "FirstMarker");
        assert_eq!(note["revision"], 1);
        assert_eq!(note["space_id"], *a_id);
        Ok(())
    }

    /// Startup admits private pristine notes stores left by a failed first open.
    /// Capabilities subsequently initializes and binds both stores through the resident.
    #[tokio::test]
    async fn spaces_v1_startup_recovers_pristine_notes() -> Result<()> {
        use clap::Parser;
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let entries = [
            listed_entry(&root.join("empty"), "empty")?,
            listed_entry(&root.join("rolled-back"), "rolled-back")?,
        ];
        let settings = config::ResidentSettings {
            workspaces: entries
                .iter()
                .map(|entry| entry.target.workspace.root.clone())
                .collect(),
            ..Default::default()
        };
        let mut lengths = Vec::new();
        for entry in &entries {
            let workspace = &entry.target.workspace;
            let path = notes::path_for(&workspace.db);
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            if workspace.name == "rolled-back" {
                let mut db = rusqlite::Connection::open(&path)?;
                // Materialize a SQLite header before simulating a rolled-back migration.
                db.execute_batch("PRAGMA user_version=1; PRAGMA user_version=0;")?;
                let tx = db.transaction()?;
                tx.execute_batch(
                    "CREATE TABLE note_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     PRAGMA application_id=123;
                     PRAGMA user_version=1;",
                )?;
                tx.rollback()?;
                assert_eq!(
                    db.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))?,
                    0
                );
                assert_eq!(
                    db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                    0
                );
                assert_eq!(
                    db.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row
                        .get::<_, i64>(0))?,
                    0
                );
            }
            lengths.push(path.metadata()?.len());
        }
        assert_eq!(lengths[0], 0);
        assert!(lengths[1] > 0);
        let cli = Cli::try_parse_from(["agent-memory", "serve"])?;
        let loaded = targets(&cli, &settings, &[])?;
        assert_eq!(
            loaded
                .iter()
                .map(|entry| entry.workspace.name.as_str())
                .collect::<Vec<_>>(),
            ["empty", "rolled-back"]
        );

        let served = Served::default();
        for (entry, length) in entries.into_iter().zip(lengths) {
            assert_eq!(
                notes::path_for(&entry.target.workspace.db)
                    .metadata()?
                    .len(),
                length
            );
            served.insert(entry);
        }
        let policy = Ingress {
            owner: rustix::process::geteuid().as_raw(),
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        for workspace in ["empty", "rolled-back"] {
            let wire = json!({
                "version":VERSION, "method":"spaces_v1", "selection":{"workspace":workspace},
                "arguments":{"operation":"memory_v1_capabilities", "arguments":{"workspace":workspace}}
            });
            let response = raw_exchange(&policy, &served, &wire.to_string()).await?;
            assert!(response.error.is_none());
            let data = response
                .result
                .context("missing result")?
                .page
                .data
                .context("missing data")?;
            assert_eq!(data["ok"], true, "{data}");
            assert!(
                data["data"]["store_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("db_"))
            );
        }
        Ok(())
    }

    /// A retained bound store refuses registration under a different label before
    /// writing the replacement config. Startup also skips a manually relabeled
    /// workspace while continuing to serve unrelated and unbound workspaces.
    #[tokio::test]
    async fn spaces_v1_retained_notes_workspace_binding() -> Result<()> {
        use clap::Parser;
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let project_root = root.join("project");
        let healthy_root = root.join("healthy");
        let original = listed_entry(&project_root, "original")?;
        let healthy = listed_entry(&healthy_root, "healthy")?;
        let workspace = &original.target.workspace;
        let path = notes::path_for(&workspace.db);
        {
            let redactor = Redactor::with_key(None)?;
            let limits = notes::Limits::default();
            let mut store = notes::open_writable(&path)?;
            let response = notes::spaces_v1::execute(
                &mut store,
                &notes::write::Context {
                    redactor: &redactor,
                    index: None,
                    limits: &limits,
                    now: notes::now_ms(),
                    workspace: &workspace.name,
                    batch: None,
                },
                &notes::Author {
                    kind: "session".into(),
                    ..notes::Author::default()
                },
                "memory_v1_capabilities",
                json!({"workspace":"original"}),
            );
            ensure!(response.ok(), "{response:?}");
        }
        // An existing unbound store is accepted under the workspace's configured name.
        drop(notes::open_writable(&notes::path_for(
            &healthy.target.workspace.db,
        ))?);
        let settings = config::ResidentSettings {
            register_roots: vec![root.clone()],
            workspaces: vec![project_root.clone(), healthy_root.clone()],
            ..config::ResidentSettings::default()
        };
        let cli = Cli::try_parse_from(["agent-memory", "serve"])?;
        assert_eq!(targets(&cli, &settings, &[])?.len(), 2);
        let owner_cli = |root: &Path, command: &[&str]| {
            Cli::try_parse_from(
                [
                    std::ffi::OsStr::new("agent-memory"),
                    std::ffi::OsStr::new("--root"),
                    root.as_os_str(),
                ]
                .into_iter()
                .chain(command.iter().map(std::ffi::OsStr::new)),
            )
        };
        for root in [&project_root, &healthy_root] {
            for command in [&["notes", "list"][..], &["brief"][..]] {
                crate::run(owner_cli(root, command)?, &mut Vec::new())?;
            }
        }

        let data = project_root.join(config::DIR);
        remove_state(&data, false)?;
        assert!(path.exists());
        let uid = rustix::process::geteuid().as_raw();
        let registrar = Registrar {
            settings: settings.clone(),
            service_config: None,
            owner: uid,
            registry: Some(Registry::new(root.join("registry"), uid)),
            records: tokio::sync::Mutex::new(Vec::new()),
            statics: BTreeSet::new(),
            install: mpsc::channel(1).0,
        };
        let err = registrar
            .register(
                Peer {
                    uid,
                    gid: rustix::process::getegid().as_raw(),
                    pid: None,
                },
                RegisterArgs {
                    root: project_root.clone(),
                    name: Some("renamed".into()),
                    embeddings: Some(false),
                },
                &Served::default(),
            )
            .await
            .err()
            .context("renamed registration was accepted")?;
        assert!(
            matches!(
                err.downcast_ref::<ResidentError>(),
                Some(ResidentError::NotesWorkspaceMismatch)
            ),
            "{err:#}"
        );
        assert!(!data.join(WORKSPACE_CONFIG).exists());
        registration::verify_notes_workspace(&path, "original")?;

        listed_entry(&project_root, "renamed")?;
        for command in [
            &["notes", "list"][..],
            &["notes", "undo", "j-1"][..],
            &["brief"][..],
        ] {
            let error = crate::run(owner_cli(&project_root, command)?, &mut Vec::new())
                .err()
                .context("owner-local command accepted a mismatched notes store")?;
            assert!(
                matches!(
                    error.downcast_ref::<ResidentError>(),
                    Some(ResidentError::NotesWorkspaceMismatch)
                ),
                "{error:#}"
            );
        }
        let loaded = targets(&cli, &settings, &[])?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].workspace.name, "healthy");
        let records = [project_root, healthy_root].map(|root| Registration {
            root,
            uid,
            registered_at: 0,
        });
        let loaded = registered_targets(&settings, None, &records, &[]);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].workspace.name, "healthy");
        Ok(())
    }

    /// `brief_read` answers exactly what `brief` does, for a workspace and for an overview
    /// above it, and refuses a notes store of an older schema without changing any file. The
    /// entry's index readers never run, so the route cannot reach `status` or any other
    /// index read. `locate` names the workspace and member on that older store, again without
    /// changing any file.
    #[tokio::test]
    async fn brief_read_matches_brief_and_refuses_upgrades_without_writing() -> Result<()> {
        use serde_json::json;

        let policy = Ingress {
            owner: rustix::process::geteuid().as_raw(),
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("demo");
        let served = Served::default();
        served.insert(listed_entry(&root, "demo")?);
        for title in ["Seed fact", "Second fact"] {
            let wire = json!({"version":1,"method":"note_add","selection":{"workspace":"demo"},
                "arguments":{"category":"fact","title":title,"body":"General note."}});
            let seeded = raw_exchange(&policy, &served, &wire.to_string()).await?;
            ensure!(seeded.error.is_none(), "{:?}", seeded.error);
        }
        // Close the seeding writer, so that only the reads below open the store.
        let entry = served.snapshot()[0].clone();
        drop(served.remove(&entry.target.workspace.root));
        let path = notes::path_for(&entry.target.workspace.db);
        drop(entry);
        served.insert(listed_entry(&root, "demo")?);

        let ask = |method: &str, selection: &serde_json::Value, arguments: &serde_json::Value| {
            let wire = json!({"version":1,"method":method,"selection":selection,
                "arguments":arguments})
            .to_string();
            let served = &served;
            let policy = &policy;
            async move { raw_exchange(policy, served, &wire).await }
        };
        let selections = [
            json!({"workspace":"demo"}),
            json!({"cwd":root}),
            json!({"cwd":temp.path()}),
        ];
        let arguments = [json!({}), json!({"counts":true}), json!({"budget":420})];
        for selection in &selections {
            for args in &arguments {
                let brief = ask("brief", selection, args).await?;
                let read = ask("brief_read", selection, args).await?;
                ensure!(
                    brief.error.is_none(),
                    "{selection} {args}: {:?}",
                    brief.error
                );
                let page = brief.result.as_ref().context("brief page")?;
                ensure!(!page.page.text.is_empty(), "{selection} {args}");
                assert_eq!(
                    serde_json::to_value(&read)?,
                    serde_json::to_value(&brief)?,
                    "{selection} {args}"
                );
            }
        }
        let overview = ask("brief_read", &selections[2], &arguments[0]).await?;
        let data = overview.result.and_then(|result| result.page.data);
        assert_eq!(data.context("overview data")?["overview"], true);

        // Claim an older schema. A write-free read must refuse it rather than migrate it.
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=5;")?;
        drop(conn);
        let state = path.parent().context("notes directory")?.to_path_buf();
        let files = || -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
            let mut files = Vec::new();
            for entry in fs::read_dir(&state)? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    files.push((entry.file_name(), fs::read(entry.path())?));
                }
            }
            files.sort();
            Ok(files)
        };
        let before = files()?;
        for selection in &selections {
            for args in &arguments {
                let read = ask("brief_read", selection, args).await?;
                assert!(read.result.is_none(), "{selection} {args}");
                assert_eq!(
                    read.error.as_deref(),
                    Some("notes_upgrade_required"),
                    "{selection} {args}"
                );
                assert_eq!(files()?, before, "{selection} {args}");
            }
        }
        for selection in &selections[..2] {
            let located = ask("locate", selection, &json!(null)).await?;
            let data = located.result.and_then(|result| result.page.data);
            assert_eq!(
                data.context("locate data")?["workspace"],
                "demo",
                "{selection}"
            );
        }
        // Above every served workspace nothing is selected.
        let above = ask("locate", &selections[2], &json!(null)).await?;
        assert_eq!(above.error.as_deref(), Some("invalid_cwd"));
        assert_eq!(files()?, before);
        Ok(())
    }

    /// A failed `brief_read` maps the resident's upgrade refusal and an old resident's
    /// closed connection to write-free refusals, and keeps other safe errors.
    #[tokio::test]
    async fn write_free_brief_failures_name_the_refusal() -> Result<()> {
        use crate::brief::WriteFreeRefusal;

        let refusal = |error| {
            write_free_failure(error)
                .downcast_ref::<WriteFreeRefusal>()
                .copied()
        };
        assert_eq!(
            refusal(ResidentError::NotesUpgrade.into()),
            Some(WriteFreeRefusal::NotesUpgrade)
        );
        let kept = write_free_failure(ResidentError::Unauthorized.into());
        assert!(matches!(
            kept.downcast_ref::<ResidentError>(),
            Some(ResidentError::Unauthorized)
        ));

        // A resident that predates `brief_read` cannot parse it and closes without a reply.
        let temp = tempfile::tempdir()?;
        let socket = temp.path().join("s");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let old = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let frame = agent_memory_mcp::read_frame(&mut stream).await?;
            anyhow::Ok(serde_json::from_slice::<serde_json::Value>(&frame)?)
        });
        let request = Request {
            version: VERSION,
            selection: Selection {
                workspace: None,
                cwd: Some(temp.path().to_path_buf()),
            },
            client: None,
            cursor: None,
            method: Method::BriefRead(agent_memory_mcp::BriefArgs::default()),
        };
        let uid = rustix::process::geteuid().as_raw();
        let Err(ExchangeError::Failed(error)) =
            agent_memory_mcp::exchange(&socket, uid, &request).await
        else {
            bail!("an old resident answered");
        };
        assert_eq!(refusal(error), Some(WriteFreeRefusal::Resident));
        assert_eq!(old.await??["method"], "brief_read");
        Ok(())
    }

    /// A served entry for a freshly initialized workspace whose workers never run: enough
    /// for methods answered from the served list itself.
    fn listed_entry(root: &Path, name: &str) -> Result<Arc<Resident>> {
        test_entry(root, name, None)
    }

    /// Create a synthetic served workspace with an optional explicit service file.
    fn test_entry(
        root: &Path,
        name: &str,
        service_config: Option<PathBuf>,
    ) -> Result<Arc<Resident>> {
        fs::create_dir_all(root)?;
        config::init(
            Some(root),
            None,
            config::InitOptions {
                name: Some(name),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let target = Arc::new(Target::new(
            config::discover(Some(root), None, None)?,
            &config::ResidentSettings::default(),
            service_config,
        ));
        let state = Arc::new(WorkspaceState::new(&target));
        Ok(Arc::new(Resident {
            target,
            readers: std::array::from_fn(|_| mpsc::channel(1).0),
            next_reader: AtomicUsize::new(0),
            refresh: mpsc::channel(1).0,
            project: mpsc::channel(1).0,
            notes: Arc::default(),
            state,
            retired: Arc::new(AtomicBool::new(false)),
            stopped: Mutex::new(None),
        }))
    }

    /// The page is a compact Markdown list whose names match `data.workspaces` exactly.
    #[test]
    fn workspace_list_page_shape() {
        let page = workspace_list_page(vec!["alpha".into(), "zeta".into()]);
        assert_eq!(page.text, "Workspaces · 2\n- alpha\n- zeta");
        assert!(page.cursor.is_none());
        assert_eq!(
            page.data,
            Some(serde_json::json!({"workspaces": ["alpha", "zeta"]}))
        );
    }

    fn page(text: usize, data: Option<serde_json::Value>) -> Page {
        Page {
            text: "t".repeat(text),
            cursor: None,
            data,
        }
    }

    fn retained(cache: &ResponseCache) -> (Vec<[u8; 32]>, usize) {
        let pages = cache.0.read().ok();
        let keys = pages
            .iter()
            .flat_map(|pages| pages.entries.iter().map(|(key, _, _)| key.1))
            .collect();
        (keys, pages.map_or(0, |pages| pages.bytes))
    }

    /// A page larger than the whole budget is not retained and evicts nothing.
    #[test]
    fn oversized_page_is_not_retained() {
        let cache = ResponseCache::default();
        let (generation, key) = ([7; 32], [1; 32]);
        cache.put(generation, key, &page(4, None));
        let huge = serde_json::json!({"rows": ["x".repeat(RESPONSE_BYTES)]});
        cache.put(generation, [2; 32], &page(RESPONSE_BYTES + 1, None));
        cache.put(generation, [3; 32], &page(1, Some(huge)));
        assert_eq!(retained(&cache), (vec![key], 4));
        assert!(cache.get(generation, [3; 32]).is_none());
        assert!(cache.get(generation, [2; 32]).is_none());
        assert_eq!(
            cache.get(generation, key).map(|page| page.text.len()),
            Some(4)
        );
    }

    /// Structured data counts toward the budget: the oldest pages leave first, the
    /// page count limit still holds, and clearing releases the byte count.
    #[test]
    fn response_bytes_bound_retention() {
        let cache = ResponseCache::default();
        let generation = [7; 32];
        let data = serde_json::json!({"rows": ["x".repeat(1_000)]});
        cache.put(generation, [1; 32], &page(10, Some(data.clone())));
        cache.put(generation, [2; 32], &page(10, Some(data)));
        let (keys, bytes) = retained(&cache);
        assert_eq!(keys, [[1; 32], [2; 32]]);
        assert!(bytes > 2 * 1_010, "data is not counted: {bytes}");

        let heavy = page(RESPONSE_BYTES / 2, None);
        cache.put(generation, [3; 32], &heavy);
        cache.put(generation, [4; 32], &heavy);
        // The two data pages no longer fit beside the two heavy pages.
        assert_eq!(
            retained(&cache),
            (vec![[3; 32], [4; 32]], 2 * (RESPONSE_BYTES / 2))
        );

        let unit = RESPONSE_BYTES / RESPONSE_ENTRIES;
        for at in 5..=u8::MAX {
            cache.put(generation, [at; 32], &page(unit, None));
        }
        let (keys, bytes) = retained(&cache);
        // The count limit is not reached; the byte budget released both heavy pages.
        assert_eq!(keys.len(), 251);
        assert_eq!(keys.first(), Some(&[5; 32]));
        assert_eq!(keys.last(), Some(&[u8::MAX; 32]));
        assert_eq!(bytes, 251 * unit);

        // Tiny pages exhaust the count limit long before the byte budget.
        for at in 0..=u8::MAX {
            cache.put([8; 32], [at; 32], &page(1, None));
        }
        let (keys, bytes) = retained(&cache);
        assert_eq!(keys.len(), RESPONSE_ENTRIES);
        assert_eq!(keys.first(), Some(&[0u8; 32]));
        assert_eq!(bytes, RESPONSE_ENTRIES);

        cache.clear();
        assert_eq!(retained(&cache), (vec![], 0));
    }

    /// The exact v1 Hub request the delegated Hub UID and the service UID send.
    const WORKSPACE_LIST: &str = r#"{"version":1,"method":"workspace_list","selection":{}}"#;

    /// A caller the resident does not let list workspaces is told how to select one and
    /// learns no name.
    #[test]
    fn refused_listing_names_no_workspace() {
        let text = super::unserved_text(None, Err("this account may not list them".into()));
        assert!(
            text.contains("Add `--workspace NAME`")
                && text.contains("this account may not list them")
                && !text.contains("with one of"),
            "{text}"
        );
    }

    /// Only the service UID and the delegated Hub UID may list workspaces; any other admitted
    /// reader, a delegate for another UID and a revoked delegate are refused.
    #[tokio::test]
    async fn workspace_list_needs_owner_or_delegate() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let other = if uid == 42 { 43 } else { 42 };
        let served = Served::default();
        let cases = [
            // A reader: allowed to connect, not the owner, not delegated.
            (other, BTreeSet::from([other, uid]), None, false),
            // Delegating another UID does not admit this reader.
            (
                other,
                BTreeSet::from([other, uid]),
                Some(other.wrapping_add(7)),
                false,
            ),
            // A delegate removed from allowed_uids is not admitted at all.
            (other, BTreeSet::from([other]), Some(uid), false),
            // The delegated Hub UID.
            (other, BTreeSet::from([other, uid]), Some(uid), true),
            // The service UID.
            (uid, BTreeSet::new(), None, true),
        ];
        for (owner, allowed_uids, check_uid, admitted) in cases {
            let policy = Ingress {
                owner,
                allowed_uids,
                check_uid,
                checkpoint_owner: None,
            };
            assert_eq!(policy.may_list_workspaces(uid), admitted);
            let response = raw_exchange(&policy, &served, WORKSPACE_LIST).await?;
            if admitted {
                assert!(response.error.is_none(), "{:?}", response.error);
                let page = response.result.context("page")?.page;
                assert_eq!(page.text, "Workspaces · 0");
                assert_eq!(page.data, Some(serde_json::json!({"workspaces": []})));
            } else {
                assert_eq!(response.error.as_deref(), Some("unauthorized"));
                assert!(response.result.is_none());
            }
        }
        Ok(())
    }

    /// The list holds sorted, deduplicated names of every served entry, including one
    /// registered after start, and never a root, cwd or index path; the selection is ignored
    /// and a continuation refused.
    #[tokio::test]
    async fn workspace_list_names_served_workspaces_only() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let owner = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let temp = tempfile::tempdir()?;
        let served = Served::default();
        served.insert(listed_entry(&temp.path().join("zeta-root"), "zeta")?);
        served.insert(listed_entry(&temp.path().join("alpha-root"), "alpha")?);
        // A second root under an existing name is listed once.
        served.insert(listed_entry(&temp.path().join("alpha-copy"), "alpha")?);
        let names = |response: Response| -> Result<serde_json::Value> {
            ensure!(response.error.is_none(), "{:?}", response.error);
            let page = response.result.context("page")?.page;
            ensure!(page.cursor.is_none());
            let data = page.data.context("data")?;
            ensure!(
                data.as_object().map(serde_json::Map::len) == Some(1),
                "{data}"
            );
            let listed: Vec<String> = serde_json::from_value(data["workspaces"].clone())?;
            // The text lists the same names as the data, one per line.
            ensure!(
                page.text == workspace_list_page(listed.clone()).text,
                "{}",
                page.text
            );
            Ok(serde_json::json!(listed))
        };
        assert_eq!(
            names(raw_exchange(&owner, &served, WORKSPACE_LIST).await?)?,
            serde_json::json!(["alpha", "zeta"])
        );

        // A runtime registration (`agent-memory init` through the registrar) inserts into
        // the same served list, so the next call names it.
        served.insert(listed_entry(&temp.path().join("mid-root"), "mid")?);
        let selected = format!(
            r#"{{"version":1,"method":"workspace_list","selection":{{"workspace":"absent","cwd":{}}}}}"#,
            serde_json::to_string(temp.path())?
        );
        let response = raw_exchange(&owner, &served, &selected).await?;
        let wire = serde_json::to_string(&response)?;
        let root = temp.path().to_str().context("utf-8 temp path")?;
        assert!(!wire.contains(root), "{wire}");
        assert!(!wire.contains(".agent-memory"), "{wire}");
        assert_eq!(
            names(response)?,
            serde_json::json!(["alpha", "mid", "zeta"])
        );

        // Unregistering removes the name again.
        assert!(
            served
                .remove(&served.snapshot()[0].target.workspace.root)
                .is_some()
        );
        assert_eq!(
            names(raw_exchange(&owner, &served, WORKSPACE_LIST).await?)?,
            serde_json::json!(["alpha", "mid"])
        );

        let continued = raw_exchange(
            &owner,
            &served,
            r#"{"version":1,"method":"workspace_list","selection":{},"cursor":"o1"}"#,
        )
        .await?;
        assert_eq!(continued.error.as_deref(), Some("invalid_cursor"));
        Ok(())
    }

    /// Settings are scoped to one exact served name and require an explicit service
    /// config, even when the caller belongs to the service owner.
    #[tokio::test]
    async fn workspace_settings_require_admin_and_named_workspace() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let other = if uid == 42 { 43 } else { 42 };
        let temp = tempfile::tempdir()?;
        let served = Served::default();
        served.insert(listed_entry(&temp.path().join("alpha"), "alpha")?);
        let named = r#"{"version":1,"method":"workspace_settings","selection":{"workspace":"alpha"},"arguments":{"action":"get"}}"#;
        let cases = [
            (other, BTreeSet::from([uid]), None, "unauthorized"),
            (other, BTreeSet::from([uid]), Some(other), "unauthorized"),
            (other, BTreeSet::new(), Some(uid), "unauthorized"),
            (
                other,
                BTreeSet::from([uid]),
                Some(uid),
                "settings_unavailable",
            ),
            (uid, BTreeSet::new(), None, "settings_unavailable"),
        ];
        for (owner, allowed_uids, check_uid, code) in cases {
            let policy = Ingress {
                owner,
                allowed_uids,
                check_uid,
                checkpoint_owner: None,
            };
            let response = raw_exchange(&policy, &served, named).await?;
            assert_eq!(response.error.as_deref(), Some(code));
            assert!(response.result.is_none());
        }

        let policy = Ingress {
            owner: uid,
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        for (selection, cursor, code) in [
            (serde_json::json!({}), None, "invalid_settings"),
            (
                serde_json::json!({"workspace": ""}),
                None,
                "invalid_settings",
            ),
            (
                serde_json::json!({"workspace": "alpha", "cwd": temp.path()}),
                None,
                "invalid_settings",
            ),
            (
                serde_json::json!({"workspace": "alpha"}),
                Some("o1"),
                "invalid_settings",
            ),
            (
                serde_json::json!({"workspace": "Alpha"}),
                None,
                "invalid_workspace",
            ),
        ] {
            let request = serde_json::json!({
                "version": VERSION,
                "method": "workspace_settings",
                "selection": selection,
                "cursor": cursor,
                "arguments": {"action": "get"},
            });
            let response = raw_exchange(&policy, &served, &request.to_string()).await?;
            assert_eq!(response.error.as_deref(), Some(code));
            assert!(response.result.is_none());
        }
        served.insert(listed_entry(&temp.path().join("alpha-copy"), "alpha")?);
        let duplicate = raw_exchange(&policy, &served, named).await?;
        assert_eq!(duplicate.error.as_deref(), Some("invalid_workspace"));
        assert!(duplicate.result.is_none());
        Ok(())
    }

    /// A delegate can read and save settings. A stale revision yields only its safe
    /// conflict code with no partial result.
    #[tokio::test]
    async fn workspace_settings_reports_conflict() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let policy = Ingress {
            owner: if uid == 42 { 43 } else { 42 },
            allowed_uids: BTreeSet::from([uid]),
            checkpoint_owner: None,
            check_uid: Some(uid),
        };
        let temp = tempfile::tempdir()?;
        let service = temp.path().join("service.toml");
        let state = serde_json::to_string(&temp.path().join("resident-state"))?;
        fs::write(&service, format!("[service]\nstate_dir = {state}\n"))?;
        let served = Served::default();
        let entry = test_entry(&temp.path().join("alpha"), "alpha", Some(service.clone()))?;
        served.insert(Arc::clone(&entry));
        let mut wire = serde_json::json!({
            "version": VERSION,
            "method": "workspace_settings",
            "selection": {"workspace": "alpha"},
            "arguments": {"action": "get"},
        });
        let initial = raw_exchange(&policy, &served, &wire.to_string()).await?;
        assert!(initial.error.is_none(), "{:?}", initial.error);
        let initial = initial
            .result
            .context("get page")?
            .page
            .data
            .context("get data")?;
        assert_eq!(initial["workspace"], "alpha");
        assert!(initial["revision"].is_string());
        wire["arguments"] = serde_json::json!({
            "action": "save",
            "revision": initial["revision"],
            "limits": {
                "adds_per_hour": 17,
                "mutations_per_hour": 60,
                "adds_per_day": 300,
                "max_live": 5000,
                "max_unverified": 300,
            },
        });
        let saved = raw_exchange(&policy, &served, &wire.to_string()).await?;
        assert!(saved.error.is_none(), "{:?}", saved.error);
        let saved = saved
            .result
            .context("save page")?
            .page
            .data
            .context("save data")?;
        assert_eq!(saved["effective"]["adds_per_hour"], 17);
        assert_ne!(saved["revision"], initial["revision"]);
        let runtime_limits = config::notes_limits(
            &entry.target.workspace,
            entry.target.service_config.as_deref(),
        )?;
        assert_eq!(runtime_limits.adds_per_hour, 17);

        let stale = raw_exchange(&policy, &served, &wire.to_string()).await?;
        assert_eq!(stale.error.as_deref(), Some("settings_conflict"));
        assert!(stale.result.is_none());

        wire["arguments"] = serde_json::json!({"action": "save"});
        let invalid = raw_exchange(&policy, &served, &wire.to_string()).await?;
        assert_eq!(invalid.error.as_deref(), Some("invalid_settings"));
        assert!(invalid.result.is_none());

        fs::remove_file(service)?;
        wire["arguments"] = serde_json::json!({"action": "get"});
        let unavailable = raw_exchange(&policy, &served, &wire.to_string()).await?;
        assert_eq!(unavailable.error.as_deref(), Some("settings_unavailable"));
        assert!(unavailable.result.is_none());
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

    /// A refresh reads the config as it is now and survives a worktree that vanished: removing
    /// the entry applies without a restart, and a still-listed one is skipped with a warning.
    #[cfg(feature = "source-git")]
    #[test]
    fn refresh_follows_config_and_survives_removed_worktrees() -> Result<()> {
        use std::process::Command;
        let git = |path: &std::path::Path, args: &[&str]| -> Result<()> {
            let status = Command::new("git")
                .current_dir(path)
                .args([
                    "-c",
                    "user.name=Memory Test",
                    "-c",
                    "user.email=m@example.test",
                ])
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            ensure!(status.success(), "git {args:?} failed");
            Ok(())
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let linked = temp.path().join("linked");
        fs::create_dir_all(&root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("README.md"), "# Base\nbasecontent")?;
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-q", "-m", "base"])?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        let linked_text = linked.to_str().context("path")?;
        git(&root, &["worktree", "add", "-q", "-b", "task", linked_text])?;
        fs::write(linked.join("extra.md"), "# Extra\nextracontent")?;
        git(&linked, &["add", "."])?;
        git(&linked, &["commit", "-q", "-m", "extra"])?;
        let options = config::InitOptions {
            name: Some("refreshing"),
            embeddings: Some(false),
            exclude: false,
        };
        let initial = config::init(Some(&root), None, options)?;
        let file = initial.config;
        let plain = fs::read_to_string(&file)?;
        let listed = plain.replace("path = \".\"", "path = \".\"\nworktrees = [\"../linked\"]");
        ensure!(listed != plain, "config did not list the worktree");
        fs::write(&file, &listed)?;
        let settings = config::ResidentSettings::default();
        let target = Target::new(config::discover(Some(&root), None, None)?, &settings, None);
        let progress = build::Progress::default();
        let report = |target: &Target| -> Result<serde_json::Value> {
            let conn = store::readable(&target.workspace.db)?;
            let json = store::meta(&conn, "last_build")?.context("no build")?;
            Ok(serde_json::from_str(&json)?)
        };
        refresh(&target, true, &progress)?;
        let first = report(&target)?;
        assert_eq!(
            first["revisions"]["refreshing"].as_array().map(Vec::len),
            Some(2),
            "{first}"
        );

        // The service still holds the old member list while the config no longer names the
        // worktree, which is now gone.
        fs::remove_dir_all(&linked)?;
        git(&root, &["worktree", "prune"])?;
        fs::write(&file, &plain)?;
        assert!(refresh(&target, false, &progress)?.is_some());
        let current = report(&target)?;
        assert_eq!(
            current["revisions"]["refreshing"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(current.get("warnings").is_none(), "{current}");

        // A config that still lists it is skipped with a warning naming the path.
        fs::write(&file, &listed)?;
        assert!(refresh(&target, false, &progress)?.is_some());
        let current = report(&target)?;
        let warnings = current["warnings"].as_array().context("warnings")?;
        assert_eq!(warnings.len(), 1, "{current}");
        let warning = warnings[0].as_str().unwrap_or_default();
        assert!(
            warning.contains("refreshing") && warning.contains("../linked"),
            "{warning}"
        );
        Ok(())
    }

    /// Run `init` the way both init paths do: the embedding choice comes from
    /// [`init_embeddings`] for the default state directory.
    fn init_with(root: &Path, explicit: Option<bool>) -> Result<config::Initialized> {
        config::init(
            Some(root),
            None,
            config::InitOptions {
                name: Some("synthetic"),
                embeddings: init_embeddings(&root.join(config::DIR), explicit),
                exclude: false,
            },
        )
    }

    /// An explicit choice always wins; otherwise only a missing config yields lexical.
    #[test]
    fn init_embeddings_defaults_only_new_workspaces_to_lexical() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join(config::DIR);
        assert_eq!(init_embeddings(&data, None), Some(false));
        assert_eq!(init_embeddings(&data, Some(true)), Some(true));
        fs::create_dir(&data)?;
        // State directory without a config (for example after `unregister --delete-index`
        // kept the notes) still counts as a new workspace.
        assert_eq!(init_embeddings(&data, None), Some(false));
        fs::write(data.join(WORKSPACE_CONFIG), "name = \"synthetic\"\n")?;
        assert_eq!(init_embeddings(&data, None), None);
        assert_eq!(init_embeddings(&data, Some(false)), Some(false));
        assert_eq!(init_embeddings(&data, Some(true)), Some(true));
        Ok(())
    }

    /// A new workspace records `embeddings = false`; an opt-in survives a repeated plain init.
    #[test]
    fn new_workspace_is_lexical_and_repeated_init_keeps_the_choice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("fresh");
        fs::create_dir(&root)?;
        let created = init_with(&root, None)?;
        assert!(created.created);
        assert_eq!(created.embeddings, Some(false));
        let text = fs::read_to_string(&created.config)?;
        assert!(text.contains("embeddings = false"), "{text}");
        assert!(!config::discover(Some(&root), None, None)?.embeddings);

        let again = init_with(&root, None)?;
        assert!(!again.created && !again.changed);
        assert_eq!(again.embeddings, Some(false));

        let opted = init_with(&root, Some(true))?;
        assert!(opted.changed);
        assert_eq!(opted.embeddings, Some(true));
        let kept = init_with(&root, None)?;
        assert!(!kept.changed);
        assert_eq!(kept.embeddings, Some(true));
        assert!(config::discover(Some(&root), None, None)?.embeddings);
        Ok(())
    }

    /// A config written before the lexical default (no `embeddings` key) is left untouched.
    #[test]
    fn repeated_init_preserves_a_config_without_a_recorded_choice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("legacy");
        fs::create_dir(&root)?;
        let legacy = config::init(
            Some(&root),
            None,
            config::InitOptions {
                name: Some("synthetic"),
                embeddings: None,
                exclude: false,
            },
        )?;
        assert_eq!(legacy.embeddings, None);
        let before = fs::read_to_string(&legacy.config)?;

        let again = init_with(&root, None)?;
        assert!(!again.created && !again.changed);
        assert_eq!(again.embeddings, None);
        assert_eq!(fs::read_to_string(&again.config)?, before);
        assert!(config::discover(Some(&root), None, None)?.embeddings);
        Ok(())
    }

    /// The opt-in hint appears only when the workspace itself records lexical.
    #[test]
    fn lexical_text_names_the_opt_in() {
        let plain = lexical_text(false);
        assert_eq!(
            plain,
            "Embeddings: off. Builds stay local (BM25 and graph only).\n"
        );
        let hinted = lexical_text(true);
        assert!(hinted.starts_with(&plain), "{hinted}");
        assert!(
            hinted.contains("`agent-memory init --embeddings on`"),
            "{hinted}"
        );
    }

    /// The socket handler routes `checkpoint_restore` as a checkpoint method: a caller that
    /// is not an Agent Run process gets an empty page and no store is created.
    #[tokio::test]
    async fn checkpoint_restore_is_empty_for_an_unmanaged_caller() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let entry = listed_entry(&temp.path().join("demo"), "demo")?;
        let store = entry
            .target
            .workspace
            .db
            .with_file_name(crate::checkpoint::STORE_FILES[0]);
        let served = Served::default();
        served.insert(entry);
        let policy = Ingress {
            owner: rustix::process::geteuid().as_raw(),
            allowed_uids: BTreeSet::new(),
            checkpoint_owner: None,
            check_uid: None,
        };
        let (mut client, server) = UnixStream::pair()?;
        let mut request = serde_json::to_vec(&Request {
            version: VERSION,
            selection: Selection {
                workspace: Some("demo".into()),
                cwd: None,
            },
            client: Some(agent_memory_mcp::PACKAGE_VERSION.into()),
            cursor: None,
            method: Method::CheckpointRestore,
        })?;
        request.push(b'\n');
        client.write_all(&request).await?;
        handle(server, &served, &policy, None).await?;
        let response: Response =
            serde_json::from_slice(&agent_memory_mcp::read_frame(&mut client).await?)?;
        assert_eq!(response.error, None);
        let page = response.result.context("missing page")?.page;
        assert!(page.text.is_empty());
        assert!(!store.exists());
        Ok(())
    }
}
