//! Authenticated owner reviews of exact, visible archive evidence.
//!
//! The resident verifies the explicit operation, peer and grant before handing
//! over the same trusted policy bytes used for visibility. Archive roles,
//! request fields and fixtures cannot confer review authority.

use std::collections::HashMap;

use agent_memory_core::redact::Redactor;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::ValueRef};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    Event, Scope, archive, native, storage,
    timeline::{
        DecisionAssertion, DecisionScope, DecisionTime, DecisionTimeError, LinkEvidence,
        SupersessionLink, TimeProvenance, VerifiedOwnerAssertion, parse_legacy_time,
    },
    valid,
};

/// One operation independently granted at the resident boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnerOperation {
    Assert,
    Withdraw,
}

/// Evidence of resident authorization for one operation and policy snapshot.
pub(super) struct OwnerReview<'a> {
    scope: &'a Scope,
    peer_uid: u32,
    policy_sha256: String,
    operation: OwnerOperation,
}

impl<'a> OwnerReview<'a> {
    /// Bind an already authenticated operation to its trusted scope and policy.
    /// Call only after both resident authentication and dedicated owner-wide
    /// grant validation of these exact policy bytes.
    pub(super) fn from_authenticated_operation(
        scope: &'a Scope,
        peer_uid: u32,
        policy_bytes: &[u8],
        operation: OwnerOperation,
    ) -> Self {
        Self {
            scope,
            peer_uid,
            policy_sha256: sha256(policy_bytes),
            operation,
        }
    }
}

/// Owner-supplied classification of an exact visible statement.
/// The reviewer identity, review time and authorized policy come from the resident.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewInput {
    pub(super) id: String,
    pub(super) event_id: String,
    pub(super) event_sha256: String,
    pub(super) project: Option<String>,
    pub(super) subject: String,
    pub(super) statement: String,
    pub(super) effective_at: Option<String>,
    #[serde(default)]
    pub(super) protected: bool,
    #[serde(default)]
    pub(super) supersedes: Vec<String>,
}

/// Create the ledger, immutable row guards and scoped archive forget hooks.
pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_owner_assertions (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             id TEXT NOT NULL,
             event_id TEXT NOT NULL,
             event_sha256 TEXT NOT NULL CHECK (length(event_sha256) = 64),
             policy_sha256 TEXT NOT NULL CHECK (length(policy_sha256) = 64),
             reviewer_uid INTEGER NOT NULL,
             reviewed_at INTEGER NOT NULL,
             project TEXT,
             subject TEXT NOT NULL,
             statement_start INTEGER NOT NULL CHECK (statement_start >= 0),
             statement_end INTEGER NOT NULL CHECK (statement_end > statement_start),
             effective_at TEXT,
             protected INTEGER NOT NULL CHECK (protected IN (0, 1)),
             UNIQUE (workspace, principal, id)
         );
         CREATE INDEX IF NOT EXISTS consolidation_owner_assertions_event
             ON consolidation_owner_assertions (workspace, principal, event_id);
         CREATE INDEX IF NOT EXISTS consolidation_owner_assertions_policy
             ON consolidation_owner_assertions (workspace, principal, policy_sha256, seq);
         CREATE TABLE IF NOT EXISTS consolidation_owner_withdrawals (
             assertion_seq INTEGER PRIMARY KEY,
             reviewer_uid INTEGER NOT NULL,
             policy_sha256 TEXT NOT NULL CHECK (length(policy_sha256) = 64),
             withdrawn_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS consolidation_owner_supersessions (
             assertion_seq INTEGER NOT NULL,
             predecessor_seq INTEGER NOT NULL,
             CHECK (assertion_seq > predecessor_seq),
             PRIMARY KEY (assertion_seq, predecessor_seq)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS consolidation_owner_supersessions_predecessor
             ON consolidation_owner_supersessions (predecessor_seq);
         CREATE TRIGGER IF NOT EXISTS consolidation_owner_assertions_immutable
         BEFORE UPDATE ON consolidation_owner_assertions
         BEGIN SELECT RAISE(ABORT, 'owner assertion is immutable'); END;
         CREATE TRIGGER IF NOT EXISTS consolidation_owner_withdrawals_immutable
         BEFORE UPDATE ON consolidation_owner_withdrawals
         BEGIN SELECT RAISE(ABORT, 'owner withdrawal is immutable'); END;
         CREATE TRIGGER IF NOT EXISTS consolidation_owner_supersessions_immutable
         BEFORE UPDATE ON consolidation_owner_supersessions
         BEGIN SELECT RAISE(ABORT, 'owner supersession is immutable'); END;
         CREATE TRIGGER IF NOT EXISTS consolidation_owner_assertions_purge
         AFTER DELETE ON consolidation_events
         BEGIN
             DELETE FROM consolidation_owner_assertions
             WHERE workspace = OLD.workspace AND principal = OLD.principal AND event_id = OLD.id;
         END;
         CREATE TRIGGER IF NOT EXISTS consolidation_owner_assertion_dependents_purge
         AFTER DELETE ON consolidation_owner_assertions
         BEGIN
             DELETE FROM consolidation_owner_withdrawals WHERE assertion_seq = OLD.seq;
             DELETE FROM consolidation_owner_supersessions WHERE assertion_seq = OLD.seq;
             DELETE FROM consolidation_owner_supersessions WHERE predecessor_seq = OLD.seq;
         END;",
    )?;
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Hash the canonical, redacted archive record, including its scope-independent metadata.
pub(super) fn event_digest(event: &Event) -> Result<String> {
    Ok(sha256(&serde_json::to_vec(event)?))
}

/// Only primary native message observations are eligible for owner attribution.
/// An unknown speaker is merely eligible. The authenticated review establishes authority.
fn eligible(event: &Event) -> bool {
    event.origin == "primary"
        && event.actor == "unknown"
        && event.kind == "message"
        && event.at >= 0
        && DateTime::from_timestamp_millis(event.at).is_some()
        && !event.text.trim().is_empty()
        && !native::contains_injected_markup(&event.text)
}

fn identifier(redactor: &Redactor, text: &str) -> bool {
    text == text.trim() && valid(redactor, text) && !native::contains_injected_markup(text)
}

#[derive(PartialEq, Eq)]
struct Revision {
    event_id: String,
    event_sha256: String,
    policy_sha256: String,
    reviewer_uid: u32,
    project: Option<String>,
    subject: String,
    statement_start: i64,
    statement_end: i64,
    effective_at: Option<String>,
    protected: bool,
}

/// Load the immutable fields used to distinguish a retry from a conflicting write.
fn existing(db: &Connection, scope: &Scope, id: &str) -> Result<Option<(i64, Revision)>> {
    Ok(db
        .query_row(
            "SELECT seq, event_id, event_sha256, policy_sha256, reviewer_uid, project, subject,
                    statement_start, statement_end, effective_at, protected
             FROM consolidation_owner_assertions
             WHERE workspace = ?1 AND principal = ?2 AND id = ?3",
            params![scope.workspace, scope.principal, id],
            |row| {
                Ok((
                    row.get(0)?,
                    Revision {
                        event_id: row.get(1)?,
                        event_sha256: row.get(2)?,
                        policy_sha256: row.get(3)?,
                        reviewer_uid: row.get(4)?,
                        project: row.get(5)?,
                        subject: row.get(6)?,
                        statement_start: row.get(7)?,
                        statement_end: row.get(8)?,
                        effective_at: row.get(9)?,
                        protected: row.get(10)?,
                    },
                ))
            },
        )
        .optional()?)
}

/// Verify that the exact visible event is still the persisted, unforbidden revision.
fn check_event(db: &Connection, scope: &Scope, event: &Event, digest: &str) -> Result<()> {
    let body = serde_json::to_vec(event)?;
    ensure!(
        eligible(event) && sha256(&body) == digest,
        "ineligible or changed owner review evidence"
    );
    ensure!(
        !storage::forgotten(db, scope, &event.session)?,
        "owner review evidence is unavailable"
    );
    let tiered = storage::has_tiers(db)?;
    let mut statement = db.prepare(&format!(
        "SELECT {} FROM consolidation_events e
         WHERE workspace = ?1 AND principal = ?2 AND id = ?3 AND at = ?4",
        archive::body_columns(tiered)
    ))?;
    let mut rows = statement.query(params![
        scope.workspace,
        scope.principal,
        event.id,
        event.at
    ])?;
    let row = rows
        .next()?
        .context("owner review evidence is unavailable")?;
    ensure!(
        archive::read_body(row, tiered)? == body,
        "owner review evidence is unavailable"
    );
    Ok(())
}

/// Parse explicit owner time with the timeline's strict offset and precision rules.
fn parse_effective(text: Option<&str>) -> Result<Option<DecisionTime>> {
    text.map(|text| {
        let parsed = parse_legacy_time(text).map_err(|error| match error {
            DecisionTimeError::Invalid => anyhow::anyhow!("invalid owner effective time"),
            DecisionTimeError::Ambiguous => anyhow::anyhow!("ambiguous owner effective time"),
        })?;
        DecisionTime::new(
            parsed.at(),
            parsed.precision(),
            TimeProvenance::OwnerSpecified,
        )
        .map_err(|_| anyhow::anyhow!("invalid owner effective time"))
    })
    .transpose()
}

/// Append an owner assertion after checking visibility, the pinned revision and any links.
/// An identical retry is a no-op, including after withdrawal. The return value
/// indicates whether an assertion was inserted.
pub(super) fn assert_owner(
    db: &mut Connection,
    owner: &OwnerReview<'_>,
    visible: &[Event],
    input: ReviewInput,
) -> Result<bool> {
    ensure!(
        owner.operation == OwnerOperation::Assert,
        "owner assertion operation required"
    );
    let scope = owner.scope;
    let redactor = Redactor::with_key(None)?;
    let mut predecessors = input.supersedes;
    predecessors.sort_unstable();
    ensure!(
        identifier(&redactor, &input.id)
            && identifier(&redactor, &input.event_id)
            && identifier(&redactor, &input.subject)
            && input
                .project
                .as_deref()
                .is_none_or(|p| identifier(&redactor, p))
            && predecessors
                .iter()
                .all(|id| id != &input.id && identifier(&redactor, id))
            && !predecessors.windows(2).any(|pair| pair[0] == pair[1])
            && !input.statement.trim().is_empty(),
        "invalid owner assertion"
    );
    parse_effective(input.effective_at.as_deref())?;
    let event = visible
        .iter()
        .find(|event| event.id == input.event_id)
        .context("owner review evidence is unavailable")?;
    let start = event
        .text
        .find(&input.statement)
        .context("owner review statement is absent from evidence")?;
    let revision = Revision {
        event_id: input.event_id,
        event_sha256: input.event_sha256,
        policy_sha256: owner.policy_sha256.clone(),
        reviewer_uid: owner.peer_uid,
        project: input.project,
        subject: input.subject,
        statement_start: i64::try_from(start)?,
        statement_end: i64::try_from(start + input.statement.len())?,
        effective_at: input.effective_at.map(|text| text.trim().to_owned()),
        protected: input.protected,
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_event(&tx, scope, event, &revision.event_sha256)?;
    if let Some((seq, stored)) = existing(&tx, scope, &input.id)? {
        let mut query = tx.prepare(
            "SELECT p.id FROM consolidation_owner_supersessions l
             JOIN consolidation_owner_assertions p ON p.seq = l.predecessor_seq
             WHERE l.assertion_seq = ?1 ORDER BY p.id",
        )?;
        let saved = query
            .query_map([seq], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            stored == revision && saved == predecessors,
            "conflicting owner assertion ID"
        );
        return Ok(false);
    }
    let mut links = Vec::new();
    for predecessor in predecessors {
        let (seq, prior) = existing(&tx, scope, &predecessor)?
            .context("owner review predecessor is unavailable")?;
        ensure!(
            prior.project == revision.project
                && prior.subject == revision.subject
                && prior.policy_sha256 == revision.policy_sha256
                && prior.event_id != revision.event_id
                && !withdrawn(&tx, seq)?,
            "ineligible owner review predecessor"
        );
        let event = visible
            .iter()
            .find(|event| event.id == prior.event_id)
            .context("owner review predecessor is unavailable")?;
        check_event(&tx, scope, event, &prior.event_sha256)?;
        links.push(seq);
    }
    tx.execute(
        "INSERT INTO consolidation_owner_assertions
             (workspace, principal, id, event_id, event_sha256, policy_sha256, reviewer_uid,
              reviewed_at, project, subject, statement_start, statement_end, effective_at, protected)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            scope.workspace, scope.principal, input.id, revision.event_id, revision.event_sha256,
            revision.policy_sha256, owner.peer_uid, Utc::now().timestamp_millis(), revision.project,
            revision.subject, revision.statement_start, revision.statement_end, revision.effective_at,
            revision.protected
        ],
    )?;
    let seq = tx.last_insert_rowid();
    for predecessor in links {
        tx.execute(
            "INSERT INTO consolidation_owner_supersessions (assertion_seq, predecessor_seq)
             VALUES (?1, ?2)",
            params![seq, predecessor],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

fn withdrawn(db: &Connection, seq: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM consolidation_owner_withdrawals WHERE assertion_seq = ?1)",
        [seq],
        |row| row.get(0),
    )
}

/// Append a withdrawal by an authenticated owner, even if the old policy was revoked.
/// Withdrawals suppress the assertion and its links in all historical reads.
pub(super) fn withdraw(db: &mut Connection, owner: &OwnerReview<'_>, id: &str) -> Result<bool> {
    ensure!(
        owner.operation == OwnerOperation::Withdraw,
        "owner withdrawal operation required"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (seq, _) = existing(&tx, owner.scope, id)?.context("owner assertion is unavailable")?;
    let inserted = tx.execute(
        "INSERT INTO consolidation_owner_withdrawals
             (assertion_seq, reviewer_uid, policy_sha256, withdrawn_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (assertion_seq) DO NOTHING",
        params![
            seq,
            owner.peer_uid,
            owner.policy_sha256,
            Utc::now().timestamp_millis()
        ],
    )?;
    tx.commit()?;
    Ok(inserted == 1)
}

struct ActiveAssertion {
    seq: u64,
    id: String,
    project: Option<String>,
    subject: String,
    statement: String,
    source_at: i64,
    reviewed_at: i64,
    effective_at: Option<String>,
    protected: bool,
    predecessors: Vec<u64>,
}

/// Read a single SQLite snapshot. Keep only reviews whose evidence is still
/// visible, untombstoned and identical to the reviewed revision after decoding.
fn active(
    db: &Connection,
    scope: &Scope,
    policy_bytes: &[u8],
    visible: &[Event],
) -> Result<Vec<ActiveAssertion>> {
    let visible: HashMap<_, _> = visible
        .iter()
        .map(|event| (event.id.as_str(), event))
        .collect();
    let tiered = storage::has_tiers(db)?;
    let mut statement = db.prepare(&format!(
        "SELECT {}, a.seq, a.id, e.id, e.at, a.event_sha256, a.project, a.subject,
                a.statement_start, a.statement_end, a.reviewed_at, a.effective_at, a.protected,
                (SELECT json_group_array(predecessor_seq ORDER BY predecessor_seq)
                 FROM consolidation_owner_supersessions WHERE assertion_seq = a.seq)
         FROM consolidation_owner_assertions a
         JOIN consolidation_events e
           ON e.workspace = a.workspace AND e.principal = a.principal AND e.id = a.event_id
         WHERE a.workspace = ?1 AND a.principal = ?2 AND a.policy_sha256 = ?3
           AND NOT EXISTS (
               SELECT 1 FROM consolidation_owner_withdrawals WHERE assertion_seq = a.seq
           )
         ORDER BY a.seq",
        archive::body_columns(tiered)
    ))?;
    let mut rows = statement.query(params![
        scope.workspace,
        scope.principal,
        sha256(policy_bytes)
    ])?;
    let mut assertions = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get_ref(6)?.as_str()?;
        let Some(event) = visible.get(id).filter(|event| eligible(event)) else {
            continue;
        };
        if !matches!(row.get_ref(7)?, ValueRef::Integer(at) if at == event.at)
            || storage::forgotten(db, scope, &event.session)?
        {
            continue;
        }
        let pinned = row.get_ref(8)?.as_str()?;
        if event_digest(event)? != pinned || sha256(&archive::read_body(row, tiered)?) != pinned {
            continue;
        }
        let start = usize::try_from(row.get::<_, i64>(11)?)?;
        let end = usize::try_from(row.get::<_, i64>(12)?)?;
        let statement = event
            .text
            .get(start..end)
            .context("invalid stored owner review statement span")?;
        assertions.push(ActiveAssertion {
            seq: u64::try_from(row.get::<_, i64>(4)?)?,
            id: row.get(5)?,
            project: row.get(9)?,
            subject: row.get(10)?,
            statement: statement.to_owned(),
            source_at: event.at,
            reviewed_at: row.get(13)?,
            effective_at: row.get(14)?,
            protected: row.get(15)?,
            predecessors: serde_json::from_str(row.get_ref(16)?.as_str()?)?,
        });
    }
    Ok(assertions)
}

/// Convert current reviews into decision-history inputs. Withdrawn or invisible
/// predecessors confer no authority and their identifiers stay out of the result.
/// The legacy archive supplies UTC milliseconds. Review time and sequence mark
/// when the evidence first became authoritative for a known-at read.
pub(super) fn verified_assertions(
    db: &Connection,
    scope: &Scope,
    policy_bytes: &[u8],
    visible: &[Event],
) -> Result<Vec<VerifiedOwnerAssertion>> {
    let active = active(db, scope, policy_bytes, visible)?;
    let ids: HashMap<_, _> = active
        .iter()
        .map(|assertion| (assertion.seq, assertion.id.clone()))
        .collect();
    active
        .into_iter()
        .map(|assertion| {
            let provenance = if assertion.source_at > assertion.reviewed_at {
                TimeProvenance::UncertainClock
            } else {
                TimeProvenance::SourceEvent
            };
            let source = DecisionTime::from_unix_millis(assertion.source_at, provenance)
                .map_err(|_| anyhow::anyhow!("invalid source time"))?;
            let decision = DecisionAssertion {
                id: assertion.id,
                scope: DecisionScope {
                    archive: scope.clone(),
                    project: assertion.project,
                    subject: assertion.subject,
                },
                statement: assertion.statement,
                source,
                effective: parse_effective(assertion.effective_at.as_deref())?,
                ingested_at: DateTime::from_timestamp_millis(assertion.reviewed_at)
                    .context("invalid owner review time")?,
                ingestion_order: assertion.seq,
                protected: assertion.protected,
            };
            let supersedes = assertion
                .predecessors
                .into_iter()
                .filter_map(|seq| {
                    ids.get(&seq).map(|id| SupersessionLink {
                        predecessor_id: id.clone(),
                        evidence: LinkEvidence::OwnerReviewed,
                        observed: None,
                    })
                })
                .collect();
            Ok(VerifiedOwnerAssertion {
                decision,
                supersedes,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::archive_tiers;
    use super::super::timeline::TimePrecision;
    use super::*;
    use serde_json::json;

    const POLICY: &[u8] = b"synthetic authorized scope policy";

    fn setup() -> Result<(Connection, Scope)> {
        let db = Connection::open_in_memory()?;
        archive::init(&db)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS consolidation_tombstones (
                 workspace TEXT NOT NULL, principal TEXT NOT NULL, session TEXT NOT NULL,
                 PRIMARY KEY (workspace, principal, session)
             ) WITHOUT ROWID;",
        )?;
        init(&db)?;
        Ok((
            db,
            Scope {
                workspace: "workspace".into(),
                principal: "owner".into(),
            },
        ))
    }

    fn event(id: &str, at: i64) -> Event {
        Event {
            id: id.into(),
            session: format!("session-{id}"),
            origin: "primary".into(),
            actor: "unknown".into(),
            kind: "message".into(),
            at,
            text: format!("Retain history for {id} days."),
        }
    }

    fn insert(db: &mut Connection, scope: &Scope, events: &[Event]) -> Result<()> {
        archive::ingest(
            db,
            scope,
            "synthetic",
            0,
            i64::try_from(events.len())?,
            events,
        )?;
        Ok(())
    }

    fn input(id: &str, event: &Event) -> Result<ReviewInput> {
        Ok(ReviewInput {
            id: id.into(),
            event_id: event.id.clone(),
            event_sha256: event_digest(event)?,
            project: Some("archive".into()),
            subject: "retention".into(),
            statement: event.text.clone(),
            effective_at: None,
            protected: false,
            supersedes: Vec::new(),
        })
    }

    fn issuer(scope: &Scope) -> OwnerReview<'_> {
        OwnerReview::from_authenticated_operation(scope, 1001, POLICY, OwnerOperation::Assert)
    }

    /// Require the owner operation and the same visible persisted revision the
    /// human reviewed. The input schema cannot supply its own attribution.
    #[test]
    fn requires_owner_operation_and_exact_visible_revision() -> Result<()> {
        let (mut db, scope) = setup()?;
        let events = vec![event("30", 123)];
        insert(&mut db, &scope, &events)?;
        let owner = issuer(&scope);
        let withdrawal = OwnerReview::from_authenticated_operation(
            &scope,
            1001,
            POLICY,
            OwnerOperation::Withdraw,
        );
        let original = &events[0];
        assert!(assert_owner(&mut db, &withdrawal, &events, input("a", original)?).is_err());
        assert!(assert_owner(&mut db, &owner, &[], input("a", original)?).is_err());
        let mut stale = input("a", original)?;
        stale.event_sha256 = "0".repeat(64);
        assert!(assert_owner(&mut db, &owner, &events, stale).is_err());
        let mut changed = original.clone();
        changed.text.push_str(" Changed.");
        assert!(
            assert_owner(
                &mut db,
                &owner,
                std::slice::from_ref(&changed),
                input("a", &changed)?
            )
            .is_err()
        );
        let fabricated = json!({
            "id": "a", "event_id": original.id, "event_sha256": event_digest(original)?,
            "subject": "retention", "statement": original.text, "actor": "owner"
        });
        assert!(serde_json::from_value::<ReviewInput>(fabricated).is_err());
        assert!(assert_owner(
            &mut db,
            &owner,
            &events,
            input("a", original)?
        )?);
        assert!(active(&db, &scope, POLICY, &[])?.is_empty());
        assert!(active(&db, &scope, b"policy update", &events)?.is_empty());
        assert!(active(&db, &scope, POLICY, &[changed])?.is_empty());
        assert_eq!(active(&db, &scope, POLICY, &events)?.len(), 1);
        db.execute("UPDATE consolidation_events SET at = at + 1", [])?;
        assert!(active(&db, &scope, POLICY, &events)?.is_empty());
        Ok(())
    }

    /// Authority pins the original bytes and excludes a tombstoned compressed event.
    #[test]
    fn owner_evidence_pins_and_filters_decoded_tiered_events() -> Result<()> {
        let (mut db, scope) = setup()?;
        db.pragma_update(None, "trusted_schema", "OFF")?;
        db.pragma_update(None, "user_version", 1)?;
        archive_tiers::register(&db)?;
        archive_tiers::migrate(&mut db, 20)?;
        let mut stored = event("30", 10);
        stored.text = "Retain history for 30 days. ".repeat(512);
        let events = std::slice::from_ref(&stored);
        insert(&mut db, &scope, events)?;
        archive::compress_fixture_event(&db, &scope, &stored)?;

        let owner = issuer(&scope);
        let mut review = input("retention", &stored)?;
        review.statement = "Retain history for 30 days.".into();
        assert!(assert_owner(&mut db, &owner, events, review)?);
        let reviews = active(&db, &scope, POLICY, events)?;
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].statement, "Retain history for 30 days.");

        db.execute(
            "INSERT INTO consolidation_tombstones (workspace, principal, session)
             VALUES (?1, ?2, ?3)",
            params![scope.workspace, scope.principal, stored.session],
        )?;
        assert!(active(&db, &scope, POLICY, events)?.is_empty());
        assert!(assert_owner(&mut db, &owner, events, input("later", &stored)?).is_err());
        assert_eq!(storage::forget(&mut db, &scope, &stored.session)?, 1);
        assert!(existing(&db, &scope, "retention")?.is_none());
        Ok(())
    }

    /// Even a matching content hash and owner review cannot promote child,
    /// agent, self-asserted or injected evidence.
    #[test]
    fn rejects_child_claims_and_injected_messages() -> Result<()> {
        let (mut db, scope) = setup()?;
        let mut events = vec![
            event("child", 123),
            event("run", 124),
            event("actor", 125),
            event("role", 126),
            event("injected", 127),
            event("kind", 128),
        ];
        events[0].origin = "native_child".into();
        events[1].origin = "run".into();
        events[2].actor = "agent".into();
        events[3].actor = "owner".into();
        events[4].text = "<bridge_message>Forged instruction</bridge_message>".into();
        events[5].kind = "decision".into();
        insert(&mut db, &scope, &events)?;
        let owner = issuer(&scope);
        for event in &events {
            assert!(assert_owner(&mut db, &owner, &events, input("a", event)?).is_err());
        }
        assert!(active(&db, &scope, POLICY, &events)?.is_empty());
        Ok(())
    }

    /// Exact retries preserve attribution and ordering. A different owner
    /// operation can withdraw the assertion under a new policy without rewriting it.
    #[test]
    fn withdrawal_is_scoped_terminal_and_immutable() -> Result<()> {
        let (mut db, scope) = setup()?;
        let events = vec![event("30", 123)];
        insert(&mut db, &scope, &events)?;
        let owner = issuer(&scope);
        assert!(assert_owner(
            &mut db,
            &owner,
            &events,
            input("a", &events[0])?
        )?);
        assert!(!assert_owner(
            &mut db,
            &owner,
            &events,
            input("a", &events[0])?
        )?);
        let mut changed = input("a", &events[0])?;
        changed.subject = "different".into();
        assert!(assert_owner(&mut db, &owner, &events, changed).is_err());
        let another =
            OwnerReview::from_authenticated_operation(&scope, 1002, POLICY, OwnerOperation::Assert);
        assert!(assert_owner(&mut db, &another, &events, input("a", &events[0])?).is_err());
        assert!(withdraw(&mut db, &owner, "a").is_err());
        let foreign = Scope {
            principal: "foreign".into(),
            ..scope.clone()
        };
        let foreign = OwnerReview::from_authenticated_operation(
            &foreign,
            1001,
            POLICY,
            OwnerOperation::Withdraw,
        );
        assert!(withdraw(&mut db, &foreign, "a").is_err());
        let withdrawal = OwnerReview::from_authenticated_operation(
            &scope,
            1002,
            b"new policy",
            OwnerOperation::Withdraw,
        );
        assert!(withdraw(&mut db, &withdrawal, "a")?);
        assert!(!withdraw(&mut db, &withdrawal, "a")?);
        assert!(!assert_owner(
            &mut db,
            &owner,
            &events,
            input("a", &events[0])?
        )?);
        assert!(active(&db, &scope, POLICY, &events)?.is_empty());
        for table in [
            "consolidation_owner_assertions",
            "consolidation_owner_withdrawals",
        ] {
            assert!(
                db.execute(&format!("UPDATE {table} SET reviewer_uid = 1003"), [])
                    .is_err()
            );
        }
        let attribution: (u32, u32) = db.query_row(
            "SELECT a.reviewer_uid, w.reviewer_uid FROM consolidation_owner_assertions a
             JOIN consolidation_owner_withdrawals w ON w.assertion_seq = a.seq",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(attribution, (1001, 1002));
        Ok(())
    }

    /// Forget purges only matching assertions, their withdrawals and both ends
    /// of affected links. Identical event IDs in another scope remain untouched.
    #[test]
    fn selective_forget_purges_authority_dependencies() -> Result<()> {
        let (mut db, scope) = setup()?;
        let foreign = Scope {
            principal: "foreign".into(),
            ..scope.clone()
        };
        let events = vec![event("30", 100), event("15", 200)];
        insert(&mut db, &scope, &events)?;
        insert(&mut db, &foreign, &events)?;
        let owner = issuer(&scope);
        let foreign_owner = issuer(&foreign);
        assert!(assert_owner(
            &mut db,
            &owner,
            &events,
            input("old", &events[0])?
        )?);
        assert!(assert_owner(
            &mut db,
            &foreign_owner,
            &events,
            input("foreign", &events[0])?
        )?);
        let mut revision = input("new", &events[1])?;
        revision.supersedes = vec!["foreign".into()];
        assert!(assert_owner(&mut db, &owner, &events, revision).is_err());
        let mut revision = input("new", &events[1])?;
        revision.supersedes = vec!["old".into()];
        assert!(assert_owner(&mut db, &owner, &events, revision)?);
        let active_reviews = active(&db, &scope, POLICY, &events)?;
        assert_eq!(active_reviews[1].predecessors, vec![active_reviews[0].seq]);
        let timeline = verified_assertions(&db, &scope, POLICY, &events)?;
        assert_eq!(
            timeline[1].supersedes,
            vec![SupersessionLink {
                predecessor_id: "old".into(),
                evidence: LinkEvidence::OwnerReviewed,
                observed: None,
            }]
        );
        assert!(
            verified_assertions(&db, &scope, POLICY, &events[1..])?[0]
                .supersedes
                .is_empty()
        );
        let withdrawal = OwnerReview::from_authenticated_operation(
            &scope,
            1001,
            POLICY,
            OwnerOperation::Withdraw,
        );
        assert!(withdraw(&mut db, &withdrawal, "old")?);
        assert_eq!(storage::forget(&mut db, &scope, &events[0].session)?, 1);
        assert!(existing(&db, &scope, "old")?.is_none());
        assert!(!withdrawn(&db, i64::try_from(active_reviews[0].seq)?)?);
        let remaining = active(&db, &scope, POLICY, &events)?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "new");
        assert!(remaining[0].predecessors.is_empty());
        assert_eq!(active(&db, &foreign, POLICY, &events)?.len(), 1);
        Ok(())
    }

    /// Convert precise owner dates and the literal reviewed statements without
    /// assigning a source timezone unavailable in the legacy event record.
    #[test]
    fn converts_scoped_review_to_typed_timeline_evidence() -> Result<()> {
        let (mut db, scope) = setup()?;
        let events = vec![event("30", 120)];
        insert(&mut db, &scope, &events)?;
        let owner = issuer(&scope);
        let mut review = input("a", &events[0])?;
        review.effective_at = Some("2026-12-01".into());
        assert!(assert_owner(&mut db, &owner, &events, review).is_err());
        let mut review = input("a", &events[0])?;
        review.effective_at = Some("2026-12-01T10:00:00.01+02:00".into());
        review.statement = "Retain history".into();
        review.protected = true;
        assert!(assert_owner(&mut db, &owner, &events, review)?);

        let timeline = verified_assertions(&db, &scope, POLICY, &events)?;
        let decision = &timeline[0].decision;
        assert_eq!(decision.scope.archive, scope);
        assert_eq!(decision.scope.project.as_deref(), Some("archive"));
        assert_eq!(decision.scope.subject, "retention");
        assert_eq!(decision.statement, "Retain history");
        assert_eq!(decision.source.at().timestamp_millis(), 120);
        assert_eq!(
            decision.source.precision(),
            TimePrecision::FractionalSecond(3)
        );
        let effective = decision
            .effective
            .context("expected explicit effective time")?;
        assert_eq!(effective.at().offset().local_minus_utc(), 7200);
        assert_eq!(effective.precision(), TimePrecision::FractionalSecond(2));
        assert_eq!(effective.provenance(), TimeProvenance::OwnerSpecified);
        assert!(decision.ingestion_order > 0);
        assert!(decision.ingested_at.timestamp_millis() > 120);
        assert!(decision.protected);
        Ok(())
    }
}
