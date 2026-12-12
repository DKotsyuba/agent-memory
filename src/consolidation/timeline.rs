//! Read-only decision history within an authenticated archive partition.
//!
//! The caller verifies owner authorship and link evidence before constructing
//! assertions. Native actor labels are outside this module's input contract.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use agent_memory_core::redact::Redactor;
use anyhow::{Context, ensure};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeDelta, Timelike, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Scope, native, valid};

/// Exact archive, project and subject identifiers for one decision history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionScope {
    pub archive: Scope,
    pub project: Option<String>,
    pub subject: String,
}

/// Resolution of a timestamp at its original offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TimePrecision {
    #[allow(
        dead_code,
        reason = "typed inputs can carry an explicitly offset calendar date"
    )]
    Day,
    #[allow(
        dead_code,
        reason = "typed inputs can carry minute-resolution observations"
    )]
    Minute,
    Second,
    /// Decimal digits after the second, from one to nine inclusive.
    FractionalSecond(u8),
}

impl TimePrecision {
    /// Return the width of one unit of the recorded precision.
    fn width(self) -> Option<TimeDelta> {
        match self {
            Self::Day => Some(TimeDelta::days(1)),
            Self::Minute => Some(TimeDelta::minutes(1)),
            Self::Second => Some(TimeDelta::seconds(1)),
            Self::FractionalSecond(digits @ 1..=9) => {
                Some(TimeDelta::nanoseconds(10_i64.pow(u32::from(9 - digits))))
            }
            Self::FractionalSecond(_) => None,
        }
    }
}

/// Origin and reliability of a timestamp, independent of author verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TimeProvenance {
    SourceEvent,
    #[allow(
        dead_code,
        reason = "independently timed review evidence uses this provenance"
    )]
    OwnerReview,
    OwnerSpecified,
    LegacyParsed,
    UncertainClock,
}

/// A typed time retaining the recorded offset, precision and provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecisionTime {
    at: DateTime<FixedOffset>,
    precision: TimePrecision,
    provenance: TimeProvenance,
}

/// Input that needs correction or explicit date and timezone evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionTimeError {
    Invalid,
    Ambiguous,
}

impl fmt::Display for DecisionTimeError {
    /// Report a time validation error without echoing the submitted text.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "invalid decision timestamp",
            Self::Ambiguous => "ambiguous decision timestamp",
        })
    }
}

impl std::error::Error for DecisionTimeError {}

impl DecisionTime {
    /// Construct a timestamp aligned to its reported precision in local time.
    /// Leap seconds are unsupported.
    pub(crate) fn new(
        at: DateTime<FixedOffset>,
        precision: TimePrecision,
        provenance: TimeProvenance,
    ) -> Result<Self, DecisionTimeError> {
        let unit = precision
            .width()
            .and_then(|width| width.num_nanoseconds())
            .ok_or(DecisionTimeError::Invalid)?;
        let local = at
            .naive_utc()
            .checked_add_offset(*at.offset())
            .ok_or(DecisionTimeError::Invalid)?;
        let nanos = i64::from(local.num_seconds_from_midnight()) * 1_000_000_000
            + i64::from(local.nanosecond());
        if local.nanosecond() >= 1_000_000_000 || nanos % unit != 0 {
            return Err(DecisionTimeError::Invalid);
        }
        Ok(Self {
            at,
            precision,
            provenance,
        })
    }

    /// Convert a UTC Unix-millisecond archive timestamp with its original resolution.
    pub(crate) fn from_unix_millis(
        millis: i64,
        provenance: TimeProvenance,
    ) -> Result<Self, DecisionTimeError> {
        let at = DateTime::from_timestamp_millis(millis).ok_or(DecisionTimeError::Invalid)?;
        Self::new(
            at.fixed_offset(),
            TimePrecision::FractionalSecond(3),
            provenance,
        )
    }

    /// Return the start of the recorded time unit with its original offset.
    pub(crate) fn at(self) -> DateTime<FixedOffset> {
        self.at
    }

    /// Return the reported resolution.
    pub(crate) fn precision(self) -> TimePrecision {
        self.precision
    }

    /// Return the provenance attached to this time.
    pub(crate) fn provenance(self) -> TimeProvenance {
        self.provenance
    }

    /// Check that this time starts after the predecessor's whole recorded unit.
    fn follows(self, predecessor: Self) -> bool {
        predecessor
            .precision()
            .width()
            .is_some_and(|width| self.at().signed_duration_since(predecessor.at()) >= width)
    }
}

/// Parse a legacy RFC 3339 timestamp while retaining its offset and precision.
/// A calendar date, local ISO timestamp or unknown local offset needs review.
/// Other formats and precision beyond nanoseconds are invalid.
pub(crate) fn parse_legacy_time(value: &str) -> Result<DecisionTime, DecisionTimeError> {
    parse_time(value, TimeProvenance::LegacyParsed)
}

/// Parse an offset-bearing time and retain the evidence provenance supplied by the caller.
pub(crate) fn parse_time(
    value: &str,
    provenance: TimeProvenance,
) -> Result<DecisionTime, DecisionTimeError> {
    let value = value.trim();
    let Ok(at) = DateTime::parse_from_rfc3339(value) else {
        if NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
            || [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%dT%H:%M",
                "%Y-%m-%d %H:%M",
            ]
            .iter()
            .any(|format| NaiveDateTime::parse_from_str(value, format).is_ok())
        {
            return Err(DecisionTimeError::Ambiguous);
        }
        return Err(DecisionTimeError::Invalid);
    };
    if value.ends_with("-00:00") {
        return Err(DecisionTimeError::Ambiguous);
    }
    let precision = match value.split_once('.') {
        Some((_, fraction)) => {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            TimePrecision::FractionalSecond(
                u8::try_from(digits).map_err(|_| DecisionTimeError::Invalid)?,
            )
        }
        None => TimePrecision::Second,
    };
    DecisionTime::new(at, precision, provenance)
}

/// An immutable decision and its original times in a verified owner assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionAssertion {
    pub id: String,
    pub scope: DecisionScope,
    pub statement: String,
    pub source: DecisionTime,
    pub effective: Option<DecisionTime>,
    pub ingested_at: DateTime<Utc>,
    /// Durable, monotonic archive order. Rows in one commit may share an order.
    pub ingestion_order: u64,
    /// A protected predecessor requires owner review before supersession.
    pub protected: bool,
}

impl DecisionAssertion {
    /// Return the explicit effective time or fall back to source event time.
    pub(crate) fn effective_time(&self) -> DecisionTime {
        self.effective.unwrap_or(self.source)
    }

    /// Check both time axes for clock uncertainty.
    fn uncertain_time(&self) -> bool {
        [self.source, self.effective_time()]
            .iter()
            .any(|time| time.provenance() == TimeProvenance::UncertainClock)
    }
}

/// Trusted DTO constructed only after verifying an owner assertion upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedOwnerAssertion {
    pub decision: DecisionAssertion,
    pub supersedes: Vec<SupersessionLink>,
}

/// Caller-validated evidence for an explicit supersession claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LinkEvidence {
    Unverified,
    Verified,
    OwnerReviewed,
}

/// Source and ingestion coordinates for evidence obtained outside the assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkObservation {
    pub source: DecisionTime,
    pub ingested_at: DateTime<Utc>,
    pub ingestion_order: u64,
}

/// One explicit claim that this decision supersedes a predecessor in its scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupersessionLink {
    pub predecessor_id: String,
    pub evidence: LinkEvidence,
    /// None means evidence from the assertion itself. Append later evidence
    /// with its own observation so historical reads retain prior link states.
    pub observed: Option<LinkObservation>,
}

/// Inclusive, independent source/effective and ingestion cutoffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineCutoff {
    pub as_of: DateTime<Utc>,
    pub known_at: Option<DateTime<Utc>>,
    /// Pin an archive snapshot even when ingestion timestamps repeat or regress.
    pub through_ingestion_order: Option<u64>,
}

impl TimelineCutoff {
    /// Check a source event against both the event and ingestion cutoffs.
    fn sees(self, source: DecisionTime, ingested_at: DateTime<Utc>, order: u64) -> bool {
        source.at() <= self.as_of
            && self.known_at.is_none_or(|known_at| ingested_at <= known_at)
            && self
                .through_ingestion_order
                .is_none_or(|through_order| order <= through_order)
    }
}

/// Visibility and review state of an explicit link at the requested cutoffs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkOutcome<'a> {
    /// The dated predecessor remains available in history.
    Accepted(&'a DecisionAssertion),
    Unverified,
    /// The target is absent or invisible in this exact history and snapshot.
    PredecessorUnavailable,
    ProtectedPredecessor,
    UncertainTime,
    DateConflict,
}

/// A visible link claim with its original evidence and computed disposition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionLink<'a> {
    pub successor: &'a DecisionAssertion,
    pub claim: &'a SupersessionLink,
    pub outcome: LinkOutcome<'a>,
}

/// Review signals beyond the dispositions on individual link claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TimelineReview<'a> {
    UncertainTime(&'a DecisionAssertion),
    EffectiveTie(Vec<&'a DecisionAssertion>),
    /// Different statements remain current without a resolved supersession.
    PossibleCorrection,
}

/// Decisions and explicit link claims visible at one historical snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionTimeline<'a> {
    pub history: Vec<&'a DecisionAssertion>,
    pub current: Vec<&'a DecisionAssertion>,
    pub links: Vec<DecisionLink<'a>>,
    pub review: Vec<TimelineReview<'a>>,
}

/// A visible assertion ID must identify exactly one immutable row in its scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineError {
    DuplicateAssertionId,
}

/// Compute the disposition of visible evidence using only scoped, visible rows.
fn link_outcome<'a>(
    by_id: &BTreeMap<&str, &'a DecisionAssertion>,
    successor: &DecisionAssertion,
    claim: &SupersessionLink,
    source: DecisionTime,
) -> LinkOutcome<'a> {
    if claim.evidence == LinkEvidence::Unverified {
        return LinkOutcome::Unverified;
    }
    let Some(&predecessor) = by_id.get(claim.predecessor_id.as_str()) else {
        return LinkOutcome::PredecessorUnavailable;
    };
    if successor.uncertain_time()
        || predecessor.uncertain_time()
        || source.provenance() == TimeProvenance::UncertainClock
    {
        return LinkOutcome::UncertainTime;
    }
    if !successor
        .effective_time()
        .follows(predecessor.effective_time())
    {
        return LinkOutcome::DateConflict;
    }
    if predecessor.protected && claim.evidence == LinkEvidence::Verified {
        return LinkOutcome::ProtectedPredecessor;
    }
    LinkOutcome::Accepted(predecessor)
}

/// Recompute scoped history from immutable verified rows, in effective time order.
/// Cutoffs use the start of each recorded time unit. Only explicit accepted links
/// remove a visible predecessor from the current set. Source time and archive
/// order stabilize display order for ties without deciding the winner.
pub(crate) fn timeline<'a>(
    assertions: &'a [VerifiedOwnerAssertion],
    scope: &DecisionScope,
    cutoff: TimelineCutoff,
) -> Result<DecisionTimeline<'a>, TimelineError> {
    let mut visible = Vec::new();
    let mut by_id = BTreeMap::new();
    for row in assertions {
        let decision = &row.decision;
        if &decision.scope != scope
            || !cutoff.sees(
                decision.source,
                decision.ingested_at,
                decision.ingestion_order,
            )
            || decision.effective_time().at() > cutoff.as_of
        {
            continue;
        }
        if by_id.insert(decision.id.as_str(), decision).is_some() {
            return Err(TimelineError::DuplicateAssertionId);
        }
        visible.push(row);
    }
    visible.sort_unstable_by_key(|&row| {
        let decision = &row.decision;
        (
            decision.effective_time().at(),
            decision.source.at(),
            decision.ingestion_order,
            decision.id.as_str(),
        )
    });

    let mut superseded = BTreeSet::new();
    let mut links = Vec::new();
    for row in &visible {
        let successor = &row.decision;
        for claim in &row.supersedes {
            let source = if let Some(observation) = &claim.observed {
                if !cutoff.sees(
                    observation.source,
                    observation.ingested_at,
                    observation.ingestion_order,
                ) {
                    continue;
                }
                observation.source
            } else {
                successor.source
            };
            let outcome = link_outcome(&by_id, successor, claim, source);
            if let LinkOutcome::Accepted(predecessor) = outcome {
                superseded.insert(predecessor.id.as_str());
            }
            links.push(DecisionLink {
                successor,
                claim,
                outcome,
            });
        }
    }

    let history: Vec<_> = visible.iter().map(|row| &row.decision).collect();
    let current: Vec<_> = history
        .iter()
        .copied()
        .filter(|decision| !superseded.contains(decision.id.as_str()))
        .collect();
    let mut review = Vec::new();
    for decision in history.iter().copied().filter(|row| row.uncertain_time()) {
        review.push(TimelineReview::UncertainTime(decision));
    }
    for group in history.chunk_by(|a, b| a.effective_time().at() == b.effective_time().at()) {
        if group.len() > 1 {
            review.push(TimelineReview::EffectiveTie(group.to_vec()));
        }
    }
    if let Some(first) = current.first()
        && current.iter().any(|row| row.statement != first.statement)
    {
        review.push(TimelineReview::PossibleCorrection);
    }
    Ok(DecisionTimeline {
        history,
        current,
        links,
        review,
    })
}

/// Validate a request identifier using the same shape as archive decision keys.
fn request_id<'a>(redactor: &Redactor, value: &'a Value) -> anyhow::Result<&'a str> {
    let text = value.as_str().context("invalid timeline identifier")?;
    ensure!(
        text == text.trim() && valid(redactor, text) && !native::contains_injected_markup(text),
        "invalid timeline identifier"
    );
    Ok(text)
}

/// Parse a service cutoff as Unix milliseconds or an explicitly offset timestamp.
fn request_time(value: &Value) -> anyhow::Result<DateTime<Utc>> {
    match value.as_str() {
        Some(text) => Ok(parse_legacy_time(text)?.at().to_utc()),
        None => value
            .as_i64()
            .and_then(DateTime::from_timestamp_millis)
            .context("invalid timeline cutoff"),
    }
}

/// Render a timestamp without losing its original offset or precision.
fn time_json(time: DecisionTime) -> Value {
    json!({
        "at": time.at().to_rfc3339(),
        "precision": time.precision(),
        "provenance": time.provenance(),
    })
}

/// Validate the service arguments and render a timeline in the supplied archive partition.
/// `subject` is required. Omit `project` for the workspace-level subject only.
/// `as_of` defaults to an unbounded snapshot. `known_at` and
/// `through_ingestion_order` optionally cap the ingestion snapshot independently.
pub(crate) fn render(
    scope: &Scope,
    assertions: Vec<VerifiedOwnerAssertion>,
    request: &Value,
) -> anyhow::Result<Value> {
    let args = request
        .as_object()
        .context("timeline arguments must be an object")?;
    ensure!(
        args.keys().all(|key| matches!(
            key.as_str(),
            "project" | "subject" | "as_of" | "known_at" | "through_ingestion_order"
        )),
        "unknown timeline argument"
    );
    let redactor = Redactor::with_key(None)?;
    let scope = DecisionScope {
        archive: scope.clone(),
        project: args
            .get("project")
            .map(|value| request_id(&redactor, value).map(str::to_owned))
            .transpose()?,
        subject: request_id(
            &redactor,
            args.get("subject").context("timeline subject required")?,
        )?
        .into(),
    };
    let cutoff = TimelineCutoff {
        as_of: args
            .get("as_of")
            .map(request_time)
            .transpose()?
            .unwrap_or(DateTime::<Utc>::MAX_UTC),
        known_at: args.get("known_at").map(request_time).transpose()?,
        through_ingestion_order: args
            .get("through_ingestion_order")
            .map(|value| value.as_u64().context("invalid timeline ingestion order"))
            .transpose()?,
    };
    let view =
        timeline(&assertions, &scope, cutoff).map_err(|TimelineError::DuplicateAssertionId| {
            anyhow::anyhow!("duplicate visible owner assertion ID")
        })?;
    let history: Vec<_> = view
        .history
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "statement": row.statement,
                "source": time_json(row.source),
                "effective": row.effective.map(time_json),
                "effective_at": row.effective_time().at().to_rfc3339(),
                "ingested_at": row.ingested_at.to_rfc3339(),
                "ingestion_order": row.ingestion_order,
                "protected": row.protected,
            })
        })
        .collect();
    let current: Vec<_> = view.current.iter().map(|row| row.id.as_str()).collect();
    let links: Vec<_> = view
        .links
        .iter()
        .map(|link| {
            let (status, predecessor_at) = match &link.outcome {
                LinkOutcome::Accepted(row) => {
                    ("accepted", Some(row.effective_time().at().to_rfc3339()))
                }
                LinkOutcome::Unverified => ("unverified", None),
                LinkOutcome::PredecessorUnavailable => ("predecessor_unavailable", None),
                LinkOutcome::ProtectedPredecessor => ("protected_predecessor", None),
                LinkOutcome::UncertainTime => ("uncertain_time", None),
                LinkOutcome::DateConflict => ("date_conflict", None),
            };
            let observed = link.claim.observed.as_ref().map(|observation| {
                json!({
                    "source": time_json(observation.source),
                    "ingested_at": observation.ingested_at.to_rfc3339(),
                    "ingestion_order": observation.ingestion_order,
                })
            });
            json!({
                "successor_id": link.successor.id,
                "successor_effective_at": link.successor.effective_time().at().to_rfc3339(),
                "predecessor_id": link.claim.predecessor_id,
                "predecessor_effective_at": predecessor_at,
                "evidence": link.claim.evidence,
                "observed": observed,
                "status": status,
            })
        })
        .collect();
    let review: Vec<_> = view
        .review
        .iter()
        .map(|issue| match issue {
            TimelineReview::UncertainTime(row) => json!({"kind": "uncertain_time", "id": row.id}),
            TimelineReview::EffectiveTie(rows) => json!({
                "kind": "effective_tie",
                "ids": rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            }),
            TimelineReview::PossibleCorrection => json!({"kind": "possible_correction"}),
        })
        .collect();
    Ok(json!({
        "project": scope.project,
        "subject": scope.subject,
        "history": history,
        "current": current,
        "links": links,
        "review": review,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Partition fixture rows by archive principal, project and subject.
    fn scope() -> DecisionScope {
        DecisionScope {
            archive: Scope {
                workspace: "workspace".into(),
                principal: "owner".into(),
            },
            project: Some("project".into()),
            subject: "subject".into(),
        }
    }

    /// Construct fixture times on the UTC epoch in milliseconds.
    fn at(millis: i64) -> anyhow::Result<DateTime<Utc>> {
        DateTime::from_timestamp_millis(millis).context("invalid fixture time")
    }

    /// Create an immutable fixture assertion with distinct text for each ID.
    fn assertion(
        id: &str,
        source: i64,
        ingest: i64,
        order: u64,
    ) -> anyhow::Result<VerifiedOwnerAssertion> {
        Ok(VerifiedOwnerAssertion {
            decision: DecisionAssertion {
                id: id.into(),
                scope: scope(),
                statement: format!("decision {id}"),
                source: DecisionTime::from_unix_millis(source, TimeProvenance::SourceEvent)?,
                effective: None,
                ingested_at: at(ingest)?,
                ingestion_order: order,
                protected: false,
            },
            supersedes: Vec::new(),
        })
    }

    /// Create a link claimed within its successor's original assertion.
    fn link(predecessor_id: &str, evidence: LinkEvidence) -> SupersessionLink {
        SupersessionLink {
            predecessor_id: predecessor_id.into(),
            evidence,
            observed: None,
        }
    }

    /// Set event-time and ingestion-time cutoffs independently.
    fn cutoff(as_of: i64, known_at: Option<i64>) -> anyhow::Result<TimelineCutoff> {
        Ok(TimelineCutoff {
            as_of: at(as_of)?,
            known_at: known_at.map(at).transpose()?,
            through_ingestion_order: None,
        })
    }

    /// Render row IDs for snapshot assertions.
    fn ids<'a>(rows: &[&'a DecisionAssertion]) -> Vec<&'a str> {
        rows.iter().map(|row| row.id.as_str()).collect()
    }

    /// Query the fixture partition while surfacing validation failures.
    fn view(
        rows: &[VerifiedOwnerAssertion],
        cutoff: TimelineCutoff,
    ) -> anyhow::Result<DecisionTimeline<'_>> {
        timeline(rows, &scope(), cutoff).map_err(|error| anyhow::anyhow!("{error:?}"))
    }

    /// Late arrival changes the visible evidence while effective time governs supersession.
    #[test]
    fn recomputes_late_older_data_at_both_cutoffs() -> anyhow::Result<()> {
        let prior = assertion("prior", 10, 50, 2)?;
        let mut next = assertion("next", 20, 40, 1)?;
        next.decision.effective = Some(DecisionTime::from_unix_millis(
            30,
            TimeProvenance::OwnerSpecified,
        )?);
        next.supersedes.push(link("prior", LinkEvidence::Verified));
        let rows = [next, prior];

        let early_knowledge = view(&rows, cutoff(30, Some(40))?)?;
        assert_eq!(ids(&early_knowledge.current), ["next"]);
        assert_eq!(
            early_knowledge.links[0].outcome,
            LinkOutcome::PredecessorUnavailable
        );

        let as_of_prior = view(&rows, cutoff(25, Some(50))?)?;
        assert_eq!(ids(&as_of_prior.current), ["prior"]);
        assert!(as_of_prior.links.is_empty());

        let current = view(&rows, cutoff(30, Some(50))?)?;
        assert_eq!(ids(&current.history), ["prior", "next"]);
        assert_eq!(ids(&current.current), ["next"]);
        assert_eq!(
            current.links[0].outcome,
            LinkOutcome::Accepted(&rows[1].decision)
        );

        let pinned = view(
            &rows,
            TimelineCutoff {
                through_ingestion_order: Some(1),
                ..cutoff(30, Some(50))?
            },
        )?;
        assert_eq!(pinned, early_knowledge);
        Ok(())
    }

    /// Earlier effective dates still require a visible source event.
    #[test]
    fn excludes_retroactive_assertion_before_its_source_event() -> anyhow::Result<()> {
        let mut retroactive = assertion("retroactive", 30, 40, 2)?;
        retroactive.decision.effective = Some(DecisionTime::from_unix_millis(
            20,
            TimeProvenance::OwnerSpecified,
        )?);
        retroactive
            .supersedes
            .push(link("prior", LinkEvidence::Verified));
        let rows = [assertion("prior", 10, 15, 1)?, retroactive];
        assert_eq!(ids(&view(&rows, cutoff(20, None)?)?.current), ["prior"]);
        assert_eq!(
            ids(&view(&rows, cutoff(30, None)?)?.current),
            ["retroactive"]
        );
        Ok(())
    }

    /// Exact scopes keep foreign decision text and link resolution out of the result.
    #[test]
    fn isolates_workspace_principal_project_and_subject() -> anyhow::Result<()> {
        let mut next = assertion("next", 20, 20, 2)?;
        next.supersedes
            .push(link("foreign", LinkEvidence::OwnerReviewed));
        let foreign = assertion("foreign", 10, 10, 1)?;
        let mut other_workspace = foreign.clone();
        other_workspace.decision.scope.archive.workspace = "other".into();
        let mut other_principal = foreign.clone();
        other_principal.decision.scope.archive.principal = "other".into();
        let mut other_project = foreign.clone();
        other_project.decision.scope.project = None;
        let mut other_subject = foreign;
        other_subject.decision.scope.subject = "other".into();
        let rows = vec![
            other_workspace,
            other_principal,
            other_project,
            other_subject,
            next,
        ];

        let request = json!({"subject": "subject", "project": "project", "as_of": 20});
        let result = render(&scope().archive, rows, &request)?;
        assert_eq!(result["current"], json!(["next"]));
        assert_eq!(
            result["history"]
                .as_array()
                .context("missing history")?
                .len(),
            1
        );
        assert_eq!(result["links"][0]["status"], "predecessor_unavailable");
        assert!(!result.to_string().contains("decision foreign"));
        Ok(())
    }

    /// Ties, unverified claims and uncertain clocks retain conflicting decisions.
    #[test]
    fn preserves_ties_uncertainty_and_unverified_links() -> anyhow::Result<()> {
        let mut tie = assertion("tie", 10, 25, 3)?;
        tie.supersedes
            .push(link("first", LinkEvidence::OwnerReviewed));
        let mut uncertain = assertion("uncertain", 20, 20, 2)?;
        uncertain.decision.source =
            DecisionTime::from_unix_millis(20, TimeProvenance::UncertainClock)?;
        uncertain
            .supersedes
            .push(link("tie", LinkEvidence::Verified));
        uncertain
            .supersedes
            .push(link("first", LinkEvidence::Unverified));
        let rows = [tie, uncertain, assertion("first", 10, 10, 1)?];
        let result = view(&rows, cutoff(20, None)?)?;
        assert_eq!(ids(&result.current), ["first", "tie", "uncertain"]);
        assert_eq!(result.links[0].outcome, LinkOutcome::DateConflict);
        assert_eq!(result.links[1].outcome, LinkOutcome::UncertainTime);
        assert_eq!(result.links[2].outcome, LinkOutcome::Unverified);
        assert_eq!(
            result.review,
            [
                TimelineReview::UncertainTime(&rows[1].decision),
                TimelineReview::EffectiveTie(vec![&rows[2].decision, &rows[0].decision]),
                TimelineReview::PossibleCorrection,
            ]
        );
        Ok(())
    }

    /// A later review may resolve a protected predecessor within its own snapshot.
    #[test]
    fn preserves_protected_history_until_owner_review_is_visible() -> anyhow::Result<()> {
        let mut prior = assertion("prior", 10, 10, 1)?;
        prior.decision.protected = true;
        let mut next = assertion("next", 20, 20, 2)?;
        next.supersedes.push(link("prior", LinkEvidence::Verified));
        next.supersedes.push(SupersessionLink {
            observed: Some(LinkObservation {
                source: DecisionTime::from_unix_millis(30, TimeProvenance::OwnerReview)?,
                ingested_at: at(40)?,
                ingestion_order: 3,
            }),
            ..link("prior", LinkEvidence::OwnerReviewed)
        });
        let rows = [prior, next];

        for earlier in [cutoff(29, Some(40))?, cutoff(30, Some(39))?] {
            let result = view(&rows, earlier)?;
            assert_eq!(ids(&result.current), ["prior", "next"]);
            assert_eq!(result.links.len(), 1);
            assert_eq!(result.links[0].outcome, LinkOutcome::ProtectedPredecessor);
        }
        let reviewed = view(&rows, cutoff(30, Some(40))?)?;
        assert_eq!(ids(&reviewed.history), ["prior", "next"]);
        assert_eq!(ids(&reviewed.current), ["next"]);
        assert_eq!(
            reviewed.links[1].outcome,
            LinkOutcome::Accepted(&rows[0].decision)
        );
        Ok(())
    }

    /// Retain explicit offsets and reject ambiguous or invalid legacy dates.
    #[test]
    fn validates_legacy_dates_and_precision() -> anyhow::Result<()> {
        let time = parse_legacy_time("2026-12-10T12:13:14.1200+01:30")?;
        assert_eq!(time.at().offset().local_minus_utc(), 5400);
        assert_eq!(time.precision(), TimePrecision::FractionalSecond(4));
        assert_eq!(time.provenance(), TimeProvenance::LegacyParsed);
        for input in [
            "2026-12-10",
            "2026-12-10T12:13:14",
            "2026-12-10T12:13:14-00:00",
        ] {
            assert_eq!(parse_legacy_time(input), Err(DecisionTimeError::Ambiguous));
        }
        for input in ["2026-02-29", "invalid", "2026-12-10T12:13:14.1234567890Z"] {
            assert_eq!(parse_legacy_time(input), Err(DecisionTimeError::Invalid));
        }
        let midday = parse_legacy_time("2026-12-10T12:00:00+01:30")?;
        let midnight = parse_legacy_time("2026-12-10T00:00:00+01:30")?;
        let day = DecisionTime::new(
            midnight.at(),
            TimePrecision::Day,
            TimeProvenance::OwnerSpecified,
        )?;
        assert!(!midday.follows(day));
        assert!(parse_legacy_time("2026-12-11T00:00:00+01:30")?.follows(day));
        Ok(())
    }

    /// Reject malformed request values and any attempts to override the archive scope.
    #[test]
    fn validates_service_args() -> anyhow::Result<()> {
        for args in [
            json!(null),
            json!({}),
            json!({"subject": " subject"}),
            json!({"subject": "subject", "project": 5}),
            json!({"subject": "subject", "as_of": "2026-12-12"}),
            json!({"subject": "subject", "known_at": true}),
            json!({"subject": "subject", "through_ingestion_order": -1}),
            json!({"subject": "subject", "principal": "other"}),
        ] {
            assert!(render(&scope().archive, Vec::new(), &args).is_err());
        }
        let args = json!({"subject": "subject", "as_of": "2026-12-12T00:00:00Z", "known_at": 10});
        let result = render(
            &scope().archive,
            vec![assertion("project-only", 5, 5, 1)?],
            &args,
        )?;
        assert_eq!(result["history"], json!([]));
        assert_eq!(result["project"], Value::Null);
        Ok(())
    }
}
