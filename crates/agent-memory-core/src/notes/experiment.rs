//! Structured experiment evidence and local review of comparable runs.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    NoteError, TargetType, dependencies,
    write::{Context, LinkRow, Snapshot, redact, snapshot},
};
use crate::{
    redact::safe_identifier,
    reference::{FileRef, Labels, normalize_copy},
};

/// Category name in note writes and retrieval.
pub const CATEGORY: &str = "experiment";

/// Additional input guidance for experiment notes.
pub const FIELD_HELP: &str = "Experiment fields use a stable subject, exact immutable code_version and dataset_version identifiers, and a UTC interval [period_start, period_end) with matching precision (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ). parameters is a JSON object; use {} for no parameters. metrics maps names to {value: number, unit: string, source: memory ref, cost_basis?: before_costs|after_costs}. A metric source must match a run, report or source link. An after_costs metric requires an explicit cost_model that includes fees; omit cost_basis when unknown.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum CostBasis {
    BeforeCosts,
    AfterCosts,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Metric {
    value: f64,
    unit: String,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost_basis: Option<CostBasis>,
}

fn invalid(field: &str, reason: &str) -> NoteError {
    NoteError::invalid(&format!("fields.{field}"), reason)
}

fn redact_parameters(value: &mut Value, ctx: &Context<'_>, count: &mut usize) -> Result<()> {
    match value {
        Value::String(text) => *text = redact(ctx, text, count),
        Value::Array(values) => {
            for value in values {
                redact_parameters(value, ctx, count)?;
            }
        }
        Value::Object(object) => {
            for (key, value) in object {
                if !safe_identifier(ctx.redactor, key)
                    || !safe_identifier(ctx.redactor, &format!(r#"{key}="parameter""#))
                {
                    return Err(
                        invalid("parameters", "omit credential-bearing parameter keys").into(),
                    );
                }
                redact_parameters(value, ctx, count)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn clean_object(
    ctx: &Context<'_>,
    field: &str,
    value: &Value,
    count: &mut usize,
) -> Result<Value> {
    let bad_value = || invalid(field, "expected a JSON object");
    if !value.is_object() {
        return Err(bad_value().into());
    }
    if value.to_string().len() > ctx.limits.field_max_bytes {
        return Err(NoteError::too_large(
            &format!("fields.{field}"),
            format!("at most {} bytes", ctx.limits.field_max_bytes),
        )
        .into());
    }
    if field == "parameters" {
        let mut cleaned = value.clone();
        redact_parameters(&mut cleaned, ctx, count)?;
        return Ok(cleaned);
    }
    let mut metrics: BTreeMap<String, Metric> =
        serde_json::from_value(value.clone()).map_err(|_| {
            invalid(
                field,
                "expected named metrics with numeric value, unit, source and optional cost_basis",
            )
        })?;
    if metrics.is_empty() {
        return Err(invalid(field, "at least one measured result is required").into());
    }
    for (name, metric) in &mut metrics {
        metric.unit = metric.unit.trim().to_owned();
        metric.source = normalize_copy(metric.source.trim()).into_owned();
        if !label(name)
            || name.trim() != name
            || !label(&metric.unit)
            || !safe_identifier(ctx.redactor, name)
            || !safe_identifier(ctx.redactor, &metric.unit)
            || !safe_identifier(ctx.redactor, &metric.source)
            || metric.source.is_empty()
            || !metric.value.is_finite()
        {
            return Err(invalid(
                field,
                "metrics require a safe name, unit, source and finite value",
            )
            .into());
        }
    }
    Ok(serde_json::to_value(metrics)?)
}

fn label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

fn instant(text: &str) -> bool {
    let Some(day) = text.get(..10) else {
        return false;
    };
    if !day.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    }) || !super::parse_date(day).is_some_and(|at| super::date(at) == day)
    {
        return false;
    }
    let time = text.as_bytes().get(10..);
    match time {
        Some([]) => true,
        Some([b'T', h1, h2, b':', m1, m2, b':', s1, s2, b'Z']) => {
            let in_range = |a: u8, b: u8, max| {
                a.is_ascii_digit() && b.is_ascii_digit() && (a - b'0') * 10 + b - b'0' <= max
            };
            in_range(*h1, *h2, 23) && in_range(*m1, *m2, 59) && in_range(*s1, *s2, 59)
        }
        _ => false,
    }
}

pub(super) fn evidence_link(kind: &str) -> bool {
    matches!(kind, "run" | "report" | "source")
}

fn resolve_metric_source(ctx: &Context<'_>, source: &str, links: &[LinkRow]) -> Result<String> {
    let mut evidence = links.iter().filter(|link| evidence_link(&link.kind));
    if evidence.clone().any(|link| link.target == source) {
        return Ok(source.to_owned());
    }
    if FileRef::parse(source).is_ok()
        && let Some(index) = ctx.index
    {
        let labels = Labels::from_snapshot(index)?;
        let canonical = labels.canonical(source);
        if evidence.any(|link| link.target == canonical) {
            return Ok(canonical);
        }
    }
    Err(invalid(
        "metrics",
        "every source must match the target of a run, report or source link",
    )
    .into())
}

/// Check experiment fields and require note evidence in general.
pub(super) fn validate(
    tx: &Connection,
    ctx: &Context<'_>,
    own_id: Option<i64>,
    fields: &mut Map<String, Value>,
    links: &[LinkRow],
) -> Result<()> {
    let text = |name| fields.get(name).and_then(Value::as_str).unwrap_or_default();
    let start = text("period_start");
    let end = text("period_end");
    if !(instant(start) && instant(end) && start.len() == end.len() && start < end) {
        return Err(invalid(
            "period_end",
            "use an increasing UTC interval with matching YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ endpoints",
        )
        .into());
    }
    for field in [
        "subject",
        "code_version",
        "dataset_id",
        "dataset_version",
        "market_regime",
    ] {
        if let Some(value) = fields.get(field).and_then(Value::as_str)
            && (!label(value)
                || !safe_identifier(ctx.redactor, value)
                || value.contains("[REDACTED]"))
        {
            return Err(invalid(field, "use a single-line identifier of at most 128 bytes").into());
        }
    }
    for key in ["code_version", "dataset_version"] {
        let version = text(key);
        if matches!(
            version.to_ascii_lowercase().as_str(),
            "head" | "main" | "master" | "latest"
        ) || version.starts_with("refs/heads/")
            || version.starts_with("refs/remotes/")
        {
            return Err(invalid(
                key,
                "use an immutable version identifier rather than a moving revision",
            )
            .into());
        }
    }
    let mut metrics: BTreeMap<String, Metric> = serde_json::from_value(fields["metrics"].clone())?;
    for metric in metrics.values_mut() {
        if metric.cost_basis == Some(CostBasis::AfterCosts)
            && (text("cost_model").is_empty() || text("cost_model").contains("[REDACTED]"))
        {
            return Err(invalid(
                "cost_model",
                "required for after_costs metrics; include the fee model",
            )
            .into());
        }
        metric.source = resolve_metric_source(ctx, &metric.source, links)?;
    }
    fields.insert("metrics".into(), serde_json::to_value(metrics)?);
    for link in links
        .iter()
        .filter(|link| link.target_type == TargetType::Note)
    {
        let id = super::note_id(&link.target)?;
        let category: Option<String> = tx
            .query_row(
                "SELECT category FROM notes WHERE space_slot=1 AND workspace=? AND id=?",
                (ctx.workspace, id),
                |r| r.get(0),
            )
            .optional()?;
        let valid = category.is_some()
            && Some(id) != own_id
            && (link.kind != "rerun_of"
                || (category.as_deref() == Some(CATEGORY) && own_id.is_none_or(|own| id < own)));
        if !valid {
            return Err(NoteError::invalid(
                "links",
                "note links must name another note in the workspace; rerun_of must name an earlier experiment",
            )
            .into());
        }
    }
    Ok(())
}

/// Structured selection for `memory_note_list`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    /// Exact stable subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Exact market regime from the experiment fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_regime: Option<String>,
    /// Match a named metric in the specified unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<MetricFilter>,
    /// Compare to this experiment and list runs of the same subject and repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_to: Option<String>,
}

/// A metric selection within an experiment.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricFilter {
    /// Exact metric name.
    pub name: String,
    /// Exact unit.
    pub unit: String,
    /// Strict lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_exclusive: Option<f64>,
    /// Require explicit after-cost measurement and a cost model including fees.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_costs: bool,
}

impl Filter {
    /// Textual description of the structured selection.
    pub fn text(&self, state: &str) -> String {
        let mut criteria = Vec::new();
        if let Some(subject) = &self.subject {
            criteria.push(format!("subject {subject}"));
        }
        if let Some(regime) = &self.market_regime {
            criteria.push(format!("market regime {regime}"));
        }
        if let Some(metric) = &self.metric {
            let mut selected = format!("{} ({})", metric.name, metric.unit);
            if let Some(min) = metric.min_exclusive {
                let _ = write!(selected, " > {min}");
            }
            if metric.after_costs {
                selected.push_str(" after costs");
            }
            criteria.push(selected);
        }
        if let Some(reference) = &self.compare_to {
            criteria.push(format!("compare with {reference}"));
        }
        if state == "active" {
            criteria.push("active and current".to_owned());
        }
        criteria.join(" · ")
    }

    pub(super) fn compare_id(&self) -> Result<Option<i64>> {
        if self
            .subject
            .as_deref()
            .is_some_and(|subject| !label(subject))
        {
            return Err(NoteError::invalid(
                "experiment.subject",
                "expected a nonempty single-line value",
            )
            .into());
        }
        if self
            .market_regime
            .as_deref()
            .is_some_and(|regime| !label(regime))
        {
            return Err(NoteError::invalid(
                "experiment.market_regime",
                "expected a nonempty single-line value",
            )
            .into());
        }
        if let Some(metric) = &self.metric
            && (!label(&metric.name)
                || !label(&metric.unit)
                || metric.min_exclusive.is_some_and(|value| !value.is_finite()))
        {
            return Err(NoteError::invalid(
                "experiment.metric",
                "expected a name, unit and optional finite threshold",
            )
            .into());
        }
        self.compare_to
            .as_deref()
            .map(super::note_id)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) fn clauses(
        &self,
        comparison: Option<&Snapshot>,
        bind: &mut impl FnMut(SqlValue) -> String,
    ) -> Vec<String> {
        let mut fields = Vec::new();
        if let Some(subject) = &self.subject {
            fields.push(format!("e.subject={}", bind(subject.clone().into())));
        }
        if let Some(regime) = &self.market_regime {
            fields.push(format!("e.market_regime={}", bind(regime.clone().into())));
        }
        if let Some(origin) = comparison {
            fields.push(format!(
                "e.subject={}",
                bind(field(origin, "subject").to_owned().into())
            ));
            fields.push(format!("n.id<>{}", bind(origin.id.into())));
            fields.push(format!(
                "n.repo IS {}",
                bind(origin.repo.clone().map_or(SqlValue::Null, Into::into))
            ));
        }
        if let Some(metric) = &self.metric {
            let mut clause = format!(
                "EXISTS(SELECT 1 FROM json_each(e.metrics) m WHERE m.key={} AND json_extract(m.value,'$.unit')={}",
                bind(metric.name.clone().into()),
                bind(metric.unit.clone().into()),
            );
            if let Some(min) = metric.min_exclusive {
                let _ = write!(
                    clause,
                    " AND json_extract(m.value,'$.value')>{}",
                    bind(min.into())
                );
            }
            if metric.after_costs {
                clause.push_str(" AND json_extract(m.value,'$.cost_basis')='after_costs' AND e.cost_model IS NOT NULL");
            }
            clause.push(')');
            fields.push(clause);
        }
        fields
    }
}

pub(super) fn comparison_origin(conn: &Connection, workspace: &str, id: i64) -> Result<Snapshot> {
    snapshot(conn, id)?
        .filter(|note| {
            note.category == CATEGORY && note.workspace == workspace && note.state != "forgotten"
        })
        .ok_or_else(|| NoteError::not_found(id).into())
}

const RELATED_RUN_LIMIT: i64 = 8;
const RECENT_RUN_LIMIT: i64 = 16;
const NIGHTLY_CONFLICT_LIMIT: usize = 3;

/// Discovers disagreements once per pair within a list page or nightly report.
#[derive(Default)]
pub(super) struct Discovery {
    reported: BTreeSet<(i64, i64)>,
}

impl Discovery {
    /// Reviews live same-subject runs in the same workspace and repository.
    /// Call within a transaction so comparisons and warnings share a read snapshot.
    pub(super) fn for_run(
        &mut self,
        conn: &Connection,
        run: &Snapshot,
        limit: usize,
    ) -> Result<Vec<Comparison>> {
        if !run.state().live() {
            return Ok(Vec::new());
        }
        let ids = related_disagreements(conn, run)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let warnings = dependencies::warning_lines(conn, run.id)?;
        let mut findings = Vec::new();
        for id in ids {
            let pair = (run.id.min(id), run.id.max(id));
            if self.reported.contains(&pair) {
                continue;
            }
            let Some(other) = snapshot(conn, id)? else {
                continue;
            };
            let other_warnings = dependencies::warning_lines(conn, id)?;
            let review = if run.id < id {
                Comparison::between(run, &warnings, &other, &other_warnings)?
            } else {
                Comparison::between(&other, &other_warnings, run, &warnings)?
            };
            if review.differing_measurement().is_some() {
                findings.push((pair, review));
            }
        }
        findings.sort_by_key(|(_, review)| review.priority());
        Ok(findings
            .into_iter()
            .take(limit)
            .map(|(pair, review)| {
                self.reported.insert(pair);
                review
            })
            .collect())
    }
}

/// Finds plausible disagreements within general for full comparison. Shared metric names
/// and differing values find candidates while scope and unit checks happen in the review.
fn related_disagreements(conn: &Connection, run: &Snapshot) -> Result<Vec<i64>> {
    Ok(conn
        .prepare_cached(
            "SELECT n.id
             FROM note_experiment origin
             JOIN note_experiment e ON e.subject=origin.subject
             JOIN notes n ON n.id=e.note_id
             WHERE n.space_slot=1 AND origin.note_id=?1 AND n.id<>?1 AND n.workspace=?2 AND n.repo IS ?3
               AND n.state IN ('active','unverified')
               AND EXISTS(
                   SELECT 1 FROM json_each(origin.metrics) original
                   JOIN json_each(e.metrics) other ON other.key=original.key
                   WHERE json_extract(original.value,'$.value')<>json_extract(other.value,'$.value')
               )
             ORDER BY EXISTS(
                 SELECT 1 FROM note_links k WHERE k.kind='rerun_of' AND (
                     (k.note_id=n.id AND k.target='note-'||?1) OR
                     (k.note_id=?1 AND k.target='note-'||n.id)
                 )
             ) DESC,
             (e.hypothesis=origin.hypothesis) DESC,
             (e.dataset_id=origin.dataset_id AND e.dataset_version=origin.dataset_version
                 AND e.period_start=origin.period_start AND e.period_end=origin.period_end) DESC,
             n.updated_at DESC, n.id DESC
             LIMIT ?4",
        )?
        .query_map(
            params![run.id, run.workspace, run.repo, RELATED_RUN_LIMIT],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// Returns up to three disagreements among recent live general experiments for the nightly
/// vacuum summary. Each line cites evidence from both runs. The review only reads notes.
pub fn recent_conflict_lines(conn: &Connection, workspace: &str) -> Result<Vec<String>> {
    let consistent = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let ids: Vec<i64> = conn
        .prepare_cached(
            "SELECT id FROM notes
             WHERE space_slot=1 AND workspace=?1 AND category='experiment' AND state IN ('active','unverified')
             ORDER BY updated_at DESC, id DESC LIMIT ?2",
        )?
        .query_map(params![workspace, RECENT_RUN_LIMIT], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut discovery = Discovery::default();
    let mut findings = Vec::new();
    for id in ids {
        if let Some(run) = snapshot(conn, id)? {
            findings.extend(discovery.for_run(conn, &run, NIGHTLY_CONFLICT_LIMIT)?);
            findings.sort_by_key(Comparison::priority);
            findings.truncate(NIGHTLY_CONFLICT_LIMIT);
        }
    }
    Ok(findings.iter().map(Comparison::summary).collect())
}

fn field<'a>(snap: &'a Snapshot, key: &str) -> &'a str {
    snap.fields
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn metrics(snap: &Snapshot) -> Result<BTreeMap<String, Metric>> {
    Ok(serde_json::from_value(snap.fields["metrics"].clone())?)
}

#[derive(Debug, Clone, Serialize)]
struct Evidence {
    note: String,
    revision: i64,
    #[serde(flatten)]
    metric: Metric,
}

impl Evidence {
    fn new(note: &Snapshot, metric: Metric) -> Self {
        Self {
            note: format!("note-{}", note.id),
            revision: note.revision,
            metric,
        }
    }
}

/// A selected metric and evidence for a structured list result.
#[derive(Debug, Clone, Serialize)]
pub struct SelectedMetric {
    name: String,
    #[serde(flatten)]
    evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_model: Option<String>,
}

impl SelectedMetric {
    pub(super) fn load(snap: &Snapshot, filter: &MetricFilter) -> Result<Option<Self>> {
        Ok(metrics(snap)?.remove(&filter.name).map(|metric| Self {
            name: filter.name.clone(),
            evidence: Evidence::new(snap, metric),
            cost_model: snap
                .fields
                .get("cost_model")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }))
    }

    /// Compact evidence for the textual read interface.
    pub fn text(&self) -> String {
        let metric = &self.evidence.metric;
        let mut text = format!(
            "{}: {} {} from {}",
            self.name, metric.value, metric.unit, metric.source
        );
        match metric.cost_basis {
            Some(CostBasis::BeforeCosts) => text.push_str(" · before costs"),
            Some(CostBasis::AfterCosts) => {
                if let Some(cost_model) = &self.cost_model {
                    let _ = write!(text, " · after costs ({cost_model})");
                }
            }
            None => {}
        }
        text
    }
}

#[derive(Debug, Clone, Serialize)]
struct Difference {
    field: String,
    reference: Option<Value>,
    candidate: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
struct Measurement {
    name: String,
    reference: Evidence,
    candidate: Evidence,
}

impl Measurement {
    /// Shows each recorded value beside its evidence reference.
    fn text(&self) -> String {
        let a = &self.reference.metric;
        let b = &self.candidate.metric;
        format!(
            "{}: {} {} ({}) → {} {} ({})",
            self.name, a.value, a.unit, a.source, b.value, b.unit, b.source,
        )
    }
}

/// Local review result. Proposes no mutation and makes no determination of correctness.
#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    reference: String,
    candidate: String,
    relation: &'static str,
    reference_dependency_warnings: Vec<String>,
    candidate_dependency_warnings: Vec<String>,
    differences: Vec<Difference>,
    measurements: Vec<Measurement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_supersession_of: Option<String>,
}

fn fixed_issue<'a>(new: &'a Snapshot, old: &Snapshot) -> Option<&'a str> {
    let target = format!("note-{}", old.id);
    if !new
        .links
        .iter()
        .any(|link| link.kind == "rerun_of" && link.target == target)
    {
        return None;
    }
    new.links
        .iter()
        .find(|link| {
            link.kind == "fixes"
                && old
                    .links
                    .iter()
                    .any(|known| known.kind == "known_issue" && known.target == link.target)
        })
        .map(|link| link.target.as_str())
}

impl Comparison {
    /// Compares the recorded scope, measurements, corrections and warnings of two runs.
    pub(super) fn between(
        reference: &Snapshot,
        reference_warnings: &[String],
        candidate: &Snapshot,
        candidate_warnings: &[String],
    ) -> Result<Self> {
        let mut differences: Vec<_> = [
            "hypothesis",
            "dataset_id",
            "dataset_version",
            "period_start",
            "period_end",
            "methodology",
            "parameters",
            "market_regime",
            "cost_model",
        ]
        .into_iter()
        .filter_map(|field| {
            let a = reference.fields.get(field);
            let b = candidate.fields.get(field);
            (a != b).then(|| Difference {
                field: field.to_owned(),
                reference: a.cloned(),
                candidate: b.cloned(),
            })
        })
        .collect();
        let scope_redacted = ["hypothesis", "methodology", "parameters", "cost_model"]
            .into_iter()
            .any(|key| {
                reference
                    .fields
                    .get(key)
                    .is_some_and(|value| value.to_string().contains("[REDACTED]"))
                    || candidate
                        .fields
                        .get(key)
                        .is_some_and(|value| value.to_string().contains("[REDACTED]"))
            });
        if scope_redacted {
            differences.push(Difference {
                field: "redacted_methodology".into(),
                reference: None,
                candidate: None,
            });
        }
        let same_scope = differences.is_empty();
        let (issue, old, new, new_warnings) = if let Some(issue) = fixed_issue(candidate, reference)
        {
            (
                Some(issue.to_owned()),
                reference,
                candidate,
                candidate_warnings,
            )
        } else {
            (
                fixed_issue(reference, candidate).map(str::to_owned),
                candidate,
                reference,
                reference_warnings,
            )
        };
        let same_code = field(reference, "code_version") == field(candidate, "code_version");
        if !same_code {
            differences.push(Difference {
                field: "code_version".into(),
                reference: reference.fields.get("code_version").cloned(),
                candidate: candidate.fields.get("code_version").cloned(),
            });
        }
        let mut measurement_mismatch = false;
        let mut changed_measurements = false;
        let mut measurements = Vec::new();
        let reference_metrics = metrics(reference)?;
        let other_metrics = metrics(candidate)?;
        if reference_metrics.keys().ne(other_metrics.keys()) {
            measurement_mismatch = true;
            differences.push(Difference {
                field: "metrics.names".into(),
                reference: Some(serde_json::json!(
                    reference_metrics.keys().collect::<Vec<_>>()
                )),
                candidate: Some(serde_json::json!(other_metrics.keys().collect::<Vec<_>>())),
            });
        }
        let costs_relevant = !field(reference, "market_regime").is_empty()
            || !field(candidate, "market_regime").is_empty()
            || !field(reference, "cost_model").is_empty()
            || !field(candidate, "cost_model").is_empty();
        for (name, a) in reference_metrics {
            let Some(b) = other_metrics.get(&name) else {
                continue;
            };
            let same_basis = a.unit == b.unit
                && a.cost_basis == b.cost_basis
                && (!costs_relevant || a.cost_basis.is_some());
            if !same_basis {
                measurement_mismatch = true;
                differences.push(Difference {
                    field: format!("metrics.{name}.unit_or_cost_basis"),
                    reference: Some(
                        serde_json::json!({"unit": a.unit, "cost_basis": a.cost_basis}),
                    ),
                    candidate: Some(
                        serde_json::json!({"unit": b.unit, "cost_basis": b.cost_basis}),
                    ),
                });
            } else {
                changed_measurements |= a.value != b.value;
            }
            measurements.push(Measurement {
                name,
                reference: Evidence::new(reference, a),
                candidate: Evidence::new(candidate, b.clone()),
            });
        }
        let (relation, review_supersession_of) =
            if !same_scope || (!same_code && issue.is_none()) || measurement_mismatch {
                ("incomparable", None)
            } else if !changed_measurements {
                ("consistent", None)
            } else if issue.is_some()
                && old.state().live()
                && new.state == "active"
                && new.stale_since.is_none()
                && new_warnings.is_empty()
            {
                ("possible_supersession", Some(format!("note-{}", old.id)))
            } else {
                ("different_results", None)
            };
        Ok(Self {
            reference: format!("note-{}", reference.id),
            candidate: format!("note-{}", candidate.id),
            relation,
            reference_dependency_warnings: reference_warnings.to_vec(),
            candidate_dependency_warnings: candidate_warnings.to_vec(),
            differences,
            measurements,
            issue,
            review_supersession_of,
        })
    }

    /// Orders actionable findings before differences that require scope review.
    fn priority(&self) -> u8 {
        match self.relation {
            "possible_supersession" => 0,
            "different_results" => 1,
            _ => 2,
        }
    }

    /// A shared named metric whose reported numeric values differ.
    fn differing_measurement(&self) -> Option<&Measurement> {
        self.measurements.iter().find(|measurement| {
            measurement.reference.metric.value != measurement.candidate.metric.value
        })
    }

    /// Identifies the pair and the comparison's disposition.
    fn heading(&self) -> String {
        format!(
            "{} → {} · {}",
            self.reference, self.candidate, self.relation
        )
    }

    /// Condenses a disagreement for the nightly summary.
    fn summary(&self) -> String {
        let mut text = self.heading();
        if let Some(measurement) = self.differing_measurement() {
            let _ = write!(text, " · {}", measurement.text());
        }
        if let Some(issue) = &self.issue {
            let _ = write!(text, " · correction for {issue}");
        }
        if !self.differences.is_empty() {
            let fields = self
                .differences
                .iter()
                .map(|difference| difference.field.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(text, " · differences in {fields}");
        }
        let reference_warnings = self.reference_dependency_warnings.len();
        let candidate_warnings = self.candidate_dependency_warnings.len();
        if reference_warnings + candidate_warnings > 0 {
            let _ = write!(
                text,
                " · dependency warnings ({reference_warnings} reference, {candidate_warnings} candidate)"
            );
        }
        text
    }

    /// Review context and source references for the textual read interface.
    pub fn text(&self) -> String {
        let mut text = self.heading();
        for (note, warnings) in [
            (&self.reference, &self.reference_dependency_warnings),
            (&self.candidate, &self.candidate_dependency_warnings),
        ] {
            for warning in warnings {
                let _ = write!(text, "\n   Dependency warning for {note}: {warning}");
            }
        }
        for difference in &self.differences {
            let shown = |value: &Option<Value>| {
                value.as_ref().map_or_else(
                    || "unspecified".to_owned(),
                    |value| crate::chunk::prefix(&value.to_string(), 96).to_owned(),
                )
            };
            let _ = write!(
                text,
                "\n   {}: {} → {}",
                difference.field,
                shown(&difference.reference),
                shown(&difference.candidate)
            );
        }
        for measurement in &self.measurements {
            let _ = write!(text, "\n   {}", measurement.text());
        }
        if let Some(old) = &self.review_supersession_of {
            let _ = write!(
                text,
                "\n   Review whether to supersede {old} for {}",
                self.issue.as_deref().unwrap_or_default()
            );
        }
        text
    }
}
