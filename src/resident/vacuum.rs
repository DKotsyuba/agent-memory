//! The resident's daily vacuum scheduler.
//!
//! Once a day, inside the workspace's local-time window (`[notes.vacuum] schedule`), the
//! resident opens a vacuum batch and starts the cleanup agent through Agent Run with the
//! `[agents]` chain of job `vacuum`, falling back on refusal for notes-only runs.
//! A frozen transcript cycle shares that run and requires a pinned subscription route.
//! It runs only when the workspace config opts in with `[agents.jobs.vacuum] enabled = true`.
//!
//! The launch record (`.agent-memory/job-vacuum.json`) is the scheduler's whole state: its
//! key is the window's day, so a day is used once whatever happened, and a started agent is
//! watched until Run reports it finished, then its batch is closed. While an agent
//! runs no other starts, even on a later day. An uncertain transcript-bearing start holds
//! later windows until reconciled, because Run may have admitted that start.
//!
//! Each settled day is also kept as its own private file, `.agent-memory/job-vacuum-<day>.json`
//! (a [`JobRecord`] in the same schema), written by the same save that settles the launch record and never
//! read by the scheduler. It is an audit copy only: it cannot start, retry or hold anything.
//!
//! After a verified consolidation summary the archive records the review. When the
//! workspace's scheduler capability names a principal, assisted promotion follows in
//! split authenticated phases: the archive reserves each draft it derives from the frozen
//! evidence, the resident applies only reservations equal to its own drafts as unverified
//! notes through the single writer, and the archive acknowledges each notes receipt. Each
//! launch first reconciles reservations whose acknowledgement was lost; a failure there
//! refuses the day like a refused preparation.

use std::{path::Path, sync::Arc, time::Duration};

use agent_memory_core::{
    notes::{Limits, NoteError, VacuumSettings, vacuum::Plan},
    redact::Redactor,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike as _};

use super::{Target, WorkspaceState};
use crate::{
    agents::{
        self, AgentsConfig, ConsolidationAnswer, JobLog, JobRecord, JobState, Launch, RunApi,
    },
    consolidation::{
        Scope,
        application::{ApplyRequest, NotesResult, RecoveryRequest},
        daily::{self, Completion, Prepared, Promoted},
    },
};

/// The job name in `[agents.jobs]` and in the launch record.
pub(crate) const JOB: &str = "vacuum";
/// The window when `[notes.vacuum] schedule` is absent.
const DEFAULT_WINDOW: &str = "daily 03:00-05:00";
/// Seconds between scheduler checks.
const TICK: Duration = Duration::from_secs(60);
/// Recovery time for an observed terminal execution before leaving review to the archive.
const COMPLETION_RETRY_MS: i64 = 30 * 60 * 1000;

/// A daily local-time window: a start and a length of at most one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    start: NaiveTime,
    minutes: i64,
}

impl Window {
    /// Parse `daily HH:MM` (a one-hour window) or `daily HH:MM-HH:MM` (may cross midnight).
    pub(crate) fn parse(text: Option<&str>) -> Result<Self> {
        let text = text.unwrap_or(DEFAULT_WINDOW);
        let invalid =
            || format!("invalid [notes.vacuum] schedule {text:?}: use \"daily HH:MM-HH:MM\"");
        let spec = text
            .trim()
            .strip_prefix("daily ")
            .with_context(invalid)?
            .trim();
        let time =
            |part: &str| NaiveTime::parse_from_str(part.trim(), "%H:%M").with_context(invalid);
        let (start, minutes) = match spec.split_once('-') {
            Some((start, end)) => {
                let (start, end) = (time(start)?, time(end)?);
                let minutes = (end - start).num_minutes().rem_euclid(24 * 60);
                ensure!(minutes > 0, invalid());
                (start, minutes)
            }
            None => (time(spec)?, 60),
        };
        Ok(Self { start, minutes })
    }

    fn opens(&self, day: NaiveDate) -> NaiveDateTime {
        day.and_time(self.start)
    }

    fn closes(&self, day: NaiveDate) -> NaiveDateTime {
        self.opens(day) + chrono::Duration::minutes(self.minutes)
    }

    /// The day whose window contains `now`: the date the window opened on.
    pub(crate) fn containing(&self, now: NaiveDateTime) -> Option<NaiveDate> {
        [now.date().pred_opt(), Some(now.date())]
            .into_iter()
            .flatten()
            .find(|day| self.opens(*day) <= now && now < self.closes(*day))
    }

    /// When the next unused window opens (or `now` when one is open and unused).
    pub(crate) fn next(&self, now: NaiveDateTime, used: Option<NaiveDate>) -> NaiveDateTime {
        let mut day = now.date().pred_opt().unwrap_or(now.date());
        loop {
            if self.closes(day) > now && Some(day) != used {
                return self.opens(day).max(now);
            }
            match day.succ_opt() {
                Some(next) => day = next,
                None => return self.opens(day),
            }
        }
    }

    fn describe(&self) -> String {
        let end = self.start + chrono::Duration::minutes(self.minutes);
        format!(
            "daily {:02}:{:02}-{:02}:{:02}",
            self.start.hour(),
            self.start.minute(),
            end.hour(),
            end.minute()
        )
    }
}

/// What the scheduler needs from the notes store.
pub(crate) trait Batches {
    /// Settle assisted-promotion reservations whose acknowledgement was lost.
    fn reconcile(&self, workspace: &str) -> Result<()>;
    /// Freeze a provisioned transcript cycle and check its subscription budget.
    fn prepare(&self, workspace: &str, day: &str) -> Result<Prepared>;
    /// Recheck the same authorized evidence just before sending it to Run.
    fn revalidate(&self, workspace: &str, day: &str, id: &str, appendix: &str) -> Result<()>;
    /// `notes vacuum apply`: open a batch when due.
    fn apply(&self, force: bool) -> Result<Plan>;
    /// Bind the Run execution to the batch.
    fn bind(&self, batch: &str, execution: &str) -> Result<()>;
    /// Close the batch; returns its summary.
    fn close(&self, batch: &str, reason: &str, execution: Option<&str>) -> Result<String>;
    /// Replay archive completion against the same cycle and exact Run summary.
    fn complete(&self, workspace: &str, day: &str, id: &str, summary: &str) -> Result<Completion>;
    /// Apply the archive-reserved drafts as unverified notes through the resident writer
    /// and acknowledge them; `None` keeps the cycle preview-only.
    fn promote(&self, workspace: &str, completion: &Completion) -> Result<Option<Promoted>>;
}

/// One workspace's configuration as the scheduler reads it on a tick.
pub(crate) struct Inputs<'a> {
    pub workspace: &'a str,
    pub workdir: &'a Path,
    pub agents: Option<&'a AgentsConfig>,
    pub settings: &'a VacuumSettings,
}

/// What one scheduler step publishes: the human status lines and the structured snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub lines: Vec<String>,
    pub snapshot: Snapshot,
}

/// The scheduler's state for the structured status (`result.data.vacuum`), without agent
/// ids, paths or raw error text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// Whether the workspace opted in with `[agents.jobs.vacuum] enabled = true`.
    pub enabled: bool,
    /// The model chain, primary first; empty when off or when the allowlist leaves none.
    pub models: Vec<String>,
    /// The daily window; `None` when off or when the schedule is invalid.
    pub window: Option<String>,
    /// When the next unused window opens (unix ms); `None` when off or unknown.
    pub next_at_ms: Option<i64>,
    /// The latest scheduler attempt from the launch record.
    pub last_run: Option<LastRun>,
}

/// The latest scheduler attempt as the launch record holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastRun {
    /// [`JobState::as_str`]: `starting`, `running`, `refused`, `failed`, `skipped` or
    /// `finished` (notes-only observes disappearance; consolidation verifies completion).
    pub state: &'static str,
    /// The model Run admitted; `None` when no start was admitted.
    pub model: Option<String>,
    pub started_at_ms: i64,
    /// When the record settled; `None` while starting or running.
    pub finished_at_ms: Option<i64>,
    /// The vacuum batch of the attempt; internal, never published.
    pub batch: Option<String>,
}

/// One scheduler step at local time `now`; returns the status lines and snapshot.
/// `to_ms` converts a local time to unix ms (`None` for a time the zone skips).
pub(crate) fn tick(
    inputs: &Inputs<'_>,
    log: &JobLog,
    run: &dyn RunApi,
    batches: &dyn Batches,
    (now, now_ms): (NaiveDateTime, i64),
    to_ms: &dyn Fn(NaiveDateTime) -> Option<i64>,
) -> Result<Status> {
    let _lease = log.lease(JOB)?;
    let enabled = agents::enabled(inputs.agents, JOB);
    let mut record = log.load(JOB)?;
    let mut watch_error = None;
    if let Some(rec) = record.as_mut() {
        match rec.state {
            JobState::Started => match rec.agent_id.clone() {
                Some(agent) if rec.consolidation_cycle.is_some() => {
                    match run.consolidation_answer(&agent) {
                        Ok(ConsolidationAnswer::Active) => {}
                        Ok(answer) => finish_consolidation(
                            inputs.workspace,
                            rec,
                            batches,
                            &agent,
                            answer,
                            log,
                            now_ms,
                        )?,
                        Err(_) if rec.consolidation_retry_since.is_some() => retry_completion(
                            rec,
                            log,
                            now_ms,
                            "cannot re-read the sealed consolidation summary",
                        )?,
                        Err(error) => watch_error = Some(format!("{error:#}")),
                    }
                }
                Some(agent) => match run.active(&agent) {
                    Ok(true) => {}
                    Ok(false) => match run.consolidation_answer(&agent) {
                        Ok(ConsolidationAnswer::Active) => {}
                        answer => finish(rec, batches, &agent, answer, log, now_ms)?,
                    },
                    Err(error) => watch_error = Some(format!("{error:#}")),
                },
                None => {
                    rec.state = JobState::Failed;
                    rec.stage = Some("admission".into());
                    rec.result = Some("started without an agent id".into());
                    log.save(rec)?;
                }
            },
            JobState::Starting => {
                if let Some(batch) = &rec.context {
                    let _ = batches.close(batch, "launch interrupted", None);
                }
                rec.consolidation_interrupted = rec.consolidation_cycle.is_some();
                rec.state = JobState::Failed;
                rec.stage = Some("interrupted".into());
                rec.result = Some(
                    "interrupted: the resident stopped before Run answered the start; not retried"
                        .into(),
                );
                rec.updated_at = now_ms;
                log.save(rec)?;
            }
            _ => {}
        }
    }
    let running = record
        .as_ref()
        .is_some_and(|rec| rec.state == JobState::Started);
    let unresolved = record
        .as_ref()
        .is_some_and(JobRecord::consolidation_admission_unresolved);
    let window = Window::parse(inputs.settings.schedule.as_deref());
    if enabled
        && !running
        && !unresolved
        && let Ok(window) = &window
        && let Some(day) = window.containing(now)
        && record.as_ref().is_none_or(|rec| rec.key != day.to_string())
    {
        // Before another day replaces it, a record written before histories existed
        // (or one the audit could not write) gets its day's file. The same audit rule
        // as every save: it cannot fail the launch and starts nothing.
        if let Some(prior) = &record
            && let Some(history) = prior.history()
            && log.archive(&history).is_err()
        {
            eprintln!("job {JOB}: could not write the history of {}", prior.key);
        }
        record = Some(launch(inputs, log, run, batches, &day.to_string(), now_ms)?);
    }
    let snapshot = snapshot(
        inputs,
        enabled,
        window.as_ref().ok(),
        record.as_ref(),
        now,
        to_ms,
    );
    let lines = status(inputs, enabled, window, record.as_ref(), watch_error, now);
    Ok(Status { lines, snapshot })
}

/// The structured counterpart of [`status`].
fn snapshot(
    inputs: &Inputs<'_>,
    enabled: bool,
    window: Option<&Window>,
    record: Option<&JobRecord>,
    now: NaiveDateTime,
    to_ms: &dyn Fn(NaiveDateTime) -> Option<i64>,
) -> Snapshot {
    let window = window.filter(|_| enabled);
    let models = if enabled {
        agents::chain_for(inputs.agents, JOB)
            .map(|chain| chain.iter().map(ToString::to_string).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let next_at_ms = window
        .filter(|_| !record.is_some_and(JobRecord::consolidation_admission_unresolved))
        .and_then(|window| {
            let used = record.and_then(|record| record.key.parse::<NaiveDate>().ok());
            to_ms(window.next(now, used))
        });
    let last_run = record.map(|record| LastRun {
        state: record.state.as_str(),
        model: record.model.clone(),
        started_at_ms: record.started_at,
        finished_at_ms: (!matches!(record.state, JobState::Starting | JobState::Started))
            .then_some(record.updated_at),
        batch: record.context.clone(),
    });
    Snapshot {
        enabled,
        models,
        window: window.map(Window::describe),
        next_at_ms,
        last_run,
    }
}

/// `result.data.vacuum` of the first status page: the scheduler snapshot with operation
/// counts read from the notes store. A count the store cannot answer is `null`;
/// `last_completed` names a model only when the launch record of that batch holds one.
pub(crate) fn data(snapshot: &Snapshot, notes: Option<&rusqlite::Connection>) -> serde_json::Value {
    use agent_memory_core::notes::vacuum as store;
    let last_run = snapshot.last_run.as_ref().map(|run| {
        let stats = run
            .batch
            .as_deref()
            .zip(notes)
            .and_then(|(batch, conn)| store::batch_stats(conn, batch).ok().flatten());
        run_value(
            run.state,
            run.model.as_deref(),
            (Some(run.started_at_ms), run.finished_at_ms),
            stats.as_ref(),
        )
    });
    let last_completed = notes
        .and_then(|conn| store::last_completed(conn).ok().flatten())
        .map(|stats| {
            let model = snapshot
                .last_run
                .as_ref()
                .filter(|run| run.batch.as_deref() == Some(stats.batch.as_str()))
                .and_then(|run| run.model.as_deref());
            // Only the reasons Memory itself writes; a caller's free-text reason is not shown.
            let state = stats
                .closed_reason
                .as_deref()
                .filter(|reason| matches!(*reason, "finished" | "deadline"))
                .unwrap_or("closed");
            run_value(
                state,
                model,
                (Some(stats.started_at), stats.finished_at),
                Some(&stats),
            )
        });
    serde_json::json!({
        "enabled": snapshot.enabled,
        "models": snapshot.models,
        "window": snapshot.window,
        "next_at_ms": snapshot.next_at_ms,
        "last_run": last_run,
        "last_completed": last_completed,
    })
}

/// One `Run` object of `result.data.vacuum`; counts are `null` without the batch's stats.
fn run_value(
    state: &str,
    model: Option<&str>,
    (started_at_ms, finished_at_ms): (Option<i64>, Option<i64>),
    stats: Option<&agent_memory_core::notes::vacuum::BatchStats>,
) -> serde_json::Value {
    serde_json::json!({
        "state": state,
        "model": model,
        "started_at_ms": started_at_ms,
        "finished_at_ms": finished_at_ms,
        "actions": stats.map(|stats| stats.actions),
        "max_actions": stats.map(|stats| stats.max_actions),
        "by_action": stats.map(|stats| &stats.by_action),
    })
}

/// Close the batch of an ended notes-only agent and record the notes summary. An agent
/// without a successful sealed answer is a failed job, not a finished one.
fn finish(
    rec: &mut JobRecord,
    batches: &dyn Batches,
    agent: &str,
    answer: Result<ConsolidationAnswer>,
    log: &JobLog,
    now_ms: i64,
) -> Result<()> {
    let summary = match &rec.context {
        Some(batch) => match batches.close(batch, "finished", Some(agent)) {
            Ok(summary) => summary,
            Err(error) => {
                rec.stage = Some("close".into());
                format!("agent finished; closing {batch} failed: {error:#}")
            }
        },
        None => "agent finished".into(),
    };
    (rec.state, rec.result) = match answer {
        Ok(ConsolidationAnswer::Verified(_)) => (JobState::Finished, Some(summary)),
        // The changes are already journaled; an unreadable answer only hides the outcome.
        Err(_) => (
            JobState::Finished,
            Some(format!("{summary}; agent outcome unknown")),
        ),
        Ok(_) => {
            rec.stage = Some("agent".into());
            (
                JobState::Failed,
                Some(format!("{summary}; the agent did not succeed")),
            )
        }
    };
    rec.updated_at = now_ms;
    log.save(rec)
}

/// Close the batch, then replay archive completion and assisted promotion from the
/// same sealed answer. Definite promotion refusals settle the job immediately,
/// while transient completion failures remain eligible for retry.
fn finish_consolidation(
    workspace: &str,
    rec: &mut JobRecord,
    batches: &dyn Batches,
    agent: &str,
    answer: ConsolidationAnswer,
    log: &JobLog,
    now_ms: i64,
) -> Result<()> {
    let cycle = rec
        .consolidation_cycle
        .as_deref()
        .context("missing consolidation cycle")?;
    let batch = rec
        .context
        .as_deref()
        .context("missing consolidation vacuum batch")?;
    let result: std::result::Result<(JobState, String), &str> = (|| {
        let note_summary = batches
            .close(batch, "finished", Some(agent))
            .map_err(|_| "cannot close the consolidation vacuum batch")?;
        let ConsolidationAnswer::Verified(summary) = answer else {
            return Ok((
                JobState::Failed,
                "no successful sealed consolidation summary".into(),
            ));
        };
        let completion = batches
            .complete(workspace, &rec.key, cycle, &summary)
            .map_err(|_| "cannot complete the archived consolidation review")?;
        let promoted = match batches.promote(workspace, &completion) {
            Ok(promoted) => promoted,
            Err(error)
                if error.downcast_ref::<NoteError>().is_some_and(|note| {
                    note.code == "note_conflict" && note.field.as_deref() == Some("external_id")
                }) =>
            {
                return Ok((JobState::Failed,
                    "Promotion stopped on an external ID conflict. The archived review remains available for manual correction.".into()));
            }
            Err(_) => {
                return Err(
                    "cannot apply unverified promotions; archived review remains available",
                );
            }
        };
        Ok((
            JobState::Finished,
            consolidation_summary(&note_summary, promoted.as_ref()),
        ))
    })();
    match result {
        Ok((state, summary)) => {
            rec.state = state;
            // The kept history carries no result text, so the fixed stage is the only
            // explanation it gets of a missing sealed answer.
            rec.stage = (state == JobState::Failed).then(|| "completion".into());
            rec.result = Some(summary);
            rec.consolidation_retry_since = None;
        }
        Err(reason) => return retry_completion(rec, log, now_ms, reason),
    }
    rec.updated_at = now_ms;
    log.save(rec)
}

/// The job result after a completed consolidation: the vacuum summary and what assisted
/// promotion did, or that the review stays preview-only.
fn consolidation_summary(notes: &str, promoted: Option<&Promoted>) -> String {
    match promoted {
        Some(promoted) => format!(
            "{notes}; consolidation: {} unverified added, {} already recorded",
            promoted.added,
            promoted.skipped + promoted.recorded
        ),
        None => format!("{notes}; consolidation review archived, assisted promotion off"),
    }
}

/// Keep the same daily job pending during transient completion failures.
fn retry_completion(rec: &mut JobRecord, log: &JobLog, now_ms: i64, reason: &str) -> Result<()> {
    let first = *rec.consolidation_retry_since.get_or_insert(now_ms);
    if now_ms.saturating_sub(first) >= COMPLETION_RETRY_MS {
        rec.state = JobState::Failed;
        rec.stage = Some("completion".into());
        rec.result = Some(format!("{reason}; completion retry window expired"));
    } else {
        rec.result = Some(format!("{reason}; completion will retry"));
    }
    rec.updated_at = now_ms;
    log.save(rec)
}

/// Open a batch and start the agent for `day`. The day is used whatever the outcome.
fn launch(
    inputs: &Inputs<'_>,
    log: &JobLog,
    run: &dyn RunApi,
    batches: &dyn Batches,
    day: &str,
    now_ms: i64,
) -> Result<JobRecord> {
    // `stage` names the step for the day's history; the history keeps no result of a
    // step that failed with an error, so those results need no label of their own.
    let settle = |state: JobState,
                  result: String,
                  cycle: Option<&str>,
                  stage: Option<&str>|
     -> Result<JobRecord> {
        let mut record = JobRecord::new(JOB, day, None, now_ms);
        record.consolidation_cycle = cycle.map(str::to_owned);
        record.state = state;
        record.stage = stage.map(str::to_owned);
        record.result = Some(result);
        log.save(&record)?;
        Ok(record)
    };
    if batches.reconcile(inputs.workspace).is_err() {
        return settle(
            JobState::Refused,
            "consolidation reconciliation refused".into(),
            None,
            Some("reconciliation"),
        );
    }
    let consolidation = match batches.prepare(inputs.workspace, day) {
        Ok(Prepared::Unprovisioned) => None,
        Ok(Prepared::Empty) => {
            return settle(
                JobState::Skipped,
                "no uncovered consolidation evidence".into(),
                None,
                None,
            );
        }
        Ok(Prepared::Ready { id, appendix }) => Some((id, appendix)),
        Err(error) => {
            let stage = daily::stage(&error).unwrap_or("preparation");
            return settle(
                JobState::Refused,
                format!("consolidation {stage} refused"),
                None,
                Some(stage),
            );
        }
    };
    let cycle = consolidation.as_ref().map(|(id, _)| id.as_str());
    let route = if cycle.is_some() {
        agents::consolidation_choice(inputs.agents, JOB).map(drop)
    } else {
        agents::chain_for(inputs.agents, JOB).map(drop)
    };
    if let Err(error) = route {
        return settle(
            JobState::Refused,
            format!("{error:#}"),
            cycle,
            Some("model_chain"),
        );
    }
    let plan = match batches.apply(cycle.is_some()) {
        Ok(plan) => plan,
        Err(error) => {
            return settle(
                JobState::Failed,
                format!("vacuum apply failed: {error:#}"),
                cycle,
                Some("vacuum_apply"),
            );
        }
    };
    let Some(batch) = plan.batch_id.clone().filter(|_| plan.due) else {
        return settle(
            JobState::Skipped,
            format!("not due: {}", plan.reason),
            cycle,
            None,
        );
    };
    let mut task = plan.brief;
    if let Some((id, appendix)) = &consolidation {
        if batches
            .revalidate(inputs.workspace, day, id, appendix)
            .is_err()
        {
            let _ = batches.close(&batch, "consolidation evidence recheck refused", None);
            return settle(
                JobState::Refused,
                "consolidation evidence recheck refused".into(),
                cycle,
                Some("evidence_recheck"),
            );
        }
        task.push_str(appendix);
    }
    let name = format!("({:.48}) memory vacuum", inputs.workspace);
    let mut record = agents::start_job(
        log,
        run,
        inputs.agents,
        &Launch {
            job: JOB,
            profile: &inputs.settings.run_profile,
            task: &task,
            workdir: inputs.workdir,
            name: &name,
            key: day,
            context: Some(batch.clone()),
            consolidation_cycle: cycle,
        },
        now_ms,
    )?;
    match (&record.state, record.agent_id.clone()) {
        (JobState::Started, Some(agent)) => {
            if let Err(error) = batches.bind(&batch, &agent) {
                record.result = Some(format!("binding {batch} failed: {error:#}"));
                log.save(&record)?;
            }
        }
        (state, _) => {
            let reason = if *state == JobState::Refused {
                "launch refused"
            } else {
                "launch failed"
            };
            let _ = batches.close(&batch, reason, None);
        }
    }
    Ok(record)
}

/// Status lines: the configuration, the last launch and the next due time.
fn status(
    inputs: &Inputs<'_>,
    enabled: bool,
    window: Result<Window>,
    record: Option<&JobRecord>,
    watch_error: Option<String>,
    now: NaiveDateTime,
) -> Vec<String> {
    if !enabled && record.is_none() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if enabled {
        let models = match agents::chain_for(inputs.agents, JOB) {
            Ok(chain) => chain
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" → "),
            Err(error) => format!("{error:#}"),
        };
        match &window {
            Ok(window) => lines.push(format!("Vacuum {}, models {models}", window.describe())),
            Err(error) => lines.push(format!("Vacuum: {error:#}")),
        }
    } else {
        lines.push(format!(
            "Vacuum off (set [agents.jobs.{JOB}] enabled = true to schedule it)"
        ));
    }
    if let Some(record) = record {
        lines.push(format!("  last run {}", record.describe()));
    }
    if let Some(error) = watch_error {
        lines.push(format!("  cannot check the running agent: {error}"));
    }
    if record.is_some_and(JobRecord::consolidation_admission_unresolved) {
        lines.push(
            "  next launch held until the uncertain consolidation admission is resolved".into(),
        );
    } else if enabled && let Ok(window) = window {
        let used = record.and_then(|record| record.key.parse::<NaiveDate>().ok());
        let next = window.next(now, used);
        let mut line = format!("  next due {}", next.format("%Y-%m-%d %H:%M"));
        if record.is_some_and(|record| record.state == JobState::Started) {
            line.push_str(" (after the running agent finishes)");
        }
        lines.push(line);
    }
    lines
}

/// The notes store of a served workspace, through its single writer.
struct Store<'a> {
    target: &'a Target,
    writer: &'a crate::notes::Writer,
}

impl Store<'_> {
    /// The credential filter and workspace limits the single writer opens its session with.
    fn setup(&self) -> Result<(Redactor, Limits)> {
        let (_, redactor) = self.target.context(false)?;
        let limits = crate::config::notes_limits(
            &self.target.workspace,
            self.target.service_config.as_deref(),
        )?;
        Ok((redactor, limits))
    }

    /// The resident itself as the writer's peer.
    fn caller(&self) -> crate::notes::Caller<'_> {
        let uid = rustix::process::geteuid().as_raw();
        #[cfg(feature = "source-run")]
        let run_home = self
            .target
            .workspace
            .run
            .enabled
            .then_some(self.target.workspace.run.home.as_path());
        #[cfg(not(feature = "source-run"))]
        let run_home = None;
        crate::notes::Caller {
            scheduler: true,
            #[cfg(target_os = "linux")]
            peer: None,
            uid,
            owner: uid,
            run_home,
        }
    }

    /// Use the same single writer and workspace limits as resident note mutations.
    fn write(&self, method: agent_memory_mcp::Method) -> Result<agent_memory_mcp::Page> {
        self.writer.write(
            &self.target.workspace,
            || self.setup(),
            method,
            self.caller(),
        )
    }

    fn call(&self, args: agent_memory_mcp::NoteVacuumArgs) -> Result<serde_json::Value> {
        let page = self.write(agent_memory_mcp::Method::NoteVacuum(args))?;
        let data = page.data.context("vacuum method returned no data")?;
        if data.get("error").is_some() {
            bail!("{}", page.text.trim_end_matches('\n'));
        }
        Ok(data)
    }
}

/// The notes-side promotion phases run through the resident's single writer.
impl daily::Notes for Store<'_> {
    fn apply(
        &self,
        scope: &Scope,
        request: &ApplyRequest,
        completion: &Completion,
    ) -> Result<NotesResult> {
        self.writer.apply_promotion(
            &self.target.workspace,
            || self.setup(),
            self.caller(),
            scope,
            request,
            completion,
        )
    }

    fn recover(&self, scope: &Scope, request: &RecoveryRequest) -> Result<Option<NotesResult>> {
        self.writer
            .recover_promotion(&self.target.workspace, || self.setup(), scope, request)
    }
}

impl Batches for Store<'_> {
    fn reconcile(&self, workspace: &str) -> Result<()> {
        self.writer
            .reconcile_dependencies(&self.target.workspace, || self.setup())?;
        daily::reconcile(workspace, self).map(drop)
    }

    fn prepare(&self, workspace: &str, day: &str) -> Result<Prepared> {
        daily::prepare(workspace, day)
    }

    fn revalidate(&self, workspace: &str, day: &str, id: &str, appendix: &str) -> Result<()> {
        daily::revalidate(workspace, day, id, appendix)
    }

    fn apply(&self, force: bool) -> Result<Plan> {
        Ok(serde_json::from_value(self.call(
            agent_memory_mcp::NoteVacuumArgs {
                action: "apply".into(),
                force,
                ..Default::default()
            },
        )?)?)
    }

    fn bind(&self, batch: &str, execution: &str) -> Result<()> {
        self.call(agent_memory_mcp::NoteVacuumArgs {
            action: "bind".into(),
            batch: Some(batch.into()),
            execution: Some(execution.into()),
            ..Default::default()
        })
        .map(drop)
    }

    fn close(&self, batch: &str, reason: &str, execution: Option<&str>) -> Result<String> {
        let data = self.call(agent_memory_mcp::NoteVacuumArgs {
            action: "close".into(),
            batch: Some(batch.into()),
            execution: execution.map(str::to_owned),
            reason: Some(reason.into()),
            ..Default::default()
        })?;
        Ok(data["summary"].as_str().unwrap_or_default().to_owned())
    }

    fn complete(&self, workspace: &str, day: &str, id: &str, summary: &str) -> Result<Completion> {
        daily::complete(workspace, day, id, summary)
    }

    fn promote(&self, workspace: &str, completion: &Completion) -> Result<Option<Promoted>> {
        daily::promote(workspace, completion, self)
    }
}

/// Local archive maintenance is authorized by its own server-side capability.
/// Keep model admission off and do not create a vacuum job for a local-only workspace.
fn archive_only_status(enabled: bool, existing: bool, line: &mut Option<String>) -> Option<Status> {
    (!enabled && !existing).then(|| Status {
        lines: line.take().into_iter().collect(),
        snapshot: Snapshot::default(),
    })
}

#[test]
fn local_archive_maintenance_keeps_model_jobs_off() {
    let mut line = Some("Archive maintenance: done".to_owned());
    let result = archive_only_status(false, false, &mut line);
    assert!(result.is_some_and(
        |status| !status.snapshot.enabled && status.lines == ["Archive maintenance: done"]
    ));
    assert!(
        archive_only_status(false, false, &mut None).is_some_and(|status| status.lines.is_empty())
    );
    assert!(archive_only_status(true, false, &mut None).is_none());
    assert!(archive_only_status(false, true, &mut None).is_none());
}

/// One tick for a served workspace, with its config read again so opt-ins and windows take
/// effect without a restart.
#[cfg(feature = "source-run")]
fn tick_target(target: &Target, writer: &crate::notes::Writer) -> Result<Status> {
    let workspace = super::reloaded(&target.workspace)?;
    let enabled = agents::enabled(workspace.agents.as_ref(), JOB);
    let dir = workspace
        .db
        .parent()
        .context("workspace index has no state directory")?;
    let log = JobLog::new(dir);
    let limits = crate::config::notes_limits(&workspace, target.service_config.as_deref())?;
    let run = agents::RunCli {
        binary: workspace.run.binary.clone(),
        home: workspace.run.home.clone(),
        broker_socket: workspace.run.broker_socket.clone(),
    };
    let now = chrono::Local::now().naive_local();
    let mut maintenance = None;
    if let Ok(window) = Window::parse(limits.vacuum.schedule.as_deref())
        && let Some(day) = window.containing(now)
    {
        maintenance = match crate::consolidation::service::scheduled_maintenance(
            &workspace.name,
            &day.to_string(),
            window
                .closes(day)
                .and_local_timezone(chrono::Local)
                .earliest()
                .map_or(0, |t| t.timestamp_millis()),
        ) {
            Ok(Some(report)) => Some(format!("Archive maintenance: {report}")),
            Ok(None) => None,
            Err(_) => Some(
                "Archive maintenance failed; check the archive service and permissions".to_owned(),
            ),
        };
    }
    if let Some(status) = archive_only_status(
        enabled,
        dir.join(format!("job-{JOB}.json")).exists(),
        &mut maintenance,
    ) {
        return Ok(status);
    }
    let mut status = tick(
        &Inputs {
            workspace: &workspace.name,
            workdir: &workspace.root,
            agents: workspace.agents.as_ref(),
            settings: &limits.vacuum,
        },
        &log,
        &run,
        &Store { target, writer },
        (now, agents::now_ms()),
        &|local| {
            use chrono::TimeZone as _;
            chrono::Local
                .from_local_datetime(&local)
                .earliest()
                .map(|at| at.timestamp_millis())
        },
    )?;
    status.lines.extend(maintenance);
    Ok(status)
}

/// Check the schedule every minute and publish the status lines. Never returns; it stops
/// with the workspace's refresh worker.
pub(super) async fn vacuum_worker(
    target: Arc<Target>,
    state: Arc<WorkspaceState>,
    writer: Arc<crate::notes::Writer>,
) {
    #[cfg(not(feature = "source-run"))]
    {
        let _ = (target, state, writer);
        std::future::pending::<()>().await;
    }
    #[cfg(feature = "source-run")]
    loop {
        let (current, notes) = (Arc::clone(&target), Arc::clone(&writer));
        // A failed step publishes no snapshot: its structured status is unavailable.
        let (lines, snapshot) =
            match tokio::task::spawn_blocking(move || tick_target(&current, &notes)).await {
                Ok(Ok(status)) => (status.lines, Some(status.snapshot)),
                Ok(Err(error)) => {
                    let text = format!("Vacuum scheduler error: {error:#}");
                    eprintln!("workspace {} {text}", target.workspace.name);
                    (vec![text], None)
                }
                Err(error) => (vec![format!("Vacuum scheduler failed: {error}")], None),
            };
        state.set_vacuum(lines, snapshot);
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::BTreeSet};

    use super::*;
    use crate::{agents::tests::FakeRun, consolidation::promotion::Candidate};

    #[derive(Default)]
    struct FakeBatches {
        due: bool,
        open: RefCell<u32>,
        bound: RefCell<Vec<(String, String)>>,
        closed: RefCell<Vec<(String, String)>>,
        reconcile_error: bool,
        prepare_error: bool,
        /// The preparation step a fake refusal reports, when it is not the generic one.
        stage: Option<daily::Stage>,
        revalidate_error: bool,
        transcripts: bool,
        empty_archive: bool,
        preview_only: bool,
        calls: RefCell<Vec<&'static str>>,
        reviews: RefCell<Vec<(String, String, String, String)>>,
        saved: RefCell<BTreeSet<String>>,
        fail_candidate_write: RefCell<bool>,
        /// A classified refusal for the second candidate, after the first was saved.
        promotion_error: Option<NoteError>,
    }

    const CYCLE: &str = "0123456789abcdef0123456789abcdef";
    /// Stands in for note evidence or a path that a result may carry.
    const SENTINEL: &str = "SENTINEL note-9 SECRET-EVIDENCE /secret/path";
    const APPENDIX: &str = "\nsynthetic transcript appendix";

    impl Batches for FakeBatches {
        fn reconcile(&self, _: &str) -> Result<()> {
            self.calls.borrow_mut().push("reconcile");
            ensure!(!self.reconcile_error, "synthetic reconciliation failure");
            Ok(())
        }

        fn prepare(&self, _: &str, _: &str) -> Result<Prepared> {
            self.calls.borrow_mut().push("prepare");
            ensure!(
                !self.prepare_error,
                self.stage
                    .map(anyhow::Error::new)
                    .unwrap_or_else(|| anyhow::anyhow!("synthetic secret preparation detail"))
            );
            Ok(if self.transcripts {
                Prepared::Ready {
                    id: CYCLE.into(),
                    appendix: APPENDIX.into(),
                }
            } else if self.empty_archive {
                Prepared::Empty
            } else {
                Prepared::Unprovisioned
            })
        }

        fn revalidate(&self, _: &str, _: &str, id: &str, appendix: &str) -> Result<()> {
            self.calls.borrow_mut().push("revalidate");
            assert_eq!(id, CYCLE);
            assert_eq!(appendix, APPENDIX);
            ensure!(!self.revalidate_error, "synthetic evidence revocation");
            Ok(())
        }

        fn apply(&self, force: bool) -> Result<Plan> {
            self.calls
                .borrow_mut()
                .push(if force { "force" } else { "apply" });
            let due = force || self.due;
            let mut open = self.open.borrow_mut();
            let batch = due.then(|| {
                *open += 1;
                format!("b-{open}")
            });
            Ok(Plan {
                due,
                reason: if due {
                    "12 work items".into()
                } else {
                    format!("3 work items, fewer than min_work 10; {SENTINEL}")
                },
                batch_id: batch,
                workspace: "atlas".into(),
                workdir: "/w".into(),
                model: String::new(),
                effort: String::new(),
                max_actions: 60,
                max_minutes: 20,
                deadline: None,
                work: Vec::new(),
                mcp_args: Vec::new(),
                brief: "tidy the notes".into(),
                brief_version: 1,
            })
        }

        fn bind(&self, batch: &str, execution: &str) -> Result<()> {
            self.bound
                .borrow_mut()
                .push((batch.into(), execution.into()));
            Ok(())
        }

        fn close(&self, batch: &str, reason: &str, _: Option<&str>) -> Result<String> {
            self.closed.borrow_mut().push((batch.into(), reason.into()));
            // Like a real close, the summary carries lines built from note text.
            Ok(format!(
                "vacuum: 2 merge; closed: {reason}\nExperiment conflicts for review\n{SENTINEL}"
            ))
        }

        fn complete(
            &self,
            workspace: &str,
            day: &str,
            id: &str,
            summary: &str,
        ) -> Result<Completion> {
            self.reviews.borrow_mut().push((
                workspace.into(),
                day.into(),
                id.into(),
                summary.into(),
            ));
            Ok(Completion {
                cycle: id.into(),
                proposals: serde_json::Value::Array(Vec::new()),
                candidates: ["first", "second"]
                    .into_iter()
                    .map(|name| Candidate {
                        category: "fact".into(),
                        title: name.into(),
                        body: "synthetic claim".into(),
                        external_id: name.into(),
                    })
                    .collect(),
            })
        }

        fn promote(&self, _: &str, completion: &Completion) -> Result<Option<Promoted>> {
            if self.preview_only {
                return Ok(None);
            }
            let mut promoted = Promoted::default();
            for candidate in &completion.candidates {
                if candidate.external_id == "second" {
                    ensure!(
                        !*self.fail_candidate_write.borrow(),
                        "synthetic writer failure"
                    );
                    if let Some(error) = &self.promotion_error {
                        return Err(
                            anyhow::Error::new(error.clone()).context("synthetic promotion")
                        );
                    }
                }
                let added = self
                    .saved
                    .borrow_mut()
                    .insert(candidate.external_id.clone());
                if added {
                    promoted.added += 1;
                } else {
                    promoted.recorded += 1;
                }
            }
            Ok(Some(promoted))
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        log: JobLog,
        agents: Option<AgentsConfig>,
        settings: VacuumSettings,
    }

    impl Fixture {
        fn new(agents: Option<&str>) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let log = JobLog::new(dir.path());
            let agents = agents.map(toml::from_str).transpose()?;
            Ok(Self {
                _dir: dir,
                log,
                agents,
                settings: VacuumSettings {
                    schedule: Some("daily 03:00-05:00".into()),
                    ..VacuumSettings::default()
                },
            })
        }

        fn enabled() -> Result<Self> {
            Self::new(Some(
                "models = [\"claude/claude-sonnet-5-5:high\", \"glm/glm-5.4:low\"]\n[jobs.vacuum]\nenabled = true",
            ))
        }

        fn consolidation() -> Result<Self> {
            Self::new(Some(
                "models = [\"codex/gpt-6.2-sol:medium\"]\n[jobs.vacuum]\nenabled = true",
            ))
        }

        fn tick(&self, run: &FakeRun, batches: &FakeBatches, at: &str) -> Result<Vec<String>> {
            Ok(self.step(run, batches, at)?.lines)
        }

        /// One tick with UTC as the local zone.
        fn step(&self, run: &FakeRun, batches: &FakeBatches, at: &str) -> Result<Status> {
            let now = NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M")?;
            tick(
                &Inputs {
                    workspace: "atlas",
                    workdir: Path::new("/w"),
                    agents: self.agents.as_ref(),
                    settings: &self.settings,
                },
                &self.log,
                run,
                batches,
                (now, now.and_utc().timestamp_millis()),
                &|local| Some(local.and_utc().timestamp_millis()),
            )
        }
    }

    /// The kept history of `day` and the raw bytes of its file.
    fn kept_bytes(fx: &Fixture, day: &str) -> Result<(JobRecord, Vec<u8>)> {
        let record = fx.log.history(JOB, day)?.context("missing history")?;
        let path = fx.log.dir().join(format!("job-{JOB}-{day}.json"));
        Ok((record, std::fs::read(&path)?))
    }

    /// A day settles, the next day replaces the launch record, and the first day stays
    /// readable while nothing starts again for it.
    #[test]
    fn settled_day_is_kept_when_the_next_day_takes_over() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun::default();
        *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified("done".into()));
        let batches = due();
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert!(fx.log.history(JOB, "2026-12-11")?.is_none(), "not settled");
        let agent = run
            .active
            .borrow()
            .first()
            .context("missing started agent")?
            .clone();
        run.active.borrow_mut().clear();
        fx.tick(&run, &batches, "2026-12-11 03:05")?;
        let settled = fx.log.load(JOB)?.context("missing record")?;
        let (first, bytes) = kept_bytes(&fx, "2026-12-11")?;
        let mut expected = settled.clone();
        expected.result = None;
        assert_eq!(first, expected);
        assert_eq!(first.state, JobState::Finished);
        assert_eq!(first.result, None);
        let settled_text = settled.result.as_deref().unwrap_or_default();
        assert!(
            settled_text.contains(SENTINEL),
            "the launch result is intact"
        );
        assert!(!String::from_utf8_lossy(&bytes).contains("SENTINEL"));
        assert_eq!(first.agent_id.as_deref(), Some(agent.as_str()));
        assert_eq!(first.context.as_deref(), Some("b-1"));
        assert!(bytes.starts_with(b"{\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(fx.log.dir().join("job-vacuum-2026-12-11.json"))?
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }

        // The next day is used once; the kept first day is unchanged and still read.
        fx.tick(&run, &batches, "2026-12-12 03:00")?;
        fx.tick(&run, &batches, "2026-12-12 03:30")?;
        fx.tick(&run, &batches, "2026-12-13 02:00")?;
        let (again, _) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(again, first);
        let current = fx.log.load(JOB)?.context("missing record")?;
        assert_eq!(current.key, "2026-12-12");
        assert_eq!(current.state, JobState::Started);
        assert_eq!(fx.log.history(JOB, "2026-12-12")?, None);
        assert_eq!(run.starts.borrow().len(), 2);
        assert_eq!(fx.log.history(JOB, "2026-12-10")?, None, "no attempt");
        Ok(())
    }

    /// A launch record written before histories existed, by an older resident, is kept
    /// when the next day first takes over; its result stays as it was written.
    #[test]
    fn legacy_record_is_kept_at_the_first_rollover() -> Result<()> {
        let fx = Fixture::enabled()?;
        let legacy = br#"{"job":"vacuum","key":"2026-12-10","consolidation_cycle":null,
            "consolidation_retry_since":null,"consolidation_request_id":null,
            "consolidation_task_sha256":null,"consolidation_interrupted":false,
            "state":"refused","agent_id":null,"model":null,"attempts":[],
            "result":"consolidation preparation or subscription budget refused",
            "started_at":1,"updated_at":2}"#;
        std::fs::write(fx.log.dir().join("job-vacuum.json"), legacy)?;
        let run = FakeRun::default();
        fx.tick(&run, &due(), "2026-12-11 03:00")?;
        let (kept, _) = kept_bytes(&fx, "2026-12-10")?;
        assert_eq!(kept.state, JobState::Refused);
        assert_eq!(kept.stage.as_deref(), Some("preparation_or_budget"));
        assert_eq!(kept.result, None);
        assert_eq!(
            fx.log.load(JOB)?.context("missing record")?.key,
            "2026-12-11"
        );
        assert_eq!(run.starts.borrow().len(), 1);
        Ok(())
    }

    /// Skips, refusals and failures are kept by state with a fixed step code, and the kept
    /// copy holds neither the error text, Run's messages, the task nor the transcript.
    #[test]
    fn skips_refusals_and_failures_are_kept_without_error_text() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let secret = "synthetic secret preparation detail";

        // Budget, archive request and local briefing are three different codes.
        for (stage, code) in [
            (daily::BUDGET, "budget"),
            (daily::ARCHIVE_REQUEST, "archive_request"),
            (daily::BRIEFING, "briefing"),
        ] {
            let fx = Fixture::consolidation()?;
            let batches = FakeBatches {
                prepare_error: true,
                stage: Some(stage),
                ..FakeBatches::default()
            };
            fx.tick(&FakeRun::default(), &batches, "2026-12-11 03:00")?;
            let (kept, bytes) = kept_bytes(&fx, "2026-12-11")?;
            assert_eq!(kept.state, JobState::Refused);
            assert_eq!(kept.stage.as_deref(), Some(code));
            assert_eq!(kept.result, None);
            assert!(!String::from_utf8_lossy(&bytes).contains(secret));
        }

        // A refusal without a step code gets the generic preparation label.
        let batches = FakeBatches {
            prepare_error: true,
            ..FakeBatches::default()
        };
        fx.tick(&FakeRun::default(), &batches, "2026-12-11 03:00")?;
        let (kept, bytes) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(kept.stage.as_deref(), Some("preparation"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(secret), "{text}");

        // An empty archive is a kept skip with Memory's own summary.
        let fx = Fixture::consolidation()?;
        fx.tick(
            &FakeRun::default(),
            &FakeBatches {
                empty_archive: true,
                ..FakeBatches::default()
            },
            "2026-12-11 03:00",
        )?;
        let (kept, _) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(kept.state, JobState::Skipped);
        assert_eq!(kept.result, None);

        // A failed transcript-bearing start: cycle and request ID stay for the joins,
        // Run's message and the refusal detail do not.
        let fx = Fixture::consolidation()?;
        let run = FakeRun {
            fail: true,
            ..FakeRun::default()
        };
        fx.tick(
            &run,
            &FakeBatches {
                transcripts: true,
                ..FakeBatches::default()
            },
            "2026-12-11 03:00",
        )?;
        let (kept, bytes) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(kept.state, JobState::Failed);
        assert_eq!(kept.consolidation_cycle.as_deref(), Some(CYCLE));
        assert_eq!(
            kept.consolidation_request_id.as_deref(),
            Some(run.starts.borrow()[0].1.as_str())
        );
        assert_eq!(kept.attempts[0].detail, None);
        assert!(kept.result.is_none());
        let text = String::from_utf8_lossy(&bytes);
        for hidden in [
            APPENDIX.trim(),
            "broker connection reset",
            "tidy the notes",
            secret,
        ] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }

        // An interrupted launch found after a restart is kept as a failure too.
        let fx = Fixture::consolidation()?;
        fx.log.save(&JobRecord::new(JOB, "2026-12-12", None, 0))?;
        fx.tick(
            &FakeRun::default(),
            &FakeBatches::default(),
            "2026-12-12 03:30",
        )?;
        let (kept, _) = kept_bytes(&fx, "2026-12-12")?;
        assert_eq!(kept.state, JobState::Failed);
        assert_eq!(kept.stage.as_deref(), Some("interrupted"));
        Ok(())
    }

    /// A skip keeps its state and nothing of the store's reason; a later day leaves it
    /// as it is.
    #[test]
    fn skipped_day_is_kept_without_the_store_reason() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun::default();
        let batches = FakeBatches::default();
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        let current = fx.log.load(JOB)?.context("missing skip")?;
        assert_eq!(current.state, JobState::Skipped);
        assert!(
            current
                .result
                .as_deref()
                .is_some_and(|text| text.contains(SENTINEL))
        );
        let (kept, bytes) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(kept.state, JobState::Skipped);
        assert_eq!(kept.result, None);
        assert!(!String::from_utf8_lossy(&bytes).contains("SENTINEL"));
        assert!(run.starts.borrow().is_empty());

        fx.tick(&run, &due(), "2026-12-12 03:00")?;
        assert_eq!(fx.log.history(JOB, "2026-12-11")?, Some(kept));
        assert_eq!(run.starts.borrow().len(), 1);
        Ok(())
    }

    fn due() -> FakeBatches {
        FakeBatches {
            due: true,
            ..FakeBatches::default()
        }
    }

    fn utc_ms(at: &str) -> Result<i64> {
        Ok(NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M")?
            .and_utc()
            .timestamp_millis())
    }

    #[test]
    fn consolidation_forces_one_vacuum_and_replays_the_same_sealed_summary() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            fail_candidate_write: RefCell::new(true),
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert_eq!(
            &*batches.calls.borrow(),
            &["reconcile", "prepare", "force", "revalidate"]
        );
        assert_eq!(batches.bound.borrow().len(), 1);
        assert_eq!(run.starts.borrow()[0].0, agents::CONSOLIDATION_MODEL);
        assert_eq!(&*run.tasks.borrow(), &[format!("tidy the notes{APPENDIX}")]);
        let started = fx.log.load(JOB)?.context("missing launch record")?;
        assert_eq!(started.consolidation_cycle.as_deref(), Some(CYCLE));
        assert!(!serde_json::to_string(&started)?.contains(APPENDIX.trim()));

        let summary = format!(r#"{{"cycle":"{CYCLE}","proposals":[]}}"#);
        *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified(summary.clone()));
        run.active.borrow_mut().clear();
        fx.tick(&run, &batches, "2026-12-11 03:10")?;
        let pending = fx.log.load(JOB)?.context("missing retry record")?;
        assert_eq!(pending.state, JobState::Started);
        assert_eq!(
            pending.consolidation_retry_since,
            Some(utc_ms("2026-12-11 03:10")?)
        );
        assert_eq!(*batches.saved.borrow(), BTreeSet::from(["first".into()]));
        assert!(!serde_json::to_string(&pending)?.contains("proposals"));

        *batches.fail_candidate_write.borrow_mut() = false;
        // The next tick reloads the durable record and replays the same archive completion.
        fx.tick(&run, &batches, "2026-12-11 03:11")?;
        let finished = fx.log.load(JOB)?.context("missing finished record")?;
        assert_eq!(finished.state, JobState::Finished);
        assert_eq!(finished.consolidation_retry_since, None);
        let text = finished.result.as_deref().unwrap_or_default();
        assert!(
            text.ends_with("; consolidation: 1 unverified added, 1 already recorded"),
            "{text}"
        );
        let reviews = batches.reviews.borrow();
        assert_eq!(
            *reviews,
            vec![("atlas".into(), "2026-12-11".into(), CYCLE.into(), summary); 2]
        );
        assert_eq!(
            *batches.saved.borrow(),
            BTreeSet::from(["first".into(), "second".into()])
        );
        assert_eq!(run.starts.borrow().len(), 1);
        Ok(())
    }

    #[test]
    fn consolidation_budget_and_fallback_configuration_fail_before_apply() -> Result<()> {
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            ..FakeBatches::default()
        };
        let fx = Fixture::new(Some(
            "models = [\"codex/gpt-6.2-sol:medium\", \"glm/glm-5.4:low\"]\nallowed = [\"codex/*\"]\n[jobs.vacuum]\nenabled = true",
        ))?;
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert_eq!(&*batches.calls.borrow(), &["reconcile", "prepare"]);
        assert_eq!(
            fx.log.load(JOB)?.context("missing refusal")?.state,
            JobState::Refused
        );

        let fx = Fixture::consolidation()?;
        let denied = FakeBatches {
            prepare_error: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &denied, "2026-12-11 03:00")?;
        assert_eq!(&*denied.calls.borrow(), &["reconcile", "prepare"]);
        assert_eq!(
            fx.log.load(JOB)?.context("missing refusal")?.state,
            JobState::Refused
        );
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn empty_provisioned_archive_cannot_trigger_an_unguarded_run() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            empty_archive: true,
            ..due()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        let skipped = fx.log.load(JOB)?.context("missing skip record")?;
        assert_eq!(skipped.state, JobState::Skipped);
        assert_eq!(&*batches.calls.borrow(), &["reconcile", "prepare"]);
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn evidence_revoked_after_preparation_never_reaches_run() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            revalidate_error: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        let refused = fx.log.load(JOB)?.context("missing evidence refusal")?;
        assert_eq!(refused.state, JobState::Refused);
        assert_eq!(
            batches.closed.borrow()[0].1,
            "consolidation evidence recheck refused"
        );
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn uncertain_consolidation_admission_holds_later_windows() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun {
            fail: true,
            ..FakeRun::default()
        };
        let batches = FakeBatches {
            transcripts: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        let record = fx.log.load(JOB)?.context("missing failed admission")?;
        assert_eq!(record.state, JobState::Failed);
        assert_eq!(record.consolidation_cycle.as_deref(), Some(CYCLE));
        assert_eq!(
            record.consolidation_request_id.as_deref(),
            Some(run.starts.borrow()[0].1.as_str())
        );
        assert_eq!(
            record.consolidation_task_sha256.as_deref().map(str::len),
            Some(64)
        );
        assert_eq!(batches.closed.borrow()[0].1, "launch failed");

        fx.tick(&run, &batches, "2026-12-11 03:01")?;
        let next = fx.step(&run, &batches, "2026-12-12 03:00")?;
        assert_eq!(next.snapshot.next_at_ms, None);
        assert!(
            next.lines
                .iter()
                .any(|line| line.contains("next launch held"))
        );
        assert_eq!(run.starts.borrow().len(), 1);
        assert!(batches.reviews.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_consolidation_holds_later_windows_without_a_receipt() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches::default();
        let mut record = JobRecord::new(JOB, "2026-12-11", None, 0);
        record.consolidation_cycle = Some(CYCLE.into());
        fx.log.save(&record)?;

        fx.tick(&run, &batches, "2026-12-12 03:00")?;

        let persisted = fx.log.load(JOB)?.context("missing interrupted record")?;
        assert!(persisted.consolidation_admission_unresolved());
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn overlapping_scheduler_tick_cannot_admit_run() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches::default();
        let _lease = fx.log.lease(JOB)?;

        assert!(fx.tick(&run, &batches, "2026-12-12 03:00").is_err());
        assert!(run.starts.borrow().is_empty());
        assert!(batches.calls.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn unavailable_consolidation_answer_cannot_complete_the_archive() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        run.active.borrow_mut().clear();
        fx.tick(&run, &batches, "2026-12-11 03:01")?;
        assert_eq!(
            fx.log.load(JOB)?.context("missing finish record")?.state,
            JobState::Failed
        );
        // Without its result text the kept day still names the step that failed.
        let (kept, _) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(kept.state, JobState::Failed);
        assert_eq!(kept.stage.as_deref(), Some("completion"));
        assert_eq!(kept.result, None);
        assert_eq!(batches.closed.borrow().len(), 1);
        assert!(batches.reviews.borrow().is_empty());
        assert!(batches.saved.borrow().is_empty());
        Ok(())
    }

    /// External ID conflicts are terminal without exposing the conflicting content.
    /// Other typed note errors still take the existing completion retry path.
    #[test]
    fn consolidation_external_id_conflict_keeps_review_without_retry() -> Result<()> {
        for (code, field, terminal) in [
            ("note_conflict", "external_id", true),
            ("note_conflict", "revision", false),
            ("note_invalid", "external_id", false),
        ] {
            let fx = Fixture::consolidation()?;
            let run = FakeRun::default();
            let batches = FakeBatches {
                transcripts: true,
                promotion_error: Some(NoteError {
                    code,
                    field: Some(field.into()),
                    reason: SENTINEL.into(),
                }),
                ..FakeBatches::default()
            };
            fx.tick(&run, &batches, "2026-12-11 03:00")?;
            run.active.borrow_mut().clear();
            *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified("sealed fixture".into()));
            fx.tick(&run, &batches, "2026-12-11 03:10")?;
            let record = fx.log.load(JOB)?.context("missing completion record")?;
            let result = record
                .result
                .as_deref()
                .context("missing completion result")?;
            assert!(!result.contains(SENTINEL));
            assert_eq!(batches.reviews.borrow().len(), 1);
            assert_eq!(*batches.saved.borrow(), BTreeSet::from(["first".into()]));
            if terminal {
                assert_eq!(record.state, JobState::Failed);
                assert_eq!(record.stage.as_deref(), Some("completion"));
                assert!(record.consolidation_retry_since.is_none());
                assert!(result.contains("archived review remains available for manual correction"));
            } else {
                assert_eq!(record.state, JobState::Started);
                assert!(record.consolidation_retry_since.is_some());
                assert!(result.contains("completion will retry"));
            }
            fx.tick(&run, &batches, "2026-12-11 03:11")?;
            assert_eq!(batches.reviews.borrow().len(), if terminal { 1 } else { 2 });
        }
        Ok(())
    }

    #[test]
    fn consolidation_write_retries_expire_with_archived_review_intact() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            fail_candidate_write: RefCell::new(true),
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        run.active.borrow_mut().clear();
        *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified("sealed fixture".into()));
        fx.tick(&run, &batches, "2026-12-11 03:10")?;
        fx.tick(&run, &batches, "2026-12-11 03:40")?;
        let expired = fx.log.load(JOB)?.context("missing expired record")?;
        assert_eq!(expired.state, JobState::Failed);
        assert!(
            expired
                .describe()
                .contains("archived review remains available")
        );
        assert_eq!(batches.reviews.borrow().len(), 2);
        fx.tick(&run, &batches, "2026-12-11 03:41")?;
        assert_eq!(batches.reviews.borrow().len(), 2);
        assert_eq!(run.starts.borrow().len(), 1);
        Ok(())
    }

    /// Unsettled promotion reservations refuse the day before any preparation or batch.
    #[test]
    fn failed_reconciliation_refuses_the_day_before_preparing() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            reconcile_error: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert_eq!(&*batches.calls.borrow(), &["reconcile"]);
        let record = fx.log.load(JOB)?.context("missing refusal")?;
        assert_eq!(record.state, JobState::Refused);
        assert_eq!(record.consolidation_cycle, None);
        assert!(run.starts.borrow().is_empty());
        fx.tick(&run, &batches, "2026-12-11 03:01")?;
        assert_eq!(&*batches.calls.borrow(), &["reconcile"], "the day is used");
        Ok(())
    }

    /// Without a provisioned principal the archived review finishes preview-only.
    #[test]
    fn preview_only_consolidation_finishes_without_promotion() -> Result<()> {
        let fx = Fixture::consolidation()?;
        let run = FakeRun::default();
        let batches = FakeBatches {
            transcripts: true,
            preview_only: true,
            ..FakeBatches::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        run.active.borrow_mut().clear();
        let summary = format!(r#"{{"cycle":"{CYCLE}","proposals":[]}}"#);
        *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified(summary));
        fx.tick(&run, &batches, "2026-12-11 03:10")?;
        let record = fx.log.load(JOB)?.context("missing finished record")?;
        assert_eq!(record.state, JobState::Finished);
        assert!(
            record
                .result
                .unwrap_or_default()
                .contains("consolidation review archived, assisted promotion off")
        );
        assert!(batches.saved.borrow().is_empty());
        Ok(())
    }

    /// The structured snapshot follows the record: schedule, chain, next window and the
    /// latest attempt, without the agent id.
    #[test]
    fn snapshot_follows_the_record() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun::default();
        let batches = due();
        let idle = fx.step(&run, &batches, "2026-12-11 02:00")?.snapshot;
        assert_eq!(
            idle,
            Snapshot {
                enabled: true,
                models: vec![
                    "claude/claude-sonnet-5-5:high".into(),
                    "glm/glm-5.4:low".into()
                ],
                window: Some("daily 03:00-05:00".into()),
                next_at_ms: Some(utc_ms("2026-12-11 03:00")?),
                last_run: None,
            }
        );
        let running = fx.step(&run, &batches, "2026-12-11 03:00")?.snapshot;
        assert_eq!(running.next_at_ms, Some(utc_ms("2026-12-12 03:00")?));
        let started = utc_ms("2026-12-11 03:00")?;
        assert_eq!(
            running.last_run,
            Some(LastRun {
                state: "running",
                model: Some("claude/claude-sonnet-5-5:high".into()),
                started_at_ms: started,
                finished_at_ms: None,
                batch: Some("b-1".into()),
            })
        );
        run.active.borrow_mut().clear();
        *run.answer.borrow_mut() = Some(ConsolidationAnswer::Verified("done".into()));
        let done = fx.step(&run, &batches, "2026-12-11 03:30")?.snapshot;
        let last = done.last_run.context("last run")?;
        assert_eq!(last.state, "finished");
        assert_eq!(last.finished_at_ms, Some(utc_ms("2026-12-11 03:30")?));
        // An agent that ended without a successful answer is a failed launch.
        let fx = Fixture::enabled()?;
        let blocked = FakeRun::default();
        fx.tick(&blocked, &batches, "2026-12-11 03:00")?;
        blocked.active.borrow_mut().clear();
        fx.tick(&blocked, &batches, "2026-12-11 03:30")?;
        let (failed, _) = kept_bytes(&fx, "2026-12-11")?;
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.stage.as_deref(), Some("agent"));
        // A skipped day keeps no model and no batch.
        let fx = Fixture::enabled()?;
        let skipped = fx.step(&run, &FakeBatches::default(), "2026-12-11 03:00")?;
        let last = skipped.snapshot.last_run.context("last run")?;
        assert_eq!(
            (last.state, last.model, last.batch),
            ("skipped", None, None)
        );
        // Off without a record: nothing scheduled, nothing attempted.
        let fx = Fixture::new(Some("[jobs.vacuum]\nenabled = false"))?;
        let off = fx.step(&run, &batches, "2026-12-11 03:00")?;
        assert_eq!(off.snapshot, Snapshot::default());
        Ok(())
    }

    /// `result.data.vacuum` carries the recorded operation names and counts, the model only
    /// for the batch the record names, nulls for what is unknown, and no agent id.
    #[test]
    fn data_reads_recorded_operations() -> Result<()> {
        use agent_memory_core::notes::{self, vacuum as store, write};
        let dir = tempfile::tempdir()?;
        let mut notes = notes::open_writable(&dir.path().join("notes.sqlite"))?;
        let tx = write::begin(&mut notes)?;
        let fixture = write::add(
            &tx,
            &write::Context {
                redactor: &Redactor::with_key(None)?,
                index: None,
                limits: &Limits::default(),
                now: 0,
                workspace: "atlas",
                batch: None,
            },
            &notes::Author::cli(0),
            &write::Draft {
                category: "fact".into(),
                title: "Vacuum fixture".into(),
                body: "A General note with synthetic vacuum journal history.".into(),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        let settings = VacuumSettings::default();
        let open = |now: i64| -> Result<String> {
            store::plan(&notes, &settings, ("atlas", "/w"), now, true, true)?
                .batch_id
                .context("forced batch")
        };
        let journal = |batch: &str, op: &str| {
            notes.execute(
                "INSERT INTO note_journal(batch_id,at,op,note_id) VALUES(?,1,?,?)",
                rusqlite::params![batch, op, fixture.id],
            )
        };
        let first = open(1_000)?;
        for op in ["merge", "merge", "move_unverified"] {
            journal(&first, op)?;
        }
        notes.execute(
            "UPDATE vacuum_batches SET actions=3 WHERE batch_id=?",
            [&first],
        )?;
        store::close(&notes, &first, 2_000, "finished", Some("ag-hidden-1"))?;
        // A later attempt whose batch is still open: live counts, no completion yet.
        let second = open(3_000)?;
        journal(&second, "reanchor")?;
        let snapshot = Snapshot {
            enabled: true,
            models: vec!["glm/glm-5.4:low".into()],
            window: Some("daily 03:00-05:00".into()),
            next_at_ms: Some(86_400_000),
            last_run: Some(LastRun {
                state: "running",
                model: Some("glm/glm-5.4:low".into()),
                started_at_ms: 3_000,
                finished_at_ms: None,
                batch: Some(second.clone()),
            }),
        };
        let value = data(&snapshot, Some(&notes));
        assert_eq!(
            value,
            serde_json::json!({
                "enabled": true,
                "models": ["glm/glm-5.4:low"],
                "window": "daily 03:00-05:00",
                "next_at_ms": 86_400_000,
                "last_run": {
                    "state": "running",
                    "model": "glm/glm-5.4:low",
                    "started_at_ms": 3_000,
                    "finished_at_ms": null,
                    "actions": 0,
                    "max_actions": settings.max_actions,
                    "by_action": {"reanchor": 1},
                },
                "last_completed": {
                    "state": "finished",
                    "model": null,
                    "started_at_ms": 1_000,
                    "finished_at_ms": 2_000,
                    "actions": 3,
                    "max_actions": settings.max_actions,
                    "by_action": {"merge": 2, "move_unverified": 1},
                },
            })
        );
        let text = value.to_string();
        assert!(!text.contains("ag-") && !text.contains(&first), "{text}");
        // The record of the completed batch names its model.
        let mut finished = snapshot.clone();
        if let Some(run) = finished.last_run.as_mut() {
            run.state = "finished";
            run.batch = Some(first.clone());
        }
        let value = data(&finished, Some(&notes));
        assert_eq!(value["last_completed"]["model"], "glm/glm-5.4:low");
        // Without the notes store every count and the completion are unknown.
        let value = data(&snapshot, None);
        assert_eq!(value["last_run"]["actions"], serde_json::Value::Null);
        assert_eq!(value["last_run"]["by_action"], serde_json::Value::Null);
        assert_eq!(value["last_completed"], serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn windows_parse_and_advance() -> Result<()> {
        let at = |text: &str| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M");
        let window = Window::parse(Some("daily 23:30-01:00"))?;
        assert_eq!(window.describe(), "daily 23:30-01:00");
        let day = |text: &str| text.parse::<NaiveDate>();
        assert_eq!(
            window.containing(at("2026-12-12 00:30")?),
            Some(day("2026-12-11")?)
        );
        assert_eq!(
            window.containing(at("2026-12-11 23:40")?),
            Some(day("2026-12-11")?)
        );
        assert_eq!(window.containing(at("2026-12-11 12:00")?), None);
        assert_eq!(
            window.next(at("2026-12-12 00:30")?, Some(day("2026-12-11")?)),
            at("2026-12-12 23:30")?
        );
        let hour = Window::parse(Some("daily 03:30"))?;
        assert_eq!(hour.describe(), "daily 03:30-04:30");
        assert_eq!(
            hour.next(at("2026-12-11 04:00")?, None),
            at("2026-12-11 04:00")?
        );
        assert_eq!(Window::parse(None)?.describe(), DEFAULT_WINDOW);
        for bad in [
            "03:30",
            "daily",
            "daily 25:00",
            "daily 03:00-03:00",
            "weekly 03:00",
        ] {
            assert!(Window::parse(Some(bad)).is_err(), "{bad}");
        }
        Ok(())
    }

    /// The schedule fires once per day, inside its window only, and watches the agent until
    /// Run stops listing it, then closes its batch.
    #[test]
    fn fires_once_per_day() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun::default();
        let batches = due();
        fx.tick(&run, &batches, "2026-12-11 02:59")?;
        assert!(run.starts.borrow().is_empty(), "before the window");
        let lines = fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert_eq!(run.starts.borrow().len(), 1);
        assert_eq!(run.starts.borrow()[0].2, "(atlas) memory vacuum");
        assert_eq!(batches.bound.borrow()[0].0, "b-1");
        let text = lines.join("\n");
        assert!(
            text.contains(
                "Vacuum daily 03:00-05:00, models claude/claude-sonnet-5-5:high → glm/glm-5.4:low"
            ),
            "{text}"
        );
        assert!(text.contains("last run 2026-12-11 running ag-"), "{text}");
        assert!(
            text.contains("next due 2026-12-12 03:00 (after the running agent finishes)"),
            "{text}"
        );
        run.active.borrow_mut().clear();
        let lines = fx.tick(&run, &batches, "2026-12-11 03:30")?;
        assert_eq!(run.starts.borrow().len(), 1, "one run per day");
        assert_eq!(
            batches.closed.borrow()[0],
            ("b-1".into(), "finished".into())
        );
        let text = lines.join("\n");
        assert!(
            text.contains("finished") && text.contains("vacuum: 2 merge"),
            "{text}"
        );
        fx.tick(&run, &batches, "2026-12-11 04:59")?;
        fx.tick(&run, &batches, "2026-12-12 02:00")?;
        assert_eq!(run.starts.borrow().len(), 1);
        fx.tick(&run, &batches, "2026-12-12 03:01")?;
        assert_eq!(run.starts.borrow().len(), 2, "the next day runs again");
        Ok(())
    }

    #[test]
    fn falls_back_on_refusal() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun {
            refuse: BTreeSet::from(["claude/claude-sonnet-5-5".to_owned()]),
            ..FakeRun::default()
        };
        let batches = due();
        let lines = fx.tick(&run, &batches, "2026-12-11 03:10")?;
        let starts: Vec<String> = run.starts.borrow().iter().map(|s| s.0.clone()).collect();
        assert_eq!(starts, ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"]);
        let record = fx.log.load(JOB)?.context("record")?;
        assert_eq!(record.state, JobState::Started);
        assert_eq!(record.model.as_deref(), Some("glm/glm-5.4:low"));
        assert_eq!(record.context.as_deref(), Some("b-1"));
        let text = lines.join("\n");
        assert!(
            text.contains("refused: claude/claude-sonnet-5-5:high (quota_exhausted)"),
            "{text}"
        );
        // Every model refused: the batch is closed and the day is used.
        let fx = Fixture::enabled()?;
        let run = FakeRun {
            refuse: BTreeSet::from([
                "claude/claude-sonnet-5-5".to_owned(),
                "glm/glm-5.4".to_owned(),
            ]),
            ..FakeRun::default()
        };
        fx.tick(&run, &batches, "2026-12-11 03:10")?;
        assert_eq!(
            fx.log.load(JOB)?.context("record")?.state,
            JobState::Refused
        );
        assert_eq!(
            batches.closed.borrow().last().map(|c| c.1.as_str()),
            Some("launch refused")
        );
        fx.tick(&run, &batches, "2026-12-11 03:20")?;
        assert_eq!(run.starts.borrow().len(), 2, "not retried the same day");
        Ok(())
    }

    /// An agent still running on the next day blocks the next start, and so does an
    /// unanswerable activity check.
    #[test]
    fn no_duplicate_while_active() -> Result<()> {
        let fx = Fixture::enabled()?;
        let run = FakeRun::default();
        let batches = due();
        fx.tick(&run, &batches, "2026-12-11 03:00")?;
        fx.tick(&run, &batches, "2026-12-12 03:00")?;
        assert_eq!(run.starts.borrow().len(), 1);
        let unreachable = FakeRun {
            active_error: true,
            ..FakeRun::default()
        };
        let lines = fx.tick(&unreachable, &batches, "2026-12-13 03:00")?;
        assert!(unreachable.starts.borrow().is_empty());
        assert!(
            lines.join("\n").contains("cannot check the running agent"),
            "{lines:?}"
        );
        assert!(batches.closed.borrow().is_empty());
        Ok(())
    }

    /// A new resident (fresh scheduler, same state directory) neither repeats a day nor
    /// retries a start whose outcome it never saw.
    #[test]
    fn restart_safety() -> Result<()> {
        let fx = Fixture::enabled()?;
        let batches = due();
        let first = FakeRun::default();
        fx.tick(&first, &batches, "2026-12-11 03:00")?;
        first.active.borrow_mut().clear();
        fx.tick(&first, &batches, "2026-12-11 03:20")?;
        // Restart: a new endpoint and batches, the same record.
        let second = FakeRun::default();
        let fresh = due();
        fx.tick(&second, &fresh, "2026-12-11 03:40")?;
        assert!(second.starts.borrow().is_empty());
        // A resident that stopped between `starting` and Run's answer.
        let mut record = JobRecord::new(JOB, "2026-12-12", Some("b-7".into()), 1);
        record.state = JobState::Starting;
        fx.log.save(&record)?;
        let lines = fx.tick(&second, &fresh, "2026-12-12 03:10")?;
        assert!(
            second.starts.borrow().is_empty(),
            "an unknown start is not retried"
        );
        assert_eq!(
            fresh.closed.borrow()[0],
            ("b-7".into(), "launch interrupted".into())
        );
        assert!(lines.join("\n").contains("interrupted"), "{lines:?}");
        assert_eq!(fx.log.load(JOB)?.context("record")?.state, JobState::Failed);
        fx.tick(&second, &fresh, "2026-12-13 03:10")?;
        assert_eq!(second.starts.borrow().len(), 1);
        Ok(())
    }

    /// No `[agents]` section, or a section without the vacuum opt-in, never starts anything
    /// and opens no batch, even inside the window.
    #[test]
    fn disabled_config_does_nothing() -> Result<()> {
        for agents in [
            None,
            Some("models = [\"glm/glm-5.4\"]"),
            Some("[jobs.vacuum]\nenabled = false"),
        ] {
            let fx = Fixture::new(agents)?;
            let run = FakeRun::default();
            let batches = due();
            let lines = fx.tick(&run, &batches, "2026-12-11 03:00")?;
            assert!(run.starts.borrow().is_empty(), "{agents:?}");
            assert_eq!(*batches.open.borrow(), 0, "{agents:?}");
            assert!(lines.is_empty(), "{lines:?}");
            assert!(fx.log.load(JOB)?.is_none());
        }
        Ok(())
    }

    /// An allowlist without any chain model refuses before a batch opens; a plan that is not
    /// due uses the day without starting.
    #[test]
    fn refused_and_skipped_days() -> Result<()> {
        let fx = Fixture::new(Some(
            "allowed = [\"local/*\"]\n[jobs.vacuum]\nenabled = true",
        ))?;
        let run = FakeRun::default();
        let batches = due();
        let lines = fx.tick(&run, &batches, "2026-12-11 03:00")?;
        assert!(run.starts.borrow().is_empty());
        assert_eq!(*batches.open.borrow(), 0);
        assert!(lines.join("\n").contains("refused"), "{lines:?}");
        let fx = Fixture::enabled()?;
        let idle = FakeBatches::default();
        fx.tick(&run, &idle, "2026-12-11 03:00")?;
        let record = fx.log.load(JOB)?.context("record")?;
        assert_eq!(record.state, JobState::Skipped);
        assert!(record.result.unwrap_or_default().contains("min_work"));
        assert!(run.starts.borrow().is_empty());
        Ok(())
    }
}
