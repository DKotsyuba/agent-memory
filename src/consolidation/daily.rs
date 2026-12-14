//! Connect the daily scheduler to the scoped archive, the proposal validators and
//! the split phases of assisted promotion.
//!
//! The scheduler capability's optional `principal` enables assisted promotion and
//! binds the notes-side scope. Every phase is a separate authenticated archive
//! request: `promote` reserves drafts, the resident's note writer applies each
//! reservation (`Notes::apply`), and `acknowledge` records its notes receipt.
//! `reconcile` settles reservations whose acknowledgement was lost.

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Scope,
    application::{ApplyRequest, NotesResult, Preparation, Receipt, RecoveryRequest},
    briefing, budget, promotion, service,
};

/// Archive-accepted output of one completed cycle, held only in memory.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Completion {
    /// The frozen cycle whose review the archive recorded.
    pub(crate) cycle: String,
    /// The exact validated proposals whose digest the archive recorded.
    pub(crate) proposals: Value,
    /// Unverified drafts derived from the same frozen evidence.
    pub(crate) candidates: Vec<promotion::Candidate>,
}

/// The notes-side phases of assisted promotion, run by the resident's single note writer.
pub(crate) trait Notes {
    /// Apply one archive reservation only if it equals a draft of `completion`.
    fn apply(
        &self,
        scope: &Scope,
        request: &ApplyRequest,
        completion: &Completion,
    ) -> Result<NotesResult>;
    /// Read the committed notes receipt of a reservation without writing.
    fn recover(&self, scope: &Scope, request: &RecoveryRequest) -> Result<Option<NotesResult>>;
}

/// What one promotion pass did, for the scheduler's job result.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Promoted {
    /// New unverified notes.
    pub(crate) added: usize,
    /// Drafts whose claim a live note or an earlier application already records.
    pub(crate) skipped: usize,
    /// Drafts the archive had already acknowledged in an earlier attempt.
    pub(crate) recorded: usize,
}

/// Whether the workspace has a transcript cycle ready for its scheduled Run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Prepared {
    /// There is no scheduler capability. The standalone notes job may run.
    Unprovisioned,
    /// The archive is provisioned and found no uncovered evidence.
    Empty,
    /// The archive froze the evidence and the nightly quota check passed.
    Ready { id: String, appendix: String },
}

/// The step of [`prepare_with`] that failed, as a fixed code the scheduler records
/// without the error text. Attached to the error with [`anyhow::Context::context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stage(pub &'static str);

/// The scoped archive did not answer its `prepare` request or answered nothing usable.
pub(crate) const ARCHIVE_REQUEST: Stage = Stage("archive_request");
/// The archive's batch could not be turned into the local briefing, or names no cycle.
pub(crate) const BRIEFING: Stage = Stage("briefing");
/// The nightly subscription budget check refused the workspace.
pub(crate) const BUDGET: Stage = Stage("budget");

impl std::error::Error for Stage {}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// The fixed label of the preparation step `error` comes from, when it carries one.
pub(crate) fn stage(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<Stage>().map(|stage| stage.0)
}

/// Prepare the workspace's frozen briefing and check its nightly quota before
/// returning it to the scheduler. An empty provisioned day has no model work.
pub(crate) fn prepare(workspace: &str, day: &str) -> Result<Prepared> {
    prepare_with(
        workspace,
        day,
        |request| service::scheduler_request(workspace, request),
        budget::check,
    )
}

/// Confirm the prepared appendix still has exactly the same visible evidence
/// after the quota check and notes-side preparation, just before sending it to Run.
pub(crate) fn revalidate(workspace: &str, day: &str, id: &str, appendix: &str) -> Result<()> {
    let batch = frozen_batch(day, id, |request| {
        service::scheduler_request(workspace, request)
    })?;
    ensure!(
        briefing::build(&batch)? == appendix,
        "consolidation briefing changed before admission"
    );
    Ok(())
}

fn prepare_with(
    workspace: &str,
    day: &str,
    request: impl FnOnce(Value) -> Result<Option<Value>>,
    check_budget: impl FnOnce(&str) -> Result<()>,
) -> Result<Prepared> {
    let Some(batch) = request(json!({"op": "prepare", "day": day}))
        .map_err(|error| error.context(ARCHIVE_REQUEST))?
    else {
        return Ok(Prepared::Unprovisioned);
    };
    if batch.is_null() {
        return Ok(Prepared::Empty);
    }

    let appendix = briefing::build(&batch).map_err(|error| error.context(BRIEFING))?;
    let id = batch["id"]
        .as_str()
        .context("missing consolidation cycle ID")
        .map_err(|error| error.context(ARCHIVE_REQUEST))?;
    check_budget(workspace).map_err(|error| error.context(BUDGET))?;
    Ok(Prepared::Ready {
        id: id.to_owned(),
        appendix,
    })
}

/// Validate the finish summary against the exact frozen cycle and return the
/// completion with its unverified drafts after the archive accepts the review.
/// The persisted cycle and stable draft external IDs allow retries after partial
/// completion. Pass the scheduler day originally supplied to `prepare`.
pub(crate) fn complete(workspace: &str, day: &str, id: &str, summary: &str) -> Result<Completion> {
    complete_with(day, id, summary, |request| {
        service::scheduler_request(workspace, request)
    })
}

fn complete_with(
    day: &str,
    id: &str,
    summary: &str,
    mut request: impl FnMut(Value) -> Result<Option<Value>>,
) -> Result<Completion> {
    let batch = frozen_batch(day, id, &mut request)?;

    let proposals = briefing::parse(summary, &batch)?;
    let events = batch["events"]
        .as_array()
        .context("invalid frozen consolidation evidence")?
        .iter()
        .map(|row| briefing::read_event(row).map(|(event, _)| event))
        .collect::<Result<Vec<_>>>()?;
    let candidates = promotion::candidates(&events, &proposals)?;

    let receipt = request(json!({"op": "complete", "id": id, "proposals": &proposals}))?
        .context("consolidation scheduler provisioning is unavailable")?;
    ensure!(
        receipt["review"]
            .as_str()
            .is_some_and(|review| !review.is_empty()),
        "missing consolidation review receipt"
    );
    Ok(Completion {
        cycle: id.to_owned(),
        proposals,
        candidates,
    })
}

/// Fetch an existing scoped cycle without scheduling new work or widening its sources.
fn frozen_batch(
    day: &str,
    id: &str,
    request: impl FnOnce(Value) -> Result<Option<Value>>,
) -> Result<Value> {
    let batch = request(json!({"op": "prepare", "day": day, "id": id}))?
        .context("consolidation scheduler provisioning is unavailable")?;
    ensure!(
        batch["id"].as_str() == Some(id),
        "frozen consolidation cycle is missing or does not match"
    );
    Ok(batch)
}

/// Apply the cycle's archive-reserved drafts as unverified notes and acknowledge each
/// notes receipt to the archive. `None` keeps the cycle preview-only because the
/// workspace's scheduler capability names no principal.
pub(crate) fn promote(
    workspace: &str,
    completion: &Completion,
    notes: &dyn Notes,
) -> Result<Option<Promoted>> {
    let Some(scope) = service::scheduler_scope(workspace)? else {
        return Ok(None);
    };
    promote_with(&scope, completion, notes, |request| {
        service::scheduler_request(workspace, request)
    })
    .map(Some)
}

fn promote_with(
    scope: &Scope,
    completion: &Completion,
    notes: &dyn Notes,
    mut request: impl FnMut(Value) -> Result<Option<Value>>,
) -> Result<Promoted> {
    let mut promoted = Promoted::default();
    if completion.candidates.is_empty() {
        return Ok(promoted);
    }
    let reply = send(
        &mut request,
        json!({
            "op": "promote",
            "id": completion.cycle,
            "proposals": &completion.proposals,
            "principal": scope.principal,
        }),
    )?;
    let applications = Vec::<Preparation<ApplyRequest>>::deserialize(&reply["applications"])
        .map_err(|_| anyhow!("invalid consolidation promotion reply"))?;
    ensure!(
        applications.len() == completion.candidates.len(),
        "consolidation promotion reply does not match the drafts"
    );
    for application in applications {
        match application {
            // The archive already holds this draft's notes receipt from an earlier attempt
            // of the same completion. Count what that receipt wrote, not the fact that it
            // was recorded: a written note is an add, an empty application or a receipt
            // without an outcome is not.
            Preparation::Recorded(receipt) => {
                let added = receipt.undo_batch.is_none()
                    && receipt
                        .applied
                        .as_ref()
                        .is_some_and(|applied| !applied.skipped());
                if added {
                    promoted.added += 1
                } else {
                    promoted.recorded += 1
                }
            }
            Preparation::Dispatch(apply) => {
                let result = notes.apply(scope, &apply, completion)?;
                acknowledge(&mut request, scope, &result)?;
                if result.applied().skipped() {
                    promoted.skipped += 1;
                } else {
                    promoted.added += 1;
                }
            }
        }
    }
    Ok(promoted)
}

/// Settle promotion reservations whose acknowledgement was lost: acknowledge each
/// committed notes receipt, or report an uncommitted reservation absent so the
/// archive drops it. Returns how many reservations were settled. A workspace
/// without assisted promotion has none.
pub(crate) fn reconcile(workspace: &str, notes: &dyn Notes) -> Result<usize> {
    let Some(scope) = service::scheduler_scope(workspace)? else {
        return Ok(0);
    };
    reconcile_with(&scope, notes, |request| {
        service::scheduler_request(workspace, request)
    })
}

fn reconcile_with(
    scope: &Scope,
    notes: &dyn Notes,
    mut request: impl FnMut(Value) -> Result<Option<Value>>,
) -> Result<usize> {
    let reply = send(
        &mut request,
        json!({"op": "reconcile", "principal": scope.principal}),
    )?;
    let pending = Vec::<RecoveryRequest>::deserialize(&reply["pending"])
        .map_err(|_| anyhow!("invalid consolidation reconciliation reply"))?;
    for recovery in &pending {
        match notes.recover(scope, recovery)? {
            Some(result) => acknowledge(&mut request, scope, &result)?,
            None => {
                let absent = serde_json::to_value(recovery)?;
                let reply = send(
                    &mut request,
                    json!({"op": "acknowledge", "principal": scope.principal, "absent": absent}),
                )?;
                ensure!(
                    reply["released"].is_boolean(),
                    "invalid consolidation release reply"
                );
            }
        }
    }
    Ok(pending.len())
}

/// Send one phase request. A missing capability is an error once a phase has started.
fn send(request: &mut impl FnMut(Value) -> Result<Option<Value>>, input: Value) -> Result<Value> {
    request(input)?.context("consolidation scheduler provisioning is unavailable")
}

/// Record a notes receipt in the archive and check that the archive kept it unchanged.
fn acknowledge(
    request: &mut impl FnMut(Value) -> Result<Option<Value>>,
    scope: &Scope,
    result: &NotesResult,
) -> Result<()> {
    let result_value = serde_json::to_value(result)?;
    let reply = send(
        request,
        json!({"op": "acknowledge", "principal": scope.principal, "result": result_value}),
    )?;
    let receipt = Receipt::deserialize(&reply["receipt"])
        .map_err(|_| anyhow!("invalid consolidation acknowledgement"))?;
    ensure!(
        receipt.applied.as_ref() == Some(result.applied()),
        "consolidation acknowledgement does not match the notes receipt"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use agent_memory_core::{
        notes::{Author, Limits, open_writable, write::Context as WriteContext},
        redact::Redactor,
    };
    use anyhow::bail;
    use rusqlite::Connection;

    use super::*;
    use crate::consolidation::{Event, application, cycle};

    const DAY: &str = "2026-12-11";
    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn batch() -> Value {
        json!({
            "id": ID,
            "events": [{
                "id": "fixture-event", "session": "fixture-session", "origin": "run",
                "actor": "agent", "kind": "message", "at": 1000, "text": "Cache read failed."
            }]
        })
    }

    fn summary() -> String {
        json!({
            "cycle": ID,
            "proposals": [{
                "kind": "gotcha", "target": "Cache reads can fail", "evidence": [{"id": "e1"}]
            }]
        })
        .to_string()
    }

    #[test]
    fn prepares_only_nonempty_batches_with_budget_admission() -> Result<()> {
        const WORKSPACE: &str = "agent-mcp";
        for (absent, expected) in [
            (None, Prepared::Unprovisioned),
            (Some(Value::Null), Prepared::Empty),
        ] {
            assert_eq!(
                prepare_with(
                    WORKSPACE,
                    DAY,
                    |_| Ok(absent),
                    |_| bail!("unexpected quota check")
                )?,
                expected
            );
        }

        let archive = |request| {
            assert_eq!(request, json!({"op": "prepare", "day": DAY}));
            Ok(Some(batch()))
        };
        let refused = prepare_with(WORKSPACE, DAY, archive, |_| bail!("quota unavailable"))
            .err()
            .context("expected a budget refusal")?;
        assert_eq!(stage(&refused), Some(BUDGET.0));
        assert!(!refused.to_string().contains("quota unavailable"));

        // An archive that does not answer, and a batch too large for the local briefing,
        // are three different codes from the budget check.
        let mut anonymous = batch();
        anonymous["events"][0]["text"] = json!("x".repeat(40_000));
        for (archive_error, code) in [(true, ARCHIVE_REQUEST.0), (false, BRIEFING.0)] {
            let refused = prepare_with(
                WORKSPACE,
                DAY,
                |_| {
                    ensure!(!archive_error, "archive offline");
                    Ok(Some(anonymous.clone()))
                },
                |_| bail!("unexpected quota check"),
            )
            .err()
            .context("expected a preparation refusal")?;
            assert_eq!(stage(&refused), Some(code));
        }

        let Prepared::Ready { id, appendix } =
            prepare_with(WORKSPACE, DAY, archive, |workspace| {
                assert_eq!(workspace, WORKSPACE);
                Ok(())
            })?
        else {
            bail!("expected admitted cycle");
        };
        assert_eq!(id, ID);
        assert!(appendix.contains(r#""id":"e1""#));
        assert!(appendix.contains("Cache read failed."));
        assert!(!appendix.contains("fixture-event"));
        assert!(!appendix.contains("fixture-session"));
        Ok(())
    }

    #[test]
    fn rejects_missing_or_different_frozen_batch_and_invalid_summary() {
        let mut wrong_cycle = batch();
        wrong_cycle["id"] = json!("abcdef0123456789abcdef0123456789");
        for (frozen, summary) in [
            (None, summary()),
            (Some(Value::Null), summary()),
            (Some(wrong_cycle), summary()),
            (Some(batch()), "unstructured finish report".to_owned()),
        ] {
            let result = complete_with(DAY, ID, &summary, |request| {
                assert_eq!(request, json!({"op": "prepare", "day": DAY, "id": ID}));
                Ok(frozen.clone())
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn retries_the_same_review_and_derives_stable_drafts_after_acknowledgment() -> Result<()> {
        let expected = json!({
            "op": "complete", "id": ID, "proposals": [{
                "kind": "gotcha", "target": "Cache reads can fail",
                "evidence": [{"id": "fixture-event", "quote": "Cache read failed."}]
            }]
        });
        let respond = |request, receipt: Option<Value>| {
            if request == json!({"op": "prepare", "day": DAY, "id": ID}) {
                return Ok(Some(batch()));
            }
            assert_eq!(request, expected);
            match receipt {
                Some(receipt) => Ok(Some(receipt)),
                None => bail!("lost archive response"),
            }
        };
        let summary = summary();
        assert!(complete_with(DAY, ID, &summary, |request| respond(request, None)).is_err());
        assert!(
            complete_with(DAY, ID, &summary, |request| {
                respond(request, Some(json!({})))
            })
            .is_err()
        );

        let archive = |request| respond(request, Some(json!({"review": "Synthetic review"})));
        let completion = complete_with(DAY, ID, &summary, archive)?;
        assert_eq!(completion, complete_with(DAY, ID, &summary, archive)?);
        assert_eq!(completion.cycle, ID);
        assert_eq!(completion.proposals, expected["proposals"]);
        assert_eq!(completion.candidates.len(), 1);
        assert_eq!(completion.candidates[0].category, "gotcha");
        assert!(
            completion.candidates[0]
                .external_id
                .starts_with("consolidation:")
        );
        Ok(())
    }

    /// A synthetic archive that routes scheduler phases as the service dispatch does.
    struct Archive {
        db: RefCell<Connection>,
        scope: Scope,
        events: Vec<Event>,
        lose_acknowledgements: Cell<bool>,
        operations: RefCell<Vec<String>>,
    }

    impl Archive {
        fn new(scope: &Scope) -> Result<Self> {
            let event = Event {
                id: "fixture-event".into(),
                session: "fixture-session".into(),
                origin: "run".into(),
                actor: "agent".into(),
                kind: "message".into(),
                at: 1000,
                text: "Cache read failed.".into(),
            };
            Ok(Self {
                db: RefCell::new(Connection::open_in_memory()?),
                scope: scope.clone(),
                events: vec![event],
                lose_acknowledgements: Cell::new(false),
                operations: RefCell::new(Vec::new()),
            })
        }

        /// Freeze today's cycle and return its ID.
        fn prepare(&self) -> Result<String> {
            let mut db = self.db.borrow_mut();
            let batch = cycle::prepare(&mut db, &self.scope, &self.events, DAY, 4096)?;
            Ok(batch["id"].as_str().context("missing cycle")?.to_owned())
        }

        fn request(&self, request: Value) -> Result<Option<Value>> {
            let op = request["op"].as_str().context("missing operation")?;
            self.operations.borrow_mut().push(op.to_owned());
            if matches!(op, "promote" | "acknowledge" | "reconcile") {
                ensure!(
                    request["principal"] == self.scope.principal.as_str(),
                    "consolidation principal mismatch"
                );
            }
            let mut db = self.db.borrow_mut();
            let (scope, events) = (&self.scope, &self.events);
            let id = || request["id"].as_str().context("missing cycle");
            let reply = match op {
                "prepare" => cycle::exact(&db, scope, events, id()?)?,
                "complete" => {
                    json!({"review": cycle::complete(&mut db, scope, id()?, events, &request["proposals"])?})
                }
                "promote" => {
                    let reserved =
                        application::promote(&mut db, scope, id()?, events, &request["proposals"])?;
                    json!({"applications": serde_json::to_value(reserved)?})
                }
                "acknowledge" if self.lose_acknowledgements.get() => bail!("lost acknowledgement"),
                "acknowledge" => match request.get("result") {
                    Some(result) => {
                        let result = NotesResult::deserialize(result)?;
                        let receipt = application::record_promotion(&mut db, scope, &result)?;
                        json!({"receipt": serde_json::to_value(receipt)?})
                    }
                    None => {
                        let absent = RecoveryRequest::deserialize(&request["absent"])?;
                        json!({"released": application::release(&mut db, scope, &absent)?})
                    }
                },
                "reconcile" => {
                    let pending = application::pending_recoveries(&db, scope, 64)?;
                    json!({"pending": serde_json::to_value(pending)?})
                }
                _ => bail!("unexpected scheduler operation"),
            };
            Ok(Some(reply))
        }
    }

    /// The resident's note writer over a synthetic notes store.
    struct Writer {
        dir: tempfile::TempDir,
        redactor: Redactor,
        limits: Limits,
        author: Author,
        fail: Cell<bool>,
    }

    impl Writer {
        fn new() -> Result<Self> {
            Ok(Self {
                dir: tempfile::tempdir()?,
                redactor: Redactor::with_key(None)?,
                limits: Limits::default(),
                author: Author::cli(123),
                fail: Cell::new(false),
            })
        }

        fn open(&self) -> Result<Connection> {
            open_writable(&self.dir.path().join("notes.sqlite"))
        }

        fn context<'a>(&'a self, workspace: &'a str) -> WriteContext<'a> {
            WriteContext {
                redactor: &self.redactor,
                index: None,
                limits: &self.limits,
                now: 1_796_000_000_000,
                workspace,
                batch: None,
            }
        }

        fn notes(&self) -> Result<i64> {
            let db = self.open()?;
            Ok(db.query_row("SELECT count(*) FROM notes", [], |row| row.get(0))?)
        }
    }

    impl Notes for Writer {
        fn apply(
            &self,
            scope: &Scope,
            request: &ApplyRequest,
            completion: &Completion,
        ) -> Result<NotesResult> {
            ensure!(!self.fail.get(), "synthetic notes failure");
            let mut db = self.open()?;
            application::apply_promotion(
                &mut db,
                scope,
                &self.context(&scope.workspace),
                &self.author,
                request,
                &completion.cycle,
                &completion.candidates,
            )
        }

        fn recover(&self, scope: &Scope, request: &RecoveryRequest) -> Result<Option<NotesResult>> {
            let db = self.open()?;
            application::recover_notes(&db, scope, &self.context(&scope.workspace), request)
        }
    }

    /// Promotion survives a failed notes write and a lost acknowledgement: each is
    /// settled by reconciliation, and no draft is written twice.
    #[test]
    fn split_phases_recover_failed_writes_and_lost_acknowledgements() -> Result<()> {
        let scope = Scope {
            workspace: "agent-mcp".into(),
            principal: "fixture-principal".into(),
        };
        let archive = Archive::new(&scope)?;
        let id = archive.prepare()?;
        let summary = json!({
            "cycle": id,
            "proposals": [{"kind": "gotcha", "target": "Cache reads can fail", "evidence": [{"id": "e1"}]}]
        })
        .to_string();
        let route = |request| archive.request(request);
        let completion = complete_with(DAY, &id, &summary, route)?;
        assert_eq!(completion.candidates.len(), 1);
        let notes = Writer::new()?;

        notes.fail.set(true);
        assert!(promote_with(&scope, &completion, &notes, route).is_err());
        notes.fail.set(false);
        assert_eq!(reconcile_with(&scope, &notes, route)?, 1);
        assert_eq!(reconcile_with(&scope, &notes, route)?, 0);

        archive.lose_acknowledgements.set(true);
        assert!(promote_with(&scope, &completion, &notes, route).is_err());
        assert_eq!(notes.notes()?, 1);
        archive.lose_acknowledgements.set(false);
        assert_eq!(reconcile_with(&scope, &notes, route)?, 1);

        // The receipt recorded during the lost acknowledgement holds the note this
        // completion wrote, so the settled pass counts it as an add, not as a skip.
        let settled = promote_with(&scope, &completion, &notes, route)?;
        assert_eq!(
            settled,
            Promoted {
                added: 1,
                ..Promoted::default()
            }
        );
        assert_eq!(notes.notes()?, 1);
        let operations = archive.operations.borrow();
        assert_eq!(operations.iter().filter(|op| *op == "promote").count(), 3);
        Ok(())
    }

    /// A first pass adds the draft, a foreign principal is refused, and a reply that
    /// does not cover the drafts fails closed before any write.
    #[test]
    fn promotion_binds_principal_and_draft_count() -> Result<()> {
        let scope = Scope {
            workspace: "agent-mcp".into(),
            principal: "fixture-principal".into(),
        };
        let archive = Archive::new(&scope)?;
        let id = archive.prepare()?;
        let summary = json!({
            "cycle": id,
            "proposals": [{"kind": "gotcha", "target": "Cache reads can fail", "evidence": [{"id": "e1"}]}]
        })
        .to_string();
        let route = |request| archive.request(request);
        let completion = complete_with(DAY, &id, &summary, route)?;
        let notes = Writer::new()?;

        let foreign = Scope {
            principal: "other".into(),
            ..scope.clone()
        };
        assert!(promote_with(&foreign, &completion, &notes, route).is_err());
        assert!(reconcile_with(&foreign, &notes, route).is_err());
        let empty = |_: Value| -> Result<Option<Value>> { Ok(Some(json!({"applications": []}))) };
        assert!(promote_with(&scope, &completion, &notes, empty).is_err());
        assert_eq!(notes.notes()?, 0);

        let added = promote_with(&scope, &completion, &notes, route)?;
        assert_eq!(
            added,
            Promoted {
                added: 1,
                ..Promoted::default()
            }
        );
        assert_eq!(notes.notes()?, 1);
        Ok(())
    }
}
