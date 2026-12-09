//! Periodic `git fetch` of each workspace member's remote-tracking base.
//!
//! The refresh loop reads only refs that are already fetched, so without this the index
//! lags behind the remote. Fetches run as the service user, one per repository at a time,
//! with bounded parallelism and jitter. A repository that cannot be fetched (owned by another
//! user, no usable credentials, unreachable remote) records a status error and nothing else.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use tokio::{sync::Semaphore, task::JoinSet};

use super::{Target, WorkspaceState};

/// Fetches allowed to run at once across all workspaces.
static SLOTS: Semaphore = Semaphore::const_new(4);
/// Repositories being fetched now, so a repository shared by workspaces is fetched once.
static ACTIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
/// Longest a single fetch may run.
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_JITTER: Duration = Duration::from_secs(30);
const DETAIL: usize = 300;

/// A member repository whose snapshot base is a remote-tracking branch.
#[derive(Clone)]
struct Member {
    name: String,
    path: PathBuf,
    base: String,
}

/// What the latest fetch of one member did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Updated,
    Unchanged,
    Failed(String),
}

/// Per-member fetch results shown by `status`.
pub(super) struct FetchBoard {
    seconds: u64,
    members: BTreeMap<String, (String, Option<(SystemTime, Outcome)>)>,
}

impl FetchBoard {
    /// Track every member of the target whose base is a remote ref.
    pub(super) fn new(target: &Target) -> Self {
        Self {
            seconds: target.fetch_seconds,
            members: members(target)
                .into_iter()
                .map(|member| (member.name, (member.base, None)))
                .collect(),
        }
    }

    /// A board without members, for workspaces or tests that track no fetches.
    #[cfg(test)]
    pub(super) fn empty() -> Self {
        Self {
            seconds: 0,
            members: BTreeMap::new(),
        }
    }

    pub(super) fn record(&mut self, name: &str, outcome: Outcome) -> Option<Outcome> {
        let entry = self.members.get_mut(name)?;
        entry
            .1
            .replace((SystemTime::now(), outcome))
            .map(|last| last.1)
    }

    /// Status lines: the interval, then each member's last fetch. Empty without remote members.
    pub(super) fn describe(&self) -> Vec<String> {
        if self.members.is_empty() {
            return Vec::new();
        }
        if self.seconds == 0 {
            return vec!["Fetch disabled (fetch_seconds = 0)".into()];
        }
        let mut lines = vec![format!("Fetch every {}s", self.seconds)];
        let now = SystemTime::now();
        for (name, (base, last)) in &self.members {
            lines.push(match last {
                None => format!("  {name} {base}: pending"),
                Some((at, outcome)) => {
                    let age = age(now.duration_since(*at).unwrap_or_default());
                    match outcome {
                        Outcome::Updated => format!("  {name} {base}: updated {age}"),
                        Outcome::Unchanged => format!("  {name} {base}: unchanged {age}"),
                        Outcome::Failed(error) => format!("  {name} {base}: failed {age}: {error}"),
                    }
                }
            });
        }
        lines
    }
}

/// A coarse relative age such as `45s ago` or `3m ago`.
fn age(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86_400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

#[cfg(feature = "source-git")]
fn members(target: &Target) -> Vec<Member> {
    target
        .workspace
        .repos
        .iter()
        .filter(|repo| agent_memory_source_git::remote_base(repo.base()).is_some())
        .map(|repo| Member {
            name: repo.name.clone(),
            path: repo.path.clone(),
            base: repo.base().to_owned(),
        })
        .collect()
}

#[cfg(not(feature = "source-git"))]
fn members(_: &Target) -> Vec<Member> {
    Vec::new()
}

#[cfg(feature = "source-git")]
fn fetch(member: &Member) -> anyhow::Result<bool> {
    agent_memory_source_git::fetch_base(&member.path, &member.base, TIMEOUT)
}

#[cfg(not(feature = "source-git"))]
fn fetch(_: &Member) -> anyhow::Result<bool> {
    Ok(false)
}

/// A pseudo-random delay in `0..=max`, spread by the seed and the clock.
fn jitter(seed: &Path, max: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let mut digest = Sha256::new();
    digest.update(seed.as_os_str().as_encoded_bytes());
    digest.update(nanos.to_le_bytes());
    let digest = digest.finalize();
    let value = u64::from_le_bytes(digest[..8].try_into().unwrap_or_default());
    let span = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(value % span.saturating_add(1))
}

/// Holds a repository's fetch slot until dropped.
struct Claim(PathBuf);

impl Claim {
    /// Claim `path`, or `None` when it is already being fetched.
    fn take(path: &Path) -> Option<Self> {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let mut active = ACTIVE.lock().ok()?;
        active.insert(key.clone()).then(|| Self(key))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE.lock() {
            active.remove(&self.0);
        }
    }
}

/// Fetch every remote member each `fetch_seconds` and wake the refresh loop when refs moved.
/// Never returns: a disabled or remote-free workspace simply waits for its refresh worker to
/// drop this future.
pub(super) async fn fetch_worker(target: Arc<Target>, state: Arc<WorkspaceState>) {
    let members = members(&target);
    if target.fetch_seconds == 0 || members.is_empty() {
        std::future::pending::<()>().await;
    }
    let interval = Duration::from_secs(target.fetch_seconds);
    let spread = (interval / 10).min(MAX_JITTER);
    loop {
        let mut running = JoinSet::new();
        for member in &members {
            let (member, target, state) = (member.clone(), Arc::clone(&target), Arc::clone(&state));
            running.spawn(async move {
                tokio::time::sleep(jitter(&member.path, spread)).await;
                // The semaphore is static and never closed.
                let Ok(_slot) = SLOTS.acquire().await else {
                    return;
                };
                let name = member.name.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _claim = Claim::take(&member.path)?;
                    Some(fetch(&member))
                })
                .await;
                let outcome = match result {
                    Ok(Some(Ok(true))) => Outcome::Updated,
                    Ok(Some(Ok(false))) => Outcome::Unchanged,
                    Ok(Some(Err(error))) => Outcome::Failed(describe(&target, &error)),
                    // Another workspace is fetching the same repository.
                    Ok(None) => return,
                    Err(error) => Outcome::Failed(format!("fetch worker failed: {error}")),
                };
                let previous = state.record_fetch(&name, outcome.clone());
                if let Outcome::Failed(error) = &outcome
                    && previous.as_ref() != Some(&outcome)
                {
                    eprintln!(
                        "workspace {} fetch of {name} failed: {error}",
                        target.workspace.name
                    );
                }
                if outcome == Outcome::Updated {
                    state.wake.notify_one();
                }
            });
        }
        while running.join_next().await.is_some() {}
        tokio::time::sleep(interval).await;
    }
}

/// Redact and bound a fetch error for status pages. Without a usable redactor the detail
/// is dropped, because a remote URL can carry credentials.
fn describe(target: &Target, error: &anyhow::Error) -> String {
    let detail = target
        .context(false)
        .map(|(_, redactor)| redactor.text(&format!("{error:#}")))
        .unwrap_or_default();
    let detail = agent_memory_core::chunk::prefix(detail.trim(), DETAIL);
    if detail.is_empty() {
        "fetch failed".to_owned()
    } else {
        detail.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_coarse() {
        assert_eq!(age(Duration::from_secs(5)), "5s ago");
        assert_eq!(age(Duration::from_secs(150)), "2m ago");
        assert_eq!(age(Duration::from_secs(7300)), "2h ago");
        assert_eq!(age(Duration::from_secs(200_000)), "2d ago");
    }

    #[test]
    fn jitter_stays_within_its_bound() {
        for _ in 0..50 {
            assert!(
                jitter(Path::new("/p"), Duration::from_millis(100)) <= Duration::from_millis(100)
            );
        }
        assert_eq!(jitter(Path::new("/p"), Duration::ZERO), Duration::ZERO);
    }

    /// A repository is fetched by one holder at a time and can be claimed again afterwards.
    #[test]
    fn a_repository_has_one_fetch_at_a_time() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Claim::take(dir.path());
        assert!(first.is_some());
        assert!(Claim::take(dir.path()).is_none());
        drop(first);
        assert!(Claim::take(dir.path()).is_some());
        Ok(())
    }

    #[test]
    fn board_describes_each_outcome() {
        let mut board = FetchBoard {
            seconds: 300,
            members: BTreeMap::from([
                ("a".to_owned(), ("origin/main".to_owned(), None)),
                ("b".to_owned(), ("origin/main".to_owned(), None)),
                ("c".to_owned(), ("origin/main".to_owned(), None)),
            ]),
        };
        board.record("a", Outcome::Updated);
        board.record("b", Outcome::Failed("permission denied".into()));
        let text = board.describe().join("\n");
        assert!(text.starts_with("Fetch every 300s\n"), "{text}");
        assert!(text.contains("a origin/main: updated 0s ago"), "{text}");
        assert!(
            text.contains("b origin/main: failed 0s ago: permission denied"),
            "{text}"
        );
        assert!(text.contains("c origin/main: pending"), "{text}");
        board.seconds = 0;
        assert_eq!(board.describe(), ["Fetch disabled (fetch_seconds = 0)"]);
        board.members.clear();
        assert!(board.describe().is_empty());
    }
}
