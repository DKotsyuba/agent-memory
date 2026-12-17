//! Reconcile references using workspace-local evidence. Unavailable sources produce unknowns.

use agent_memory_core::{notes, redact::Redactor, reference::FileRef, store};
use agent_memory_mcp::{CheckpointDraft, CheckpointLinkKind};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::config::Workspace;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Completed,
    Active,
    Review,
    Recorded,
    Unknown,
}

impl Status {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Active => "active",
            Self::Review => "review",
            Self::Recorded => "recorded",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Snapshot {
    pub(super) checked_at_ms: i64,
    pub(super) runs: Vec<RunObservation>,
    pub(super) experiments: Vec<ExperimentObservation>,
    pub(super) links: Vec<LinkObservation>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct RunObservation {
    pub(super) id: String,
    pub(super) status: Status,
    pub(super) report: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct ExperimentObservation {
    pub(super) id: String,
    pub(super) status: Status,
    pub(super) revision: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct LinkObservation {
    pub(super) reference: String,
    pub(super) kind: CheckpointLinkKind,
    pub(super) available: bool,
}

pub(super) struct Evidence<'a> {
    workspace: &'a Workspace,
    redactor: &'a Redactor,
    index: Option<Connection>,
    notes: Option<Connection>,
    #[cfg(feature = "source-run")]
    runs: Option<agent_memory_source_run::CheckpointRuns>,
    #[cfg(feature = "source-run")]
    membership: Option<super::membership::Membership<'a>>,
    #[cfg(all(feature = "source-run", target_os = "linux"))]
    live: Option<crate::notes::launch::Live>,
}

/// Open existing note evidence without the normal note reader's automatic
/// schema upgrade. The caller decides whether unavailable notes are optional.
pub(super) fn open_notes(workspace: &Workspace) -> anyhow::Result<Connection> {
    let path = notes::path_for(&workspace.db);
    store::private_file(&path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_millis(100))?;
    Ok(conn)
}

impl<'a> Evidence<'a> {
    /// Legacy checkpoint operations tolerate a missing notes store.
    pub(super) fn open(
        workspace: &'a Workspace,
        _workspaces: &[&'a Workspace],
        redactor: &'a Redactor,
    ) -> Self {
        Self::with_notes(workspace, _workspaces, redactor, open_notes(workspace).ok())
    }

    /// Use the caller's notes snapshot for exclusions and all references.
    /// V1 passes the same connection on which it checked store identity.
    pub(super) fn with_notes(
        workspace: &'a Workspace,
        _workspaces: &[&'a Workspace],
        redactor: &'a Redactor,
        notes: Option<Connection>,
    ) -> Self {
        #[cfg(feature = "source-run")]
        let excluded = workspace
            .configured_run_exclusions()
            .ok()
            .and_then(|mut ids| {
                if let Some(conn) = &notes {
                    ids.extend(notes::vacuum::executions(conn).ok()?);
                }
                Some(ids)
            });
        let index = store::readable(&workspace.db).ok().and_then(|index| {
            index.busy_timeout(Duration::from_millis(100)).ok()?;
            Some(index)
        });
        Self {
            workspace,
            redactor,
            index,
            notes,
            #[cfg(feature = "source-run")]
            runs: excluded
                .and_then(|ids| crate::registry::run_source(workspace, ids).ok().flatten())
                .and_then(|source| agent_memory_source_run::CheckpointRuns::open(&source).ok()),
            #[cfg(feature = "source-run")]
            membership: super::membership::Membership::open(_workspaces).ok(),
            #[cfg(all(feature = "source-run", target_os = "linux"))]
            live: workspace
                .run
                .enabled
                .then(|| crate::notes::launch::Live::open(&workspace.run.home).ok())
                .flatten(),
        }
    }

    pub(super) fn run_visible(&self, id: &str) -> bool {
        self.run_state(id).is_some()
    }

    fn run_state(&self, _id: &str) -> Option<(String, Option<f64>)> {
        #[cfg(feature = "source-run")]
        {
            let state = self.runs.as_ref()?.status(_id).ok()??;
            self.membership
                .as_ref()?
                .owns(self.workspace, &state.recorded_workdir, &state.workdir)
                .then_some((state.status, state.finished_at))
        }
        #[cfg(not(feature = "source-run"))]
        None
    }

    #[cfg(all(feature = "source-run", target_os = "linux"))]
    pub(super) fn identify(&self, peer: crate::notes::launch::Process, uid: u32) -> Option<String> {
        let execution = self.live.as_ref()?.identify(peer, uid).ok()?;
        self.run_visible(&execution).then_some(execution)
    }

    fn active(&self, _id: &str) -> bool {
        #[cfg(all(feature = "source-run", target_os = "linux"))]
        return self.live.as_ref().is_some_and(|live| live.active(_id));
        #[cfg(not(all(feature = "source-run", target_os = "linux")))]
        false
    }

    fn report_available(&self, id: &str) -> bool {
        let Some(index) = &self.index else {
            return false;
        };
        if !self.run_visible(id) {
            return false;
        }
        // A verified, indexed answer is readable using memory_show even after its run ends.
        // Match the exact execution. Some retained lineage answers name a later execution.
        index
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM source_records WHERE source='report' AND
             kind='run-answer' AND digest_kind='answer-sha256' AND
             external_id=?1 AND agent_id=?1)",
                [id],
                |row| row.get(0),
            )
            .unwrap_or(false)
    }

    fn file_available(&self, reference: &str) -> bool {
        let Some(index) = &self.index else {
            return false;
        };
        let Ok(file) = FileRef::parse(reference) else {
            return false;
        };
        self.workspace
            .repos
            .iter()
            .any(|repo| repo.name == file.repo)
            && store::snapshot_source(index, &file, self.redactor).is_ok_and(|body| body.is_some())
    }

    /// Resolve a checkpoint reference only against general notes.
    fn note(&self, reference: &str, experiment: bool) -> Option<(Status, i64)> {
        let id = notes::note_id(reference).ok()?;
        note_evidence(self.notes.as_ref()?, &self.workspace.name, id, experiment)
    }

    pub(super) fn restrict_history(&self, snapshot: &mut Snapshot) {
        // An older capture may predate a workspace registration or provenance change.
        // Never expose previously authorized Run observations without current membership.
        restrict_run_history(snapshot, |id| self.run_visible(id));
    }

    pub(super) fn reconcile(&self, draft: &CheckpointDraft) -> Snapshot {
        reconcile(
            draft,
            |id| self.run_state(id),
            |id| self.active(id),
            |id| self.report_available(id),
            |id| self.note(id, true),
            |kind, reference| match kind {
                CheckpointLinkKind::Report => self.report_available(reference),
                CheckpointLinkKind::File => self.file_available(reference),
                CheckpointLinkKind::Note => self.note(reference, false).is_some(),
            },
        )
    }
}

/// Pin schema detection and the lookup together so a concurrent upgrade
/// cannot add work notes between them. Checkpoint reads never migrate stores.
fn note_evidence(
    conn: &Connection,
    workspace: &str,
    id: i64,
    experiment: bool,
) -> Option<(Status, i64)> {
    let snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()
        .ok()?;
    let tx = snapshot.as_deref().unwrap_or(conn);
    let version = tx
        .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
        .ok()?;
    let scope = match version {
        1..=5 => "",
        6..=notes::SCHEMA_VERSION => "AND space_slot=1",
        _ => return None,
    };
    let (mut status, revision) = tx
        .query_row(
            &format!(
                "SELECT state, stale_since, revision FROM notes
             WHERE id=?1 AND workspace=?2 AND state<>'forgotten' {scope}
             AND (NOT ?3 OR category='experiment')"
            ),
            params![id, workspace, experiment],
            |row| {
                let state: String = row.get(0)?;
                let stale: Option<i64> = row.get(1)?;
                let status = match (state.as_str(), stale) {
                    ("active", None) => Status::Recorded,
                    ("active" | "unverified" | "superseded", _) => Status::Review,
                    _ => Status::Unknown,
                };
                Ok((status, row.get(2)?))
            },
        )
        .optional()
        .ok()
        .flatten()?;
    if experiment && status == Status::Recorded {
        status = dependency_status(notes::dependencies::warning_lines(tx, id));
    }
    Some((status, revision))
}

fn dependency_status(warnings: anyhow::Result<Vec<String>>) -> Status {
    match warnings {
        Ok(lines) if lines.is_empty() => Status::Recorded,
        Ok(_) => Status::Review,
        Err(_) => Status::Unknown,
    }
}

fn restrict_run_history(snapshot: &mut Snapshot, visible: impl Fn(&str) -> bool) {
    for run in &mut snapshot.runs {
        if !visible(&run.id) {
            run.status = Status::Unknown;
            run.report = None;
        }
    }
    for link in &mut snapshot.links {
        if link.kind == CheckpointLinkKind::Report && !visible(&link.reference) {
            link.available = false;
        }
    }
}

fn reconcile(
    draft: &CheckpointDraft,
    run_state: impl Fn(&str) -> Option<(String, Option<f64>)>,
    active: impl Fn(&str) -> bool,
    report: impl Fn(&str) -> bool,
    experiment: impl Fn(&str) -> Option<(Status, i64)>,
    available: impl Fn(CheckpointLinkKind, &str) -> bool,
) -> Snapshot {
    let checked_at_ms = notes::now_ms();
    let runs = draft
        .runs
        .iter()
        .map(|run| {
            let status = match run_state(&run.id) {
                Some((state, Some(finished))) if finished.is_finite() && finished > 0.0 => {
                    match state.as_str() {
                        "succeeded" if !run.review_required => Status::Completed,
                        "succeeded" | "failed" | "timed_out" | "cancelled" | "lost" => {
                            Status::Review
                        }
                        _ => Status::Unknown,
                    }
                }
                Some((state, None))
                    if matches!(state.as_str(), "starting" | "running") && active(&run.id) =>
                {
                    Status::Active
                }
                _ => Status::Unknown,
            };
            RunObservation {
                id: run.id.clone(),
                status,
                report: report(&run.id).then(|| run.id.clone()),
            }
        })
        .collect();
    let experiments = draft
        .experiments
        .iter()
        .map(|id| {
            let (status, revision) = experiment(id)
                .map_or((Status::Unknown, None), |(status, revision)| {
                    (status, Some(revision))
                });
            ExperimentObservation {
                id: id.clone(),
                status,
                revision,
            }
        })
        .collect();
    let links = draft
        .links
        .iter()
        .map(|link| LinkObservation {
            reference: link.reference.clone(),
            kind: link.kind,
            available: available(link.kind, &link.reference),
        })
        .collect();
    Snapshot {
        checked_at_ms,
        runs,
        experiments,
        links,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_mcp::{CheckpointLink, CheckpointRun};

    /// Evidence reads leave older stores alone and resolve only general IDs after upgrade.
    #[test]
    fn note_evidence_across_space_migration() -> anyhow::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "PRAGMA user_version=5;
             CREATE TABLE notes(id,workspace,state,stale_since,revision,category);
             INSERT INTO notes VALUES(1,'ws','active',NULL,3,'experiment');
             CREATE TABLE research_warnings(workspace,note_id,revision,issue_id,possible,trace);
             CREATE TABLE research_issues(id,workspace,target,reason);
             CREATE TABLE research_reviews(id,issue_id,note_id,revision,action);
             CREATE TABLE research_issue_actions(id,issue_id,restored);",
        )?;
        let recorded = Some((Status::Recorded, 3));
        assert_eq!(note_evidence(&db, "ws", 1, true), recorded);
        assert_eq!(note_evidence(&db, "other", 1, true), None);
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?,
            5
        );
        db.execute_batch(
            "ALTER TABLE notes ADD COLUMN space_slot INTEGER DEFAULT 1;
             INSERT INTO notes VALUES(2,'ws','active',NULL,9,'experiment',2);
             PRAGMA user_version=6;",
        )?;
        assert_eq!(note_evidence(&db, "ws", 1, true), recorded);
        assert_eq!(note_evidence(&db, "ws", 2, true), None);
        assert_eq!(note_evidence(&db, "ws", 2, false), None);
        Ok(())
    }

    #[test]
    fn unresolved_experiment_dependencies_require_review() {
        assert_eq!(
            dependency_status(Ok(vec!["upstream invalidation".into()])),
            Status::Review
        );
        assert_eq!(dependency_status(Ok(Vec::new())), Status::Recorded);
        assert_eq!(
            dependency_status(Err(anyhow::anyhow!("source unavailable"))),
            Status::Unknown
        );
    }

    #[test]
    fn restores_two_completed_one_active_one_review() {
        let mut draft = super::super::tests::draft();
        draft.runs = ["done-a", "done-b", "live", "recheck"]
            .into_iter()
            .map(|id| CheckpointRun {
                id: id.into(),
                review_required: id == "recheck",
            })
            .collect();
        draft.experiments = vec!["note-1".into(), "note-2".into()];
        draft.links = vec![
            CheckpointLink {
                kind: CheckpointLinkKind::Report,
                reference: "done-a".into(),
            },
            CheckpointLink {
                kind: CheckpointLinkKind::Note,
                reference: "note-2".into(),
            },
        ];
        let result = reconcile(
            &draft,
            |id| {
                Some(if id == "live" {
                    ("running".into(), None)
                } else {
                    ("succeeded".into(), Some(1.0))
                })
            },
            |id| id == "live",
            |id| id == "done-a",
            |id| (id == "note-1").then_some((Status::Recorded, 3)),
            |kind, _| kind == CheckpointLinkKind::Report,
        );
        assert_eq!(
            result.runs.iter().map(|run| run.status).collect::<Vec<_>>(),
            [
                Status::Completed,
                Status::Completed,
                Status::Active,
                Status::Review
            ]
        );
        assert_eq!(result.runs[0].report.as_deref(), Some("done-a"));
        assert!(result.runs[1].report.is_none());
        assert_eq!(result.experiments[0].revision, Some(3));
        assert_eq!(result.experiments[1].status, Status::Unknown);
        assert!(result.links[0].available);
        assert!(!result.links[1].available);
    }

    #[test]
    fn missing_unrecognized_and_unowned_runs_are_unknown() {
        let mut draft = super::super::tests::draft();
        draft.runs = ["absent", "future", "unowned", "untimed"]
            .into_iter()
            .map(|id| CheckpointRun {
                id: id.into(),
                review_required: false,
            })
            .collect();
        let result = reconcile(
            &draft,
            |id| match id {
                "future" => Some(("future_status".into(), Some(1.0))),
                "unowned" => Some(("running".into(), None)),
                "untimed" => Some(("succeeded".into(), None)),
                _ => None,
            },
            |_| false,
            |_| false,
            |_| None,
            |_, _| false,
        );
        assert!(
            result
                .runs
                .iter()
                .all(|run| run.status == Status::Unknown && run.report.is_none())
        );
    }
}
