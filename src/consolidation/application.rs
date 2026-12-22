//! Two independent receipt stores for authenticated consolidation applications.
//!
//! The archive reserves the exact reviewed operation or validated promotion draft.
//! The notes writer commits the operation and its receipt together. After a lost
//! acknowledgement the same request returns that receipt without changing notes.
//! The archive acknowledges the committed receipt in a separate transaction.
//!
//! RPC adapters must authenticate each other, bind workspace and principal from
//! trusted routing, and keep source and approval revalidation serialized with
//! dispatch against revocation. A serialized request is not an authorization
//! credential. Each service opens only its own database.
//!
//! The resident scheduler drives assisted promotion in split phases. The archive
//! `promote` operation proves the cycle's frozen evidence and completed proposal
//! digest, then reserves each derived draft (`promote`). The resident applies a
//! reservation only when it equals a draft the resident derived from the same
//! sealed summary (`apply_promotion`), then sends the notes receipt back for
//! `record_promotion`. The archive `reconcile` operation lists promotion
//! reservations without an acknowledgement (`pending_recoveries`). The resident
//! reads each notes receipt (`recover_notes`) and acknowledges it, or reports it
//! absent so the archive drops the reservation (`release`).
//!
//! The authenticated owner route reserves approved operations and undo. It sends
//! the notes service a lease on the archive lock and records the committed receipt.
//! Recovery looks up the notes-side marker without replaying the mutation.

use agent_memory_core::{
    notes::{
        Author, NoteError,
        write::{self, Change, Context as WriteContext, Draft, LinkInput, UndoTarget},
    },
    redact::Redactor,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    Event, Scope, cycle,
    promotion::{self, Candidate},
};

/// Proposal ID namespace of assisted promotions, kept apart from owner approvals.
const PROMOTION: &str = "promotion:";
/// Most reservations one `reconcile` reply asks the resident to recover.
pub(crate) const RECONCILE_LIMIT: usize = 64;

/// An owner-approved creation or replacement, with attribution supplied by the writer.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DraftSpec {
    pub category: String,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub links: Vec<LinkInput>,
    pub fields: Map<String, Value>,
    pub state: Option<String>,
    pub repo: Option<String>,
}

impl From<&DraftSpec> for Draft {
    fn from(spec: &DraftSpec) -> Self {
        Self {
            category: spec.category.clone(),
            title: spec.title.clone(),
            body: spec.body.clone(),
            labels: spec.labels.clone(),
            links: spec.links.clone(),
            fields: spec.fields.clone(),
            state: spec.state.clone(),
            repo: spec.repo.clone(),
            ..Self::default()
        }
    }
}

/// The exact fields the owner approved changing on an existing note.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EditSpec {
    pub title: Option<String>,
    pub body: Option<String>,
    pub labels: Option<Vec<String>>,
    pub links: Option<Vec<LinkInput>>,
    pub fields: Option<Map<String, Value>>,
    pub category: Option<String>,
    pub state: Option<String>,
    pub reason: Option<String>,
}

/// The scoped operation explicitly authorized by the owner.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ApprovedOperation {
    Add(DraftSpec),
    Edit {
        note: i64,
        revision: i64,
        edit: EditSpec,
    },
    Supersede {
        note: i64,
        revision: i64,
        replacement: DraftSpec,
        reason: Option<String>,
    },
    Forget {
        note: i64,
        revision: i64,
        reason: String,
    },
}

impl ApprovedOperation {
    /// Get the required optimistic-concurrency target for existing-note operations.
    fn target(&self) -> Option<(i64, i64)> {
        match self {
            Self::Add(_) => None,
            Self::Edit { note, revision, .. }
            | Self::Supersede { note, revision, .. }
            | Self::Forget { note, revision, .. } => Some((*note, *revision)),
        }
    }

    /// Use the ordinary journaled writer after checking workspace and pinned revision.
    fn apply(
        &self,
        tx: &Transaction<'_>,
        ctx: &WriteContext<'_>,
        author: &Author,
    ) -> Result<write::Outcome> {
        if let Some((note, revision)) = self.target() {
            let current = write::snapshot(tx, note)?
                .filter(|note| note.workspace == ctx.workspace)
                .ok_or_else(|| NoteError::not_found(note))?;
            if !current.state().live() || current.revision != revision {
                return Err(NoteError::conflict(
                    "the consolidation target changed; review it again",
                )
                .into());
            }
        }
        match self {
            Self::Add(draft) => write::add(tx, ctx, author, &Draft::from(draft)),
            Self::Edit {
                note,
                revision,
                edit,
            } => write::update(
                tx,
                ctx,
                author,
                *note,
                &Change {
                    title: edit.title.clone(),
                    body: edit.body.clone(),
                    labels: edit.labels.clone(),
                    links: edit.links.clone(),
                    fields: edit.fields.clone(),
                    category: edit.category.clone(),
                    state: edit.state.clone(),
                    reason: edit.reason.clone(),
                    expect_revision: Some(*revision),
                    ..Change::default()
                },
            ),
            Self::Supersede {
                note,
                replacement,
                reason,
                ..
            } => write::supersede(
                tx,
                ctx,
                author,
                *note,
                &Draft::from(replacement),
                reason.as_deref(),
            ),
            Self::Forget { note, reason, .. } => write::forget(tx, ctx, author, *note, reason),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Approved(ApprovedOperation),
    Promotion {
        category: String,
        title: String,
        body: String,
        claim: String,
    },
}

impl Operation {
    /// Keep target coordinates and assisted promotion categories constrained on both services.
    fn validate(&self) -> Result<()> {
        match self {
            Self::Approved(operation) => {
                if let Some((note, revision)) = operation.target() {
                    ensure!(
                        note > 0 && revision > 0,
                        "invalid consolidation target revision"
                    );
                }
            }
            Self::Promotion {
                category, claim, ..
            } => {
                ensure!(
                    matches!(category.as_str(), "fact" | "todo" | "gotcha" | "howto"),
                    "category requires explicit owner approval"
                );
                let digest = claim.strip_prefix("consolidation:").unwrap_or_default();
                ensure!(
                    digest.len() == 32
                        && digest
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "invalid consolidation promotion claim"
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Key {
    scope: Scope,
    proposal: String,
    fingerprint: String,
}

impl Key {
    /// Keep archive identities out of notes-side persistence.
    fn notes_key(&self) -> Result<String> {
        digest(&("consolidation-application-v1", &self.scope, &self.proposal))
    }
}

/// Exact archive request sent only over the authenticated notes RPC.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplyRequest {
    key: Key,
    cycle: String,
    operation: Operation,
}

/// The archive can return a settled receipt or ask the notes service to continue.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Preparation<Request> {
    Dispatch(Request),
    Recorded(Receipt),
}

/// Protected notes RPC requests. This protocol is separate from all MCP and scheduler methods.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum OwnerRequest {
    Apply(Box<ApplyRequest>),
    Undo(UndoRequest),
    Recover(RecoveryRequest),
}

impl OwnerRequest {
    /// Apply only the owner operation, undo its exact journal batch, or read a receipt.
    pub(crate) fn execute(
        &self,
        db: &mut Connection,
        scope: &Scope,
        ctx: &WriteContext<'_>,
        author: &Author,
    ) -> Result<Option<NotesResult>> {
        match self {
            Self::Apply(req) => {
                let Operation::Approved(operation) = &req.operation else {
                    bail!("the owner writer applies only explicit owner operations");
                };
                ensure!(
                    req.key.proposal == approved_proposal(&req.cycle, operation)?,
                    "invalid approved operation ID"
                );
                apply_notes(db, scope, ctx, author, req).map(Some)
            }
            Self::Undo(req) => undo_notes(db, scope, ctx, author, req).map(Some),
            Self::Recover(req) => recover_notes(db, scope, ctx, req),
        }
    }

    /// Check the response against the exact dispatched operation before acknowledging it.
    pub(super) fn matches(&self, result: &NotesResult) -> bool {
        let key = match self {
            Self::Apply(req) => &req.key,
            Self::Undo(req) => &req.key,
            Self::Recover(req) => &req.key,
        };
        key.scope == result.key.scope
            && key.proposal == result.key.proposal
            && key.fingerprint == result.key.fingerprint
            && (!matches!(self, Self::Undo(_)) || result.undo_batch.is_some())
    }
}

/// Request to undo the recorded application for this exact scoped proposal.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UndoRequest {
    key: Key,
}

/// Read-only request for recovery when an acknowledgement may have been lost.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryRequest {
    key: Key,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoteVersion {
    pub id: i64,
    pub revision: i64,
    pub journal_id: Option<i64>,
}

/// Note versions written by one application. A promotion whose claim a live general note
/// or an earlier application already records is kept as an empty, batchless
/// application so that retries stay idempotent.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Applied {
    pub batch: Option<String>,
    pub notes: Vec<NoteVersion>,
}

impl Applied {
    /// Whether the application recorded an already present claim and wrote nothing.
    pub(crate) fn skipped(&self) -> bool {
        self.batch.is_none() && self.notes.is_empty()
    }
}

/// Minimal notes-side response. The archive accepts it only from the notes service.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotesResult {
    key: Key,
    applied: Applied,
    undo_batch: Option<String>,
}

impl NotesResult {
    /// The note versions this application committed, or an empty skip.
    pub(crate) fn applied(&self) -> &Applied {
        &self.applied
    }
}

/// The outcome an archive receipt substantiates, without note text.
pub(super) fn outcome(receipt: &Receipt) -> Value {
    // Written note versions stay visible while an undo is only requested.
    let notes: Vec<_> = receipt
        .applied
        .iter()
        .filter(|_| receipt.undo_batch.is_none())
        .flat_map(|applied| &applied.notes)
        .map(|note| json!({"id": note.id, "revision": note.revision}))
        .collect();
    let written = receipt
        .applied
        .as_ref()
        .is_some_and(|applied| !applied.notes.is_empty());
    let state = if receipt.undo_batch.is_some() {
        "undone"
    } else if receipt.undo_requested {
        "undo_pending"
    } else if written {
        "added"
    } else if receipt.applied.as_ref().is_some_and(Applied::skipped) {
        "skipped"
    } else {
        "unconfirmed"
    };
    let mut outcome = json!({"state": state});
    if !notes.is_empty() {
        outcome["notes"] = Value::Array(notes);
    }
    outcome
}

/// Read a scoped cycle's application receipts in a stable order, each with its
/// archive proposal ID. Reads nothing before the optional ledger exists.
pub(crate) fn outcomes(
    db: &Connection,
    scope: &Scope,
    cycle: &str,
) -> Result<Vec<(String, Value)>> {
    if !has_table(db, "consolidation_applications")? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT proposal, applied, undo_requested, undo_batch FROM consolidation_applications
         WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3 ORDER BY proposal",
    )?;
    let rows = statement.query_map(params![scope.workspace, scope.principal, cycle], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, bool>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut outcomes = Vec::new();
    for row in rows {
        let (proposal, applied, undo_requested, undo_batch) = row?;
        let receipt = Receipt {
            applied: applied.as_deref().map(serde_json::from_str).transpose()?,
            undo_requested,
            undo_batch,
        };
        outcomes.push((proposal, outcome(&receipt)));
    }
    Ok(outcomes)
}

/// Scoped archive acknowledgement. A missing application or undo batch can be pending.
#[derive(Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub applied: Option<Applied>,
    pub undo_requested: bool,
    pub undo_batch: Option<String>,
}

/// Fingerprint canonical operation data without retaining it in either receipt store.
fn digest(input: &impl Serialize) -> Result<String> {
    let mut value = serde_json::to_value(input)?;
    value.sort_all_objects();
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?)))
}

/// Initialize the protected archive ledger after checking its source cycle exists.
fn init_archive(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_applications (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             proposal TEXT NOT NULL,
             cycle_id TEXT NOT NULL,
             fingerprint TEXT NOT NULL,
             applied TEXT,
             undo_requested INTEGER NOT NULL DEFAULT 0 CHECK (undo_requested IN (0, 1)),
             undo_batch TEXT CHECK (undo_batch IS NULL OR (applied IS NOT NULL AND undo_requested = 1)),
             PRIMARY KEY (workspace, principal, proposal)
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS consolidation_applications_purge
         AFTER DELETE ON consolidation_cycles
         BEGIN
             DELETE FROM consolidation_applications
             WHERE workspace = OLD.workspace AND principal = OLD.principal AND cycle_id = OLD.id;
         END;",
    )?;
    Ok(())
}

/// Initialize the opaque notes-side idempotency markers in the notes transaction.
fn init_notes(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS note_consolidation_applications (
             operation_key TEXT PRIMARY KEY,
             fingerprint TEXT NOT NULL,
             promotion_claim TEXT,
             applied TEXT NOT NULL,
             undo_batch TEXT
         ) WITHOUT ROWID;
         CREATE UNIQUE INDEX IF NOT EXISTS note_consolidation_live_promotion
         ON note_consolidation_applications (promotion_claim)
         WHERE promotion_claim IS NOT NULL AND undo_batch IS NULL;",
    )?;
    Ok(())
}

/// Fingerprint the cycle and operation together, pinning their format for retries.
fn fingerprint(cycle: &str, operation: &Operation) -> Result<String> {
    digest(&("consolidation-operation-v1", cycle, operation))
}

/// Reserve one operation from a current scoped cycle without copying proposal text into receipts.
fn prepare(
    db: &mut Connection,
    scope: &Scope,
    cycle: &str,
    proposal: &str,
    operation: Operation,
) -> Result<Preparation<ApplyRequest>> {
    let redactor = Redactor::with_key(None)?;
    ensure!(
        [
            scope.workspace.as_str(),
            scope.principal.as_str(),
            cycle,
            proposal
        ]
        .into_iter()
        .all(|id| super::valid(&redactor, id)),
        "invalid consolidation application identity"
    );
    operation.validate()?;
    match &operation {
        Operation::Approved(_) => ensure!(
            !proposal.starts_with(PROMOTION),
            "approved operations cannot use the promotion namespace"
        ),
        Operation::Promotion { claim, .. } => ensure!(
            proposal == promotion_proposal(cycle, claim)?,
            "invalid consolidation promotion identity"
        ),
    }
    let key = Key {
        scope: scope.clone(),
        proposal: proposal.to_owned(),
        fingerprint: fingerprint(cycle, &operation)?,
    };

    db.pragma_update(None, "secure_delete", "ON")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let complete: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM consolidation_cycles
         WHERE workspace = ?1 AND principal = ?2 AND id = ?3
           AND citations IS NOT NULL AND proposal_digest IS NOT NULL)",
        params![scope.workspace, scope.principal, cycle],
        |row| row.get(0),
    )?;
    ensure!(complete, "unknown or incomplete scoped consolidation cycle");
    if matches!(&operation, Operation::Approved(_)) {
        ensure!(
            has_table(&tx, "consolidation_reviews")?,
            "consolidation review requires explicit acceptance"
        );
        let accepted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM consolidation_reviews
             WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3 AND status = 'accepted')",
            params![scope.workspace, scope.principal, cycle],
            |row| row.get(0),
        )?;
        ensure!(
            accepted,
            "consolidation review requires explicit acceptance"
        );
    }
    init_archive(&tx)?;
    tx.execute(
        "INSERT INTO consolidation_applications (workspace, principal, proposal, cycle_id, fingerprint)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (workspace, principal, proposal) DO NOTHING",
        params![scope.workspace, scope.principal, proposal, cycle, key.fingerprint],
    )?;
    let (saved, state) =
        archive_state(&tx, scope, proposal)?.context("missing application reservation")?;
    ensure!(
        saved == key.fingerprint,
        "conflicting consolidation application replay"
    );
    tx.commit()?;
    if state.applied.is_some() {
        return Ok(Preparation::Recorded(state));
    }
    Ok(Preparation::Dispatch(ApplyRequest {
        key,
        cycle: cycle.to_owned(),
        operation,
    }))
}

/// Stable owner operation ID for an exact retry of the same approved operation.
pub(super) fn approved_proposal(cycle: &str, operation: &ApprovedOperation) -> Result<String> {
    let digest = digest(&("consolidation-owner-operation-v1", cycle, operation))?;
    Ok(format!("owner:{digest}"))
}

/// Reserve an exact operation separately confirmed by the authenticated owner.
///
/// The caller revalidates the evidence and binds the approved operation to the
/// indicated accepted cycle. `proposal` is the stable normalized operation ID
/// for the applicable evidence revisions and policy version, outside the
/// promotion namespace.
pub(crate) fn prepare_approved(
    db: &mut Connection,
    scope: &Scope,
    cycle: &str,
    proposal: &str,
    operation: ApprovedOperation,
) -> Result<Preparation<ApplyRequest>> {
    prepare(db, scope, cycle, proposal, Operation::Approved(operation))
}

/// Derive a promotion's stable proposal ID from its cycle and claim dedup key.
pub(super) fn promotion_proposal(cycle: &str, claim: &str) -> Result<String> {
    let digest = digest(&("consolidation-promotion-proposal-v1", cycle, claim))?;
    Ok(format!("{PROMOTION}{}", &digest[..32]))
}

/// Reserve one validated candidate of the cycle under its derived proposal ID.
/// The notes service creates only an unverified note from it.
fn prepare_promotion(
    db: &mut Connection,
    scope: &Scope,
    cycle: &str,
    candidate: Candidate,
) -> Result<Preparation<ApplyRequest>> {
    let proposal = promotion_proposal(cycle, &candidate.external_id)?;
    prepare(
        db,
        scope,
        cycle,
        &proposal,
        Operation::Promotion {
            category: candidate.category,
            title: candidate.title,
            body: candidate.body,
            claim: candidate.external_id,
        },
    )
}

/// Prove that `proposals` are the exact receipt of a completed scoped cycle and
/// that the owner has not rejected its review.
fn verify_completion(db: &Connection, scope: &Scope, cycle: &str, proposals: &Value) -> Result<()> {
    let saved = db
        .query_row(
            "SELECT proposal_digest FROM consolidation_cycles
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3 AND citations IS NOT NULL",
            params![scope.workspace, scope.principal, cycle],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?
        .flatten()
        .context("unknown or incomplete scoped consolidation cycle")?;
    // Match the completion receipt: compact JSON with recursively sorted object keys.
    let mut canonical = proposals.clone();
    canonical.sort_all_objects();
    ensure!(
        saved.as_slice() == Sha256::digest(serde_json::to_vec(&canonical)?).as_slice(),
        "consolidation proposals do not match the completed review"
    );
    if has_table(db, "consolidation_reviews")? {
        let rejected: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM consolidation_reviews
             WHERE workspace = ?1 AND principal = ?2 AND cycle_id = ?3 AND status = 'rejected')",
            params![scope.workspace, scope.principal, cycle],
            |row| row.get(0),
        )?;
        ensure!(!rejected, "the owner rejected this consolidation review");
    }
    Ok(())
}

/// Reserve every assisted promotion of a completed cycle from its frozen evidence.
///
/// `visible` is the service's revocation-filtered archive snapshot. Every frozen
/// member must remain visible, and `proposals` must match the completion
/// receipt. The archive service serializes this with every other dispatch. The
/// result holds one reservation or recorded receipt per derived draft.
pub(crate) fn promote(
    db: &mut Connection,
    scope: &Scope,
    cycle: &str,
    visible: &[Event],
    proposals: &Value,
) -> Result<Vec<Preparation<ApplyRequest>>> {
    let batch = cycle::exact(db, scope, visible, cycle)?;
    let events = Vec::<Event>::deserialize(&batch["events"])
        .map_err(|_| anyhow::anyhow!("invalid frozen consolidation evidence"))?;
    let candidates = promotion::candidates(&events, proposals)?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    verify_completion(db, scope, cycle, proposals)?;
    let mut reserved = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        reserved.push(prepare_promotion(db, scope, cycle, candidate)?);
    }
    Ok(reserved)
}

/// Allow read-only lookup before an optional ledger has been initialized.
fn has_table(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1 AND type = 'table')",
        [table],
        |row| row.get(0),
    )?)
}

/// Read one archive reservation and decode its current acknowledgement.
fn archive_state(
    db: &Connection,
    scope: &Scope,
    proposal: &str,
) -> Result<Option<(String, Receipt)>> {
    if !has_table(db, "consolidation_applications")? {
        return Ok(None);
    }
    let row = db.query_row(
        "SELECT fingerprint, applied, undo_requested, undo_batch FROM consolidation_applications
         WHERE workspace = ?1 AND principal = ?2 AND proposal = ?3",
        params![scope.workspace, scope.principal, proposal],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?,
                 row.get::<_, bool>(2)?, row.get::<_, Option<String>>(3)?)),
    ).optional()?;
    row.map(|(fingerprint, applied, undo_requested, undo_batch)| {
        Ok((
            fingerprint,
            Receipt {
                applied: applied.as_deref().map(serde_json::from_str).transpose()?,
                undo_requested,
                undo_batch,
            },
        ))
    })
    .transpose()
}

/// Read only the verified scope's receipt, including pending apply or undo.
pub(crate) fn receipt(db: &Connection, scope: &Scope, proposal: &str) -> Result<Option<Receipt>> {
    Ok(archive_state(db, scope, proposal)?.map(|(_, receipt)| receipt))
}

/// Reconstruct a read-only reconciliation request without the original proposal payload.
pub(crate) fn prepare_recovery(
    db: &Connection,
    scope: &Scope,
    proposal: &str,
) -> Result<RecoveryRequest> {
    let (fingerprint, _) =
        archive_state(db, scope, proposal)?.context("unknown scoped consolidation application")?;
    Ok(RecoveryRequest {
        key: Key {
            scope: scope.clone(),
            proposal: proposal.to_owned(),
            fingerprint,
        },
    })
}

/// List promotion reservations whose notes acknowledgement is missing, in a stable order.
/// Reservations of owner-approved operations and pending undo are left to the owner route.
pub(crate) fn pending_recoveries(
    db: &Connection,
    scope: &Scope,
    limit: usize,
) -> Result<Vec<RecoveryRequest>> {
    if !has_table(db, "consolidation_applications")? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT proposal, fingerprint FROM consolidation_applications
         WHERE workspace = ?1 AND principal = ?2 AND applied IS NULL
           AND substr(proposal, 1, length(?3)) = ?3
         ORDER BY cycle_id, proposal LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![
            scope.workspace,
            scope.principal,
            PROMOTION,
            i64::try_from(limit)?
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut pending = Vec::new();
    for row in rows {
        let (proposal, fingerprint) = row?;
        pending.push(RecoveryRequest {
            key: Key {
                scope: scope.clone(),
                proposal,
                fingerprint,
            },
        });
    }
    Ok(pending)
}

/// Drop a promotion reservation that the notes service reports it never committed.
///
/// Only an unacknowledged reservation without a requested undo matches. A later
/// promotion of the same cycle reserves it again under the same notes key, so the
/// notes marker still prevents a second write. Returns whether a row was dropped.
pub(crate) fn release(db: &mut Connection, scope: &Scope, req: &RecoveryRequest) -> Result<bool> {
    let key = &req.key;
    ensure!(
        scope == &key.scope && key.proposal.starts_with(PROMOTION),
        "consolidation release scope mismatch"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !has_table(&tx, "consolidation_applications")? {
        return Ok(false);
    }
    let removed = tx.execute(
        "DELETE FROM consolidation_applications
         WHERE workspace = ?1 AND principal = ?2 AND proposal = ?3 AND fingerprint = ?4
           AND applied IS NULL AND undo_requested = 0",
        params![
            scope.workspace,
            scope.principal,
            key.proposal,
            key.fingerprint
        ],
    )?;
    tx.commit()?;
    Ok(removed == 1)
}

/// Read the atomic notes receipt without interpreting current note state.
fn notes_result(db: &Connection, key: &Key) -> Result<Option<NotesResult>> {
    let row = db.query_row(
        "SELECT fingerprint, applied, undo_batch FROM note_consolidation_applications WHERE operation_key = ?1",
        [key.notes_key()?],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
    ).optional()?;
    row.map(|(fingerprint, applied, undo_batch)| {
        ensure!(
            fingerprint == key.fingerprint,
            "conflicting notes application replay"
        );
        Ok(NotesResult {
            key: key.clone(),
            applied: serde_json::from_str(&applied)?,
            undo_batch,
        })
    })
    .transpose()
}

/// Read a committed notes result even if the original operation now lacks approval.
pub(crate) fn recover_notes(
    db: &Connection,
    scope: &Scope,
    ctx: &WriteContext<'_>,
    req: &RecoveryRequest,
) -> Result<Option<NotesResult>> {
    check_route(scope, ctx, &req.key)?;
    if !has_table(db, "note_consolidation_applications")? {
        return Ok(None);
    }
    notes_result(db, &req.key)
}

/// Snapshot the whole batch, rejecting targets outside general in this workspace.
fn batch_versions(db: &Connection, workspace: &str, batch: &str) -> Result<Vec<NoteVersion>> {
    let mut statement = db.prepare(
        "SELECT j.id, j.note_id, n.workspace, n.revision, n.space_slot
         FROM note_journal AS j JOIN notes AS n ON n.id = j.note_id
         WHERE j.batch_id = ?1 ORDER BY j.id",
    )?;
    let mut rows = statement.query([batch])?;
    let mut notes = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(
            row.get::<_, String>(2)? == workspace && row.get::<_, i64>(4)? == 1,
            "consolidation journal scope mismatch"
        );
        notes.push(NoteVersion {
            id: row.get(1)?,
            revision: row.get(3)?,
            journal_id: Some(row.get(0)?),
        });
    }
    ensure!(
        !notes.is_empty(),
        "consolidation batch has no journal entries"
    );
    Ok(notes)
}

/// Require the authenticated notes route to match both scope coordinates.
fn check_route(scope: &Scope, ctx: &WriteContext<'_>, key: &Key) -> Result<()> {
    ensure!(
        scope == &key.scope && scope.workspace == ctx.workspace && ctx.batch.is_none(),
        "consolidation notes scope or batch mismatch"
    );
    Ok(())
}

/// Refuse a merged duplicate and snapshot the note versions of a completed write.
fn applied_from(
    tx: &Connection,
    ctx: &WriteContext<'_>,
    outcome: write::Outcome,
) -> Result<Applied> {
    // Note add can merge links into an existing duplicate. An add approval or
    // assisted promotion does not authorize an edit to that other note.
    if outcome.action == "duplicate" {
        return Err(
            NoteError::conflict("a live note already records this consolidation claim").into(),
        );
    }
    let batch = (!outcome.batch.is_empty()).then_some(outcome.batch);
    let notes = match &batch {
        Some(batch) => batch_versions(tx, ctx.workspace, batch)?,
        None => vec![NoteVersion {
            id: outcome.id,
            revision: outcome.revision,
            journal_id: None,
        }],
    };
    Ok(Applied { batch, notes })
}

/// Only a live General note can satisfy a new claim. Withdrawn notes in any
/// space reserve their tracker ID and cause the same conflict as a live
/// note outside General. Never load the conflicting note's ID, title or body.
fn general_claim_exists(db: &Connection, workspace: &str, claim: &str) -> Result<bool> {
    let general: Option<bool> = db
        .query_row(
            "SELECT space_slot=1 AND withdrawn=0 FROM notes
             WHERE workspace=? AND external_id=? COLLATE NOCASE
               AND (state IN ('active','unverified') OR withdrawn=1)",
            params![workspace, claim],
            |row| row.get(0),
        )
        .optional()?;
    match general {
        None => Ok(false),
        Some(true) => Ok(true),
        Some(false) => Err(NoteError {
            field: Some("external_id".into()),
            ..NoteError::conflict("promotion external_id is already in use")
        }
        .into()),
    }
}

/// Apply exactly once on the notes service. The marker commits with the journal.
///
/// Lost acknowledgements must retry the exact request. An existing marker returns
/// its original note versions and batch even when later edits changed the notes.
/// Previously applied claims stay recorded even if the tracker ID changes
/// hands. Only a new claim can hit an external ID conflict, leaving its
/// reservation without a notes receipt for manual review.
fn apply_notes(
    db: &mut Connection,
    scope: &Scope,
    ctx: &WriteContext<'_>,
    author: &Author,
    req: &ApplyRequest,
) -> Result<NotesResult> {
    let key = &req.key;
    check_route(scope, ctx, key)?;
    req.operation.validate()?;
    ensure!(
        key.fingerprint == fingerprint(&req.cycle, &req.operation)?,
        "invalid consolidation operation fingerprint"
    );
    let tx = write::begin(db)?;
    init_notes(&tx)?;
    if let Some(prior) = notes_result(&tx, key)? {
        return Ok(prior);
    }
    if !ctx.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    let (applied, promotion_claim) = match &req.operation {
        Operation::Approved(operation) => (
            applied_from(&tx, ctx, operation.apply(&tx, ctx, author)?)?,
            None,
        ),
        Operation::Promotion {
            category,
            title,
            body,
            claim,
        } => {
            let claim_key = digest(&("consolidation-promotion-v1", scope, claim))?;
            let recorded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM note_consolidation_applications
                 WHERE promotion_claim = ?1 AND undo_batch IS NULL)",
                [&claim_key],
                |row| row.get(0),
            )?;
            if recorded || general_claim_exists(&tx, ctx.workspace, claim)? {
                let skipped = Applied {
                    batch: None,
                    notes: Vec::new(),
                };
                (skipped, None)
            } else {
                let draft = Draft {
                    category: category.clone(),
                    title: title.clone(),
                    body: body.clone(),
                    state: Some("unverified".into()),
                    external_id: Some(claim.clone()),
                    ..Draft::default()
                };
                let outcome = write::add(&tx, ctx, author, &draft)?;
                (applied_from(&tx, ctx, outcome)?, Some(claim_key))
            }
        }
    };
    tx.execute(
        "INSERT INTO note_consolidation_applications (operation_key, fingerprint, promotion_claim, applied)
         VALUES (?1, ?2, ?3, ?4)",
        params![key.notes_key()?, key.fingerprint, promotion_claim, serde_json::to_string(&applied)?],
    )?;
    tx.commit()?;
    Ok(NotesResult {
        key: key.clone(),
        applied,
        undo_batch: None,
    })
}

/// Apply one archive reservation of an assisted promotion on the notes service.
///
/// This is the only notes-side apply entry for the scheduler. The request must be a
/// promotion of `cycle` under its derived proposal ID and equal one of the
/// `expected` drafts that the scheduler derived from the same sealed summary and
/// frozen evidence. Owner-approved operations are refused, so an archive reply can
/// never edit, supersede or forget a note through this path.
pub(crate) fn apply_promotion(
    db: &mut Connection,
    scope: &Scope,
    ctx: &WriteContext<'_>,
    author: &Author,
    req: &ApplyRequest,
    cycle: &str,
    expected: &[Candidate],
) -> Result<NotesResult> {
    let Operation::Promotion {
        category,
        title,
        body,
        claim,
    } = &req.operation
    else {
        bail!("the scheduler applies only assisted promotion drafts");
    };
    ensure!(
        req.cycle == cycle
            && req.key.proposal == promotion_proposal(cycle, claim)?
            && expected.iter().any(|draft| {
                draft.category == *category
                    && draft.title == *title
                    && draft.body == *body
                    && draft.external_id == *claim
            }),
        "promotion request does not match the sealed consolidation summary"
    );
    apply_notes(db, scope, ctx, author, req)
}

/// Acknowledge the trusted notes result without downgrading an already recorded undo.
pub(crate) fn record_result(
    db: &mut Connection,
    scope: &Scope,
    result: &NotesResult,
) -> Result<Receipt> {
    let key = &result.key;
    ensure!(
        scope == &key.scope,
        "consolidation acknowledgement scope mismatch"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (saved, mut state) = archive_state(&tx, scope, &key.proposal)?
        .context("unknown scoped consolidation application")?;
    ensure!(
        saved == key.fingerprint,
        "conflicting consolidation acknowledgement"
    );
    if let Some(applied) = &state.applied {
        ensure!(
            applied == &result.applied,
            "conflicting consolidation application receipt"
        );
    }
    if let Some(undo) = &result.undo_batch {
        ensure!(
            state.undo_requested,
            "unsolicited consolidation undo acknowledgement"
        );
        if let Some(previous) = &state.undo_batch {
            ensure!(previous == undo, "conflicting consolidation undo receipt");
        }
        state.undo_batch = Some(undo.clone());
    }
    state.applied = Some(result.applied.clone());
    tx.execute(
        "UPDATE consolidation_applications SET applied = ?4, undo_batch = ?5
         WHERE workspace = ?1 AND principal = ?2 AND proposal = ?3",
        params![
            scope.workspace,
            scope.principal,
            key.proposal,
            serde_json::to_string(&result.applied)?,
            state.undo_batch
        ],
    )?;
    tx.commit()?;
    Ok(state)
}

/// Acknowledge a notes receipt of an assisted promotion for the resident scheduler.
/// Receipts of owner-approved operations and undo receipts stay with the owner route.
pub(crate) fn record_promotion(
    db: &mut Connection,
    scope: &Scope,
    result: &NotesResult,
) -> Result<Receipt> {
    ensure!(
        result.key.proposal.starts_with(PROMOTION) && result.undo_batch.is_none(),
        "the scheduler acknowledges only assisted promotion receipts"
    );
    record_result(db, scope, result)
}

/// Reserve an authenticated owner's undo of a scoped journaled application.
pub(crate) fn prepare_undo(
    db: &mut Connection,
    scope: &Scope,
    proposal: &str,
) -> Result<Preparation<UndoRequest>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (fingerprint, state) =
        archive_state(&tx, scope, proposal)?.context("unknown scoped consolidation application")?;
    ensure!(
        state
            .applied
            .as_ref()
            .and_then(|applied| applied.batch.as_ref())
            .is_some(),
        "consolidation application has no acknowledged journal batch"
    );
    if state.undo_batch.is_some() {
        return Ok(Preparation::Recorded(state));
    }
    tx.execute(
        "UPDATE consolidation_applications SET undo_requested = 1
         WHERE workspace = ?1 AND principal = ?2 AND proposal = ?3",
        params![scope.workspace, scope.principal, proposal],
    )?;
    tx.commit()?;
    Ok(Preparation::Dispatch(UndoRequest {
        key: Key {
            scope: scope.clone(),
            proposal: proposal.to_owned(),
            fingerprint,
        },
    }))
}

/// Run undo and record it atomically, rolling back the whole batch on any conflict.
pub(crate) fn undo_notes(
    db: &mut Connection,
    scope: &Scope,
    ctx: &WriteContext<'_>,
    author: &Author,
    req: &UndoRequest,
) -> Result<NotesResult> {
    let key = &req.key;
    check_route(scope, ctx, key)?;
    let tx = write::begin(db)?;
    let mut result = notes_result(&tx, key)?.context("missing committed notes receipt")?;
    if result.undo_batch.is_some() {
        return Ok(result);
    }
    let batch = result
        .applied
        .batch
        .as_ref()
        .context("consolidation application has no journal batch")?;
    let current = batch_versions(&tx, ctx.workspace, batch)?;
    if current != result.applied.notes {
        return Err(
            NoteError::conflict("the consolidation batch or note revisions changed").into(),
        );
    }
    for note in &current {
        // batch_versions verified every ID in this transaction belongs to general.
        // A later edit followed by its undo can restore the same revision. An
        // intervening manual journal entry still requires conflict resolution.
        let later: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM note_journal AS j JOIN note_batches AS b ON b.id = j.batch_id
             WHERE j.note_id = ?1 AND j.id > ?2 AND b.kind != 'refresh')",
            params![note.id, note.journal_id],
            |row| row.get(0),
        )?;
        if later {
            return Err(NoteError::conflict(
                "a later journal entry affects the consolidation batch",
            )
            .into());
        }
    }
    let report = write::undo(&tx, author, &UndoTarget::Batch(batch.clone()), ctx.now)?;
    if !report.conflicts.is_empty() || report.restored.len() != current.len() {
        return Err(NoteError::conflict(
            "the consolidation batch cannot be undone without conflicts",
        )
        .into());
    }
    tx.execute(
        "UPDATE note_consolidation_applications SET undo_batch = ?2 WHERE operation_key = ?1",
        params![key.notes_key()?, report.batch],
    )?;
    tx.commit()?;
    result.undo_batch = Some(report.batch);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use agent_memory_core::notes::{Limits, open_writable};
    use serde_json::json;

    use super::*;
    use crate::consolidation::review;

    /// A synthetic owner message that supports the fixture claim.
    fn event(id: &str, at: i64) -> Event {
        Event {
            id: id.into(),
            session: "fixture-session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at,
            text: "A fixture records the result.".into(),
        }
    }

    /// Freeze the uncovered `visible` events for `day` and complete the cycle with
    /// one fact proposal that cites `source`.
    fn complete_cycle(
        db: &mut Connection,
        scope: &Scope,
        visible: &[Event],
        day: &str,
        source: &Event,
    ) -> Result<(String, Value)> {
        let proposals = json!([{
            "kind": "fact",
            "target": "Fixture result",
            "evidence": [{"id": source.id, "quote": source.text}]
        }]);
        let batch = cycle::prepare(db, scope, visible, day, 4096)?;
        let id = batch["id"]
            .as_str()
            .context("missing synthetic cycle")?
            .to_owned();
        cycle::complete(db, scope, &id, visible, &proposals)?;
        Ok((id, proposals))
    }

    /// Open separate synthetic stores and complete a reviewable proposal batch.
    fn archive(scope: &Scope, accept: bool) -> Result<(Connection, String, Event, Value)> {
        let mut db = Connection::open_in_memory()?;
        let event = event("fixture-event", 20);
        let visible = std::slice::from_ref(&event);
        let (id, proposals) = complete_cycle(&mut db, scope, visible, "2026-12-11", &event)?;
        if accept {
            review::decide(&mut db, scope, &id, "accept", "synthetic approval")?;
        }
        Ok((db, id, event, proposals))
    }

    /// Reserve the single promotion of a cycle and return its notes request.
    fn reserve(
        db: &mut Connection,
        scope: &Scope,
        cycle: &str,
        visible: &[Event],
        proposals: &Value,
    ) -> Result<ApplyRequest> {
        let mut reserved = promote(db, scope, cycle, visible, proposals)?;
        ensure!(reserved.len() == 1, "expected one synthetic promotion");
        dispatch(reserved.pop().context("missing synthetic promotion")?)
    }

    /// Use the ordinary writable note store and writer context for all note changes.
    struct Writer {
        dir: tempfile::TempDir,
        redactor: Redactor,
        limits: Limits,
        author: Author,
        scope: Scope,
    }

    impl Writer {
        fn new() -> Result<Self> {
            Ok(Self {
                dir: tempfile::tempdir()?,
                redactor: Redactor::with_key(None)?,
                limits: Limits::default(),
                author: Author::cli(123),
                scope: Scope {
                    workspace: "workspace".into(),
                    principal: "owner".into(),
                },
            })
        }

        fn open(&self) -> Result<Connection> {
            open_writable(&self.dir.path().join("notes.sqlite"))
        }

        fn context(&self) -> WriteContext<'_> {
            WriteContext {
                redactor: &self.redactor,
                index: None,
                limits: &self.limits,
                now: 1_796_000_000_000,
                workspace: &self.scope.workspace,
                batch: None,
            }
        }

        fn add(&self, db: &mut Connection, title: &str) -> Result<write::Outcome> {
            self.add_draft(db, Draft::from(&draft(title)))
        }

        /// Record a claim outside consolidation under its tracker ID.
        fn add_claim(&self, db: &mut Connection, title: &str, claim: &str) -> Result<()> {
            let draft = Draft {
                external_id: Some(claim.into()),
                ..Draft::from(&draft(title))
            };
            self.add_draft(db, draft).map(drop)
        }

        fn add_draft(&self, db: &mut Connection, draft: Draft) -> Result<write::Outcome> {
            let tx = write::begin(db)?;
            let result = write::add(&tx, &self.context(), &self.author, &draft)?;
            tx.commit()?;
            Ok(result)
        }

        /// Apply a promotion the way the resident's scheduler does.
        fn apply(
            &self,
            db: &mut Connection,
            req: &ApplyRequest,
            cycle: &str,
            expected: &[Candidate],
        ) -> Result<NotesResult> {
            apply_promotion(
                db,
                &self.scope,
                &self.context(),
                &self.author,
                req,
                cycle,
                expected,
            )
        }
    }

    fn draft(title: &str) -> DraftSpec {
        DraftSpec {
            category: "fact".into(),
            title: title.into(),
            body: format!("Details about {title}."),
            ..DraftSpec::default()
        }
    }

    fn dispatch<R>(state: Preparation<R>) -> Result<R> {
        match state {
            Preparation::Dispatch(req) => Ok(req),
            Preparation::Recorded(_) => anyhow::bail!("expected a request in the synthetic test"),
        }
    }

    fn journal_count(db: &Connection) -> Result<i64> {
        Ok(db.query_row("SELECT count(*) FROM note_journal", [], |row| row.get(0))?)
    }

    /// A lost apply or undo acknowledgement can be read after reopening notes without dispatch.
    #[test]
    fn reconcile_after_each_notes_commit() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, _, _) = archive(scope, true)?;
        let add = ApprovedOperation::Add(draft("Fixture result"));
        let req = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            add.clone(),
        )?)?;
        let req: ApplyRequest = serde_json::from_slice(&serde_json::to_vec(&req)?)?;
        let recovery = prepare_recovery(&archive, scope, "proposal")?;
        assert!(
            receipt(&archive, scope, "proposal")?
                .context("missing archive receipt")?
                .applied
                .is_none()
        );
        let mut db = writer.open()?;
        let ctx = writer.context();
        assert!(recover_notes(&db, scope, &ctx, &recovery)?.is_none());
        let initial = apply_notes(&mut db, scope, &ctx, &writer.author, &req)?;
        drop(db);
        let mut db = writer.open()?;
        let retry = apply_notes(&mut db, scope, &ctx, &writer.author, &req)?;
        assert_eq!(retry.applied, initial.applied);
        assert_eq!(journal_count(&db)?, 1);

        review::decide(&mut archive, scope, &cycle, "undo", "review changed")?;
        assert!(prepare_approved(&mut archive, scope, &cycle, "proposal", add.clone()).is_err());
        let recovered =
            recover_notes(&db, scope, &ctx, &recovery)?.context("missing notes receipt")?;
        let applied = record_result(&mut archive, scope, &recovered)?;
        assert_eq!(applied.applied.as_ref(), Some(&initial.applied));
        let undo = dispatch(prepare_undo(&mut archive, scope, "proposal")?)?;
        let undone = undo_notes(&mut db, scope, &ctx, &writer.author, &undo)?;
        drop(db);
        let mut db = writer.open()?;
        assert_eq!(
            undo_notes(&mut db, scope, &ctx, &writer.author, &undo)?.undo_batch,
            undone.undo_batch
        );
        let recovered =
            recover_notes(&db, scope, &ctx, &recovery)?.context("missing notes receipt")?;
        let receipt = record_result(&mut archive, scope, &recovered)?;
        assert_eq!(receipt.undo_batch, undone.undo_batch);
        assert!(receipt.undo_requested);
        assert_eq!(record_result(&mut archive, scope, &initial)?, receipt);
        assert!(matches!(prepare_undo(&mut archive, scope, "proposal")?,
            Preparation::Recorded(saved) if saved == receipt));
        review::decide(&mut archive, scope, &cycle, "accept", "synthetic approval")?;
        assert!(
            matches!(prepare_approved(&mut archive, scope, &cycle, "proposal", add)?,
            Preparation::Recorded(saved) if saved == receipt)
        );
        assert_eq!(journal_count(&db)?, 2);
        let note =
            write::snapshot(&db, initial.applied.notes[0].id)?.context("missing fixture note")?;
        assert_eq!(note.state, "forgotten");
        Ok(())
    }

    /// A failed marker insert rolls back the note and journal in the same transaction.
    #[test]
    fn failed_marker_insert_rolls_back_writer() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, _, _) = archive(scope, true)?;
        let req = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            ApprovedOperation::Add(draft("Fixture result")),
        )?)?;
        let mut db = writer.open()?;
        let tx = write::begin(&mut db)?;
        init_notes(&tx)?;
        tx.execute_batch(
            "CREATE TRIGGER reject_marker BEFORE INSERT ON note_consolidation_applications
             BEGIN SELECT RAISE(ABORT, 'synthetic marker failure'); END;",
        )?;
        tx.commit()?;
        let ctx = writer.context();
        assert!(apply_notes(&mut db, scope, &ctx, &writer.author, &req).is_err());
        assert_eq!(journal_count(&db)?, 0);
        let count: i64 = db.query_row("SELECT count(*) FROM notes", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        let recovery = prepare_recovery(&archive, scope, "proposal")?;
        assert!(recover_notes(&db, scope, &ctx, &recovery)?.is_none());
        db.execute_batch("DROP TRIGGER reject_marker;")?;
        apply_notes(&mut db, scope, &ctx, &writer.author, &req)?;
        assert_eq!(journal_count(&db)?, 1);
        Ok(())
    }

    /// Missing owner acceptance, wrong scope, and changed retry payload all fail closed.
    #[test]
    fn approve_exactly_one_scoped_operation() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, _, _) = archive(scope, false)?;
        let other = Scope {
            principal: "other".into(),
            ..scope.clone()
        };
        let add = ApprovedOperation::Add(draft("Fixture result"));
        assert!(prepare_approved(&mut archive, scope, &cycle, "proposal", add.clone()).is_err());
        review::decide(&mut archive, scope, &cycle, "accept", "synthetic approval")?;
        let mut req = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            add,
        )?)?;
        let changed = ApprovedOperation::Add(draft("A different claim"));
        assert!(
            prepare_approved(&mut archive, scope, &cycle, "proposal", changed.clone()).is_err()
        );
        assert!(
            prepare_approved(&mut archive, &other, &cycle, "proposal", changed.clone()).is_err()
        );
        assert!(receipt(&archive, &other, "proposal")?.is_none());

        let mut db = writer.open()?;
        let ctx = writer.context();
        assert!(apply_notes(&mut db, &other, &ctx, &writer.author, &req).is_err());
        req.operation = Operation::Approved(changed);
        assert!(apply_notes(&mut db, scope, &ctx, &writer.author, &req).is_err());
        assert_eq!(journal_count(&db)?, 0);
        cycle::purge(&archive, scope)?;
        assert!(receipt(&archive, scope, "proposal")?.is_none());
        Ok(())
    }

    /// Promotions use the bounded draft, stay unverified, carry the claim as their
    /// tracker ID and settle once acknowledged.
    #[test]
    fn promotion_is_unverified_and_idempotent() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        let req = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let mut db = writer.open()?;
        let result = writer.apply(&mut db, &req, &cycle, &expected)?;
        assert!(!result.applied().skipped());
        let retry = writer.apply(&mut db, &req, &cycle, &expected)?;
        assert_eq!(retry.applied(), result.applied());
        let note =
            write::snapshot(&db, result.applied.notes[0].id)?.context("missing fixture note")?;
        assert_eq!(note.state, "unverified");
        assert_eq!(note.external_id, Some(expected[0].external_id.clone()));
        assert!(!note.body.contains(&event.text));
        assert!(note.body.contains(&event.id));
        assert_eq!(journal_count(&db)?, 1);

        record_result(&mut archive, scope, &result)?;
        let settled = promote(&mut archive, scope, &cycle, visible, &proposals)?;
        assert!(
            matches!(settled.as_slice(), [Preparation::Recorded(receipt)]
            if receipt.applied.as_ref() == Some(result.applied()))
        );
        Ok(())
    }

    /// The archive reserves nothing without the completed digest, the full frozen
    /// evidence, the bound scope and an unrejected review.
    #[test]
    fn promotion_fails_closed_without_proof() -> Result<()> {
        let scope = Scope {
            workspace: "workspace".into(),
            principal: "owner".into(),
        };
        let (mut archive, cycle, event, proposals) = archive(&scope, false)?;
        let visible = std::slice::from_ref(&event);
        let mut changed = proposals.clone();
        changed[0]["target"] = json!("A different result");
        assert!(promote(&mut archive, &scope, &cycle, visible, &changed).is_err());
        assert!(promote(&mut archive, &scope, &cycle, &[], &proposals).is_err());
        let other = Scope {
            principal: "other".into(),
            ..scope.clone()
        };
        assert!(promote(&mut archive, &other, &cycle, visible, &proposals).is_err());
        review::decide(
            &mut archive,
            &scope,
            &cycle,
            "reject",
            "synthetic rejection",
        )?;
        assert!(promote(&mut archive, &scope, &cycle, visible, &proposals).is_err());
        assert!(pending_recoveries(&archive, &scope, RECONCILE_LIMIT)?.is_empty());
        Ok(())
    }

    /// A withdrawn tracker blocks a new claim just like an out-of-scope
    /// live tracker. A plain legacy forget releases the tracker.
    #[test]
    fn withdrawn_tracker_is_reserved_but_never_satisfies_a_claim() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE notes(workspace TEXT, space_slot INTEGER, external_id TEXT,
                                state TEXT, withdrawn INTEGER);
             INSERT INTO notes VALUES
                 ('ws',1,'General','forgotten',1),
                 ('ws',2,'Work','forgotten',1),
                 ('ws',2,'Foreign','active',0),
                 ('ws',1,'Forgotten','forgotten',0),
                 ('ws',1,'Live','unverified',0);",
        )?;
        for id in ["general", "work", "foreign"] {
            let failure = general_claim_exists(&db, "ws", id)
                .err()
                .context("reserved tracker was accepted")?;
            let conflict = failure
                .downcast_ref::<NoteError>()
                .context("missing note error")?;
            assert_eq!(conflict.code, "note_conflict");
            assert_eq!(conflict.field.as_deref(), Some("external_id"));
            assert_eq!(conflict.reason, "promotion external_id is already in use");
        }
        assert!(!general_claim_exists(&db, "ws", "forgotten")?);
        assert!(!general_claim_exists(&db, "other", "general")?);
        assert!(general_claim_exists(&db, "ws", "live")?);
        Ok(())
    }

    /// A live note that already holds the claim's tracker ID gets no second note.
    #[test]
    fn live_tracker_id_skips_the_promotion() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        let mut db = writer.open()?;
        writer.add_claim(
            &mut db,
            "Manually recorded result",
            &expected[0].external_id,
        )?;
        let req = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let result = writer.apply(&mut db, &req, &cycle, &expected)?;
        assert!(result.applied().skipped());
        let retry = writer.apply(&mut db, &req, &cycle, &expected)?;
        assert_eq!(retry.applied(), result.applied());
        assert_eq!(journal_count(&db)?, 1);
        let receipt = record_result(&mut archive, scope, &result)?;
        assert!(receipt.applied.is_some_and(|applied| applied.skipped()));
        assert!(prepare_undo(&mut archive, scope, &req.key.proposal).is_err());
        Ok(())
    }

    /// Withdrawing a manually recorded claim removes it from search while
    /// retaining its capacity and tracker reservation. The scheduler cannot
    /// resurrect it or acknowledge the promotion as a successful skip.
    #[test]
    fn withdrawn_general_note_blocks_promotion_without_receipt() -> Result<()> {
        use agent_memory_core::{
            notes::{project, read, spaces_v1},
            store,
        };

        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        let claim = &expected[0].external_id;
        let mut db = writer.open()?;
        let mut index = store::writable(&writer.dir.path().join("index.sqlite"))?;
        writer.add_claim(&mut db, "withdrawmarker", claim)?;
        let note = read::by_external_id(&db, &scope.workspace, claim)?
            .pop()
            .context("missing live claim")?;
        db.execute(
            "UPDATE notes SET stale_since=1 WHERE external_id=?",
            [claim],
        )?;
        let stale = read::ListQuery {
            state: Some("stale".into()),
            ..Default::default()
        };
        assert_eq!(read::list(&db, &stale, None, &scope.workspace)?.total, 1);
        project::fast_path(&mut index, &db, None)?;
        assert_eq!(store::lexical(&index, "withdrawmarker", 1)?.len(), 1);
        let call = |db: &mut Connection, method, args| {
            json!(spaces_v1::execute(
                db,
                &writer.context(),
                &writer.author,
                method,
                args
            ))
        };
        let caps = call(
            &mut db,
            "memory_v1_capabilities",
            json!({"workspace":scope.workspace}),
        );
        let withdrawn = call(
            &mut db,
            "memory_v1_note_withdraw",
            json!({
                "workspace":scope.workspace, "store_id":caps["data"]["store_id"],
                "space_id":caps["data"]["general_space_id"], "note_id":note.id,
                "expect_revision":1, "idempotency_key":"00000000-0000-4000-8000-000000000003"
            }),
        );
        assert_eq!(
            withdrawn["data"]["current_state"], "withdrawn",
            "{withdrawn}"
        );
        let before = journal_count(&db)?;
        let req = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let error = writer
            .apply(&mut db, &req, &cycle, &expected)
            .err()
            .context("withdrawn claim was accepted")?;
        let conflict = error
            .downcast_ref::<NoteError>()
            .context("missing note error")?;
        assert_eq!(conflict.code, "note_conflict");
        assert_eq!(conflict.field.as_deref(), Some("external_id"));
        assert_eq!(journal_count(&db)?, before);
        let pending = prepare_recovery(&archive, scope, &req.key.proposal)?;
        assert!(recover_notes(&db, scope, &writer.context(), &pending)?.is_none());
        assert_eq!(write::live_note_count(&db)?, 1);
        assert_eq!(read::list(&db, &stale, None, &scope.workspace)?.total, 0);
        assert!(read::by_external_id(&db, &scope.workspace, claim)?.is_empty());
        let overlay = read::fresh(&db, "withdrawmarker")?;
        assert!(overlay.hidden.contains(&note.id) && overlay.hits.is_empty());
        project::fast_path(&mut index, &db, None)?;
        assert!(store::lexical(&index, "withdrawmarker", 1)?.is_empty());
        Ok(())
    }

    /// A work note cannot fulfil a general promotion. The conflict leaves the
    /// frozen review available even after reconciliation releases the reservation.
    #[test]
    fn foreign_tracker_id_blocks_promotion_without_receipt() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        let mut db = writer.open()?;
        let ids = crate::notes::add_work_drafts(
            &mut db,
            &writer.context(),
            &writer.author,
            json!([{"key":"claim","note":{"category":"fact","title":"DraftMarker",
                "body":"DraftMarker body","external_id":expected[0].external_id}}]),
        )?;
        let request = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let failure = writer
            .apply(&mut db, &request, &cycle, &expected)
            .err()
            .context("foreign claim was accepted")?;
        let conflict = failure
            .downcast_ref::<NoteError>()
            .context("typed conflict")?;
        assert_eq!(conflict.code, "note_conflict");
        assert_eq!(conflict.field.as_deref(), Some("external_id"));
        assert!(!failure.to_string().contains("DraftMarker"));
        assert!(!failure.to_string().contains(&format!("note-{}", ids[0])));
        assert_eq!(journal_count(&db)?, 1);
        assert!(
            agent_memory_core::notes::read::by_external_id(
                &db,
                &scope.workspace,
                &expected[0].external_id
            )?
            .is_empty()
        );
        let pending = pending_recoveries(&archive, scope, RECONCILE_LIMIT)?
            .pop()
            .context("missing pending reservation")?;
        assert!(recover_notes(&db, scope, &writer.context(), &pending)?.is_none());
        assert!(release(&mut archive, scope, &pending)?);
        verify_completion(&archive, scope, &cycle, &proposals)?;
        let reserved_again = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        assert_eq!(request.key.notes_key()?, reserved_again.key.notes_key()?);
        Ok(())
    }

    /// A recorded claim stays skipped after the owner removes its note and
    /// a work space reuses its external ID.
    #[test]
    fn repeated_claim_is_recorded_without_recreating_a_removed_note() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, first, earlier, proposals) = archive(scope, false)?;
        let mut visible = vec![earlier];
        let expected = promotion::candidates(&visible, &proposals)?;
        let req = reserve(&mut archive, scope, &first, &visible, &proposals)?;
        let mut db = writer.open()?;
        let applied = writer.apply(&mut db, &req, &first, &expected)?;
        record_result(&mut archive, scope, &applied)?;
        let tx = write::begin(&mut db)?;
        let note = applied.applied().notes[0].id;
        write::forget(
            &tx,
            &writer.context(),
            &writer.author,
            note,
            "owner removed",
        )?;
        tx.commit()?;

        crate::notes::add_work_drafts(
            &mut db,
            &writer.context(),
            &writer.author,
            json!([{"key":"reused","note":{"category":"fact","title":"Work draft",
                "body":"Reused tracker","external_id":expected[0].external_id}}]),
        )?;
        let before = journal_count(&db)?;
        let later = event("later-event", 40);
        visible.push(later.clone());
        let (second, repeated) =
            complete_cycle(&mut archive, scope, &visible, "2026-12-12", &later)?;
        let expected = promotion::candidates(std::slice::from_ref(&later), &repeated)?;
        let req = reserve(&mut archive, scope, &second, &visible, &repeated)?;
        let skipped = writer.apply(&mut db, &req, &second, &expected)?;
        assert!(skipped.applied().skipped());
        assert_eq!(journal_count(&db)?, before);
        assert_eq!(
            write::snapshot(&db, note)?
                .context("missing fixture note")?
                .state,
            "forgotten"
        );
        Ok(())
    }

    /// Reconciliation drops a reservation that never reached notes and recovers a
    /// committed promotion whose acknowledgement was lost.
    #[test]
    fn reconcile_releases_absent_writes_and_recovers_lost_acknowledgements() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let mut db = writer.open()?;
        let ctx = writer.context();
        let absent = pending_recoveries(&archive, scope, RECONCILE_LIMIT)?
            .pop()
            .context("missing pending reservation")?;
        assert!(recover_notes(&db, scope, &ctx, &absent)?.is_none());
        let other = Scope {
            principal: "other".into(),
            ..scope.clone()
        };
        assert!(release(&mut archive, &other, &absent).is_err());
        assert!(release(&mut archive, scope, &absent)?);
        assert!(pending_recoveries(&archive, scope, RECONCILE_LIMIT)?.is_empty());

        // The same cycle reserves the same notes key again; its acknowledgement is lost.
        let req = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let applied = writer.apply(&mut db, &req, &cycle, &expected)?;
        let lost = pending_recoveries(&archive, scope, RECONCILE_LIMIT)?
            .pop()
            .context("missing unacknowledged reservation")?;
        let recovered = recover_notes(&db, scope, &ctx, &lost)?.context("missing receipt")?;
        assert_eq!(recovered.applied(), applied.applied());
        record_result(&mut archive, scope, &recovered)?;
        assert!(pending_recoveries(&archive, scope, RECONCILE_LIMIT)?.is_empty());
        assert!(!release(&mut archive, scope, &lost)?);
        assert_eq!(journal_count(&db)?, 1);
        Ok(())
    }

    /// The scheduler path writes only the exact promotion draft it derived itself.
    #[test]
    fn scheduler_refuses_approved_or_unexpected_requests() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, proposals) = archive(scope, true)?;
        let visible = std::slice::from_ref(&event);
        let expected = promotion::candidates(visible, &proposals)?;
        let approved = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            ApprovedOperation::Add(draft("Owner approved deployment window")),
        )?)?;
        let namespace = format!("{PROMOTION}{}", "0".repeat(32));
        let add = ApprovedOperation::Add(draft("Other claim"));
        assert!(prepare_approved(&mut archive, scope, &cycle, &namespace, add).is_err());
        let req = reserve(&mut archive, scope, &cycle, visible, &proposals)?;
        let forged = Candidate {
            category: expected[0].category.clone(),
            title: "Forged claim".into(),
            body: expected[0].body.clone(),
            external_id: expected[0].external_id.clone(),
        };
        let mut renamed: ApplyRequest = serde_json::from_value(serde_json::to_value(&req)?)?;
        renamed.key.proposal = namespace;

        let mut db = writer.open()?;
        assert!(writer.apply(&mut db, &approved, &cycle, &expected).is_err());
        assert!(
            writer
                .apply(&mut db, &req, "another-cycle", &expected)
                .is_err()
        );
        assert!(writer.apply(&mut db, &req, &cycle, &[]).is_err());
        assert!(writer.apply(&mut db, &req, &cycle, &[forged]).is_err());
        assert!(writer.apply(&mut db, &renamed, &cycle, &expected).is_err());
        assert_eq!(journal_count(&db)?, 0);
        let promoted = writer.apply(&mut db, &req, &cycle, &expected)?;
        assert_eq!(journal_count(&db)?, 1);

        // The scheduler acknowledges only promotion receipts without an undo.
        let owner = apply_notes(&mut db, scope, &writer.context(), &writer.author, &approved)?;
        assert!(record_promotion(&mut archive, scope, &owner).is_err());
        let undo = NotesResult {
            undo_batch: Some("synthetic-undo".into()),
            key: promoted.key.clone(),
            applied: promoted.applied.clone(),
        };
        assert!(record_promotion(&mut archive, scope, &undo).is_err());
        assert!(receipt(&archive, scope, "proposal")?.is_some_and(|r| r.applied.is_none()));
        record_promotion(&mut archive, scope, &promoted)?;
        record_result(&mut archive, scope, &owner)?;
        Ok(())
    }

    /// The owner route refuses unaccepted or revoked cycles and reconciles lost apply and undo replies.
    #[test]
    fn owner_route_recovers_committed_apply_and_undo_without_replaying() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, event, _) = archive(scope, false)?;
        let visible = std::slice::from_ref(&event);
        let operation = ApprovedOperation::Add(draft("Owner approved claim"));
        let proposal = approved_proposal(&cycle, &operation)?;
        let input = json!({"cycle": cycle, "operation": operation});
        use super::super::owner::execute;

        fn unexpected(_: &OwnerRequest) -> Result<Value> {
            panic!("unexpected notes dispatch")
        }
        assert!(
            execute(
                &mut archive,
                scope,
                visible,
                "owner_apply",
                &input,
                unexpected
            )
            .is_err()
        );
        review::decide(&mut archive, scope, &cycle, "accept", "checked")?;
        assert!(execute(&mut archive, scope, &[], "owner_apply", &input, unexpected).is_err());

        let mut notes = writer.open()?;
        let context = writer.context();
        let mut send = |req: &OwnerRequest, lose_reply: bool| -> Result<Value> {
            let committed = req.execute(&mut notes, scope, &context, &writer.author)?;
            ensure!(!lose_reply, "simulated lost acknowledgement");
            Ok(json!({"result": committed}))
        };
        let request = json!({"proposal": proposal});
        assert!(
            execute(&mut archive, scope, visible, "owner_apply", &input, |req| {
                send(req, true)
            })
            .is_err()
        );
        let actual = execute(&mut archive, scope, &[], "owner_recover", &request, |req| {
            send(req, false)
        })?;
        assert_eq!(actual["notes_committed"], true);
        let applied = actual["receipt"]["applied"].clone();
        assert_eq!(
            applied["notes"]
                .as_array()
                .context("missing applied note versions")?
                .len(),
            1
        );
        assert!(applied["batch"].is_string());
        assert_eq!(
            execute(
                &mut archive,
                scope,
                visible,
                "owner_apply",
                &input,
                unexpected
            )?["receipt"]["applied"],
            applied
        );

        assert!(
            execute(
                &mut archive,
                scope,
                &[],
                "owner_undo",
                &request,
                |req| send(req, true)
            )
            .is_err()
        );
        let recovered = execute(&mut archive, scope, &[], "owner_recover", &request, |req| {
            send(req, false)
        })?;
        assert!(recovered["receipt"]["undo_batch"].is_string());
        assert_eq!(
            execute(&mut archive, scope, &[], "owner_undo", &request, unexpected)?["receipt"],
            recovered["receipt"]
        );
        assert_eq!(journal_count(&notes)?, 2);
        Ok(())
    }

    /// The revision check is under the same notes write lock as mutation.
    #[test]
    fn stale_revision_leaves_no_notes_marker_or_mutation() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, _, _) = archive(scope, true)?;
        let mut db = writer.open()?;
        let original = writer.add(&mut db, "Fixture result")?;
        let req = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            ApprovedOperation::Forget {
                note: original.id,
                revision: original.revision,
                reason: "outdated".into(),
            },
        )?)?;
        let ctx = writer.context();
        let tx = write::begin(&mut db)?;
        write::update(
            &tx,
            &ctx,
            &writer.author,
            original.id,
            &Change {
                title: Some("Newer claim".into()),
                ..Change::default()
            },
        )?;
        tx.commit()?;
        let Err(error) = apply_notes(&mut db, scope, &ctx, &writer.author, &req) else {
            bail!("expected a stale revision conflict");
        };
        assert!(error.downcast_ref::<NoteError>().is_some());
        assert_eq!(journal_count(&db)?, 2);
        let note = write::snapshot(&db, original.id)?.context("missing fixture note")?;
        assert_eq!(note.title, "Newer claim");
        assert_eq!(note.state, "active");
        let recovery = prepare_recovery(&archive, scope, "proposal")?;
        assert!(recover_notes(&db, scope, &ctx, &recovery)?.is_none());
        Ok(())
    }

    /// Restore neither side of a supersession when an intervening live duplicate blocks undo.
    #[test]
    fn undo_rolls_back_partial_restore() -> Result<()> {
        let writer = Writer::new()?;
        let scope = &writer.scope;
        let (mut archive, cycle, _, _) = archive(scope, true)?;
        let mut db = writer.open()?;
        let original = writer.add(&mut db, "Fixture result")?;
        let req = dispatch(prepare_approved(
            &mut archive,
            scope,
            &cycle,
            "proposal",
            ApprovedOperation::Supersede {
                note: original.id,
                revision: original.revision,
                replacement: draft("Replacement claim"),
                reason: Some("corrected".into()),
            },
        )?)?;
        let ctx = writer.context();
        let result = apply_notes(&mut db, scope, &ctx, &writer.author, &req)?;
        record_result(&mut archive, scope, &result)?;
        let duplicate = writer.add(&mut db, "Fixture result")?;
        assert_ne!(original.id, duplicate.id);
        let undo = dispatch(prepare_undo(&mut archive, scope, "proposal")?)?;
        assert!(undo_notes(&mut db, scope, &ctx, &writer.author, &undo).is_err());
        assert_eq!(journal_count(&db)?, 4);
        for (id, expected) in [
            (original.id, "superseded"),
            (result.applied.notes[0].id, "active"),
        ] {
            assert_eq!(
                write::snapshot(&db, id)?
                    .context("missing fixture note")?
                    .state,
                expected
            );
        }
        let recovery = prepare_recovery(&archive, scope, "proposal")?;
        assert!(
            recover_notes(&db, scope, &ctx, &recovery)?
                .context("missing notes receipt")?
                .undo_batch
                .is_none()
        );
        Ok(())
    }
}
