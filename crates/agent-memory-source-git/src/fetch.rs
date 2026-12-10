//! Bounded, non-interactive refresh of a member repository's remote-tracking base.
//!
//! The only refs written are `refs/remotes/<remote>/<branch>` for the snapshot base (and the
//! remote's default branch). Working trees, the index and local branches are never touched.

use std::{
    io::{self, Read},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use agent_memory_core::{chunk::prefix, reference::valid_base};
use anyhow::{Context, Result, bail};

use crate::{capture, git, revision};

const STDERR_LIMIT: u64 = 16 * 1024;
const DETAIL: usize = 300;

/// Split a remote-tracking base such as `origin/main` into its remote and branch. `HEAD` and
/// malformed aliases have no remote.
pub fn remote_base(base: &str) -> Option<(&str, &str)> {
    if base == "HEAD" || !valid_base(base) {
        return None;
    }
    base.split_once('/')
}

/// Fetch the base branch, and the remote's default branch when it differs, into their
/// remote-tracking refs. Returns whether any of those refs changed.
///
/// Fetching is non-interactive and bounded by `timeout`. It runs as the calling user, with
/// repository hooks, maintenance and submodule recursion disabled. An unreachable or
/// read-only repository returns an error and is otherwise left as it was.
pub fn fetch_base(path: &Path, base: &str, timeout: Duration) -> Result<bool> {
    let (remote, branch) =
        remote_base(base).context("snapshot base is not a remote-tracking branch")?;
    let mut branches = vec![branch.to_owned()];
    let head = format!("refs/remotes/{remote}/HEAD");
    if let Ok(target) = capture(
        git(path).args(["symbolic-ref", "--quiet", &head]),
        1024,
        "read remote HEAD",
    ) && let Some(other) = std::str::from_utf8(&target)
        .ok()
        .map(str::trim)
        .and_then(|target| target.strip_prefix(&format!("refs/remotes/{remote}/")))
        && other != branch
        && valid_base(&format!("{remote}/{other}"))
    {
        branches.push(other.to_owned());
    }
    let observe = || -> Vec<Option<String>> {
        branches
            .iter()
            .map(|name| revision(path, &format!("refs/remotes/{remote}/{name}")).ok())
            .collect()
    };
    let before = observe();
    let mut command = git(path);
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            remote,
        ])
        .args(
            branches
                .iter()
                .map(|name| format!("+refs/heads/{name}:refs/remotes/{remote}/{name}")),
        )
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env_remove("SSH_ASKPASS")
        .env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh")
        .env("GIT_SSH_COMMAND", ssh_command(timeout));
    run(&mut command, timeout).with_context(|| format!("fetch {remote}/{branch}"))?;
    Ok(before != observe())
}

/// The caller's SSH command, made non-interactive. A repository's own `core.sshCommand` is
/// ignored: only the process environment and the system and global configuration are trusted.
fn ssh_command(timeout: Duration) -> String {
    let configured = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .or_else(|| {
            std::env::var("GIT_SSH")
                .ok()
                .map(|program| format!("'{}'", program.replace('\'', "'\\''")))
        })
        .or_else(|| {
            let mut command = Command::new("git");
            command.current_dir("/").env_remove("GIT_DIR").args([
                "config",
                "--get",
                "core.sshCommand",
            ]);
            let bytes = capture(&mut command, 4096, "read core.sshCommand").ok()?;
            Some(String::from_utf8(bytes).ok()?.trim().to_owned())
        })
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(|| "ssh".to_owned());
    let connect = (timeout.as_secs() / 2).max(1);
    format!("{configured} -o BatchMode=yes -o ConnectTimeout={connect}")
}

/// Run `command` to completion within `timeout`, killing its process group on expiry.
/// Failures carry Git's own message, which callers must redact before display.
fn run(command: &mut Command, timeout: Duration) -> Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("start git")?;
    let pipe = child.stderr.take().context("missing subprocess stderr")?;
    let reader = thread::spawn(move || {
        let mut pipe = pipe;
        let mut text = Vec::new();
        let _ = (&mut pipe).take(STDERR_LIMIT).read_to_end(&mut text);
        let _ = io::copy(&mut pipe, &mut io::sink());
        text
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            // A grandchild such as ssh may hold the pipe open, so the reader is not joined.
            let _ = Command::new("kill")
                .args(["-KILL", "--"])
                .arg(format!("-{}", child.id()))
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {}s", timeout.as_secs().max(1));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let text = reader.join().unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&text);
    let detail = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.is_empty() {
        bail!("{status}");
    }
    bail!("{status}: {}", prefix(&detail, DETAIL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::ensure;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn run_git(path: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .current_dir(path)
            .args([
                "-c",
                "user.name=Memory Test",
                "-c",
                "user.email=memory@example.test",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// A bare remote, a publisher clone for new commits and the member clone under test.
    struct Fixture {
        _temp: tempfile::TempDir,
        remote: std::path::PathBuf,
        publisher: std::path::PathBuf,
        member: std::path::PathBuf,
    }

    fn fixture() -> Result<Fixture> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let (remote, publisher, member) = (
            root.join("remote.git"),
            root.join("publisher"),
            root.join("member"),
        );
        fs::create_dir(&remote)?;
        run_git(&remote, &["init", "-q", "--bare", "-b", "main"])?;
        run_git(&root, &["clone", "-q", "remote.git", "publisher"])?;
        run_git(&publisher, &["checkout", "-q", "-B", "main"])?;
        fs::write(publisher.join("a.md"), "one")?;
        run_git(&publisher, &["add", "a.md"])?;
        run_git(&publisher, &["commit", "-q", "-m", "one"])?;
        run_git(&publisher, &["push", "-q", "origin", "main"])?;
        run_git(&root, &["clone", "-q", "remote.git", "member"])?;
        Ok(Fixture {
            _temp: temp,
            remote,
            publisher,
            member,
        })
    }

    fn publish(fixture: &Fixture, name: &str) -> Result<()> {
        fs::write(fixture.publisher.join(name), name)?;
        run_git(&fixture.publisher, &["add", name])?;
        run_git(&fixture.publisher, &["commit", "-q", "-m", name])?;
        run_git(&fixture.publisher, &["push", "-q", "origin", "main"])?;
        Ok(())
    }

    #[test]
    fn remote_bases_split_and_reject_local_refs() {
        assert_eq!(remote_base("origin/main"), Some(("origin", "main")));
        assert_eq!(
            remote_base("up.stream/feature/x"),
            Some(("up.stream", "feature/x"))
        );
        assert_eq!(remote_base("HEAD"), None);
        assert_eq!(remote_base("-origin/main"), None);
        assert_eq!(remote_base("origin/../main"), None);
    }

    /// A fetch moves only the remote-tracking ref and reports changes once.
    #[test]
    fn fetch_updates_the_base_and_never_the_checkout() -> Result<()> {
        let fixture = fixture()?;
        let member = &fixture.member;
        let head = run_git(member, &["rev-parse", "HEAD"])?;
        let timeout = Duration::from_secs(30);
        assert!(!fetch_base(member, "origin/main", timeout)?);
        publish(&fixture, "two.md")?;
        let published = run_git(&fixture.publisher, &["rev-parse", "HEAD"])?;
        assert!(fetch_base(member, "origin/main", timeout)?);
        assert_eq!(
            run_git(member, &["rev-parse", "refs/remotes/origin/main"])?,
            published
        );
        assert!(!fetch_base(member, "origin/main", timeout)?);
        assert_eq!(run_git(member, &["rev-parse", "HEAD"])?, head);
        assert_eq!(run_git(member, &["rev-parse", "main"])?, head);
        assert!(!member.join("two.md").exists());
        assert!(!member.join(".git/FETCH_HEAD").exists());
        Ok(())
    }

    /// The remote's default branch is fetched with the base when they differ.
    #[test]
    fn fetch_follows_the_remote_default_branch() -> Result<()> {
        let fixture = fixture()?;
        run_git(
            &fixture.publisher,
            &["push", "-q", "origin", "main:release"],
        )?;
        let member = &fixture.member;
        run_git(
            member,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )?;
        publish(&fixture, "two.md")?;
        let timeout = Duration::from_secs(30);
        assert!(fetch_base(member, "origin/release", timeout)?);
        assert_eq!(
            run_git(member, &["rev-parse", "refs/remotes/origin/main"])?,
            run_git(&fixture.publisher, &["rev-parse", "HEAD"])?
        );
        Ok(())
    }

    /// An unreachable remote and a read-only ref directory fail with a message and change nothing.
    #[test]
    fn failures_are_reported_not_fatal() -> Result<()> {
        let fixture = fixture()?;
        let member = &fixture.member;
        let timeout = Duration::from_secs(30);
        let error = fetch_base(member, "upstream/main", timeout)
            .err()
            .context("must fail")?;
        assert!(format!("{error:#}").contains("upstream"), "{error:#}");

        run_git(
            member,
            &[
                "remote",
                "set-url",
                "origin",
                fixture.remote.join("missing").to_str().unwrap_or_default(),
            ],
        )?;
        let error = fetch_base(member, "origin/main", timeout)
            .err()
            .context("must fail")?;
        assert!(format!("{error:#}").contains("origin/main"), "{error:#}");

        run_git(
            member,
            &[
                "remote",
                "set-url",
                "origin",
                fixture.remote.to_str().unwrap_or_default(),
            ],
        )?;
        publish(&fixture, "two.md")?;
        let refs = member.join(".git/refs/remotes/origin");
        fs::set_permissions(&refs, fs::Permissions::from_mode(0o500))?;
        let result = fetch_base(member, "origin/main", timeout);
        fs::set_permissions(&refs, fs::Permissions::from_mode(0o700))?;
        if running_as_root() {
            return Ok(());
        }
        let error = result.err().context("must fail")?;
        assert!(
            format!("{error:#}").contains("fetch origin/main"),
            "{error:#}"
        );
        Ok(())
    }

    fn running_as_root() -> bool {
        fs::metadata("/proc/self").is_ok_and(|meta| std::os::unix::fs::MetadataExt::uid(&meta) == 0)
    }

    /// A stalled command is killed at the deadline instead of blocking the worker.
    #[test]
    fn stalled_commands_time_out() -> Result<()> {
        let started = Instant::now();
        let error = run(Command::new("sleep").arg("30"), Duration::from_millis(200))
            .err()
            .context("must fail")?;
        assert!(format!("{error}").contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        Ok(())
    }
}
