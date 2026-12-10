//! Follow a background build from the CLI: poll the resident's status page, redraw one bar
//! line on a terminal or print occasional plain lines otherwise, and finish with a summary.
//!
//! Following only reads. Interrupting it, or losing the resident, never touches the build.

use std::{
    fmt,
    future::Future,
    io::Write,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use crate::progress::{Outcome, Snapshot, render};

/// Printed when following stops while the build keeps running.
pub(crate) const RESUME: &str = "Following stopped; the build keeps running in the background. \
                                 Resume with `agent-memory status --follow` inside the project.";

/// Following was stopped by the user (Ctrl-C). The build was not touched.
#[derive(Debug)]
pub(crate) struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("interrupted; the build continues in the background")
    }
}

impl std::error::Error for Interrupted {}

/// How a follow session is drawn and paced.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Options {
    /// Redraw one bar line with `\r` (a terminal) instead of printing plain lines.
    pub tty: bool,
    /// Terminal width in columns, used to shorten the line.
    pub columns: usize,
    /// Pause between status polls.
    pub poll: Duration,
    /// Minimum gap between plain lines when not a terminal. A phase change prints at once.
    pub plain_every: Duration,
    /// How long to wait for a registered workspace's build to start before giving up.
    pub start_wait: Duration,
}

/// How a session that did not fail or get interrupted ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// A build ran while following; its summary was printed.
    Finished,
    /// No build was running when following began. The page is the first status read.
    Idle(String),
    /// No build started within the wait; the resume hint was printed.
    NotStarted,
}

/// Erase the bar line, if one is drawn.
fn clear(out: &mut impl Write, drawn: &mut bool) -> Result<()> {
    if std::mem::take(drawn) {
        write!(out, "\r\x1b[K")?;
    }
    Ok(())
}

/// The closing report for a settled status page: the summary line, or the failure as an error.
pub(crate) fn conclude(out: &mut impl Write, page: &str, snapshot: &Snapshot) -> Result<()> {
    if snapshot.failed {
        bail!("build failed: {}", snapshot.last);
    }
    match Outcome::find(page) {
        Some(outcome) => writeln!(out, "{}", outcome.summary())?,
        None => writeln!(out, "Done: {}", snapshot.last)?,
    }
    Ok(())
}

/// Follow the build behind `poll` until it settles.
///
/// `poll` returns the status page text, or `None` when the resident does not serve the
/// workspace. A running build is followed until a new outcome is recorded; a failure ends
/// the session with an error carrying the cause. `interrupt` resolving (Ctrl-C) prints the
/// resume hint and returns [`Interrupted`]. Three consecutive failed polls end the session
/// with an error that says the build may still be running.
pub(crate) async fn follow<W, F, Fut>(
    out: &mut W,
    options: &Options,
    mut poll: F,
    interrupt: impl Future<Output = ()>,
) -> Result<Ended>
where
    W: Write,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<String>>>,
{
    let mut interrupt = std::pin::pin!(interrupt);
    let began = Instant::now();
    let mut baseline: Option<u64> = None;
    let mut high = 0u8;
    let mut drawn = false;
    let mut printed: Option<(Instant, String)> = None;
    let mut failures = 0;
    loop {
        let reading = tokio::select! {
            biased;
            () = &mut interrupt => {
                clear(out, &mut drawn)?;
                writeln!(out, "{RESUME}")?;
                out.flush()?;
                return Err(Interrupted.into());
            }
            reading = poll() => reading,
        };
        let page = match reading {
            Ok(Some(page)) => {
                failures = 0;
                page
            }
            other => {
                failures += 1;
                if failures >= 3 {
                    clear(out, &mut drawn)?;
                    let cause = match other {
                        Err(error) => format!("{error:#}"),
                        _ => "the resident no longer serves this workspace".into(),
                    };
                    bail!(
                        "lost contact with the resident ({cause}); a running build is not \
                         affected. Resume with `agent-memory status --follow`"
                    );
                }
                tokio::time::sleep(options.poll).await;
                continue;
            }
        };
        let Some(mut snapshot) = Snapshot::find(&page) else {
            clear(out, &mut drawn)?;
            bail!(
                "the resident does not report build progress; update the service to follow \
                 builds, or use `agent-memory status`"
            );
        };
        if baseline.is_none() {
            if !snapshot.running && snapshot.settled > 0 {
                return Ok(Ended::Idle(page));
            }
            baseline = Some(if snapshot.running {
                snapshot.settled
            } else {
                0
            });
        }
        if !snapshot.running && snapshot.settled > baseline.unwrap_or(0) {
            clear(out, &mut drawn)?;
            conclude(out, &page, &snapshot)?;
            out.flush()?;
            return Ok(Ended::Finished);
        }
        if snapshot.running {
            high = high.max(snapshot.percent);
            snapshot.percent = high;
            if options.tty {
                let line = render(&snapshot, options.columns.saturating_sub(1).max(20), true);
                write!(out, "\r{line}\x1b[K")?;
                drawn = true;
            } else {
                let due = printed.as_ref().is_none_or(|(at, phase)| {
                    *phase != snapshot.phase || at.elapsed() >= options.plain_every
                });
                if due {
                    writeln!(out, "{}", render(&snapshot, usize::MAX, false))?;
                    printed = Some((Instant::now(), snapshot.phase.clone()));
                }
            }
            out.flush()?;
        } else if began.elapsed() >= options.start_wait {
            clear(out, &mut drawn)?;
            writeln!(
                out,
                "The build has not started yet. Check it with `agent-memory status --follow` \
                 inside the project."
            )?;
            return Ok(Ended::NotStarted);
        } else if options.tty {
            write!(out, "\rWaiting for the build to start...\x1b[K")?;
            drawn = true;
            out.flush()?;
        }
        tokio::select! {
            biased;
            () = &mut interrupt => {
                clear(out, &mut drawn)?;
                writeln!(out, "{RESUME}")?;
                out.flush()?;
                return Err(Interrupted.into());
            }
            () = tokio::time::sleep(options.poll) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, future::pending};

    use super::*;

    const OPTIONS: Options = Options {
        tty: false,
        columns: 100,
        poll: Duration::from_millis(1),
        plain_every: Duration::from_secs(3600),
        start_wait: Duration::from_secs(5),
    };

    fn page(snapshot: &Snapshot, report: bool) -> String {
        let mut text = format!("Workspace app\nService x\n{}\n", snapshot.line());
        if report {
            text.push_str("{\n  \"mode\": \"full\",\n  \"chunks\": 12,\n  \"files\": 3,\n  \"seconds\": 4.0,\n  \"embedded_chunks\": 0,\n  \"embedding_tokens\": 0\n}\n");
        }
        text
    }

    fn running(phase: &str, percent: u8) -> Snapshot {
        Snapshot {
            v: 1,
            running: true,
            phase: phase.into(),
            percent,
            files_done: 1,
            files_total: 3,
            ..Snapshot::default()
        }
    }

    async fn run(options: &Options, pages: Vec<Result<Option<String>>>) -> (Result<Ended>, String) {
        let pages = RefCell::new(pages.into_iter());
        let mut out = Vec::new();
        let result = follow(
            &mut out,
            options,
            || {
                let next = pages
                    .borrow_mut()
                    .next()
                    .unwrap_or_else(|| Err(anyhow::anyhow!("script ended")));
                async move { next }
            },
            pending(),
        )
        .await;
        (result, String::from_utf8_lossy(&out).into_owned())
    }

    /// A plain session prints a line per phase change and the summary, without redraw codes,
    /// and the shown percent never goes down even if a reading does.
    #[tokio::test]
    async fn plain_session_prints_phases_and_summary() {
        let settled = Snapshot {
            settled: 1,
            last: "full refresh, 12 chunks".into(),
            ..Snapshot::default()
        };
        let (result, text) = run(
            &OPTIONS,
            vec![
                Ok(Some(page(&Snapshot::default(), false))),
                Ok(Some(page(&running("scan", 5), false))),
                Ok(Some(page(&running("scan", 4), false))),
                Ok(Some(page(&running("parse", 20), false))),
                Ok(Some(page(&settled, true))),
            ],
        )
        .await;
        assert_eq!(result.ok(), Some(Ended::Finished));
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].starts_with("5%  scan sources"), "{text}");
        assert!(
            lines[1].starts_with("20%  parse files  1/3 files"),
            "{text}"
        );
        assert_eq!(lines[2], "Done: 12 chunks from 3 files in 4s (full build)");
        assert!(!text.contains('\r') && !text.contains('\x1b'), "{text:?}");
    }

    /// On a terminal the bar is redrawn in place and erased before the summary.
    #[tokio::test]
    async fn terminal_session_redraws_one_line() {
        let settled = Snapshot {
            settled: 1,
            ..Snapshot::default()
        };
        let options = Options {
            tty: true,
            ..OPTIONS
        };
        let (result, text) = run(
            &options,
            vec![
                Ok(Some(page(&running("parse", 12), false))),
                Ok(Some(page(&running("embed", 40), false))),
                Ok(Some(page(&settled, true))),
            ],
        )
        .await;
        assert_eq!(result.ok(), Some(Ended::Finished));
        assert_eq!(text.matches('\n').count(), 1, "{text:?}");
        assert!(text.contains("\r[#"), "{text:?}");
        assert!(text.contains("\r\x1b[KDone: 12 chunks"), "{text:?}");
    }

    /// A failed build ends in an error with the cause; an old failure is not re-reported
    /// as new while a build runs.
    #[tokio::test]
    async fn failure_is_an_error_with_the_cause() {
        let failed = Snapshot {
            settled: 1,
            failed: true,
            last: "first build failed, retrying at the next source check: no base".into(),
            ..Snapshot::default()
        };
        let (result, _) = run(
            &OPTIONS,
            vec![
                Ok(Some(page(&running("scan", 3), false))),
                Ok(Some(page(&failed, false))),
            ],
        )
        .await;
        let error = format!(
            "{:#}",
            result.err().unwrap_or_else(|| anyhow::anyhow!("ok"))
        );
        assert!(
            error.contains("build failed: first build failed"),
            "{error}"
        );
        assert!(error.contains("no base"), "{error}");
    }

    /// With nothing running and an earlier outcome there is nothing to follow.
    #[tokio::test]
    async fn idle_workspace_returns_the_page() {
        let settled = Snapshot {
            settled: 2,
            ..Snapshot::default()
        };
        let first = page(&settled, true);
        let (result, text) = run(&OPTIONS, vec![Ok(Some(first.clone()))]).await;
        assert_eq!(result.ok(), Some(Ended::Idle(first)));
        assert!(text.is_empty());
    }

    /// A build that is already running is followed to its own outcome, not an earlier one.
    #[tokio::test]
    async fn running_build_waits_for_a_new_outcome() {
        let before = Snapshot {
            settled: 1,
            ..running("embed", 50)
        };
        let after = Snapshot {
            settled: 2,
            running: false,
            ..before.clone()
        };
        let finishing = Snapshot {
            running: false,
            ..before.clone()
        };
        let (result, text) = run(
            &OPTIONS,
            vec![
                Ok(Some(page(&before, false))),
                Ok(Some(page(&finishing, true))),
                Ok(Some(page(&after, true))),
            ],
        )
        .await;
        assert_eq!(result.ok(), Some(Ended::Finished));
        assert!(text.contains("Done: 12 chunks"), "{text}");
    }

    /// Repeated poll failures end following with an error that leaves the build alone.
    #[tokio::test]
    async fn lost_resident_ends_following_cleanly() {
        let (result, _) = run(&OPTIONS, vec![Ok(None), Ok(None), Ok(None)]).await;
        let error = format!(
            "{:#}",
            result.err().unwrap_or_else(|| anyhow::anyhow!("ok"))
        );
        assert!(error.contains("lost contact with the resident"), "{error}");
        assert!(error.contains("not affected"), "{error}");
    }

    /// Ctrl-C prints how to resume and reports `Interrupted`.
    #[tokio::test]
    async fn interrupt_prints_the_resume_hint() {
        let mut out = Vec::new();
        let result = follow(
            &mut out,
            &Options {
                tty: true,
                ..OPTIONS
            },
            || async { Ok(Some(page(&running("embed", 50), false))) },
            std::future::ready(()),
        )
        .await;
        assert!(result.is_err_and(|error| error.downcast_ref::<Interrupted>().is_some()));
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("agent-memory status --follow"), "{text}");
        assert!(text.contains("keeps running"), "{text}");
    }

    /// A workspace whose build never starts gets the resume hint after the wait.
    #[tokio::test]
    async fn unstarted_build_gives_up_with_a_hint() {
        let options = Options {
            start_wait: Duration::ZERO,
            ..OPTIONS
        };
        let (result, text) = run(&options, vec![Ok(Some(page(&Snapshot::default(), false)))]).await;
        assert_eq!(result.ok(), Some(Ended::NotStarted));
        assert!(text.contains("has not started yet"), "{text}");
    }
}
