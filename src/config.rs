//! Project-local workspace discovery, private initialization, member detection, and dobi
//! defaults.

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::{
    collections::BTreeSet,
    env, fs,
    fs::DirBuilder,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

#[cfg(feature = "source-git")]
use agent_memory_core::classify::Classifier;
use agent_memory_core::{
    classify::FileRules,
    embedding::Provider,
    source::{DEFAULT_BASE, Repo},
    store::private_file,
};

#[cfg(feature = "source-git")]
#[path = "config/worktree_selection.rs"]
mod worktree_selection;

const FAMILY: &str = "/home/pluto/projects/agent-mcp";
const FAMILY_REPOS: &[&str] = &[
    "agent-bridge",
    "agent-hub",
    "agent-mcp-libs",
    "agent-mcp-template",
    "agent-pool",
    "agent-quota",
    "agent-run",
    "agent-stats",
    "agent-worktree",
];
/// Private per-project state directory name.
pub(crate) const DIR: &str = ".agent-memory";
const CONFIG: &str = "config.toml";
/// Direct children of a project root that never become members.
const SKIPPED_DIRS: &[(&str, &str)] = &[
    ("worktrees", "linked worktree directory"),
    ("tmp", "scratch directory"),
    ("temp", "scratch directory"),
    ("node_modules", "dependency directory"),
    ("vendor", "dependency directory"),
    ("target", "build output"),
    ("build", "build output"),
    ("dist", "build output"),
    ("venv", "virtual environment"),
    ("__pycache__", "build output"),
];

/// Agent Run state, verified-answer CLI, and additional allowed workdir prefixes for this workspace.
#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RunConfig {
    pub home: PathBuf,
    pub binary: PathBuf,
    pub enabled: bool,
    pub workdirs: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_socket: Option<PathBuf>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            home: "/home/agent-mcp/.agent-run".into(),
            binary: "/home/agent-mcp/.local/bin/agent-run".into(),
            enabled: false,
            workdirs: Vec::new(),
            broker_socket: None,
        }
    }
}

/// Workspace selection and trust settings for the Agent Pool observer.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PoolConfig {
    socket: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    pub ids: BTreeSet<String>,
    pub excluded_ids: BTreeSet<String>,
}

impl PoolConfig {
    fn is_empty(&self) -> bool {
        self.socket.is_none()
            && self.auto.is_none()
            && self.ids.is_empty()
            && self.excluded_ids.is_empty()
            && self.peer_uid.is_none()
    }
    #[cfg(feature = "source-pool")]
    pub(crate) fn endpoint(&self) -> &Path {
        self.socket
            .as_deref()
            .unwrap_or_else(|| Path::new("/run/agent-pool/observer.sock"))
    }
}

/// Active work branches: linked worktrees of members under `roots`, indexed as overlays of
/// their own committed changes.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BranchSettings {
    /// Discover linked worktrees; configured `worktrees` are indexed either way.
    pub enabled: bool,
    /// Directories, relative to the project root, whose linked worktrees are discovered.
    pub roots: Vec<PathBuf>,
    /// Most overlays per workspace, most recently committed first.
    pub max_overlays: usize,
    /// Most overlay files per workspace, summed over all overlays.
    pub max_files: usize,
    /// A discovered branch whose head commit is older than this many days is left out.
    pub idle_days: u32,
}

impl Default for BranchSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            roots: vec!["worktrees".into(), "../worktrees".into()],
            max_overlays: 8,
            max_files: 400,
            idle_days: 14,
        }
    }
}

impl BranchSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Keep configured root paths so selection can resolve their current locations.
    #[cfg(feature = "source-git")]
    fn selection_roots(&self, root: &Path) -> Vec<PathBuf> {
        if self.enabled {
            self.roots.iter().map(|path| root.join(path)).collect()
        } else {
            Vec::new()
        }
    }

    /// Discovery for the Git source with absolute, normalized roots.
    #[cfg(feature = "source-git")]
    fn discovery(&self, root: &Path) -> agent_memory_source_git::Discovery {
        agent_memory_source_git::Discovery {
            roots: self
                .selection_roots(root)
                .iter()
                .map(|path| normalized(path))
                .collect(),
            max_overlays: self.max_overlays,
            max_files: self.max_files,
            idle_days: self.idle_days,
        }
    }
}

/// The canonical path when it exists, else the path with `.` and `..` resolved lexically,
/// so a root compares with the absolute worktree paths Git records.
#[cfg(feature = "source-git")]
fn normalized(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Nonsecret settings stored under a single workspace root.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    name: String,
    #[serde(default)]
    repos: Vec<Repo>,
    #[serde(default)]
    docs_roots: Vec<PathBuf>,
    #[serde(default)]
    files: FileRules,
    #[serde(default)]
    run: RunConfig,
    #[serde(default, skip_serializing_if = "PoolConfig::is_empty")]
    pool: PoolConfig,
    #[serde(default = "commit_days")]
    commit_days: u32,
    #[serde(default)]
    excluded_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    excluded_runs_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "EmbeddingSettings::is_empty")]
    embedding: EmbeddingSettings,
    /// `false` keeps the workspace lexical (BM25 and graph) and never calls the provider.
    /// Omitted follows the service configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    embeddings: Option<bool>,
    /// Seconds between resident `git fetch` runs for this workspace; `0` disables them.
    /// Omitted follows `service.fetch_seconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetch_seconds: Option<u64>,
    /// Agent-notes limits and quotas overriding the service `[notes]` table key by key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes: Option<toml::Table>,
    /// Models and opt-ins of the agent jobs the resident starts. Absent: no job runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agents: Option<crate::agents::AgentsConfig>,
    /// Discovery and bounds of active work branches.
    #[serde(default, skip_serializing_if = "BranchSettings::is_default")]
    branches: BranchSettings,
}

/// The isolated sources and SQLite location for one project. The resident can
/// open multiple projects, each with a separate database and graph.
#[derive(Debug)]
pub(crate) struct Workspace {
    pub name: String,
    pub root: PathBuf,
    pub db: PathBuf,
    /// State directory observed at discovery, used to reject a replaced workspace.
    pub(crate) state_metadata: fs::Metadata,
    pub repos: Vec<Repo>,
    #[cfg(feature = "source-git")]
    pub docs_roots: Vec<PathBuf>,
    #[cfg(feature = "source-git")]
    pub classifier: Classifier,
    #[cfg(feature = "source-run")]
    pub run: RunConfig,
    pub pool: PoolConfig,
    #[cfg(feature = "source-git")]
    pub commit_days: u32,
    /// Discovery and bounds of active work branches, with absolute roots.
    #[cfg(feature = "source-git")]
    pub branches: agent_memory_source_git::Discovery,
    /// Configured roots before symlink resolution for live worktree selection.
    #[cfg(feature = "source-git")]
    branch_selection_roots: Vec<PathBuf>,
    excluded_run_ids: Vec<String>,
    excluded_runs_file: Option<PathBuf>,
    embedding: EmbeddingSettings,
    /// False when the workspace config opts out of embedding requests.
    pub embeddings: bool,
    /// Workspace override of the resident fetch interval; `Some(0)` disables fetching.
    pub fetch_seconds: Option<u64>,
    /// Workspace `[notes]` overrides, layered over the service table by [`notes_limits`].
    notes: Option<toml::Table>,
    /// `[agents]`: model chains and opt-ins of resident-started jobs.
    pub agents: Option<crate::agents::AgentsConfig>,
}

/// The workspace's `.agent-memory` belongs to another user, usually the memory service.
/// Read commands fall back to the resident; the others report it.
#[derive(Debug)]
pub(crate) struct PrivateState(pub PathBuf);

impl std::fmt::Display for PrivateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is private to another user, usually the memory service. `search`, `show`, \
             `trace`, `pack` and `status` read through the running service; this command needs \
             the index itself, so run it as the service user",
            self.0.display()
        )
    }
}

impl std::error::Error for PrivateState {}

/// Names listed in one hint before the rest are only counted.
const HINT_NAMES: usize = 12;

/// The candidate most like `name`: one containing the other, else a small edit distance.
/// Case is ignored. `None` when nothing is close enough to be a likely typo.
pub(crate) fn closest<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let name = name.to_lowercase();
    let limit = (name.chars().count() / 3).max(2);
    candidates
        .iter()
        .filter_map(|candidate| {
            let other = candidate.to_lowercase();
            let distance = edit_distance(&name, &other);
            let contained = name.len().min(other.len()) >= 3
                && (name.contains(&other) || other.contains(&name));
            (contained || distance <= limit).then_some((distance, *candidate))
        })
        .min()
        .map(|(_, candidate)| candidate)
}

/// Levenshtein distance in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let substituted = diagonal + usize::from(left != *right);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// A short comma-separated list of names, counting those left out.
pub(crate) fn name_list(names: &[&str]) -> String {
    let mut text = names[..names.len().min(HINT_NAMES)].join(", ");
    if names.len() > HINT_NAMES {
        text.push_str(&format!(" +{} more", names.len() - HINT_NAMES));
    }
    text
}

impl Workspace {
    /// Say that `name` is no member repository, suggest the closest member and list them.
    /// `None` for a member. Names only members of this workspace, never paths.
    pub(crate) fn unknown_repo(&self, name: &str) -> Option<String> {
        let members: Vec<&str> = self.repos.iter().map(|repo| repo.name.as_str()).collect();
        if members.contains(&name) {
            return None;
        }
        let shown = agent_memory_core::chunk::prefix(name, 128);
        let suggestion = closest(shown, &members)
            .map(|found| format!(" Did you mean `{found}`?"))
            .unwrap_or_default();
        let listed = if members.is_empty() {
            "It has no member repository.".to_owned()
        } else {
            format!("Repositories: {}.", name_list(&members))
        };
        Some(format!(
            "Unknown repository `{shown}` in workspace {}.{suggestion} {listed}",
            self.name
        ))
    }

    /// [`Workspace::unknown_repo`] for the first `repo@…` ref naming no member repository.
    pub(crate) fn unknown_ref_repo<'a>(
        &self,
        references: impl IntoIterator<Item = &'a str>,
    ) -> Option<String> {
        references.into_iter().find_map(|reference| {
            let (repo, rest) = reference.trim().split_once('@')?;
            (!rest.is_empty() && agent_memory_core::reference::valid_repo(repo))
                .then(|| self.unknown_repo(repo))?
        })
    }
}

/// Resolve settings from the nearest ancestor of the invocation directory or from an explicit state directory.
pub(crate) fn discover(
    start: Option<&Path>,
    index_dir: Option<&Path>,
    name: Option<&str>,
) -> Result<Workspace> {
    let start = absolute_dir(start)?;
    if let Some(index_dir) = index_dir {
        return load(&start, index_dir, name);
    }
    for root in start.ancestors() {
        let data = root.join(DIR);
        match data.join(CONFIG).symlink_metadata() {
            Ok(_) => return load(root, &data, name),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(PrivateState(data).into());
            }
            Err(error) => return Err(error).context("locate workspace configuration"),
        }
    }
    Err(NoWorkspace.into())
}

/// The root of the nearest workspace around `start`, found as by [`discover`] but without
/// reading its configuration, which may be private or written for another version.
pub(crate) fn nearest_root(start: &Path) -> Option<PathBuf> {
    start
        .canonicalize()
        .as_deref()
        .unwrap_or(start)
        .ancestors()
        .find(
            |root| match root.join(DIR).join(CONFIG).symlink_metadata() {
                Ok(_) => true,
                Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
            },
        )
        .map(Path::to_path_buf)
}

/// No directory from the start upward holds a workspace config.
#[derive(Debug)]
pub(crate) struct NoWorkspace;

impl std::fmt::Display for NoWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no {DIR}/{CONFIG} found; run agent-memory init")
    }
}

impl std::error::Error for NoWorkspace {}

/// The nearest workspace config has another name than `--workspace` asks for. Read
/// commands then ask the resident for the named one.
#[derive(Debug)]
pub(crate) struct NameMismatch;

impl std::fmt::Display for NameMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "workspace name does not match --workspace")
    }
}

impl std::error::Error for NameMismatch {}

/// Whether discovery found no workspace of the asked name around the directory, so that
/// only the resident may still serve it.
pub(crate) fn elsewhere(error: &anyhow::Error) -> bool {
    error.is::<NoWorkspace>() || error.is::<NameMismatch>()
}

/// Choices for creating or revisiting a workspace config.
#[derive(Clone, Copy, Default)]
pub(crate) struct InitOptions<'a> {
    /// Workspace name for a new config, or the name an existing config must have.
    pub name: Option<&'a str>,
    /// Record an explicit embedding choice; `None` keeps the current or service default.
    pub embeddings: Option<bool>,
    /// Add `/.agent-memory/` to the root's and members' Git `info/exclude` files. Only the
    /// checkout owner does this; the resident never edits project Git metadata.
    pub exclude: bool,
}

/// What `init` found, created or added, for the caller's report.
pub(crate) struct Initialized {
    /// The workspace config file.
    pub config: PathBuf,
    /// True when this call created the config.
    pub created: bool,
    /// Workspace name recorded in the config.
    pub name: String,
    /// Every configured member, with paths relative to the root.
    pub repos: Vec<Repo>,
    /// Names of members this call added to an existing config.
    pub added: Vec<String>,
    /// Root children that were considered and left out, with the reason.
    pub skipped: Vec<(String, String)>,
    /// The recorded embedding choice, if any.
    pub embeddings: Option<bool>,
    /// True when this call changed an existing config.
    pub changed: bool,
}

/// Create private workspace state and an untracked config, or revisit an existing one.
///
/// A new config lists detected members with their snapshot bases. Revisiting adds newly
/// detected member repositories (except for the curated family root) and applies an explicit
/// embedding choice; it never removes members. Tracked files are never modified.
pub(crate) fn init(
    root: Option<&Path>,
    index_dir: Option<&Path>,
    options: InitOptions<'_>,
) -> Result<Initialized> {
    let root = absolute_dir(root)?;
    let data = index_dir.map_or_else(|| root.join(DIR), Path::to_owned);
    let config = data.join(CONFIG);
    let managed_here = options.exclude && (index_dir.is_none() || data == root.join(DIR));
    let mut report = if config.exists() {
        revisit(&root, &data, options)?
    } else {
        let (settings, skipped) = defaults(&root, options.name, options.embeddings)?;
        private_dir(&data, true)?;
        let payload = toml::to_string_pretty(&settings)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&data)?;
        temporary.write_all(payload.as_bytes())?;
        temporary
            .persist_noclobber(&config)
            .map_err(|error| error.error)?;
        Initialized {
            config: config.clone(),
            created: true,
            name: settings.name,
            repos: settings.repos,
            added: Vec::new(),
            skipped,
            embeddings: settings.embeddings,
            changed: false,
        }
    };
    if managed_here {
        #[cfg(feature = "source-git")]
        agent_memory_source_git::ensure_git_exclusions(
            &root,
            report.repos.iter().map(|repo| root.join(&repo.path)),
        )?;
    }
    report.config = config;
    Ok(report)
}

/// Load an existing config, add newly detected members and apply an embedding choice.
fn revisit(root: &Path, data: &Path, options: InitOptions<'_>) -> Result<Initialized> {
    let workspace = load(root, data, options.name)?;
    let config = data.join(CONFIG);
    let mut settings: Settings = read_toml(&config)?;
    let mut table: toml::Table = read_toml(&config)?;
    let mut added = Vec::new();
    let mut skipped = Vec::new();
    if root != Path::new(FAMILY) {
        let detected = detect_members(root, &settings.name)?;
        skipped = detected.skipped;
        let mut names: BTreeSet<_> = settings.repos.iter().map(|r| r.name.clone()).collect();
        let configured: Vec<_> = workspace.repos.iter().map(|repo| &repo.path).collect();
        for mut repo in detected.repos {
            if configured.contains(&&root.join(&repo.path)) {
                continue;
            }
            repo.name = unique_name(&repo.name, &names);
            names.insert(repo.name.clone());
            added.push(repo.name.clone());
            let entry = toml::Value::try_from(&repo)?;
            let repos = table
                .entry("repos")
                .or_insert_with(|| toml::Value::Array(Vec::new()));
            repos
                .as_array_mut()
                .context("repos must be an array of tables")?
                .push(entry);
            settings.repos.push(repo);
        }
    }
    let mut changed = !added.is_empty();
    if let Some(choice) = options.embeddings
        && settings.embeddings != Some(choice)
    {
        table.insert("embeddings".into(), toml::Value::Boolean(choice));
        settings.embeddings = Some(choice);
        changed = true;
    }
    if changed {
        let payload = toml::to_string_pretty(&table)?;
        let mut temporary = tempfile::NamedTempFile::new_in(data)?;
        temporary.write_all(payload.as_bytes())?;
        temporary.persist(&config).map_err(|error| error.error)?;
        load(root, data, options.name)?;
    }
    Ok(Initialized {
        config,
        created: false,
        name: settings.name,
        repos: settings.repos,
        added,
        skipped,
        embeddings: settings.embeddings,
        changed,
    })
}

/// Locate the actual root without requiring it to be a Git checkout.
fn absolute_dir(start: Option<&Path>) -> Result<PathBuf> {
    let path = start.map_or_else(env::current_dir, |path| Ok(path.to_owned()))?;
    let path = path
        .canonicalize()
        .with_context(|| format!("resolve root {}", path.display()))?;
    ensure!(path.is_dir(), "workspace root is not a directory");
    Ok(path)
}

/// Read a single private workspace configuration and validate its local namespace.
fn load(root: &Path, data: &Path, name: Option<&str>) -> Result<Workspace> {
    let state_metadata = private_dir(data, false)?;
    let config = data.join(CONFIG);
    private_file(&config).context("open workspace config; run agent-memory init")?;
    let mut settings: Settings = read_toml(&config)?;
    settings.embedding.resolve_credential(data)?;
    validate_name(&settings.name)?;
    if let Some(name) = name {
        ensure!(settings.name == name, NameMismatch);
    }
    ensure!(settings.commit_days > 0, "commit_days must be positive");
    ensure!(
        settings.branches.idle_days > 0,
        "branches.idle_days must be positive"
    );
    let mut repos = BTreeSet::new();
    for repo in &mut settings.repos {
        validate_name(&repo.name)?;
        if let Some(base) = &repo.base {
            ensure!(
                agent_memory_core::reference::valid_base(base),
                "repository {} has an invalid base; use HEAD or REMOTE/BRANCH",
                repo.name
            );
        }
        ensure!(
            repos.insert(&repo.name),
            "duplicate repository name {}",
            repo.name
        );
        ensure!(
            inside_root(&repo.path),
            "member repositories must use paths relative to and inside the workspace root"
        );
        repo.path = root.join(&repo.path);
        for checkout in &mut repo.worktrees {
            *checkout = root.join(&checkout);
        }
    }
    for docs in &mut settings.docs_roots {
        ensure!(
            inside_root(docs),
            "docs roots must use paths relative to and inside the workspace root"
        );
        *docs = root.join(&docs);
    }
    settings.run.home = root.join(&settings.run.home);
    settings.run.binary = root.join(&settings.run.binary);
    for path in &mut settings.run.workdirs {
        *path = root.join(&path);
    }
    if let Some(socket) = &mut settings.run.broker_socket {
        *socket = root.join(&socket);
    }
    if let Some(socket) = &mut settings.pool.socket {
        *socket = root.join(&socket);
    }
    ensure!(
        settings
            .pool
            .ids
            .iter()
            .chain(&settings.pool.excluded_ids)
            .all(|id| agent_memory_core::archive::valid_id(id)),
        "invalid Pool archive ID"
    );
    if let Some(agents) = &settings.agents {
        agents.validate()?;
    }
    if let Some(file) = &settings.excluded_runs_file {
        ensure!(
            file.components().count() == 1 && inside_root(file),
            "excluded_runs_file must be a filename inside .agent-memory"
        );
    }
    Ok(Workspace {
        name: settings.name,
        root: root.to_owned(),
        db: data.join("index.sqlite"),
        state_metadata,
        repos: settings.repos,
        #[cfg(feature = "source-git")]
        docs_roots: settings.docs_roots,
        #[cfg(feature = "source-git")]
        classifier: Classifier::new(&settings.files)?,
        #[cfg(feature = "source-run")]
        run: settings.run,
        pool: settings.pool,
        #[cfg(feature = "source-git")]
        commit_days: settings.commit_days,
        #[cfg(feature = "source-git")]
        branches: settings.branches.discovery(root),
        #[cfg(feature = "source-git")]
        branch_selection_roots: settings.branches.selection_roots(root),
        excluded_run_ids: settings.excluded_run_ids,
        excluded_runs_file: settings.excluded_runs_file.map(|file| data.join(file)),
        embedding: settings.embedding,
        embeddings: settings.embeddings != Some(false),
        fetch_seconds: settings.fetch_seconds,
        notes: settings.notes,
        agents: settings.agents,
    })
}

impl Workspace {
    /// Match the deepest project root, member checkout, or current linked worktree.
    pub(crate) fn selection_depth(&self, cwd: &Path) -> Option<usize> {
        let canonical = cwd.canonicalize().ok();
        let cwd = canonical.as_deref().unwrap_or(cwd);
        let root_depth = self
            .root
            .canonicalize()
            .ok()
            .filter(|root| cwd.starts_with(root))
            .map(|root| root.components().count());
        root_depth.max(
            self.repo_match(cwd, canonical.is_some())
                .map(|(_, depth)| depth),
        )
    }

    /// Return the member with the deepest checkout or verified linked worktree containing `cwd`.
    pub(crate) fn repo_of(&self, cwd: &Path) -> Option<&str> {
        let canonical = cwd.canonicalize().ok();
        self.repo_match(canonical.as_deref().unwrap_or(cwd), canonical.is_some())
            .map(|(name, _)| name)
    }

    /// The member and overlay names of the linked worktree that contains `cwd`.
    pub(crate) fn linked_branch(&self, cwd: &Path) -> Option<(&str, Vec<String>)> {
        #[cfg(feature = "source-git")]
        {
            worktree_selection::linked_branch(self, &cwd.canonicalize().ok()?)
        }
        #[cfg(not(feature = "source-git"))]
        {
            let _ = cwd;
            None
        }
    }

    /// The topic branch of the member checkout or linked worktree that contains `cwd`,
    /// read only from verified Git records.
    pub(crate) fn topic_branch(&self, cwd: &Path) -> Option<String> {
        #[cfg(feature = "source-git")]
        {
            worktree_selection::topic_branch(self, &cwd.canonicalize().ok()?)
        }
        #[cfg(not(feature = "source-git"))]
        {
            let _ = cwd;
            None
        }
    }

    /// Match member paths, giving explicit checkouts priority at equal depth. Discovery
    /// requires an existing canonical caller path.
    fn repo_match(&self, cwd: &Path, _canonical: bool) -> Option<(&str, usize)> {
        let explicit = self
            .repos
            .iter()
            .flat_map(|repo| {
                std::iter::once(&repo.path)
                    .chain(&repo.worktrees)
                    .map(move |path| (repo.name.as_str(), path))
            })
            .filter_map(|(name, path)| Some((name, path.canonicalize().ok()?)))
            .filter(|(_, path)| cwd.starts_with(path))
            .map(|(name, path)| (name, path.components().count()))
            .max_by_key(|&(_, depth)| depth);
        #[cfg(feature = "source-git")]
        if _canonical {
            return worktree_selection::matching_member(self, cwd)
                .into_iter()
                .chain(explicit)
                .max_by_key(|&(_, depth)| depth);
        }
        explicit
    }

    /// Exclusions from configuration, independent of the notes store schema.
    pub(crate) fn configured_run_exclusions(&self) -> Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        add_ids(&mut ids, include_str!("../excluded-runs.txt"));
        for list in &self.excluded_run_ids {
            add_ids(&mut ids, list);
        }
        if let Some(path) = &self.excluded_runs_file {
            private_file(path)?;
            add_ids(&mut ids, &fs::read_to_string(path)?);
        }
        Ok(ids)
    }

    /// Combine the permanent provenance exclusions with this workspace's list and the Run
    /// executions of its vacuum batches.
    pub(crate) fn excluded_runs(&self) -> Result<BTreeSet<String>> {
        let mut ids = self.configured_run_exclusions()?;
        // Vacuum runs only tidy notes; their reports are housekeeping, not project memory.
        // Best effort: an unreadable notes store must not stop the build.
        let notes = agent_memory_core::notes::path_for(&self.db);
        match agent_memory_core::notes::open_readable(&notes).and_then(|conn| {
            conn.map(|conn| agent_memory_core::notes::vacuum::executions(&conn))
                .transpose()
        }) {
            Ok(executions) => ids.extend(executions.unwrap_or_default()),
            Err(error) => eprintln!("vacuum executions unavailable: {error:#}"),
        }
        Ok(ids)
    }
}

/// Accept a nonempty relative path that cannot leave its root through traversal.
fn inside_root(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| {
            matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

/// A configured or external name uses the same restricted alphabet as refs.
fn validate_name(name: &str) -> Result<()> {
    ensure!(
        agent_memory_core::reference::valid_repo(name),
        "invalid workspace, repository, or docs root name"
    );
    Ok(())
}

/// Repositories detected under a project root and the children left out.
pub(crate) struct Detected {
    /// Members with root-relative paths and detected bases. `origin/main` stays implicit.
    pub repos: Vec<Repo>,
    /// Considered children with the reason they are not members.
    pub skipped: Vec<(String, String)>,
}

/// Detect member repositories: the root itself when it is a Git repository, otherwise the
/// Git repositories directly under it. Hidden directories, symlinks, linked worktrees and
/// the scratch, dependency and build directories in [`SKIPPED_DIRS`] are left out. Each
/// member gets the base chosen by `agent_memory_source_git::detect_base`.
pub(crate) fn detect_members(root: &Path, name: &str) -> Result<Detected> {
    let mut detected = Detected {
        repos: Vec::new(),
        skipped: Vec::new(),
    };
    #[cfg(feature = "source-git")]
    {
        use agent_memory_source_git::{Checkout, checkout_kind, detect_base};
        let member = |detected: &mut Detected, name: String, path: PathBuf, label: String| {
            match detect_base(&root.join(&path)) {
                Ok(base) => detected.repos.push(Repo {
                    name,
                    path,
                    worktrees: Vec::new(),
                    base: (base != DEFAULT_BASE).then_some(base),
                }),
                Err(error) => detected.skipped.push((label, format!("{error:#}"))),
            }
        };
        if checkout_kind(root) == Checkout::Repository {
            member(&mut detected, name.to_owned(), ".".into(), ".".into());
            return Ok(detected);
        }
        let mut children: Vec<_> = fs::read_dir(root)
            .context("list project root")?
            .collect::<io::Result<_>>()?;
        children.sort_by_key(fs::DirEntry::file_name);
        let mut names = BTreeSet::new();
        for child in children {
            let Some(label) = child.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let kind = child.file_type()?;
            if label.starts_with('.') || !kind.is_dir() && !kind.is_symlink() {
                continue;
            }
            if kind.is_symlink() {
                if child.path().join(".git").exists() {
                    detected
                        .skipped
                        .push((label, "symbolic link, not followed".into()));
                }
                continue;
            }
            if let Some((_, reason)) = SKIPPED_DIRS
                .iter()
                .find(|(skip, _)| label.eq_ignore_ascii_case(skip))
            {
                detected.skipped.push((label, (*reason).into()));
                continue;
            }
            match checkout_kind(&child.path()) {
                Checkout::Repository => {
                    let name = unique_name(&repo_name(&label), &names);
                    names.insert(name.clone());
                    member(&mut detected, name, label.clone().into(), label);
                }
                Checkout::LinkedWorktree => detected
                    .skipped
                    .push((label, "linked worktree of another member".into())),
                Checkout::None => detected
                    .skipped
                    .push((label, "not a Git repository".into())),
            }
        }
    }
    #[cfg(not(feature = "source-git"))]
    let _ = (root, name);
    Ok(detected)
}

/// Map a directory name onto the restricted repository alphabet.
fn repo_name(label: &str) -> String {
    let name: String = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if agent_memory_core::reference::valid_repo(&name) {
        name
    } else {
        "repo".into()
    }
}

/// Suffix a repository name until it is unused.
fn unique_name(name: &str, taken: &BTreeSet<String>) -> String {
    let mut candidate = name.to_owned();
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{name}-{n}");
        n += 1;
    }
    candidate
}

/// Use the known family config on dobi, and detect member checkouts elsewhere.
fn defaults(
    root: &Path,
    name: Option<&str>,
    embeddings: Option<bool>,
) -> Result<(Settings, Vec<(String, String)>)> {
    let family = root == Path::new(FAMILY);
    let name = &default_name(root, name)?;
    let (repos, skipped) = if family {
        let repos = FAMILY_REPOS
            .iter()
            .copied()
            .chain(
                root.join("agent-memory/.git")
                    .exists()
                    .then_some("agent-memory"),
            )
            .map(|name| Repo {
                name: name.into(),
                path: name.into(),
                worktrees: Vec::new(),
                base: None,
            })
            .collect();
        (repos, Vec::new())
    } else {
        let detected = detect_members(root, name)?;
        (detected.repos, detected.skipped)
    };
    let run = RunConfig {
        enabled: family,
        broker_socket: family.then(|| "/run/agent-mcp/api.sock".into()),
        workdirs: if family {
            repos
                .iter()
                .map(|repo| Path::new("../worktrees").join(&repo.name))
                .collect()
        } else {
            Vec::new()
        },
        ..RunConfig::default()
    };
    let settings = Settings {
        name: name.into(),
        repos,
        docs_roots: Vec::new(),
        files: FileRules::default(),
        run,
        pool: PoolConfig::default(),
        commit_days: commit_days(),
        excluded_run_ids: Vec::new(),
        excluded_runs_file: None,
        embedding: EmbeddingSettings::default(),
        embeddings,
        fetch_seconds: None,
        notes: None,
        agents: None,
        branches: BranchSettings::default(),
    };
    Ok((settings, skipped))
}

/// The requested workspace name, or the root's directory name when it is a valid name.
pub(crate) fn default_name(root: &Path, name: Option<&str>) -> Result<String> {
    let basename = root
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or("workspace");
    let name = name.unwrap_or(if agent_memory_core::reference::valid_repo(basename) {
        basename
    } else {
        "workspace"
    });
    validate_name(name)?;
    Ok(name.to_owned())
}

/// Default commit horizon used by the prototype.
fn commit_days() -> u32 {
    60
}

/// Read one trimmed ID per nonblank, noncomment line.
fn add_ids(ids: &mut BTreeSet<String>, list: &str) {
    ids.extend(
        list.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned),
    );
}

/// Inspect the private project state directory, optionally creating it with mode 0700.
fn private_dir(path: &Path, create: bool) -> Result<fs::Metadata> {
    if create {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create private workspace state directory"),
        }
    }
    let meta = fs::symlink_metadata(path).context("open workspace state directory")?;
    ensure!(meta.is_dir(), "workspace state must be a real directory");
    #[cfg(unix)]
    ensure!(
        meta.permissions().mode() & 0o007 == 0,
        "workspace state directory must have private permissions"
    );
    Ok(meta)
}

/// Partial provider configuration, shared by service defaults and workspace overrides.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct EmbeddingSettings {
    base_url: Option<String>,
    model: Option<String>,
    dimensions: Option<usize>,
    api_key_file: Option<PathBuf>,
    api_key_env: Option<String>,
}

impl EmbeddingSettings {
    /// Omit unconfigured overrides when generating a project config.
    fn is_empty(&self) -> bool {
        self.base_url.is_none()
            && self.model.is_none()
            && self.dimensions.is_none()
            && self.api_key_file.is_none()
            && self.api_key_env.is_none()
    }

    /// Resolve file-relative credential references and validate exclusive forms.
    fn resolve_credential(&mut self, base: &Path) -> Result<()> {
        ensure!(
            self.api_key_file.is_none() || self.api_key_env.is_none(),
            "choose one of api_key_file and api_key_env per embedding section"
        );
        if let Some(file) = &mut self.api_key_file {
            *file = base.join(&file);
        }
        if let Some(name) = &self.api_key_env {
            ensure!(
                !name.is_empty()
                    && name.bytes().enumerate().all(|(index, ch)| ch == b'_'
                        || ch.is_ascii_alphabetic()
                        || (index > 0 && ch.is_ascii_digit())),
                "invalid api_key_env variable name"
            );
        }
        Ok(())
    }

    /// Interpret a configured reference independently of its source layer.
    fn credential(&self) -> Credential {
        if let Some(path) = &self.api_key_file {
            Credential::File(path.clone())
        } else if let Some(name) = &self.api_key_env {
            Credential::Env(name.to_owned())
        } else {
            Credential::None
        }
    }
}

/// Effective provider settings plus an external reference, never the secret value.
pub(crate) struct EmbeddingConfig {
    pub provider: Provider,
    credential: Credential,
}

enum Credential {
    None,
    File(PathBuf),
    Env(String),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ServiceConfig {
    embedding: EmbeddingSettings,
    service: ResidentSettings,
    notes: Option<toml::Table>,
}

/// Installed and scratch resident settings.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ResidentSettings {
    pub socket: Option<PathBuf>,
    pub socket_gid: Option<u32>,
    pub socket_mode: Option<u32>,
    pub socket_uid: Option<u32>,
    /// Root-managed configuration for the private consolidation writer socket.
    pub consolidation_writer_config: Option<PathBuf>,
    pub allowed_uids: BTreeSet<u32>,
    /// The one UID besides the service UID that may start the semantic duplicate check
    /// (`duplicate_check_start`), normally the Hub's operator. It must also be listed in
    /// `allowed_uids`. Absent: only the service UID may start it; readers never can.
    pub duplicate_check_uid: Option<u32>,
    /// Exclusive checkpoint assignment UID. A shared socket requires an explicit
    /// allowed owner distinct from the service that runs worker processes.
    pub checkpoint_owner_uid: Option<u32>,
    pub workspaces: Vec<PathBuf>,
    pub refresh_seconds: u64,
    /// Seconds between periodic `git fetch` runs of each member's base branch; `0` disables.
    pub fetch_seconds: u64,
    pub bm25: bool,
    /// Directories whose descendants allowed callers may register with `init`. Empty
    /// disables registration.
    pub register_roots: Vec<PathBuf>,
    /// Private resident state holding registrations. Defaults to `$STATE_DIRECTORY`, then
    /// `$XDG_STATE_HOME/agent-memory`, then `~/.local/state/agent-memory`.
    pub state_dir: Option<PathBuf>,
}

impl Default for ResidentSettings {
    fn default() -> Self {
        Self {
            socket: None,
            socket_gid: None,
            socket_mode: None,
            socket_uid: None,
            consolidation_writer_config: None,
            allowed_uids: BTreeSet::new(),
            duplicate_check_uid: None,
            checkpoint_owner_uid: None,
            workspaces: Vec::new(),
            refresh_seconds: 30,
            fetch_seconds: 300,
            bm25: false,
            register_roots: Vec::new(),
            state_dir: None,
        }
    }
}

impl ResidentSettings {
    /// Resolve socket file permissions for private or group ingress.
    pub(crate) fn socket_mode(&self) -> u32 {
        self.socket_mode.unwrap_or(if self.socket_gid.is_some() {
            0o660
        } else {
            0o600
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.refresh_seconds > 0, "refresh_seconds must be positive");
        ensure!(
            self.socket_gid != Some(u32::MAX)
                && self.socket_uid != Some(u32::MAX)
                && !self.allowed_uids.contains(&u32::MAX),
            "invalid resident socket UID or GID"
        );
        ensure!(
            matches!(self.socket_mode(), 0o600 | 0o660),
            "socket_mode must be 0o600 or 0o660"
        );
        ensure!(
            self.socket_gid.is_some()
                || (self.socket_mode() == 0o600 && self.allowed_uids.is_empty()),
            "shared socket permissions and allowed_uids require socket_gid"
        );
        ensure!(
            self.checkpoint_owner_uid.is_none_or(|uid| uid != u32::MAX
                && Some(uid) != self.socket_uid
                && self.allowed_uids.contains(&uid)),
            "service.checkpoint_owner_uid must be a distinct allowed UID"
        );
        ensure!(
            self.duplicate_check_uid
                .is_none_or(|uid| uid != u32::MAX && self.allowed_uids.contains(&uid)),
            "service.duplicate_check_uid must be one of service.allowed_uids"
        );
        ensure!(
            self.socket_gid.is_none()
                || !self.workspaces.is_empty()
                || !self.register_roots.is_empty(),
            "a shared resident requires service.workspaces or service.register_roots"
        );
        ensure!(
            self.register_roots
                .iter()
                .chain(&self.state_dir)
                .all(|path| path.is_absolute()
                    && !path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)),
            "register_roots and state_dir must be absolute paths without parent traversal"
        );
        Ok(())
    }

    /// The configured registration prefix that strictly contains a canonical root, if any.
    /// Prefixes are canonicalized too, so a symlinked prefix matches its real location and
    /// a root reached through a symlink is judged by where it really lives.
    pub(crate) fn registration_prefix(&self, root: &Path) -> Option<PathBuf> {
        self.register_roots
            .iter()
            .filter_map(|prefix| prefix.canonicalize().ok())
            .find(|prefix| root != prefix && root.starts_with(prefix))
    }

    /// Resolve the private resident state directory.
    pub(crate) fn state_dir(&self) -> Result<PathBuf> {
        if let Some(path) = &self.state_dir {
            return Ok(path.clone());
        }
        // systemd lists one path per StateDirectory= entry, separated by colons.
        if let Some(path) = env::var_os("STATE_DIRECTORY")
            .and_then(|value| env::split_paths(&value).next())
            .filter(|path| path.is_absolute())
        {
            return Ok(path);
        }
        let base = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
            .context("set service.state_dir; no state directory is known")?;
        Ok(base.join("agent-memory"))
    }
}

fn service_settings(path: Option<&Path>) -> Result<(ServiceConfig, PathBuf)> {
    let explicit = path
        .map(Path::to_owned)
        .or_else(|| env::var_os("AGENT_MEMORY_CONFIG").map(PathBuf::from));
    let file = explicit
        .clone()
        .unwrap_or_else(|| PathBuf::from("/etc/agent-memory/config.toml"));
    if explicit.is_none() && hermetic() {
        return Ok((ServiceConfig::default(), file));
    }
    let service = match read_toml(&file) {
        Ok(service) => service,
        Err(error)
            if explicit.is_none()
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            ServiceConfig::default()
        }
        Err(error) => return Err(error),
    };
    Ok((service, file))
}

/// Environment variable that isolates a process from the installed service: set to any
/// non-empty value, the system config `/etc/agent-memory/config.toml` is not read and the
/// default socket is an unreachable path. An explicit `--service-config`, `AGENT_MEMORY_CONFIG`
/// or `--socket` still applies. Tests and demos set it so they can never reach a real resident.
pub(crate) const HERMETIC: &str = "AGENT_MEMORY_HERMETIC";

/// Whether this process must not reach the installed service implicitly. Unit tests are
/// always hermetic.
pub(crate) fn hermetic() -> bool {
    cfg!(test) || env::var_os(HERMETIC).is_some_and(|value| !value.is_empty())
}

/// Resolve socket configuration identically for the server and both clients.
pub(crate) fn resident_settings(path: Option<&Path>) -> Result<ResidentSettings> {
    let (service, _) = service_settings(path)?;
    service.service.validate()?;
    Ok(service.service)
}

/// Resolve the layered TOML limits and apply the current resident override when an
/// explicit service config is supplied.
pub(crate) fn notes_limits(
    workspace: &Workspace,
    service_config: Option<&Path>,
) -> Result<agent_memory_core::notes::Limits> {
    let (mut limits, state_dir) = notes_limits_defaults(workspace, service_config)?;
    if let Some(state_dir) = state_dir {
        crate::limit_settings::apply(workspace, &state_dir, &mut limits)?;
    }
    Ok(limits)
}

/// Return the configured defaults and the explicit service's state directory. The
/// builtin, service and workspace limits layer in that order, rejecting unknown keys.
pub(crate) fn notes_limits_defaults(
    workspace: &Workspace,
    service_config: Option<&Path>,
) -> Result<(agent_memory_core::notes::Limits, Option<PathBuf>)> {
    let (service, _) = service_settings(service_config)?;
    let state_dir = if service_config.is_some() {
        service.service.validate()?;
        Some(service.service.state_dir()?)
    } else {
        None
    };
    let mut table = service.notes.unwrap_or_default();
    for (key, value) in workspace.notes.clone().unwrap_or_default() {
        // `[notes.vacuum]` layers key by key like the top-level limits.
        match (table.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(local)) => base.extend(local),
            (_, value) => {
                table.insert(key, value);
            }
        }
    }
    let limits = table.try_into().context("invalid [notes] settings")?;
    Ok((limits, state_dir))
}

impl EmbeddingConfig {
    /// Merge builtin defaults, the selected service file, and project overrides.
    pub(crate) fn resolve(workspace: &Workspace, service_config: Option<&Path>) -> Result<Self> {
        Self::layered(&workspace.embedding, service_config)
    }

    /// The provider a new workspace without overrides would use.
    pub(crate) fn service_default(service_config: Option<&Path>) -> Result<Self> {
        Self::layered(&EmbeddingSettings::default(), service_config)
    }

    fn layered(local: &EmbeddingSettings, service_config: Option<&Path>) -> Result<Self> {
        let (mut service, file) = service_settings(service_config)?;
        let global = &mut service.embedding;
        global.resolve_credential(file.parent().unwrap_or_else(|| Path::new(".")))?;
        let global_url = base_url(
            global
                .base_url
                .as_deref()
                .unwrap_or("https://api.openai.com/v1"),
        )?;
        let url = match &local.base_url {
            Some(url) => base_url(url)?,
            None => global_url.clone(),
        };
        let credential = match local.credential() {
            Credential::None if url == global_url => global.credential(),
            credential => credential,
        };
        let model = local
            .model
            .as_ref()
            .or(global.model.as_ref())
            .cloned()
            .unwrap_or_else(|| "text-embedding-3-small".into());
        ensure!(
            !model.is_empty()
                && model.len() <= 128
                && model.bytes().all(|ch| ch.is_ascii_alphanumeric()
                    || matches!(ch, b'-' | b'_' | b'.' | b'/' | b':')),
            "invalid embedding model"
        );
        let dimensions = local.dimensions.or(global.dimensions).unwrap_or(1536);
        ensure!(
            (1..=4096).contains(&dimensions),
            "embedding dimensions must be in 1..=4096"
        );
        Ok(Self {
            provider: Provider {
                base_url: url.as_str().trim_end_matches('/').to_owned(),
                host: url
                    .host_str()
                    .context("embedding URL has no host")?
                    .to_owned(),
                model,
                dimensions,
            },
            credential,
        })
    }

    /// Read and bound the credential without ever putting the value in an error message.
    pub(crate) fn read_key(&self, state: &Path) -> Result<Option<String>> {
        let key = match &self.credential {
            Credential::None => return Ok(None),
            Credential::Env(name) => match env::var(name) {
                Ok(key) => key,
                Err(env::VarError::NotPresent) => return Ok(None),
                Err(_) => bail!("embedding key environment variable is not UTF-8"),
            },
            Credential::File(path) => {
                let path = match path.canonicalize() {
                    Ok(path) => path,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error).context("resolve embedding key file"),
                };
                ensure!(
                    !path.starts_with(state),
                    "embedding key must live outside workspace state"
                );
                let mut key = String::new();
                fs::File::open(path)
                    .context("open embedding key file")?
                    .take(4097)
                    .read_to_string(&mut key)
                    .context("read embedding key file")?;
                key
            }
        };
        let key = key.trim();
        ensure!(key.len() <= 4096, "embedding credential exceeds size limit");
        Ok((!key.is_empty()).then(|| key.to_owned()))
    }
}

/// Accept HTTPS providers and literal loopback HTTP for locally hosted providers.
fn base_url(value: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(value).context("invalid embedding base_url")?;
    let loopback = match url.host() {
        Some(host) => host
            .to_string()
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "embedding base_url must use HTTPS or loopback HTTP"
    );
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "embedding base_url must omit userinfo, query and fragment"
    );
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url)
}

/// Parse strict TOML without printing values or unknown field names from a credential config.
fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).map_err(|error| {
        let offset = error.span().map_or(0, |span| span.start);
        let line = text
            .as_bytes()
            .iter()
            .take(offset)
            .filter(|ch| **ch == b'\n')
            .count()
            + 1;
        anyhow::anyhow!(
            "invalid configuration at {} line {line}; check supported fields and types",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    /// Unit tests never read the system service config or inherit an `AGENT_MEMORY_CONFIG`
    /// socket, so a test cannot register with an installed resident.
    #[test]
    fn unit_tests_are_hermetic() -> anyhow::Result<()> {
        assert!(super::hermetic());
        let (service, _) = super::service_settings(None)?;
        assert!(service.service.register_roots.is_empty());
        assert!(service.service.socket.is_none());
        Ok(())
    }

    use super::*;

    /// TOML group ingress stays opt-in and accepts Unix octal modes.
    #[test]
    fn resident_group_settings() -> Result<()> {
        let settings: ServiceConfig = toml::from_str(
            "[service]\nworkspaces = [\"/project\"]\nsocket_gid = 986\nsocket_mode = 0o660\nallowed_uids = [1000, 1003]",
        )?;
        settings.service.validate()?;
        assert_eq!(settings.service.socket_mode(), 0o660);
        assert_eq!(ResidentSettings::default().socket_mode(), 0o600);
        let invalid: ServiceConfig = toml::from_str("[service]\nsocket_mode = 0o666")?;
        assert!(invalid.service.validate().is_err());
        let invalid: ServiceConfig = toml::from_str("[service]\nsocket_gid = 986")?;
        assert!(invalid.service.validate().is_err());
        Ok(())
    }

    /// The delegated duplicate-check starter is off by default, names exactly one UID and
    #[test]
    fn checkpoint_assignment_requires_an_explicit_distinct_allowed_uid() -> Result<()> {
        for (uid, allowed) in [(1001, true), (1003, false), (1002, false)] {
            let cfg: ServiceConfig = toml::from_str(&format!(
                "[service]\nworkspaces = ['/project']\nsocket_uid = 1003\nsocket_gid = 986\nallowed_uids = [1001,1003]\ncheckpoint_owner_uid = {uid}"
            ))?;
            assert_eq!(cfg.service.validate().is_ok(), allowed);
        }
        Ok(())
    }

    /// must already be an allowed peer.
    #[test]
    fn duplicate_check_uid_is_one_allowed_peer() -> Result<()> {
        assert_eq!(ResidentSettings::default().duplicate_check_uid, None);
        let shared = "[service]\nworkspaces = [\"/project\"]\nsocket_gid = 986\nallowed_uids = [1000, 1003]\n";
        let unset: ServiceConfig = toml::from_str(shared)?;
        unset.service.validate()?;
        assert_eq!(unset.service.duplicate_check_uid, None);
        let set: ServiceConfig = toml::from_str(&format!("{shared}duplicate_check_uid = 1000"))?;
        set.service.validate()?;
        assert_eq!(set.service.duplicate_check_uid, Some(1000));
        let outside: ServiceConfig =
            toml::from_str(&format!("{shared}duplicate_check_uid = 1001"))?;
        assert!(outside.service.validate().is_err());
        let private: ServiceConfig = toml::from_str("[service]\nduplicate_check_uid = 1000")?;
        assert!(private.service.validate().is_err());
        assert!(
            toml::from_str::<ServiceConfig>(&format!("{shared}duplicate_check_uid = [1000, 1003]"))
                .is_err(),
            "exactly one UID"
        );
        Ok(())
    }

    /// Resolve service defaults, scoped credentials, and strict project overrides.
    #[test]
    fn notes_limits_layer_service_then_workspace() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        let config = init(
            Some(&root),
            None,
            InitOptions {
                name: Some("notes-test"),
                exclude: true,
                ..InitOptions::default()
            },
        )?
        .config;
        let service = temp.path().join("service.toml");
        let state = temp.path().join("service-state");
        let service_state = format!("[service]\nstate_dir = {:?}\n", state.to_string_lossy());
        fs::write(
            &service,
            format!("{service_state}\n[notes]\nadds_per_hour = 5\nmax_live = 50\n"),
        )?;
        let base = fs::read_to_string(&config)?;
        fs::write(&config, format!("{base}\n[notes]\nmax_live = 7\n"))?;
        let workspace = discover(Some(&root), None, None)?;
        let limits = notes_limits(&workspace, Some(&service))?;
        assert_eq!(limits.adds_per_hour, 5);
        assert_eq!(limits.max_live, 7);
        assert_eq!(
            limits.max_note_seeds,
            agent_memory_core::notes::Limits::default().max_note_seeds
        );
        fs::write(&config, format!("{base}\n[notes]\nadds_per_minute = 1\n"))?;
        let workspace = discover(Some(&root), None, None)?;
        assert!(notes_limits(&workspace, Some(&service)).is_err());
        // `[notes.vacuum]` layers key by key.
        fs::write(
            &service,
            format!(
                "{service_state}\n[notes.vacuum]\nmax_actions = 9\nmodel = \"claude-sonnet-5-5\"\n"
            ),
        )?;
        fs::write(
            &config,
            format!("{base}\n[notes.vacuum]\nmax_actions = 4\n"),
        )?;
        let workspace = discover(Some(&root), None, None)?;
        let vacuum = notes_limits(&workspace, Some(&service))?.vacuum;
        assert_eq!(
            (vacuum.max_actions, vacuum.model.as_str()),
            (4, "claude-sonnet-5-5")
        );
        assert_eq!(vacuum.forget_after_days, 30);
        Ok(())
    }

    /// `[agents]` is optional, validated at load, and absent in a new workspace config.
    #[test]
    fn agents_section_is_optional_and_validated() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        let config = init(
            Some(&root),
            None,
            InitOptions {
                name: Some("agents-test"),
                exclude: true,
                ..InitOptions::default()
            },
        )?
        .config;
        let base = fs::read_to_string(&config)?;
        assert!(!base.contains("[agents"), "{base}");
        assert_eq!(discover(Some(&root), None, None)?.agents, None);
        fs::write(
            &config,
            format!(
                "{base}\n[agents]\nallowed = [\"claude/*\"]\n[agents.jobs.vacuum]\nenabled = true\nmodels = [\"claude/claude-sonnet-5-5:high\"]\n"
            ),
        )?;
        let agents = discover(Some(&root), None, None)?.agents;
        assert!(agents.is_some_and(|agents| agents.enabled("vacuum")));
        fs::write(
            &config,
            format!("{base}\n[agents]\nmodels = [\"no-slash\"]\n"),
        )?;
        assert!(discover(Some(&root), None, None).is_err());
        Ok(())
    }

    /// The Run executions of vacuum batches join the excluded runs.
    #[test]
    fn vacuum_executions_are_excluded_runs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        init(
            Some(&root),
            None,
            InitOptions {
                name: Some("vacuum-test"),
                exclude: true,
                ..InitOptions::default()
            },
        )?;
        let workspace = discover(Some(&root), None, None)?;
        let before = workspace.excluded_runs()?;
        let notes = agent_memory_core::notes::open_writable(&agent_memory_core::notes::path_for(
            &workspace.db,
        ))?;
        notes.execute_batch(
            "INSERT INTO note_batches(id,actor_kind,kind,started_at) VALUES('b-1','vacuum','vacuum',1);
             INSERT INTO vacuum_batches(batch_id,max_actions,deadline,forget_after_days,work,execution_id)
               VALUES('b-1',5,2,30,'[]','ag-20261210-000000-vacuum0001');",
        )?;
        let after = workspace.excluded_runs()?;
        assert!(!before.contains("ag-20261210-000000-vacuum0001"));
        assert!(after.contains("ag-20261210-000000-vacuum0001"));
        assert_eq!(after.len(), before.len() + 1);
        Ok(())
    }

    #[test]
    fn provider_config_precedence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        let config = init(
            Some(&root),
            None,
            InitOptions {
                name: Some("memory-test"),
                exclude: true,
                ..InitOptions::default()
            },
        )?
        .config;
        let state = config.parent().context("missing test state parent")?;
        let global = temp.path().join("service.toml");
        fs::write(temp.path().join("global.key"), "test-global-credential")?;
        fs::write(root.join("local.key"), "test-workspace-credential")?;
        fs::write(
            &global,
            "[embedding]\nmodel='global-model'\ndimensions=2\napi_key_file='global.key'\n",
        )?;

        let base = fs::read_to_string(&config)?;
        fs::write(
            &config,
            format!("{base}\n[embedding]\nmodel='local-model'\napi_key_file='../local.key'\n"),
        )?;
        let workspace = discover(Some(&root), None, Some("memory-test"))?;
        let embedding = EmbeddingConfig::resolve(&workspace, Some(&global))?;
        assert_eq!(embedding.provider.model, "local-model");
        assert_eq!(embedding.provider.dimensions, 2);
        assert!(
            embedding
                .read_key(state)?
                .is_some_and(|key| key == "test-workspace-credential")
        );

        fs::write(
            &config,
            format!("{base}\n[embedding]\nbase_url='http://127.0.0.1:8000/v1'\n"),
        )?;
        let workspace = discover(Some(&root), None, None)?;
        let embedding = EmbeddingConfig::resolve(&workspace, Some(&global))?;
        assert!(embedding.read_key(state)?.is_none());

        fs::write(
            &config,
            format!("{base}\n[embedding]\napi_key='inline-value-must-not-leak'\n"),
        )?;
        let result = discover(Some(&root), None, None);
        assert!(
            result.is_err_and(|error| !error.to_string().contains("inline-value-must-not-leak"))
        );
        Ok(())
    }

    /// Execute a fixture Git command with a local identity and no hooks.
    #[cfg(feature = "source-git")]
    fn git(path: &Path, args: &[&str]) -> Result<()> {
        let status = std::process::Command::new("git")
            .current_dir(path)
            .args([
                "-c",
                "user.name=Memory Test",
                "-c",
                "user.email=memory@example.test",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        ensure!(status.success(), "git {args:?} failed");
        Ok(())
    }

    #[cfg(feature = "source-git")]
    fn repository(path: &Path, branch: &str) -> Result<()> {
        fs::create_dir_all(path)?;
        git(path, &["init", "-q", "-b", branch])?;
        fs::write(path.join("README.md"), "fixture")?;
        git(path, &["add", "README.md"])?;
        git(path, &["commit", "-q", "-m", "fixture"])
    }

    /// Detect child repositories with their bases, skip non-project directories and linked
    /// worktrees, and add a later repository on a second init without other changes.
    #[cfg(feature = "source-git")]
    #[test]
    fn init_detects_members_and_bases() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("analytics project");
        let platform = root.join("platform");
        repository(&platform, "master")?;
        git(
            &platform,
            &["update-ref", "refs/remotes/origin/master", "HEAD"],
        )?;
        git(
            &platform,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/master",
            ],
        )?;
        let pipeline = root.join("data pipeline");
        repository(&pipeline, "main")?;
        git(
            &pipeline,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        )?;
        repository(&root.join("docs"), "trunk")?;
        repository(&root.join("tmp/scratch"), "main")?;
        repository(&root.join(".hidden"), "main")?;
        fs::create_dir_all(root.join("notes"))?;
        let linked = root.join("worktrees/platform-task");
        fs::create_dir_all(root.join("worktrees"))?;
        let linked_text = linked.to_str().context("non-UTF-8 test path")?;
        git(
            &platform,
            &["worktree", "add", "-q", "-b", "task", linked_text],
        )?;
        let stray = root.join("stray-worktree");
        let stray_text = stray.to_str().context("non-UTF-8 test path")?;
        git(
            &platform,
            &["worktree", "add", "-q", "-b", "stray", stray_text],
        )?;
        std::os::unix::fs::symlink(&platform, root.join("alias"))?;

        let report = init(
            Some(&root),
            None,
            InitOptions {
                embeddings: Some(false),
                ..InitOptions::default()
            },
        )?;
        assert!(report.created);
        assert_eq!(report.name, "workspace");
        let found: Vec<_> = report
            .repos
            .iter()
            .map(|repo| (repo.name.as_str(), repo.base()))
            .collect();
        assert_eq!(
            found,
            [
                ("data-pipeline", "origin/main"),
                ("docs", "HEAD"),
                ("platform", "origin/master")
            ]
        );
        let skipped: BTreeSet<_> = report.skipped.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            skipped,
            BTreeSet::from(["alias", "notes", "stray-worktree", "tmp", "worktrees"])
        );
        let text = fs::read_to_string(&report.config)?;
        assert!(text.contains("base = \"origin/master\""), "{text}");
        assert!(text.contains("base = \"HEAD\""), "{text}");
        assert!(text.contains("embeddings = false"), "{text}");
        let workspace = discover(Some(&root), None, None)?;
        assert!(!workspace.embeddings);
        assert!(
            workspace
                .repos
                .iter()
                .any(|repo| repo.base_revision() == "HEAD")
        );

        repository(&root.join("later"), "main")?;
        let again = init(Some(&root), None, InitOptions::default())?;
        assert!(!again.created && again.changed);
        assert_eq!(again.added, ["later"]);
        assert_eq!(again.embeddings, Some(false));
        assert_eq!(discover(Some(&root), None, None)?.repos.len(), 4);
        // Fetching follows the service unless the workspace overrides it.
        assert_eq!(ResidentSettings::default().fetch_seconds, 300);
        assert_eq!(workspace.fetch_seconds, None);
        let config = root.join(DIR).join(CONFIG);
        let mut text = fs::read_to_string(&config)?;
        text.insert_str(0, "fetch_seconds = 0\n");
        fs::write(&config, text)?;
        assert_eq!(discover(Some(&root), None, None)?.fetch_seconds, Some(0));
        let unchanged = init(Some(&root), None, InitOptions::default())?;
        assert!(!unchanged.changed && unchanged.added.is_empty());
        Ok(())
    }

    /// A Git root is its own single member and bases reject revision expressions.
    #[cfg(feature = "source-git")]
    #[test]
    fn root_repository_and_base_validation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("solo");
        repository(&root, "main")?;
        repository(&root.join("nested"), "main")?;
        let report = init(Some(&root), None, InitOptions::default())?;
        assert_eq!(report.repos.len(), 1);
        assert_eq!(report.repos[0].path, Path::new("."));
        assert_eq!(report.repos[0].base(), "HEAD");
        let config = fs::read_to_string(&report.config)?;
        fs::write(
            &report.config,
            config.replace("base = \"HEAD\"", "base = \"HEAD~1\""),
        )?;
        assert!(discover(Some(&root), None, None).is_err());
        Ok(())
    }

    /// Branch discovery is on by default with absolute roots, is not written by `init`, and
    /// `[branches]` overrides it or turns it off.
    #[cfg(feature = "source-git")]
    #[test]
    fn branch_discovery_defaults_and_overrides() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("solo");
        repository(&root, "main")?;
        fs::create_dir_all(temp.path().join("worktrees"))?;
        let report = init(Some(&root), None, InitOptions::default())?;
        let config = fs::read_to_string(&report.config)?;
        assert!(!config.contains("[branches]"), "{config}");
        let workspace = discover(Some(&root), None, None)?;
        let outside = temp.path().canonicalize()?.join("worktrees");
        assert_eq!(
            workspace.branches.roots,
            [root.canonicalize()?.join("worktrees"), outside.clone()]
        );
        assert_eq!(
            (
                workspace.branches.max_overlays,
                workspace.branches.max_files,
                workspace.branches.idle_days
            ),
            (8, 400, 14)
        );
        fs::write(
            &report.config,
            format!("{config}\n[branches]\nroots = [\"../worktrees\"]\nmax_files = 50\n"),
        )?;
        let workspace = discover(Some(&root), None, None)?;
        assert_eq!(workspace.branches.roots, [outside]);
        assert_eq!(workspace.branches.max_files, 50);
        fs::write(
            &report.config,
            format!("{config}\n[branches]\nenabled = false\n"),
        )?;
        assert!(discover(Some(&root), None, None)?.branches.roots.is_empty());
        fs::write(
            &report.config,
            format!("{config}\n[branches]\nidle_days = 0\n"),
        )?;
        assert!(discover(Some(&root), None, None).is_err());
        Ok(())
    }

    /// Only a likely typo is suggested, and member names are listed within a bound.
    #[test]
    fn closest_suggests_only_likely_typos() {
        let names = ["agent-memory", "agent-run", "analytix"];
        assert_eq!(closest("agent-memroy", &names), Some("agent-memory"));
        assert_eq!(closest("Memory", &names), Some("agent-memory"));
        assert_eq!(closest("billing", &names), None);
        let many: Vec<&str> = vec!["r"; HINT_NAMES + 3];
        assert!(name_list(&many).ends_with("r +3 more"));
    }

    /// Resident path selection and repository scoping require live, reciprocal Git registration.
    #[cfg(feature = "source-git")]
    #[test]
    fn discovered_worktree_selection_checks_live_membership() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        let other = temp.path().join("other");
        repository(&project, "main")?;
        repository(&other, "main")?;
        let roots = temp.path().join("worktrees");
        fs::create_dir(&roots)?;
        let linked = roots.join("task space");
        let nested = linked.join("nested");
        let report = init(Some(&project), None, InitOptions::default())?;
        init(Some(&other), None, InitOptions::default())?;
        let workspace = discover(Some(&project), None, None)?;
        let other_workspace = discover(Some(&other), None, None)?;
        let linked_arg = linked.to_str().context("fixture path is not UTF-8")?;
        git(&project, &["worktree", "add", "-q", "--detach", linked_arg])?;
        fs::create_dir(&nested)?;
        // A forged inner candidate leaves the real enclosing checkout eligible.
        fs::copy(linked.join(".git"), nested.join(".git"))?;
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&nested, &alias)?;
        let depth = linked.canonicalize()?.components().count();
        assert_eq!(workspace.selection_depth(&alias), Some(depth));
        assert_eq!(workspace.repo_of(&nested), Some("project"));
        assert_eq!(other_workspace.selection_depth(&nested), None);
        assert_eq!(other_workspace.repo_of(&nested), None);

        let outside = temp.path().join("outside");
        let outside_arg = outside.to_str().context("fixture path is not UTF-8")?;
        git(
            &project,
            &["worktree", "add", "-q", "--detach", outside_arg],
        )?;
        assert_eq!(workspace.selection_depth(&outside), None);
        assert_eq!(workspace.repo_of(&outside), None);

        let copied = roots.join("copied");
        fs::create_dir(&copied)?;
        fs::copy(linked.join(".git"), copied.join(".git"))?;
        assert_eq!(workspace.selection_depth(&copied), None);
        assert_eq!(workspace.repo_of(&copied), None);

        let config = fs::read_to_string(&report.config)?;
        let disabled = format!("{config}\n[branches]\nenabled = false\n");
        fs::write(&report.config, &disabled)?;
        let disabled_workspace = discover(Some(&project), None, None)?;
        assert_eq!(disabled_workspace.selection_depth(&nested), None);
        assert_eq!(disabled_workspace.repo_of(&nested), None);
        let manual = disabled.replace(
            "path = \".\"",
            "path = \".\"\nworktrees = [\"../worktrees/task space\"]",
        );
        fs::write(&report.config, manual)?;
        let manual_workspace = discover(Some(&project), None, None)?;
        assert_eq!(manual_workspace.selection_depth(&nested), Some(depth));
        assert_eq!(manual_workspace.repo_of(&nested), Some("project"));

        // Keep the member's administration entry to model an unpruned, stale registration.
        fs::remove_dir_all(&linked)?;
        assert_eq!(workspace.selection_depth(&nested), None);
        assert_eq!(workspace.repo_of(&nested), None);
        std::os::unix::fs::symlink(&copied, &linked)?;
        assert_eq!(workspace.selection_depth(&linked), None);
        fs::remove_file(&linked)?;
        repository(&linked, "main")?;
        assert_eq!(workspace.selection_depth(&linked), None);
        assert_eq!(workspace.repo_of(&linked), None);
        Ok(())
    }

    /// A branch is read only from regular Git records of a member: a symlink or a FIFO in
    /// place of `HEAD` is neither followed nor waited on.
    #[cfg(feature = "source-git")]
    #[test]
    fn topic_branch_reads_only_regular_records_of_members() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        let stranger = temp.path().join("stranger");
        repository(&project, "feat/primary")?;
        repository(&stranger, "feat/stranger")?;
        init(Some(&project), None, InitOptions::default())?;
        let workspace = discover(Some(&project), None, None)?;
        let linked = temp.path().join("linked");
        let linked_arg = linked.to_str().context("fixture path is not UTF-8")?;
        git(
            &project,
            &["worktree", "add", "-q", "-b", "feat/linked", linked_arg],
        )?;
        let nested = project.join("src");
        fs::create_dir(&nested)?;
        assert_eq!(
            workspace.topic_branch(&nested).as_deref(),
            Some("feat/primary")
        );
        assert_eq!(
            workspace.topic_branch(&linked).as_deref(),
            Some("feat/linked")
        );
        assert_eq!(workspace.topic_branch(&stranger), None);

        let planted = temp.path().join("planted");
        fs::write(&planted, "ref: refs/heads/feat/planted\n")?;
        for head in [
            project.join(".git/HEAD"),
            project.join(".git/worktrees/linked/HEAD"),
        ] {
            let checkout = if head.starts_with(project.join(".git/worktrees")) {
                &linked
            } else {
                &project
            };
            let original = fs::read(&head)?;
            fs::remove_file(&head)?;
            std::os::unix::fs::symlink(&planted, &head)?;
            assert_eq!(workspace.topic_branch(checkout), None, "symlink {head:?}");
            fs::remove_file(&head)?;
            let made = std::process::Command::new("mkfifo").arg(&head).status()?;
            ensure!(made.success(), "mkfifo failed");
            assert_eq!(workspace.topic_branch(checkout), None, "fifo {head:?}");
            fs::remove_file(&head)?;
            fs::write(&head, original)?;
        }
        git(&project, &["checkout", "-q", "-b", "main"])?;
        assert_eq!(workspace.topic_branch(&project), None);
        Ok(())
    }

    /// Resolve a configured root created or retargeted after workspace load.
    #[cfg(feature = "source-git")]
    #[test]
    fn discovered_worktree_selection_follows_current_root_symlinks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        repository(&project, "main")?;
        init(Some(&project), None, InitOptions::default())?;
        let root = temp.path().join("worktrees");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        for target in [&first, &second] {
            fs::create_dir(target)?;
            let checkout = target.join("task");
            let arg = checkout.to_str().context("fixture path is not UTF-8")?;
            git(&project, &["worktree", "add", "-q", "--detach", arg])?;
        }
        let first_checkout = first.join("task");
        let second_checkout = second.join("task");
        let before_symlink = discover(Some(&project), None, None)?;
        assert_eq!(before_symlink.repo_of(&first_checkout), None);
        std::os::unix::fs::symlink(&first, &root)?;
        assert_eq!(before_symlink.repo_of(&first_checkout), Some("project"));

        let workspace = discover(Some(&project), None, None)?;
        assert!(workspace.selection_depth(&first_checkout).is_some());
        assert_eq!(workspace.selection_depth(&second_checkout), None);
        fs::remove_file(&root)?;
        std::os::unix::fs::symlink(&second, &root)?;
        assert_eq!(workspace.selection_depth(&first_checkout), None);
        assert_eq!(workspace.repo_of(&first_checkout), None);
        assert!(workspace.selection_depth(&second_checkout).is_some());
        assert_eq!(workspace.repo_of(&second_checkout), Some("project"));
        Ok(())
    }

    /// Reject malformed linked or primary HEADs while accepting symbolic and detached forms.
    #[cfg(feature = "source-git")]
    #[test]
    fn discovered_worktree_selection_validates_git_heads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        repository(&project, "main")?;
        init(Some(&project), None, InitOptions::default())?;
        let roots = temp.path().join("worktrees");
        fs::create_dir(&roots)?;
        let linked = roots.join("task");
        let arg = linked.to_str().context("fixture path is not UTF-8")?;
        git(&project, &["worktree", "add", "-q", "-b", "task", arg])?;
        let workspace = discover(Some(&project), None, None)?;
        assert_eq!(workspace.repo_of(&linked), Some("project"));
        let head = project.join(".git/worktrees/task/HEAD");
        for corrupt in ["", "not a head\n", "ref: refs/heads/task..bad\n"] {
            fs::write(&head, corrupt)?;
            assert_eq!(workspace.selection_depth(&linked), None);
            assert_eq!(workspace.repo_of(&linked), None);
        }
        fs::write(&head, "ref: refs/heads/task\n")?;
        git(&linked, &["checkout", "-q", "--detach", "HEAD"])?;
        assert_eq!(workspace.repo_of(&linked), Some("project"));
        fs::write(project.join(".git/HEAD"), "")?;
        assert_eq!(workspace.selection_depth(&linked), None);
        assert_eq!(workspace.repo_of(&linked), None);
        Ok(())
    }

    /// Registration prefixes match strict descendants by real location only.
    #[test]
    fn registration_prefixes_are_canonical() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let projects = temp.path().join("projects");
        let outside = temp.path().join("outside");
        fs::create_dir_all(projects.join("app"))?;
        fs::create_dir_all(&outside)?;
        std::os::unix::fs::symlink(&outside, projects.join("escape"))?;
        let settings = ResidentSettings {
            register_roots: vec![projects.clone()],
            ..ResidentSettings::default()
        };
        settings.validate()?;
        let canonical = |path: &Path| path.canonicalize();
        assert!(
            settings
                .registration_prefix(&canonical(&projects.join("app"))?)
                .is_some()
        );
        assert!(
            settings
                .registration_prefix(&canonical(&projects)?)
                .is_none()
        );
        assert!(
            settings
                .registration_prefix(&canonical(&projects.join("escape"))?)
                .is_none()
        );
        let relative = ResidentSettings {
            register_roots: vec!["projects".into()],
            ..ResidentSettings::default()
        };
        assert!(relative.validate().is_err());
        Ok(())
    }
}
