//! Model choice and Agent Run launch shared by every agent job the memory resident starts.
//!
//! A workspace names its models once in `[agents]`: a default chain (primary, then
//! fallbacks), optional per-job chains under `[agents.jobs.<job>]`, and an optional
//! allowlist for projects that may only use certain providers. [`AgentsConfig::chain_for`]
//! resolves a job's chain and [`start_job`] walks it through Agent Run: a start Run refuses
//! (quota exhausted, model unavailable, provider cooling down) moves on to the next model,
//! and every attempt is written to the job's durable record.

use std::{
    collections::BTreeMap,
    fmt,
    io::{Read, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Built-in `[agents].models`: the default chain when the workspace names none.
pub(crate) const DEFAULT_MODELS: &[&str] =
    &["opencode-go/deepseek-v4.1-flash:max", "glm/glm-5.4:low"];

/// Built-in chains of jobs that need a different default than [`DEFAULT_MODELS`]. The
/// vacuum rewrites and merges notes, so it starts with a reliable instruction follower.
const JOB_DEFAULTS: &[(&str, &[&str])] = &[(
    "vacuum",
    &["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"],
)];

/// The only configured model chain and broker account label for transcript work.
pub(crate) const CONSOLIDATION_MODEL: &str = "codex/gpt-6.2-sol:medium";
const CONSOLIDATION_ACCOUNT: &str = "native";
const CONSOLIDATION_SUMMARY_BYTES: usize = 4096;

/// Longest a single `agent-run` call may take before its outcome counts as uncertain.
const RUN_TIMEOUT: Duration = Duration::from_secs(90);
/// Bytes of `agent-run` output read per stream.
const OUTPUT_LIMIT: u64 = 1024 * 1024;
/// Characters of a Run message kept in a record.
const DETAIL: usize = 300;

/// `[agents]` in a workspace config.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AgentsConfig {
    /// Default chain, `provider/model[:effort]`, primary first. Absent: [`DEFAULT_MODELS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    /// `provider/model` or `provider/*` patterns; when non-empty every model a job runs must
    /// match one of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
    /// Per-job overrides, keyed by job name (`vacuum`, `semantic_check`, …).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub jobs: BTreeMap<String, JobConfig>,
}

/// `[agents.jobs.<job>]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct JobConfig {
    /// Declared jobs need an explicit opt-in. Scheduled jobs default to off so
    /// a workspace under NDA never sends code to a provider it did not choose.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// The job's own chain. Absent: the default chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

/// One entry of a chain: a Run provider, its model and an optional reasoning effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelChoice {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ModelChoice {
    /// Parse `provider/model[:effort]`.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let invalid = || format!("invalid model {text:?}: use provider/model[:effort]");
        let (provider, rest) = text.split_once('/').with_context(invalid)?;
        let (model, effort) = match rest.rsplit_once(':') {
            Some((model, effort)) => (model, Some(effort)),
            None => (rest, None),
        };
        ensure!(
            provider_name(provider)
                && !model.is_empty()
                && model.len() <= 128
                && model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
                && effort.is_none_or(|effort| {
                    !effort.is_empty()
                        && effort.len() <= 16
                        && effort.bytes().all(|b| b.is_ascii_lowercase())
                }),
            invalid()
        );
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        })
    }

    /// `provider/model`, the form the allowlist matches.
    pub(crate) fn key(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

impl fmt::Display for ModelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)?;
        if let Some(effort) = &self.effort {
            write!(f, ":{effort}")?;
        }
        Ok(())
    }
}

fn provider_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn job_name(text: &str) -> bool {
    text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A job the allowlist leaves without any model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

impl AgentsConfig {
    /// Reject malformed models, patterns and job names when the workspace loads.
    pub(crate) fn validate(&self) -> Result<()> {
        let chain = |name: &str, models: &[String]| -> Result<()> {
            ensure!(
                !models.is_empty(),
                "{name} models must name at least one model"
            );
            for model in models {
                ModelChoice::parse(model).with_context(|| format!("{name} models"))?;
            }
            Ok(())
        };
        if let Some(models) = &self.models {
            chain("[agents]", models)?;
        }
        for pattern in &self.allowed {
            let valid = pattern.split_once('/').is_some_and(|(provider, model)| {
                provider_name(provider)
                    && (model == "*"
                        || ModelChoice::parse(pattern).is_ok_and(|choice| choice.effort.is_none()))
            });
            ensure!(
                valid,
                "invalid [agents] allowed pattern {pattern:?}: use provider/model or provider/*"
            );
        }
        for (job, config) in &self.jobs {
            ensure!(
                job_name(job),
                "invalid job name {job:?} in [agents.jobs]: lowercase letters, digits and _"
            );
            if let Some(models) = &config.models {
                chain(&format!("[agents.jobs.{job}]"), models)?;
            }
        }
        Ok(())
    }

    /// Whether the allowlist admits a model.
    pub(crate) fn allows(&self, choice: &ModelChoice) -> bool {
        self.allowed.is_empty()
            || self.allowed.iter().any(|pattern| {
                pattern
                    .strip_suffix("/*")
                    .map_or(*pattern == choice.key(), |provider| {
                        provider == choice.provider
                    })
            })
    }

    /// The job's chain before the allowlist, and where it came from. Precedence: the job's
    /// `[agents.jobs.<job>].models`, then the workspace `[agents].models`, then the job's
    /// built-in chain, then [`DEFAULT_MODELS`].
    fn configured(&self, job: &str) -> (Vec<String>, &'static str) {
        if let Some(models) = self.jobs.get(job).and_then(|config| config.models.clone()) {
            return (models, "job");
        }
        if let Some(models) = &self.models {
            return (models.clone(), "default");
        }
        let builtin = JOB_DEFAULTS
            .iter()
            .find(|(name, _)| *name == job)
            .map_or(DEFAULT_MODELS, |(_, models)| models);
        (
            builtin.iter().map(|model| (*model).to_owned()).collect(),
            "built-in",
        )
    }

    /// Whether the workspace opted into the job with `[agents.jobs.<job>] enabled = true`.
    pub(crate) fn enabled(&self, job: &str) -> bool {
        self.jobs.get(job).is_some_and(|config| config.enabled)
    }

    /// The models a job may run, primary first, filtered by `allowed`. A disabled job, or a
    /// chain the allowlist empties, refuses the job with the reason.
    pub(crate) fn chain_for(&self, job: &str) -> Result<Vec<ModelChoice>> {
        if !self.enabled(job) {
            return Err(Refused(format!(
                "job {job} is disabled: set [agents.jobs.{job}] enabled = true in the workspace config"
            ))
            .into());
        }
        let (models, source) = self.configured(job);
        let parsed = models
            .iter()
            .map(|model| ModelChoice::parse(model))
            .collect::<Result<Vec<_>>>()?;
        let allowed: Vec<ModelChoice> = parsed
            .iter()
            .filter(|choice| self.allows(choice))
            .cloned()
            .collect();
        if allowed.is_empty() {
            return Err(Refused(format!(
                "job {job} refused: no model of its {source} chain ({}) matches [agents] allowed ({})",
                models.join(", "),
                self.allowed.join(", ")
            ))
            .into());
        }
        Ok(allowed)
    }
}

/// Whether a workspace runs the job: it needs an `[agents]` section and the job's opt-in.
pub(crate) fn enabled(agents: Option<&AgentsConfig>, job: &str) -> bool {
    agents.is_some_and(|agents| agents.enabled(job))
}

/// The job's chain for a workspace whose config may lack `[agents]`. Without the section
/// every job is refused: built-in chains apply only after an explicit opt-in.
pub(crate) fn chain_for(agents: Option<&AgentsConfig>, job: &str) -> Result<Vec<ModelChoice>> {
    match agents {
        Some(agents) => agents.chain_for(job),
        None => Err(Refused(format!(
            "job {job} is disabled: the workspace config has no [agents] section"
        ))
        .into()),
    }
}

/// Require an opted-in, exact singleton chain before admitting any transcript.
/// An allowlist may forbid the route, but cannot turn a configured fallback chain into one.
pub(crate) fn consolidation_choice(
    agents: Option<&AgentsConfig>,
    job: &str,
) -> Result<ModelChoice> {
    let choice = ModelChoice::parse(CONSOLIDATION_MODEL)?;
    let allowed = agents.is_some_and(|agents| {
        agents.enabled(job)
            && agents.configured(job).0 == [CONSOLIDATION_MODEL]
            && agents.allows(&choice)
    });
    ensure!(
        allowed,
        "consolidation requires the sole model {CONSOLIDATION_MODEL}"
    );
    Ok(choice)
}

/// One `agent-run start` request.
#[derive(Debug, Clone)]
pub(crate) struct StartRequest<'a> {
    pub choice: &'a ModelChoice,
    /// Agent Run profile.
    pub profile: &'a str,
    pub task: &'a str,
    pub workdir: &'a Path,
    /// Display name in Run listings.
    pub name: &'a str,
    /// Idempotency key: a replay with the same key and arguments admits nothing new.
    pub request_id: &'a str,
    /// Use the pinned account and keep task contents out of CLI arguments and errors.
    pub consolidation: bool,
}

/// What Run answered to a start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartReply {
    /// Admitted.
    Started { agent_id: String },
    /// Definitely not admitted (quota exhausted, model unavailable, invalid request…): the
    /// next model of the chain may be tried.
    Refused { kind: String, message: String },
    /// The outcome is unknown or Run is unusable; no further model is tried, because the
    /// start may have been admitted.
    Failed(String),
}

/// The exact admitted execution's state and, on success, its sealed callback summary.
#[derive(Clone)]
pub(crate) enum ConsolidationAnswer {
    Active,
    Unavailable,
    Verified(String),
}

/// The Agent Run endpoint the resident uses.
pub(crate) trait RunApi {
    /// Ask Run to start an agent.
    fn start(&self, request: &StartRequest<'_>) -> StartReply;
    /// Whether the agent is still running (not finished, failed or cancelled).
    fn active(&self, agent_id: &str) -> Result<bool>;
    /// Read the sealed answer of the original execution, even if its lineage was resumed.
    fn consolidation_answer(&self, agent_id: &str) -> Result<ConsolidationAnswer>;
}

/// The `agent-run` CLI, through the owner-authorized broker socket when one is configured.
pub(crate) struct RunCli {
    pub binary: PathBuf,
    pub home: PathBuf,
    pub broker_socket: Option<PathBuf>,
}

impl RunCli {
    /// `agent-run <operation> --home … [--broker-socket …]`.
    pub(crate) fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(&self.binary);
        command.arg(operation).arg("--home").arg(&self.home);
        if let Some(socket) = &self.broker_socket {
            command.arg("--broker-socket").arg(socket);
        }
        command
    }
}

impl RunApi for RunCli {
    fn start(&self, request: &StartRequest<'_>) -> StartReply {
        if request.consolidation
            && (self.broker_socket.is_none()
                || ModelChoice::parse(CONSOLIDATION_MODEL).as_ref().ok() != Some(request.choice))
        {
            return StartReply::Refused {
                kind: "consolidation_route_unavailable".into(),
                message: String::new(),
            };
        }
        let mut command = self.command("start");
        command
            .arg("--provider")
            .arg(&request.choice.provider)
            .arg("--model")
            .arg(&request.choice.model)
            .arg("--profile")
            .arg(request.profile)
            .arg("--task")
            .arg(if request.consolidation {
                "-"
            } else {
                request.task
            })
            .arg("--workdir")
            .arg(request.workdir)
            .arg("--name")
            .arg(request.name)
            .arg("--request-id")
            .arg(request.request_id);
        if let Some(effort) = &request.choice.effort {
            command.arg("--effort").arg(effort);
        }
        if request.consolidation {
            command.args([
                "--account",
                CONSOLIDATION_ACCOUNT,
                "--explicit-finish=true",
                "--idle-ping",
                "off",
            ]);
            // Start diagnostics can contain request material. Only publish fixed messages.
            return match run(&mut command, Some(request.task.as_bytes()), RUN_TIMEOUT) {
                Ok(Some(output)) => consolidation_start_reply(&output),
                _ => StartReply::Failed("consolidation admission is uncertain".into()),
            };
        }
        settle_start(|| match run(&mut command, None, RUN_TIMEOUT) {
            Ok(Some(output)) => start_reply(&output),
            Ok(None) => StartReply::Failed("agent-run start timed out".into()),
            Err(error) => StartReply::Failed(bounded(&format!("{error:#}"))),
        })
    }

    fn active(&self, agent_id: &str) -> Result<bool> {
        let mut offset = 0_u64;
        for _ in 0..64 {
            let mut command = self.command("agents");
            command
                .arg("--active")
                .arg("--limit")
                .arg("100")
                .arg("--offset")
                .arg(offset.to_string());
            let output =
                run(&mut command, None, RUN_TIMEOUT)?.context("agent-run agents timed out")?;
            ensure!(
                output.status.success(),
                "agent-run agents failed: {}",
                bounded(&String::from_utf8_lossy(&output.stderr))
            );
            let page: ActivePage = serde_json::from_slice(&output.stdout)
                .context("invalid Agent Run active listing")?;
            if page.items.iter().any(|item| item.agent_id == agent_id) {
                return Ok(true);
            }
            match page.next_offset {
                Some(next) if !page.complete && next > offset => offset = next,
                _ => return Ok(false),
            }
        }
        bail!("Agent Run active listing exceeded its page limit")
    }

    fn consolidation_answer(&self, agent_id: &str) -> Result<ConsolidationAnswer> {
        ensure!(
            self.broker_socket.is_some(),
            "consolidation requires the Run broker"
        );
        let mut command = self.command("answer");
        // A start admits the root run, whose run ID is also the public agent ID.
        command.arg(agent_id).arg("--run-id").arg(agent_id);
        let output = run(&mut command, None, RUN_TIMEOUT)
            .ok()
            .flatten()
            .filter(|output| output.status.success())
            .context("cannot read the consolidation answer from Run")?;
        consolidation_answer_reply(&output.stdout, agent_id)
    }
}

/// Keep transcript-bearing starts on hold unless Run proves a pre-admission refusal.
/// Public storage and runtime failures can follow an admission, as can validation
/// errors that report a detached supervisor's bootstrap failure.
fn consolidation_start_reply(output: &Output) -> StartReply {
    match start_reply(output) {
        started @ StartReply::Started { .. } => started,
        StartReply::Refused { kind, .. }
            if matches!(
                kind.as_str(),
                "selection_stale"
                    | "selection_busy"
                    | "no_eligible_account"
                    | "quota_exhausted"
                    | "CapacityExhausted"
            ) =>
        {
            StartReply::Refused {
                kind: "consolidation_start_refused".into(),
                message: String::new(),
            }
        }
        _ => StartReply::Failed("consolidation admission is uncertain".into()),
    }
}

/// Validate the broker's exact-run answer envelope and the inline sealed bytes.
fn consolidation_answer_reply(bytes: &[u8], agent_id: &str) -> Result<ConsolidationAnswer> {
    #[derive(Deserialize)]
    struct Answer {
        agent_id: String,
        status: String,
        available: bool,
        inline_complete: bool,
        content: Option<String>,
        size_bytes: Option<usize>,
        sha256: Option<String>,
        kind: Option<String>,
        proof_version: Option<u32>,
    }

    let answer: Answer = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid Run answer envelope"))?;
    ensure!(answer.agent_id == agent_id, "Run answer identity mismatch");
    match answer.status.as_str() {
        "created" | "starting" | "running" | "cancelling" => Ok(ConsolidationAnswer::Active),
        "failed" | "cancelled" | "timed_out" | "lost" => Ok(ConsolidationAnswer::Unavailable),
        "succeeded" => {
            let Some(summary) = answer.content else {
                return Ok(ConsolidationAnswer::Unavailable);
            };
            let digest = format!("{:x}", Sha256::digest(summary.as_bytes()));
            if !answer.available
                || !answer.inline_complete
                || answer.kind.as_deref() != Some("agent_answer")
                || answer.proof_version != Some(2)
                || summary.is_empty()
                || summary.len() > CONSOLIDATION_SUMMARY_BYTES
                || answer.size_bytes != Some(summary.len())
                || answer.sha256.as_deref() != Some(digest.as_str())
            {
                return Ok(ConsolidationAnswer::Unavailable);
            }
            Ok(ConsolidationAnswer::Verified(summary))
        }
        _ => bail!("unknown Run answer status"),
    }
}

#[derive(Deserialize)]
struct ActivePage {
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    next_offset: Option<u64>,
    items: Vec<ActiveRow>,
}

#[derive(Deserialize)]
struct ActiveRow {
    agent_id: String,
}

/// Exit status and bounded output of one finished subprocess.
pub(crate) struct Output {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run a command with a deadline, writing `input` to its stdin (closed when `None`);
/// `None` when it was killed at the deadline.
pub(crate) fn run(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<Option<Output>> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run agent-run")?;
    let reader = |stream: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(stream) = stream {
                let _ = stream.take(OUTPUT_LIMIT).read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = reader(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let stderr = reader(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    // Written beside the readers so a child that answers before reading all its input
    // cannot block on a full pipe; a write error shows as the child's own failure.
    let writer = match (child.stdin.take(), input) {
        (Some(mut stdin), Some(input)) => {
            let input = input.to_vec();
            Some(std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            }))
        }
        _ => None,
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    Ok(status.map(|status| Output {
        status,
        stdout,
        stderr,
    }))
}

/// Read `agent-run start`: `{"agent_id":…}` on success; a refusal exits non-zero with
/// `{"error":{"type":…,"message":…}}` on stderr. Anything else is uncertain.
fn start_reply(output: &Output) -> StartReply {
    #[derive(Deserialize)]
    struct Started {
        agent_id: String,
    }
    #[derive(Deserialize)]
    struct Failure {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        message: Option<String>,
    }
    if output.status.success() {
        return match serde_json::from_slice::<Started>(&output.stdout) {
            Ok(started) if agent_memory_core::archive::valid_id(&started.agent_id) => {
                StartReply::Started {
                    agent_id: started.agent_id,
                }
            }
            _ => StartReply::Failed("agent-run start returned no agent id".into()),
        };
    }
    match serde_json::from_slice::<Failure>(&output.stderr) {
        Ok(failure)
            if refused_before_admission(&failure.error.kind)
                || rejects_request(&failure.error.kind) =>
        {
            StartReply::Refused {
                kind: bounded(&failure.error.kind),
                message: bounded(failure.error.message.as_deref().unwrap_or_default()),
            }
        }
        Ok(failure) => StartReply::Failed(bounded(&format!(
            "{}: {}",
            failure.error.kind,
            failure.error.message.unwrap_or_default()
        ))),
        Err(_) => StartReply::Failed(bounded(&format!(
            "agent-run start {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// Error kinds Run returns only before it admits a start.
fn refused_before_admission(kind: &str) -> bool {
    matches!(
        kind,
        "selection_stale"
            | "selection_busy"
            | "no_eligible_account"
            | "quota_exhausted"
            | "binding_cooldown"
            | "owner_excluded"
            | "CapacityExhausted"
    )
}

/// Error kinds that reject the request itself, but which Run can also report after an
/// admission. [`settle_start`] tells the two cases apart.
fn rejects_request(kind: &str) -> bool {
    matches!(kind, "ValidationError" | "Unsupported")
}

/// Send a start, and once more when the first reply leaves the admission open.
///
/// Run answers a repeated request id with the original admission before it checks anything
/// else, so the repeat finds an agent that was started and never starts a second one. A
/// request rejected twice was not admitted. After an unclear reply only a found agent settles
/// the start: Run may still be writing the first admission, so a refusal proves nothing and
/// the caller must not try another model.
fn settle_start(mut start: impl FnMut() -> StartReply) -> StartReply {
    match start() {
        StartReply::Refused { kind, .. } if !refused_before_admission(&kind) => start(),
        StartReply::Failed(detail) => match start() {
            started @ StartReply::Started { .. } => started,
            _ => StartReply::Failed(detail),
        },
        settled => settled,
    }
}

fn bounded(text: &str) -> String {
    agent_memory_core::chunk::prefix(text.trim(), DETAIL).to_owned()
}

/// Where a job launch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobState {
    /// A start is in progress; after a restart this means its outcome is unknown.
    Starting,
    /// Run admitted the agent and it may still run.
    Started,
    /// The allowlist or every model of the chain refused the job.
    Refused,
    /// The start failed or its outcome is unknown.
    Failed,
    /// The caller decided not to start (nothing to do).
    Skipped,
    /// The started agent finished.
    Finished,
}

impl JobState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Started => "running",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Finished => "finished",
        }
    }
}

/// One model tried for a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempt {
    /// `provider/model[:effort]`.
    pub model: String,
    /// `started`, `refused` or `failed`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The durable record of a job's latest launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct JobRecord {
    pub job: String,
    /// The caller's deduplication key, for example the day of a daily job.
    pub key: String,
    /// Caller data bound to the launch, for example the vacuum batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Frozen archive cycle associated with a transcript-bearing vacuum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consolidation_cycle: Option<String>,
    /// Unix ms when a terminal consolidation first needed a completion retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consolidation_retry_since: Option<i64>,
    /// The request ID recorded before sending the transcript-bearing start to Run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consolidation_request_id: Option<String>,
    /// SHA-256 of the transcript-bearing task, recorded without persisting its text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consolidation_task_sha256: Option<String>,
    /// An interrupted transcript start may have reached Run without a receipt.
    #[serde(default)]
    pub consolidation_interrupted: bool,
    pub state: JobState,
    /// The scheduler step that settled the launch, as one of its own fixed labels; never
    /// error text. Kept with the day's history so an audit needs no raw error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The model Run admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub attempts: Vec<Attempt>,
    /// Refusal, failure, skip reason or the finished run's summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Unix ms.
    pub started_at: i64,
    /// Unix ms.
    pub updated_at: i64,
}

impl JobRecord {
    /// A record for a launch that is about to begin.
    pub(crate) fn new(job: &str, key: &str, context: Option<String>, now: i64) -> Self {
        Self {
            job: job.to_owned(),
            key: key.to_owned(),
            context,
            consolidation_cycle: None,
            consolidation_retry_since: None,
            consolidation_request_id: None,
            consolidation_task_sha256: None,
            consolidation_interrupted: false,
            state: JobState::Starting,
            stage: None,
            agent_id: None,
            model: None,
            attempts: Vec::new(),
            result: None,
            started_at: now,
            updated_at: now,
        }
    }

    /// Whether no later tick changes the launch again (`refused`, `failed`, `skipped` or
    /// `finished`).
    pub(crate) fn settled(&self) -> bool {
        !matches!(self.state, JobState::Starting | JobState::Started)
    }

    /// Whether a transcript-bearing start may have been admitted without a local receipt.
    /// Older failure records can establish this from their failed attempt.
    pub(crate) fn consolidation_admission_unresolved(&self) -> bool {
        self.consolidation_cycle.is_some()
            && self.agent_id.is_none()
            && (self.state == JobState::Starting
                || (self.state == JobState::Failed
                    && (self.consolidation_interrupted
                        || self.consolidation_request_id.is_some()
                        || self
                            .attempts
                            .last()
                            .is_some_and(|attempt| attempt.outcome == "failed"))))
    }

    /// One line for status pages.
    pub(crate) fn describe(&self) -> String {
        let mut text = format!("{} {}", self.key, self.state.as_str());
        if let (Some(agent), Some(model)) = (&self.agent_id, &self.model) {
            text.push_str(&format!(" {agent} on {model}"));
        }
        let refused: Vec<String> = self
            .attempts
            .iter()
            .filter(|attempt| attempt.outcome == "refused")
            .map(|attempt| {
                format!(
                    "{} ({})",
                    attempt.model,
                    attempt.detail.as_deref().unwrap_or("refused")
                )
            })
            .collect();
        if !refused.is_empty() {
            text.push_str(&format!("; refused: {}", refused.join(", ")));
        }
        if let Some(result) = &self.result {
            text.push_str(&format!("; {result}"));
        }
        text
    }

    /// Whether the key is a strict calendar day and no later tick changes the launch
    /// again (`refused`, `failed`, `skipped` or `finished`).
    pub(crate) fn settled_day(&self) -> bool {
        calendar_day(&self.key).is_some() && self.settled()
    }

    /// The copy kept as this day's history: the same schema without free text. The result
    /// is left out for every state: even a finished or skipped launch can carry note
    /// evidence, an experiment conflict line or an older closing error. The step that
    /// settled the day stays as the fixed `stage` code, and Run's messages are dropped.
    pub(crate) fn history(&self) -> Option<Self> {
        self.settled_day().then(|| {
            let mut copy = self.clone();
            copy.result = None;
            // Records of residents before step codes name one refusal for two steps.
            if copy.stage.is_none() && self.result.as_deref() == Some(LEGACY_PREPARATION) {
                copy.stage = Some("preparation_or_budget".into());
            }
            for attempt in &mut copy.attempts {
                attempt.detail = None;
            }
            copy
        })
    }
}

/// A strictly written calendar day `YYYY-MM-DD`, the only text that reaches a history path.
pub(crate) fn calendar_day(text: &str) -> Option<chrono::NaiveDate> {
    let day = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    (text.len() == 10 && day.to_string() == text).then_some(day)
}

/// The result older residents wrote for a refused preparation, archive request, briefing or
/// budget check alike: one text for four steps, so it stays ambiguous.
const LEGACY_PREPARATION: &str = "consolidation preparation or subscription budget refused";

/// Durable job records: one private JSON file per job in the workspace state directory,
/// plus one kept history file per settled calendar day of a job.
pub(crate) struct JobLog {
    dir: PathBuf,
}

impl JobLog {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
        }
    }

    #[cfg(test)]
    /// The state directory, for tests that inspect the files.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, job: &str) -> PathBuf {
        self.dir.join(format!("job-{job}.json"))
    }

    /// Hold a private lease through scheduling and admission, even across worker replacement.
    pub(crate) fn lease(&self, job: &str) -> Result<std::fs::File> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        ensure!(job_name(job), "invalid job name");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(self.path(job).with_extension("lock"))
            .context("open scheduled job lease")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.nlink() == 1
                && metadata.mode() & 0o077 == 0,
            "invalid scheduled job lease"
        );
        fs2::FileExt::try_lock_exclusive(&file).context("scheduled job lease is already held")?;
        Ok(file)
    }

    /// The job's latest record, if any.
    pub(crate) fn load(&self, job: &str) -> Result<Option<JobRecord>> {
        let path = self.path(job);
        match std::fs::read(&path) {
            Ok(bytes) => {
                Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                    format!("invalid job record {}", path.display())
                })?))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("read job record"),
        }
    }

    /// Replace the job's record atomically and durably. A record of a strict calendar day
    /// that settled also gets its day's history ([`Self::archive`]); that copy is audit
    /// only, so a failure to write it never fails the launch.
    pub(crate) fn save(&self, record: &JobRecord) -> Result<()> {
        self.write(&self.path(&record.job), record)?;
        if record
            .history()
            .is_some_and(|history| self.archive(&history).is_err())
        {
            eprintln!(
                "job {}: could not write the history of {}",
                record.job, record.key
            );
        }
        Ok(())
    }

    /// Write one private JSON file atomically and durably over `path`.
    fn write(&self, path: &Path, value: &impl Serialize) -> Result<()> {
        ensure!(
            path.parent() == Some(self.dir.as_path()),
            "job file outside the state directory"
        );
        let mut file = tempfile::NamedTempFile::new_in(&self.dir).context("write job record")?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.as_file().sync_all()?;
        file.persist(path)
            .map_err(|error| error.error)
            .context("write job record")?;
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// `job-<job>-<day>.json` for a valid job and a strict `YYYY-MM-DD` day.
    fn history_path(&self, job: &str, day: &str) -> Option<PathBuf> {
        job_name(job)
            .then(|| calendar_day(day))
            .flatten()
            .map(|_| self.dir.join(format!("job-{job}-{day}.json")))
    }

    /// Keep a settled day's history as its own private file, the record in the same
    /// schema. The first history of a day is kept: a later, different record for the same
    /// day is not written over it. Returns whether `history` is what the file holds.
    pub(crate) fn archive(&self, history: &JobRecord) -> Result<bool> {
        let path = self
            .history_path(&history.job, &history.key)
            .context("invalid history job or day")?;
        if let Some(existing) = self.read(&path)? {
            return Ok(existing == *history);
        }
        self.write(&path, history)?;
        Ok(true)
    }

    fn read(&self, path: &Path) -> Result<Option<JobRecord>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("invalid job record")?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("read job record"),
        }
    }

    #[cfg(test)]
    /// The kept history of one strict `YYYY-MM-DD` day; `None` when the day has none
    /// (not attempted, off, not reached yet, or an invalid day).
    pub(crate) fn history(&self, job: &str, day: &str) -> Result<Option<JobRecord>> {
        match self.history_path(job, day) {
            Some(path) => self.read(&path),
            None => Ok(None),
        }
    }
}

/// What a job runs besides its model.
#[derive(Debug, Clone)]
pub(crate) struct Launch<'a> {
    pub job: &'a str,
    /// Agent Run profile.
    pub profile: &'a str,
    pub task: &'a str,
    pub workdir: &'a Path,
    pub name: &'a str,
    /// Deduplication key stored in the record and part of every request id.
    pub key: &'a str,
    pub context: Option<String>,
    /// An archive cycle always uses the pinned subscription route.
    pub consolidation_cycle: Option<&'a str>,
}

/// Start a job through Run, walking its chain on refusals. The `starting` record is saved
/// before Run is asked, and the record again after every attempt, so a restart never
/// mistakes an unknown outcome for "not started". The returned record is saved.
pub(crate) fn start_job(
    log: &JobLog,
    run: &dyn RunApi,
    agents: Option<&AgentsConfig>,
    launch: &Launch<'_>,
    now: i64,
) -> Result<JobRecord> {
    let mut record = JobRecord::new(launch.job, launch.key, launch.context.clone(), now);
    record.consolidation_cycle = launch.consolidation_cycle.map(str::to_owned);
    log.save(&record)?;
    let consolidation = launch.consolidation_cycle.is_some();
    let choices = if consolidation {
        consolidation_choice(agents, launch.job).map(|choice| vec![choice])
    } else {
        chain_for(agents, launch.job)
    };
    let chain = match choices {
        Ok(chain) => chain,
        Err(error) => {
            record.state = JobState::Refused;
            record.result = Some(bounded(&format!("{error:#}")));
            log.save(&record)?;
            return Ok(record);
        }
    };
    let scope = {
        let digest =
            Sha256::digest(format!("{}\0{}", launch.workdir.display(), launch.key).as_bytes());
        format!("{:x}", digest)[..12].to_owned()
    };
    for (index, choice) in chain.iter().enumerate() {
        let request_id = format!("memory-{}-{scope}-{index}", launch.job.replace('_', "-"));
        if consolidation {
            record.consolidation_request_id = Some(request_id.clone());
            record.consolidation_task_sha256 = Some(format!("{:x}", Sha256::digest(launch.task)));
            log.save(&record)?;
        }
        let request = StartRequest {
            choice,
            profile: launch.profile,
            task: launch.task,
            workdir: launch.workdir,
            name: launch.name,
            request_id: &request_id,
            consolidation,
        };
        let reply = run.start(&request);
        let model = choice.to_string();
        record.updated_at = now_ms();
        match reply {
            StartReply::Started { agent_id } => {
                record.attempts.push(Attempt {
                    model: model.clone(),
                    outcome: "started".into(),
                    detail: None,
                });
                record.state = JobState::Started;
                record.agent_id = Some(agent_id);
                record.model = Some(model);
                log.save(&record)?;
                return Ok(record);
            }
            StartReply::Refused { kind, message } => {
                record.attempts.push(Attempt {
                    model,
                    outcome: "refused".into(),
                    detail: Some(if message.is_empty() {
                        kind
                    } else {
                        format!("{kind}: {message}")
                    }),
                });
                log.save(&record)?;
            }
            StartReply::Failed(detail) => {
                record.attempts.push(Attempt {
                    model,
                    outcome: "failed".into(),
                    detail: Some(detail.clone()),
                });
                record.state = JobState::Failed;
                record.result = Some(format!("start failed or uncertain: {detail}"));
                log.save(&record)?;
                return Ok(record);
            }
        }
    }
    record.state = JobState::Refused;
    record.result = Some(format!(
        "every model of the chain was refused ({} tried)",
        record.attempts.len()
    ));
    log.save(&record)?;
    Ok(record)
}

/// Wall-clock unix milliseconds.
pub(crate) fn now_ms() -> i64 {
    agent_memory_core::notes::now_ms()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{cell::RefCell, collections::BTreeSet};

    use super::*;

    /// A Run endpoint that refuses listed models, records starts and reports listed agents
    /// as active.
    #[derive(Default)]
    pub(crate) struct FakeRun {
        pub refuse: BTreeSet<String>,
        pub fail: bool,
        pub starts: RefCell<Vec<(String, String, String)>>,
        pub active: RefCell<BTreeSet<String>>,
        pub active_error: bool,
        pub tasks: RefCell<Vec<String>>,
        pub answer: RefCell<Option<ConsolidationAnswer>>,
    }

    impl RunApi for FakeRun {
        fn start(&self, request: &StartRequest<'_>) -> StartReply {
            self.tasks.borrow_mut().push(request.task.to_owned());
            let model = request.choice.to_string();
            self.starts.borrow_mut().push((
                model.clone(),
                request.request_id.to_owned(),
                request.name.to_owned(),
            ));
            if self.fail {
                return StartReply::Failed("broker connection reset".into());
            }
            if self.refuse.contains(&request.choice.key()) {
                return StartReply::Refused {
                    kind: "quota_exhausted".into(),
                    message: String::new(),
                };
            }
            let id = format!(
                "ag-20261211-000000-{:010x}",
                self.starts.borrow().len() as u64
            );
            self.active.borrow_mut().insert(id.clone());
            StartReply::Started { agent_id: id }
        }

        fn active(&self, agent_id: &str) -> Result<bool> {
            ensure!(!self.active_error, "broker unavailable");
            Ok(self.active.borrow().contains(agent_id))
        }

        fn consolidation_answer(&self, agent_id: &str) -> Result<ConsolidationAnswer> {
            if self.active(agent_id)? {
                return Ok(ConsolidationAnswer::Active);
            }
            Ok(self
                .answer
                .borrow()
                .clone()
                .unwrap_or(ConsolidationAnswer::Unavailable))
        }
    }

    fn config(text: &str) -> AgentsConfig {
        let config: AgentsConfig = toml::from_str(text).unwrap_or_default();
        config
            .validate()
            .unwrap_or_else(|error| panic!("{error:#}"));
        config
    }

    fn names(chain: &[ModelChoice]) -> Vec<String> {
        chain.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn parses_models_with_and_without_effort() -> Result<()> {
        let choice = ModelChoice::parse("opencode-go/deepseek-v4.1-flash:max")?;
        assert_eq!(
            (
                choice.provider.as_str(),
                choice.model.as_str(),
                choice.effort.as_deref()
            ),
            ("opencode-go", "deepseek-v4.1-flash", Some("max"))
        );
        assert_eq!(choice.key(), "opencode-go/deepseek-v4.1-flash");
        assert_eq!(ModelChoice::parse("glm/glm-5.4")?.effort, None);
        for bad in [
            "glm",
            "/m",
            "glm/",
            "glm/m:",
            "GLM/m",
            "glm/m:HIGH",
            "glm/m m",
        ] {
            assert!(ModelChoice::parse(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn validation_rejects_bad_config() {
        for text in [
            "models = []",
            "models = [\"nope\"]",
            "allowed = [\"claude\"]",
            "allowed = [\"claude/sonnet:high\"]",
            "[jobs.Vacuum]\nmodels = [\"glm/glm-5.4\"]",
            "[jobs.vacuum]\nmodels = []",
            "[jobs.vacuum]\nmodel = \"glm/glm-5.4\"",
        ] {
            let parsed: Result<AgentsConfig, _> = toml::from_str(text);
            assert!(
                parsed.map_or(true, |config| config.validate().is_err()),
                "{text}"
            );
        }
    }

    /// Both jobs opted in, plus `extra` TOML.
    fn enabled_config(extra: &str) -> AgentsConfig {
        config(&format!(
            "{extra}\n[jobs.vacuum]\nenabled = true\n[jobs.semantic_check]\nenabled = true\n"
        ))
    }

    fn refusal(result: Result<Vec<ModelChoice>>) -> Result<String> {
        let error = result.err().context("expected a refusal")?;
        Ok(error
            .downcast_ref::<Refused>()
            .context("a refusal")?
            .0
            .clone())
    }

    /// NDA safety: without an `[agents]` section no job runs, not even on the built-in
    /// chains, and with the section a job still needs its own `enabled = true`.
    #[test]
    fn jobs_are_disabled_by_default() -> Result<()> {
        for job in ["vacuum", "semantic_check"] {
            assert!(!enabled(None, job));
            let reason = refusal(chain_for(None, job))?;
            assert!(reason.contains("no [agents] section"), "{reason}");
            let section = config("models = [\"glm/glm-5.4\"]");
            assert!(!enabled(Some(&section), job));
            let reason = refusal(chain_for(Some(&section), job))?;
            assert!(
                reason.contains(&format!("[agents.jobs.{job}] enabled = true")),
                "{reason}"
            );
        }
        let only_vacuum = config("[jobs.vacuum]\nenabled = true");
        assert!(enabled(Some(&only_vacuum), "vacuum"));
        assert!(!enabled(Some(&only_vacuum), "semantic_check"));
        // A disabled job never reaches Run.
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        let run = FakeRun::default();
        let record = start_job(&log, &run, None, &launch("vacuum", "d"), 1)?;
        assert_eq!(record.state, JobState::Refused);
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    /// A config written for the retired Markdown migration still loads. Its job
    /// section is inert: no scheduled job reads it and nothing starts on its behalf.
    #[test]
    fn retired_markdown_migration_job_config_still_loads() -> Result<()> {
        let retired = config(
            "models = [\"glm/glm-5.4\"]\n[jobs.markdown_migration]\nenabled = true\nmodels = [\"glm/glm-5.4:low\"]",
        );
        retired.validate()?;
        for job in ["vacuum", "semantic_check"] {
            assert!(!enabled(Some(&retired), job));
        }
        let disabled = config("[jobs.markdown_migration]\nenabled = false");
        disabled.validate()?;
        Ok(())
    }

    /// Job chain, then workspace default, then built-in job chain, then built-in default.
    #[test]
    fn override_precedence() -> Result<()> {
        let builtin = enabled_config("");
        assert_eq!(names(&builtin.chain_for("semantic_check")?), DEFAULT_MODELS);
        assert_eq!(
            names(&builtin.chain_for("vacuum")?),
            ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"]
        );
        let workspace = enabled_config("models = [\"codex/gpt-6:medium\"]");
        assert_eq!(
            names(&workspace.chain_for("vacuum")?),
            ["codex/gpt-6:medium"]
        );
        let job = config(
            "models = [\"codex/gpt-6:medium\"]\n[jobs.vacuum]\nenabled = true\nmodels = [\"glm/glm-5.4:low\"]\n[jobs.semantic_check]\nenabled = true",
        );
        assert_eq!(names(&job.chain_for("vacuum")?), ["glm/glm-5.4:low"]);
        assert_eq!(
            names(&job.chain_for("semantic_check")?),
            ["codex/gpt-6:medium"]
        );
        Ok(())
    }

    #[test]
    fn allowlist_filters_and_refuses() -> Result<()> {
        let filtered = enabled_config("allowed = [\"glm/*\"]");
        assert_eq!(names(&filtered.chain_for("vacuum")?), ["glm/glm-5.4:low"]);
        let exact = config(
            "allowed = [\"claude/claude-sonnet-5-5\"]\n[jobs.vacuum]\nenabled = true\nmodels = [\"claude/claude-haiku-5-5\", \"claude/claude-sonnet-5-5:low\"]",
        );
        assert_eq!(
            names(&exact.chain_for("vacuum")?),
            ["claude/claude-sonnet-5-5:low"]
        );
        // Job overrides and fallbacks are filtered too; an emptied chain refuses the job.
        let refused = config(
            "allowed = [\"local/*\"]\n[jobs.vacuum]\nenabled = true\nmodels = [\"claude/claude-haiku-5-5\", \"glm/glm-5.4\"]",
        );
        let reason = refusal(refused.chain_for("vacuum"))?;
        assert!(reason.contains("job vacuum refused"), "{reason}");
        assert!(reason.contains("local/*"), "{reason}");
        Ok(())
    }

    /// Losing the audit destination must not lose the durable scheduling decision.
    #[test]
    fn history_io_failure_keeps_the_authoritative_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        std::fs::create_dir(dir.path().join("job-vacuum-2026-12-11.json"))?;
        let mut record = JobRecord::new("vacuum", "2026-12-11", None, 1);
        record.state = JobState::Skipped;
        log.save(&record)?;
        assert_eq!(log.load("vacuum")?, Some(record));
        Ok(())
    }

    /// Only a strict calendar day that settled gets a history; the day cannot steer the
    /// path, and the first kept result of a day is not replaced.
    #[test]
    fn history_is_per_strict_day_and_keeps_the_first_result() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        for day in [
            "2026-1-1",
            "20260101",
            "2026-13-01",
            "2026-02-30",
            "../escape",
            "d",
        ] {
            let mut record = JobRecord::new("vacuum", day, None, 1);
            record.state = JobState::Refused;
            log.save(&record)?;
            assert!(record.history().is_none(), "{day}");
            assert!(log.history("vacuum", day)?.is_none(), "{day}");
        }
        for job in ["../escape", "Vacuum", "a/b"] {
            assert!(log.history(job, "2026-12-11")?.is_none(), "{job}");
        }
        assert_eq!(calendar_day("2024-02-29").map(|_| ()), Some(()));
        assert_eq!(
            std::fs::read_dir(dir.path())?.count(),
            1,
            "only launch records"
        );

        let mut record = JobRecord::new("vacuum", "2026-12-11", Some("b-1".into()), 1);
        record.consolidation_cycle = Some("c-1".into());
        log.save(&record)?;
        assert!(
            log.history("vacuum", "2026-12-11")?.is_none(),
            "not settled"
        );

        record.state = JobState::Started;
        record.stage = Some("apply".into());
        record.result = Some("raw /secret/path: denied".into());
        log.save(&record)?;
        assert!(
            log.history("vacuum", "2026-12-11")?.is_none(),
            "still running"
        );

        record.state = JobState::Refused;
        record.attempts.push(Attempt {
            model: "a/one".into(),
            outcome: "refused".into(),
            detail: Some("private Run message".into()),
        });
        log.save(&record)?;
        let kept = log
            .history("vacuum", "2026-12-11")?
            .context("missing history")?;
        assert_eq!(kept, record.history().context("missing history")?);
        assert_eq!(kept.stage.as_deref(), Some("apply"));
        assert_eq!(kept.result, None);
        assert_eq!(kept.attempts[0].detail, None);
        assert_eq!(kept.consolidation_cycle.as_deref(), Some("c-1"));
        assert_eq!(kept.context.as_deref(), Some("b-1"));
        let bytes = std::fs::read(dir.path().join("job-vacuum-2026-12-11.json"))?;
        assert!(!String::from_utf8_lossy(&bytes).contains("private Run message"));

        // A later, different record for the same day leaves the kept one alone.
        record.stage = Some("other".into());
        assert!(!log.archive(&record.history().context("missing history")?)?);
        assert_eq!(log.history("vacuum", "2026-12-11")?, Some(kept));
        assert!(
            !log.archive(&record)?,
            "the kept copy carries no Run message"
        );
        assert!(
            log.archive(&JobRecord::new("vacuum", "d", None, 0))
                .is_err(),
            "a record without a calendar day has no history file"
        );
        Ok(())
    }

    /// A kept day never carries free text: the launch result is dropped for a finished
    /// vacuum, a skip and the errors older residents wrote, while the launch record keeps
    /// its own result.
    #[test]
    fn history_drops_result_text_for_every_state() -> Result<()> {
        const SENTINEL: &str = "SENTINEL note-9: SECRET-EVIDENCE /secret/path";
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        for (index, (state, result)) in [
            (
                JobState::Finished,
                format!("b-1: 2 merge\nExperiment conflicts for review\n{SENTINEL}"),
            ),
            (
                JobState::Finished,
                format!("agent finished; closing b-1 failed: {SENTINEL}"),
            ),
            (JobState::Skipped, format!("not due: {SENTINEL}")),
            (JobState::Refused, format!("job vacuum refused: {SENTINEL}")),
            (
                JobState::Failed,
                format!("start failed or uncertain: {SENTINEL}"),
            ),
            // The one older refusal text that is recognised keeps only its ambiguous code.
            (JobState::Refused, LEGACY_PREPARATION.into()),
        ]
        .into_iter()
        .enumerate()
        {
            let mut record = JobRecord::new("vacuum", "2026-12-11", Some("b-1".into()), 1);
            record.state = state;
            record.result = Some(result);
            record.attempts.push(Attempt {
                model: "a/one".into(),
                outcome: "refused".into(),
                detail: Some(SENTINEL.into()),
            });
            let path = dir.path().join("job-vacuum-2026-12-11.json");
            std::fs::remove_file(&path).ok();

            log.save(&record)?;

            assert!(
                record
                    .result
                    .as_deref()
                    .is_some_and(|text| text.contains("SENTINEL") || text == LEGACY_PREPARATION)
            );
            let bytes = std::fs::read(&path)?;
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("SENTINEL"), "case {index}: {text}");
            assert!(
                !text.contains("LEGACY") && !text.contains("subscription"),
                "case {index}"
            );
            let kept = log
                .history("vacuum", "2026-12-11")?
                .context("missing history")?;
            assert_eq!(kept.state, state);
            assert_eq!(kept.result, None);
            assert_eq!(kept.attempts[0].detail, None);
            assert_eq!(kept.context.as_deref(), Some("b-1"));
            assert_eq!(
                kept.stage.as_deref(),
                (index == 5).then_some("preparation_or_budget")
            );
        }
        Ok(())
    }

    fn launch<'a>(job: &'a str, key: &'a str) -> Launch<'a> {
        Launch {
            job,
            profile: "memory-vacuum",
            task: "tidy",
            workdir: Path::new("/w"),
            name: "memory vacuum w",
            key,
            context: Some("b-1".into()),
            consolidation_cycle: None,
        }
    }

    #[test]
    fn fallback_walks_the_chain_on_refusals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        let agents = enabled_config("models = [\"a/one\", \"b/two:low\", \"c/three\"]");
        let run = FakeRun {
            refuse: BTreeSet::from(["a/one".to_owned()]),
            ..FakeRun::default()
        };
        let record = start_job(
            &log,
            &run,
            Some(&agents),
            &launch("vacuum", "2026-12-11"),
            1,
        )?;
        assert_eq!(record.state, JobState::Started);
        assert_eq!(record.model.as_deref(), Some("b/two:low"));
        assert_eq!(record.attempts.len(), 2);
        assert_eq!(record.attempts[0].outcome, "refused");
        assert_eq!(
            record.attempts[0].detail.as_deref(),
            Some("quota_exhausted")
        );
        assert_eq!(log.load("vacuum")?, Some(record.clone()));
        // Request ids are stable per job, key and position, and distinct per model.
        let starts = run.starts.borrow();
        assert_ne!(starts[0].1, starts[1].1);
        assert!(starts[0].1.starts_with("memory-vacuum-"));
        assert!(
            record
                .describe()
                .contains("refused: a/one (quota_exhausted)")
        );
        Ok(())
    }

    #[test]
    fn exhausted_chain_and_uncertain_failure_stop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = JobLog::new(dir.path());
        let agents = enabled_config("models = [\"a/one\", \"b/two\"]");
        let all = FakeRun {
            refuse: BTreeSet::from(["a/one".to_owned(), "b/two".to_owned()]),
            ..FakeRun::default()
        };
        let record = start_job(&log, &all, Some(&agents), &launch("vacuum", "d"), 1)?;
        assert_eq!(record.state, JobState::Refused);
        assert_eq!(record.attempts.len(), 2);
        // An uncertain failure never tries the next model: the first may have started.
        let failing = FakeRun {
            fail: true,
            ..FakeRun::default()
        };
        let record = start_job(&log, &failing, Some(&agents), &launch("vacuum", "d"), 1)?;
        assert_eq!(record.state, JobState::Failed);
        assert_eq!(failing.starts.borrow().len(), 1);
        // The allowlist refusal never reaches Run.
        let refused = enabled_config("models = [\"a/one\"]\nallowed = [\"z/*\"]");
        let run = FakeRun::default();
        let record = start_job(
            &log,
            &run,
            Some(&refused),
            &launch("semantic_check", "d"),
            1,
        )?;
        assert_eq!(record.state, JobState::Refused);
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        use std::os::unix::process::ExitStatusExt as _;
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn reads_run_start_replies() {
        assert_eq!(
            start_reply(&output(
                0,
                r#"{"agent_id":"ag-20261211-000000-0123456789","created":true}"#,
                ""
            )),
            StartReply::Started {
                agent_id: "ag-20261211-000000-0123456789".into()
            }
        );
        assert_eq!(
            start_reply(&output(
                2,
                "",
                r#"{"error":{"type":"quota_exhausted","message":"claude weekly limit"}}"#
            )),
            StartReply::Refused {
                kind: "quota_exhausted".into(),
                message: "claude weekly limit".into()
            }
        );
        assert!(matches!(
            start_reply(&output(2, "", r#"{"error":{"type":"broker_timeout"}}"#)),
            StartReply::Failed(_)
        ));
        assert!(matches!(
            start_reply(&output(2, "", r#"{"error":{"type":"ValidationError"}}"#)),
            StartReply::Refused { .. }
        ));
        assert!(matches!(
            start_reply(&output(1, "", "panic")),
            StartReply::Failed(_)
        ));
        assert!(matches!(
            start_reply(&output(0, "{}", "")),
            StartReply::Failed(_)
        ));
    }

    /// The CLI adapter passes the request to `agent-run start` and reads a refusal.
    #[test]
    fn cli_adapter_runs_a_fake_binary() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let args = dir.path().join("args");
        let binary = dir.path().join("agent-run");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncase \"$*\" in\n  *glm-5.4*) echo '{{\"agent_id\":\"ag-20261211-000000-0000000001\"}}' ;;\n  *) echo '{{\"error\":{{\"type\":\"no_eligible_account\"}}}}' >&2; exit 2 ;;\nesac\n",
                args.display()
            ),
        )?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))?;
        let cli = RunCli {
            binary,
            home: dir.path().into(),
            broker_socket: Some("/run/test/api.sock".into()),
        };
        let choice = ModelChoice::parse("claude/claude-sonnet-5-5:high")?;
        let request = StartRequest {
            choice: &choice,
            profile: "memory-vacuum",
            task: "tidy",
            workdir: Path::new("/w"),
            name: "memory vacuum",
            request_id: "memory-vacuum-x-0",
            consolidation: false,
        };
        assert_eq!(
            cli.start(&request),
            StartReply::Refused {
                kind: "no_eligible_account".into(),
                message: String::new()
            }
        );
        let seen = std::fs::read_to_string(&args)?;
        for expected in [
            "start",
            "--broker-socket",
            "--provider\nclaude\n",
            "--model\nclaude-sonnet-5-5\n",
            "--effort\nhigh\n",
            "--profile\nmemory-vacuum\n",
            "--request-id\nmemory-vacuum-x-0\n",
        ] {
            assert!(seen.contains(expected), "{expected} in {seen}");
        }
        assert!(!seen.contains("--write"), "{seen}");
        let glm = ModelChoice::parse("glm/glm-5.4")?;
        assert!(matches!(
            cli.start(&StartRequest {
                choice: &glm,
                ..request
            }),
            StartReply::Started { .. }
        ));
        Ok(())
    }

    #[test]
    fn consolidation_cli_pins_account_and_keeps_task_off_argv() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir()?;
        let args = dir.path().join("args");
        let input = dir.path().join("input");
        let binary = dir.path().join("agent-run");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\nprintf '%s\\n' '{{\"error\":{{\"type\":\"quota_exhausted\",\"message\":\"synthetic transcript\"}}}}' >&2\nexit 2\n",
                args.display(),
                input.display(),
            ),
        )?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))?;
        let cli = RunCli {
            binary,
            home: dir.path().into(),
            broker_socket: Some("/run/test/api.sock".into()),
        };
        let choice = ModelChoice::parse(CONSOLIDATION_MODEL)?;
        assert_eq!(
            cli.start(&StartRequest {
                choice: &choice,
                profile: "memory-vacuum",
                task: "synthetic transcript",
                workdir: Path::new("/w"),
                name: "memory vacuum",
                request_id: "memory-vacuum-x-0",
                consolidation: true,
            }),
            StartReply::Refused {
                kind: "consolidation_start_refused".into(),
                message: String::new(),
            }
        );
        let seen = std::fs::read_to_string(args)?;
        for expected in [
            "--account\nnative\n",
            "--provider\ncodex\n",
            "--model\ngpt-6.2-sol\n",
            "--effort\nmedium\n",
            "--task\n-\n",
            "--explicit-finish=true\n",
            "--idle-ping\noff\n",
        ] {
            assert!(seen.contains(expected), "{expected} in {seen}");
        }
        assert!(!seen.contains("synthetic transcript") && !seen.contains("--fast"));
        assert_eq!(std::fs::read_to_string(input)?, "synthetic transcript");
        Ok(())
    }

    #[test]
    fn ambiguous_start_errors_are_not_refusals() {
        for kind in [
            "RuntimeError",
            "IOError",
            "StorageError",
            "BrokerUnavailable",
            "RequestConflict",
            "unknown_kind",
        ] {
            let stderr = serde_json::json!({"error": {"type": kind}}).to_string();
            assert!(
                matches!(start_reply(&output(2, "", &stderr)), StartReply::Failed(_)),
                "{kind}"
            );
        }
    }

    #[test]
    fn an_open_start_is_repeated_once_with_the_same_request() {
        let refused = |kind: &str| StartReply::Refused {
            kind: kind.into(),
            message: String::new(),
        };
        let failed = || StartReply::Failed("RuntimeError: ".into());
        let started = || StartReply::Started {
            agent_id: "ag-20261211-000000-0123456789".into(),
        };
        for (replies, expected, sent) in [
            // The repeat finds the agent the first request started.
            (vec![failed(), started()], started(), 2),
            (vec![refused("ValidationError"), started()], started(), 2),
            // Rejected twice: never admitted, the next model may be tried.
            (
                vec![refused("ValidationError"), refused("ValidationError")],
                refused("ValidationError"),
                2,
            ),
            // Still open: the caller stops.
            (vec![failed(), failed()], failed(), 2),
            (vec![failed(), refused("quota_exhausted")], failed(), 2),
            // Settled by the first reply.
            (
                vec![refused("quota_exhausted")],
                refused("quota_exhausted"),
                1,
            ),
            (vec![started()], started(), 1),
        ] {
            let mut calls = 0;
            let mut replies = replies.into_iter();
            let reply = settle_start(|| {
                calls += 1;
                replies
                    .next()
                    .unwrap_or(StartReply::Failed("unexpected start".into()))
            });
            assert_eq!((reply, calls), (expected, sent));
        }
    }

    #[test]
    fn consolidation_holds_non_admission_errors_and_sanitizes_details() {
        for kind in [
            "RuntimeError",
            "StorageError",
            "IOError",
            "RequestConflict",
            "ValidationError",
        ] {
            let stderr = serde_json::json!({
                "error": {"type": kind, "message": "synthetic transcript"}
            })
            .to_string();
            assert_eq!(
                consolidation_start_reply(&output(2, "", &stderr)),
                StartReply::Failed("consolidation admission is uncertain".into())
            );
        }
    }

    #[test]
    fn consolidation_answer_requires_success_and_sealed_inline_bytes() -> Result<()> {
        use serde_json::json;

        let agent = "ag-20261211-000000-0000000001";
        let summary = r#"{"cycle":"synthetic","proposals":[]}"#;
        let envelope = json!({
            "agent_id": agent,
            "status": "succeeded",
            "available": true,
            "inline_complete": true,
            "kind": "agent_answer",
            "proof_version": 2,
            "content": summary,
            "size_bytes": summary.len(),
            "sha256": format!("{:x}", Sha256::digest(summary.as_bytes()))
        });
        assert!(matches!(
            consolidation_answer_reply(&serde_json::to_vec(&envelope)?, agent)?,
            ConsolidationAnswer::Verified(content) if content == summary
        ));
        for (field, invalid) in [
            ("status", json!("failed")),
            ("available", json!(false)),
            ("inline_complete", json!(false)),
            ("proof_version", json!(1)),
            ("content", json!("changed")),
            ("size_bytes", json!(1)),
            ("sha256", json!("invalid")),
        ] {
            let mut answer = envelope.clone();
            answer[field] = invalid;
            assert!(matches!(
                consolidation_answer_reply(&serde_json::to_vec(&answer)?, agent)?,
                ConsolidationAnswer::Unavailable
            ));
        }
        assert!(consolidation_answer_reply(&serde_json::to_vec(&envelope)?, "foreign").is_err());
        Ok(())
    }
}
