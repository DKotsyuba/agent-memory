//! General-space note reads: per-category lists, `show note-N`, the journal, the status line and the
//! search fresh lane.

use std::{collections::BTreeSet, fmt::Write as _};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    CATEGORIES, NoteError, State, category, category_names, dependencies, experiment,
    project::{NoteMeta, render},
    write::snapshot,
};

/// Filters of `memory_note_list`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ListQuery {
    /// Exclude documents before computing the count or page.
    #[serde(default)]
    pub notes_only: bool,
    /// Include the structured detail of each non-document entry.
    #[serde(default)]
    pub include_detail: bool,
    /// One category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// `active` (default), `unverified`, `stale`, `superseded`, `forgotten` or `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Status field of decisions, todos and tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task assignee (exact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Parent task (`note-N`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// One label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Author id, kind or model substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Member repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Notes anchored inside a file or span: `repo@rev:path[:A-B]`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Full-text query within notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Tracker id, matched exactly (ASCII case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Changed on or after `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// `updated` (default), `created`, `stale` or `priority` (p0–p3, then unset; the default
    /// for the task category).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Structured experiment selection and local comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<experiment::Filter>,
    /// Page size, 1 through 20 (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Order of the priority sort: p0, p1, p2, p3, then no priority; newest change, then id.
const PRIORITY_ORDER: &str = "coalesce((SELECT CASE t.priority WHEN 'p0' THEN 0 WHEN 'p1' THEN 1 \
     WHEN 'p2' THEN 2 WHEN 'p3' THEN 3 END FROM note_task t WHERE t.note_id=n.id),4), \
     n.updated_at DESC, n.id DESC";

/// One listed note.
#[derive(Debug, Clone, Serialize)]
pub struct ListItem {
    /// `note-N`.
    pub id: String,
    /// Category.
    pub category: String,
    /// State.
    pub state: String,
    /// Title.
    pub title: String,
    /// Last change date.
    pub updated: String,
    /// Author display.
    pub author: String,
    /// Labels.
    pub labels: Vec<String>,
    /// Status field, when the category has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Tracker id such as `AB-225`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Current unresolved dependency warnings, independent of lifecycle state.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<dependencies::Warning>,
    /// Evidence for the metric selected by the experiment filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric: Option<experiment::SelectedMetric>,
    /// Local review against the requested reference experiment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<experiment::Comparison>,
    /// Disagreements found among related live experiments on a list page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub experiment_conflicts: Vec<experiment::Comparison>,
    /// Stale reason, when a refresh flagged the note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
    /// Why the work of an open task may already be merged; a hint, not staleness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub possibly_done: Option<String>,
    /// Details of this exact row revision, when requested and this row is a note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// One list page. Presentation text is rendered by the front end from these fields.
#[derive(Debug, Clone, Serialize)]
pub struct ListPage {
    /// Workspace name.
    #[serde(skip)]
    pub workspace: String,
    /// The category filter, when one was given.
    #[serde(skip)]
    pub category: Option<String>,
    /// The state filter in effect (`active` by default).
    #[serde(skip)]
    pub state: String,
    /// Zero-based position of the first item.
    #[serde(skip)]
    pub offset: usize,
    /// Structured experiment selection used on this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment: Option<experiment::Filter>,
    /// Items on this page.
    pub items: Vec<ListItem>,
    /// Matching notes in total.
    pub total: usize,
    /// Cursor for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// List one page of general notes. Withdrawals leave the stale review queue.
/// `cursor` is the offset from an earlier page.
/// An experiment list without a comparison reference includes up to two discovered
/// disagreements per listed run.
pub fn list(
    conn: &Connection,
    query: &ListQuery,
    cursor: Option<&str>,
    workspace: &str,
) -> Result<ListPage> {
    let category_name = query
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    // Keep comparison snapshots, applicable filters, counts and page items in one read view.
    let consistent = ((query.notes_only
        || query.include_detail
        || query.experiment.is_some()
        || category_name == Some(experiment::CATEGORY))
        && conn.is_autocommit())
    .then(|| conn.unchecked_transaction())
    .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let mut clauses = vec![String::from("n.space_slot=1")];
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    let comparison = if let Some(filter) = &query.experiment {
        if category_name.is_some_and(|name| name != experiment::CATEGORY) {
            return Err(NoteError::invalid(
                "experiment",
                "this filter selects the experiment category",
            )
            .into());
        }
        filter
            .compare_id()?
            .map(|id| experiment::comparison_origin(conn, workspace, id))
            .transpose()?
    } else {
        None
    };
    let category_name = category_name.or(query.experiment.as_ref().map(|_| experiment::CATEGORY));
    if let Some(name) = category_name {
        let spec = category(name).ok_or_else(|| {
            NoteError::invalid("category", format!("use one of {}", category_names()))
        })?;
        clauses.push(format!("n.category={}", bind(spec.name.to_owned().into())));
    }
    if query.notes_only {
        clauses.push(format!(
            "n.category!={}",
            bind(super::document::CATEGORY.to_owned().into())
        ));
    }
    let state = query.state.as_deref().unwrap_or("active").trim();
    match state {
        "all" => {}
        "stale" => clauses.push("n.stale_since IS NOT NULL AND n.withdrawn=0".into()),
        // Open tasks and todos whose work may already be merged.
        "possibly_done" => clauses.push(format!(
            "n.withdrawn=0 AND n.state IN ('active','unverified') \
             AND (n.stale_reason LIKE '{}%' OR n.stale_reason='{}')",
            super::stale::POSSIBLY_DONE,
            super::stale::MAYBE_DONE
        )),
        "needs_recheck" => {
            clauses.push(format!("n.workspace={}", bind(workspace.to_owned().into())));
            clauses.push("n.state IN ('active','unverified')".into());
            clauses.push(dependencies::affected_clause());
        }
        other if State::parse(other).is_some() => {
            clauses.push(format!("n.state={}", bind(other.to_owned().into())));
        }
        _ => {
            return Err(NoteError::invalid(
                "state",
                "use active, unverified, stale, possibly_done, needs_recheck, superseded, forgotten or all",
            )
            .into());
        }
    }
    if category_name == Some(experiment::CATEGORY) {
        clauses.push(format!("n.workspace={}", bind(workspace.to_owned().into())));
        if state == "active" {
            clauses.push("n.stale_since IS NULL".to_owned());
            clauses.push(format!("NOT {}", dependencies::affected_clause()));
        }
        if let Some(filter) = &query.experiment {
            let fields = filter.clauses(comparison.as_ref(), &mut bind);
            if !fields.is_empty() {
                clauses.push(format!(
                    "EXISTS(SELECT 1 FROM note_experiment e WHERE e.note_id=n.id AND {})",
                    fields.join(" AND ")
                ));
            }
        }
    }
    for (field, value) in [("status", &query.status), ("assignee", &query.assignee)] {
        let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        let tables: Vec<String> = CATEGORIES
            .iter()
            .filter(|c| c.field(field).is_some())
            .filter(|c| category_name.is_none_or(|name| name == c.name))
            .map(|c| {
                format!(
                    "EXISTS(SELECT 1 FROM {} e WHERE e.note_id=n.id AND e.\"{field}\"={})",
                    c.table(),
                    bind(value.to_owned().into())
                )
            })
            .collect();
        if tables.is_empty() {
            return Err(NoteError::invalid(field, "this category has no such field").into());
        }
        clauses.push(format!("({})", tables.join(" OR ")));
    }
    if let Some(parent) = query.parent.as_deref() {
        let id = super::note_id(parent)?;
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM note_task e WHERE e.note_id=n.id AND e.parent={})",
            bind(id.into())
        ));
    }
    if let Some(label) = query
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label={})",
            bind(label.to_ascii_lowercase().into())
        ));
    }
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        let at = bind(author.to_owned().into());
        clauses.push(format!(
            "(instr(coalesce(n.author_id,''),{at})>0 OR n.author_kind={at} OR instr(coalesce(n.author_model,''),{at})>0)"
        ));
    }
    if let Some(repo) = query
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        clauses.push(format!("n.repo={}", bind(repo.to_owned().into())));
    }
    if let Some(reference) = query.reference.as_deref() {
        let file = crate::reference::FileRef::parse(reference.trim()).map_err(|_| {
            NoteError::invalid("ref", "expected repo@rev:path or repo@rev:path:A-B")
        })?;
        let mut clause = format!(
            "EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo={} AND k.path={}",
            bind(file.repo.to_owned().into()),
            bind(file.path.to_owned().into())
        );
        if let Some(lines) = file.lines {
            clause.push_str(&format!(
                " AND (k.first_line IS NULL OR (k.first_line<={} AND k.last_line>={}))",
                bind((lines.last as i64).into()),
                bind((lines.first as i64).into())
            ));
        }
        clause.push(')');
        clauses.push(clause);
    }
    if let Some(external_id) = query
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        clauses.push(format!(
            "n.external_id={} COLLATE NOCASE",
            bind(external_id.to_owned().into())
        ));
    }
    if let Some(since) = query.since.as_deref() {
        let at = super::parse_date(since.trim())
            .ok_or_else(|| NoteError::invalid("since", "expected YYYY-MM-DD"))?;
        clauses.push(format!("n.updated_at>={}", bind(at.into())));
    }
    if let Some(text) = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        let expression = super::terms(text)
            .into_iter()
            .take(32)
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        if expression.is_empty() {
            return Err(
                NoteError::invalid("query", "needs a word of three or more characters").into(),
            );
        }
        clauses.push(format!(
            "n.id IN (SELECT rowid FROM notes_fts WHERE notes_fts MATCH {})",
            bind(expression.into())
        ));
    }
    // Tasks without an explicit sort go by priority; every other list keeps newest change first.
    let sort = query
        .sort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if category_name == Some("task") {
            "priority"
        } else {
            "updated"
        });
    let order = match sort {
        "updated" => "n.updated_at DESC, n.id DESC",
        "created" => "n.created_at DESC, n.id DESC",
        "stale" => "n.stale_since IS NULL, n.stale_since, n.id",
        // p0, p1, p2, p3, then notes without a priority; newest change, then id, break ties.
        "priority" => PRIORITY_ORDER,
        _ => {
            return Err(
                NoteError::invalid("sort", "use updated, created, stale or priority").into(),
            );
        }
    };
    let limit = query.limit.unwrap_or(10);
    if !(1..=20).contains(&limit) {
        return Err(NoteError::invalid("limit", "choose 1 through 20").into());
    }
    let offset: usize = match cursor {
        Some(cursor) => cursor
            .strip_prefix('o')
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| NoteError::invalid("cursor", "use the cursor of the previous page"))?,
        None => 0,
    };
    let filter = format!("WHERE {}", clauses.join(" AND "));
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM notes n {filter}"),
        rusqlite::params_from_iter(values.iter()),
        |r| r.get(0),
    )?;
    let total = usize::try_from(total)?;
    let ids: Vec<i64> = conn
        .prepare(&format!(
            "SELECT n.id FROM notes n {filter} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
        ))?
        .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let reference_warnings = comparison
        .as_ref()
        .map(|origin| super::dependencies::warning_lines(conn, origin.id))
        .transpose()?
        .unwrap_or_default();
    let mut discovery = experiment::Discovery::default();
    let mut items = Vec::new();
    for id in ids {
        if let Some(snap) = snapshot(conn, id)? {
            let metric = query
                .experiment
                .as_ref()
                .and_then(|filter| filter.metric.as_ref())
                .map(|filter| experiment::SelectedMetric::load(&snap, filter))
                .transpose()?
                .flatten();
            let review = comparison
                .as_ref()
                .map(|origin| {
                    let candidate_warnings = super::dependencies::warning_lines(conn, snap.id)?;
                    experiment::Comparison::between(
                        origin,
                        &reference_warnings,
                        &snap,
                        &candidate_warnings,
                    )
                })
                .transpose()?;
            let conflicts = if category_name == Some(experiment::CATEGORY) && comparison.is_none() {
                discovery.for_run(conn, &snap, 2)?
            } else {
                Vec::new()
            };
            let mut item = item(conn, snap, query.include_detail)?;
            item.metric = metric;
            item.comparison = review;
            item.experiment_conflicts = conflicts;
            items.push(item);
        }
    }
    let end = offset + items.len();
    let cursor = (end < total).then(|| format!("o{end}"));
    Ok(ListPage {
        workspace: workspace.to_owned(),
        category: category_name.map(str::to_owned),
        state: state.to_owned(),
        offset,
        experiment: query.experiment.clone(),
        items,
        total,
        cursor,
    })
}

/// The list entry of a note.
fn item(conn: &Connection, snap: super::write::Snapshot, include_detail: bool) -> Result<ListItem> {
    let detail = (include_detail && snap.category != super::document::CATEGORY)
        .then(|| detail(conn, &snap))
        .transpose()?;
    let field = |name: &str| {
        snap.fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Ok(ListItem {
        dependency_warnings: dependencies::warnings(conn, snap.id, Some(snap.revision))?,
        id: format!("note-{}", snap.id),
        status: field("status"),
        priority: field("priority"),
        external_id: snap.external_id.clone(),
        updated: super::date(snap.updated_at),
        author: snap.author.display(),
        category: snap.category,
        state: snap.state,
        title: snap.title,
        labels: snap.labels,
        metric: None,
        comparison: None,
        experiment_conflicts: Vec::new(),
        possibly_done: snap.stale_reason.clone().filter(|r| super::stale::hint(r)),
        stale: snap.stale_reason.filter(|r| !super::stale::hint(r)),
        detail,
    })
}

/// Live general notes of the workspace whose tracker id is exactly `text` (ASCII case-insensitive),
/// for search to name first. Empty unless `text` has the shape of a tracker id.
pub fn by_external_id(conn: &Connection, workspace: &str, text: &str) -> Result<Vec<ListItem>> {
    let text = text.trim();
    if !super::write::valid_external_id(text) {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = conn
        .prepare_cached(
            "SELECT id FROM notes WHERE space_slot=1 AND workspace=?1 AND external_id=?2 COLLATE NOCASE
               AND state IN ('active','unverified') ORDER BY id LIMIT 3",
        )?
        .query_map(params![workspace, text], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(snap) = snapshot(conn, id)? {
            out.push(item(conn, snap, false)?);
        }
    }
    Ok(out)
}

/// Full detail of one note: fields, links with status, revisions and supersede chain.
pub fn show(
    conn: &Connection,
    id: i64,
    labels: Option<&crate::reference::Labels>,
) -> Result<String> {
    let snap = snapshot(conn, id)?.ok_or_else(|| NoteError::not_found(id))?;
    let mut out = String::new();
    if snap.category == super::document::CATEGORY {
        super::document::show_head(conn, &snap, &mut out)?;
        explicit_links(&snap, labels, &mut out);
        history(conn, &snap, &mut out)?;
        return Ok(out);
    }
    let _ = writeln!(
        out,
        "note-{id} · {} · {} · rev {} · {}",
        snap.category, snap.state, snap.revision, snap.workspace
    );
    let _ = writeln!(out, "title: {}", snap.title);
    dependencies::write_warnings(&mut out, conn, (&snap).into())?;
    let verified = if snap.author.verified {
        "verified"
    } else {
        "unverified attribution"
    };
    let mut by = format!(
        "by {} ({}, {verified}",
        snap.author.display(),
        snap.author.kind
    );
    if let Some(client) = &snap.author.client {
        by.push_str(&format!(", client {client}"));
    }
    let _ = writeln!(
        out,
        "{by}) · created {} · updated {}",
        super::date(snap.created_at),
        super::date(snap.updated_at)
    );
    if let Some(repo) = &snap.repo {
        let _ = writeln!(out, "repo: {repo}");
    }
    if let Some(external_id) = &snap.external_id {
        let _ = writeln!(out, "external_id: {external_id}");
    }
    if let Some(reason) = &snap.unverified_reason {
        let _ = writeln!(out, "unverified: {reason}");
    }
    if let Some(reason) = &snap.stale_reason {
        if super::stale::hint(reason) {
            let _ = writeln!(
                out,
                "{reason}; check the work, then set the status or update the task to dismiss \
                 this. Nothing changes it automatically"
            );
        } else {
            let since = snap
                .stale_since
                .map(|at| format!(" since {}", super::date(at)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "STALE {reason}{since}; re-anchor with memory_note_update add_links or forget the note"
            );
        }
    }
    for (name, value) in &snap.fields {
        let _ = writeln!(out, "{name}: {}", display_field(name, value));
    }
    if !snap.labels.is_empty() {
        let _ = writeln!(out, "labels: {}", snap.labels.join(", "));
    }
    out.push_str(&super::document::backlinks_line(conn, id)?);
    let _ = writeln!(out, "\n{}\n", snap.body.trim_end());
    explicit_links(&snap, labels, &mut out);
    dependencies::write_links(&mut out, conn, (&snap).into())?;
    history(conn, &snap, &mut out)?;
    Ok(out)
}

/// Format a typed category value for display, keeping task parents as note references.
fn display_field(name: &str, value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(n) if name == "parent" => format!("note-{n}"),
        other => other.to_string(),
    }
}

/// Structured display fields from the same snapshot used for the list row.
fn detail(conn: &Connection, snap: &super::write::Snapshot) -> Result<Value> {
    let field = |key| snap.fields.get(key).map(|value| display_field(key, value));
    let fields = snap
        .fields
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "status" | "priority" | "assignee" | "parent"))
        .map(|(name, value)| json!({ "name": name, "value": display_field(name, value) }))
        .collect::<Vec<_>>();
    let anchors = snap.links.iter().map(|link| {
        json!({
            "kind": link.kind, "target": link.target, "status": link.status, "symbol": link.symbol_key,
            "excerpt": link.anchor_excerpt.as_deref().unwrap_or_default().lines().collect::<Vec<_>>(),
        })
    }).collect::<Vec<_>>();
    Ok(json!({
        "revision": snap.revision, "createdAt": super::date(snap.created_at), "updatedAt": super::date(snap.updated_at),
        "authorKind": snap.author.kind, "verified": snap.author.verified, "client": snap.author.client,
        "repo": snap.repo, "unverifiedReason": snap.unverified_reason,
        "staleReason": snap.stale_reason.as_deref().filter(|r| !super::stale::hint(r)),
        "possiblyDone": snap.stale_reason.as_deref().filter(|r| super::stale::hint(r)),
        "staleSince": snap.stale_since.map(super::date),
        "priority": field("priority"), "assignee": field("assignee"), "parent": field("parent"),
        "fields": fields, "body": snap.body, "anchors": anchors,
        "revisions": revision_labels(conn, snap.id)?,
        "supersededBy": snap.superseded_by.map(|id| format!("note-{id}")),
        "supersedes": superseded_notes(conn, snap.id, 12)?,
    }))
}

/// The `Links` block of `memory_show`: every link of a note, or a document's own `about`
/// and `see` links (its body links are summarized by the document head).
fn explicit_links(
    snap: &super::write::Snapshot,
    labels: Option<&crate::reference::Labels>,
    out: &mut String,
) {
    let document = snap.category == super::document::CATEGORY;
    let links: Vec<_> = snap
        .links
        .iter()
        .filter(|link| !(document && super::document::derived(&link.kind)))
        .collect();
    if !links.is_empty() {
        let _ = writeln!(out, "Links");
        for link in links {
            let target = match (labels, &link.repo, &link.rev, &link.path) {
                (Some(labels), Some(repo), Some(rev), Some(path))
                    if matches!(
                        link.target_type,
                        super::TargetType::Code | super::TargetType::File
                    ) =>
                {
                    labels.display(
                        &crate::reference::FileRef {
                            repo,
                            rev,
                            path,
                            lines: link.first_line.zip(link.last_line).map(|(a, b)| {
                                crate::reference::Lines {
                                    first: a as usize,
                                    last: b as usize,
                                }
                            }),
                            part: None,
                        }
                        .to_string(),
                    )
                }
                _ => link.target.clone(),
            };
            let symbol = link
                .symbol_key
                .as_deref()
                .map(|key| format!(" symbol {key}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {} {target} ({}){symbol}", link.kind, link.status);
            if let Some(excerpt) = &link.anchor_excerpt {
                for line in excerpt.lines() {
                    let _ = writeln!(out, "    | {line}");
                }
            }
        }
    }
}

/// Up to eight newest revisions formatted as date and actor labels.
fn revision_labels(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let revisions: Vec<(i64, i64, String)> = conn
        .prepare_cached(
            "SELECT revision,at,actor FROM note_revisions WHERE note_id=? ORDER BY revision DESC LIMIT 8",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(revisions
        .into_iter()
        .map(|(rev, at, actor)| format!("r{rev} {} {actor}", super::date(at)))
        .collect())
}

/// General notes replaced by this note, in ID order. A negative limit returns them all.
fn superseded_notes(conn: &Connection, id: i64, limit: i64) -> Result<Vec<String>> {
    Ok(conn
        .prepare_cached(
            "SELECT id FROM notes WHERE space_slot=1 AND superseded_by=? ORDER BY id LIMIT ?",
        )?
        .query_map(params![id, limit], |row| {
            Ok(format!("note-{}", row.get::<_, i64>(0)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// General-space revisions, supersede chain, similar notes and journal lines of `memory_show`.
fn history(conn: &Connection, snap: &super::write::Snapshot, out: &mut String) -> Result<()> {
    let id = snap.id;
    let revisions = revision_labels(conn, id)?;
    if !revisions.is_empty() {
        let _ = writeln!(out, "Revisions: {}", revisions.join(" · "));
    }
    if let Some(next) = snap.superseded_by {
        let _ = writeln!(out, "Superseded by note-{next}");
    }
    let older = superseded_notes(conn, id, -1)?;
    if !older.is_empty() {
        let _ = writeln!(out, "Supersedes {}", older.join(", "));
    }
    // Similarity rows outlive withdrawal for undo. Fill the three suggestion
    // slots from live heads only, leaving authored links and history intact.
    let similar: Vec<(i64, f64)> = conn
        .prepare_cached(
            "SELECT n.id,s.score FROM note_similar s
             JOIN notes n ON n.id=CASE WHEN s.a=?1 THEN s.b ELSE s.a END
             WHERE (s.a=?1 OR s.b=?1) AND n.space_slot=1
               AND n.state IN ('active','unverified')
             ORDER BY score DESC LIMIT 3",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !similar.is_empty() {
        let list: Vec<_> = similar
            .iter()
            .map(|(other, score)| format!("note-{other} {score:.2}"))
            .collect();
        let _ = writeln!(out, "Similar: {}", list.join(" · "));
    }
    let journal: Vec<(i64, String, i64, String)> = conn
        .prepare_cached(
            "SELECT id,op,at,batch_id FROM note_journal WHERE note_id=? ORDER BY id DESC LIMIT 4",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !journal.is_empty() {
        let list: Vec<_> = journal
            .iter()
            .map(|(entry, op, at, batch)| format!("j{entry} {op} {} {batch}", super::date(*at)))
            .collect();
        let _ = writeln!(out, "Journal: {}", list.join(" · "));
    }
    Ok(())
}

/// `id, batch, at, op, note, reason, actor kind, undone by` of one journal entry.
type JournalRow = (
    i64,
    String,
    i64,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// General-space journal entries, newest first, optionally for one batch or note.
pub fn journal(
    conn: &Connection,
    batch: Option<&str>,
    note: Option<i64>,
    limit: usize,
) -> Result<String> {
    let rows: Vec<JournalRow> = conn
        .prepare(
            "SELECT j.id,j.batch_id,j.at,j.op,j.note_id,j.reason,b.actor_kind,b.undone_by
             FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
             JOIN notes n ON n.id=j.note_id AND n.space_slot=1
             WHERE (?1 IS NULL OR j.batch_id=?1) AND (?2 IS NULL OR j.note_id=?2)
             ORDER BY j.id DESC LIMIT ?3",
        )?
        .query_map(params![batch, note, limit as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("No journal entries.\n");
    }
    for (id, batch, at, op, note, reason, actor, undone) in rows {
        let _ = write!(
            out,
            "j{id} {batch} {} {op} note-{note} by {}",
            super::date(at),
            actor.unwrap_or_default()
        );
        if let Some(reason) = reason {
            let _ = write!(out, " · {reason}");
        }
        if let Some(by) = undone {
            let _ = write!(out, " · undone by {by}");
        }
        out.push('\n');
    }
    Ok(out)
}

/// Report general-space status and non-document counts from one read snapshot.
pub fn status(conn: &Connection) -> Result<(String, Value)> {
    let consistent = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let mut groups = conn.prepare(
        "SELECT category,
                count(CASE WHEN state IN ('active','unverified') THEN 1 END),
                count(CASE WHEN state='unverified' THEN 1 END),
                min(CASE WHEN state='unverified' THEN updated_at END),
                count(CASE WHEN stale_since IS NOT NULL AND state IN ('active','unverified') THEN 1 END),
                count(CASE WHEN projected_seq<seq THEN 1 END)
         FROM notes WHERE space_slot=1 GROUP BY category ORDER BY category",
    )?;
    let rows = groups.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    let (mut live, mut unverified, mut oldest, mut stale, mut pending) = (0, 0, None, 0, 0);
    let (mut note_live, mut note_unverified, mut note_oldest, mut note_stale, mut note_pending) =
        (0, 0, None, 0, 0);
    let mut per = Vec::new();
    let mut categories = Vec::new();
    for row in rows {
        let (category, count, queued, first, flagged, dirty) = row?;
        live += count;
        unverified += queued;
        oldest = oldest.into_iter().chain(first).min();
        stale += flagged;
        pending += dirty;
        if count > 0 {
            per.push(format!("{category} {count}"));
        }
        if category != super::document::CATEGORY {
            note_live += count;
            note_unverified += queued;
            note_oldest = note_oldest.into_iter().chain(first).min();
            note_stale += flagged;
            note_pending += dirty;
            if count > 0 {
                categories.push(json!({ "name": category, "count": count }));
            }
        }
    }
    // Backlog tasks are recorded wishes, counted apart from open work.
    let (open_tasks, backlog): (i64, i64) = conn.query_row(
        "SELECT count(CASE WHEN e.status IN ('open','in_progress','blocked') THEN 1 END),
                count(CASE WHEN e.status='backlog' THEN 1 END)
         FROM note_task e JOIN notes n ON n.id=e.note_id
         WHERE n.space_slot=1 AND n.state IN ('active','unverified')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut line = format!("Notes: {live} live");
    if !per.is_empty() {
        line.push_str(&format!(" ({})", per.join(", ")));
    }
    line.push_str(&format!(" · {unverified} unverified"));
    if let Some(oldest) = oldest {
        line.push_str(&format!(" (oldest {})", super::date(oldest)));
    }
    line.push_str(&format!(" · {stale} stale · {open_tasks} open tasks"));
    if backlog > 0 {
        line.push_str(&format!(" · {backlog} backlog tasks"));
    }
    if pending > 0 {
        line.push_str(&format!(" · {pending} pending projection"));
    }
    let summary = json!({
        "live": note_live, "unverified": note_unverified, "oldest": note_oldest.map(super::date),
        "stale": note_stale, "pending": note_pending, "openTasks": open_tasks,
        "backlogTasks": backlog, "categories": categories,
    });
    Ok((line, summary))
}

/// One dirty live note matched by the fresh lane.
#[derive(Debug, Clone)]
pub struct FreshNote {
    /// `note-N`.
    pub reference: String,
    /// Chunk title as the projection would store it.
    pub title: String,
    /// Chunk body as the projection would store it.
    pub body: String,
    /// Ranking metadata.
    pub meta: NoteMeta,
    /// Zero-based rank among matched dirty notes.
    pub rank: usize,
}

/// Read-your-writes overlay for search: dirty notes hide their stale projection, and dirty
/// live notes matching the query are fused in lexically.
#[derive(Debug, Clone, Default)]
pub struct Fresh {
    /// General refs whose projected rows are outdated.
    pub hidden: BTreeSet<String>,
    /// Matching dirty live notes.
    pub hits: Vec<FreshNote>,
}

/// Read hidden refs, lexical matches and their contents from one snapshot.
/// A concurrent projection mark must not hide a note without its replacement.
pub fn fresh(conn: &Connection, expression: &str) -> Result<Fresh> {
    let consistent = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = consistent.as_deref().unwrap_or(conn);
    let mut out = Fresh::default();
    let dirty: Vec<i64> = conn
        .prepare_cached(
            "SELECT id FROM notes WHERE space_slot=1 AND projected_seq<seq ORDER BY id LIMIT 200",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if dirty.is_empty() {
        return Ok(out);
    }
    out.hidden = dirty.iter().map(|id| format!("note-{id}")).collect();
    if expression.is_empty() {
        return Ok(out);
    }
    let matched: Vec<(i64, i64)> = conn
        .prepare_cached(
            "SELECT n.id,n.seq FROM notes_fts f JOIN notes n ON n.id=f.rowid
             WHERE n.space_slot=1 AND notes_fts MATCH ? AND n.projected_seq<n.seq AND n.state IN ('active','unverified')
             ORDER BY bm25(notes_fts),n.id LIMIT 8",
        )?
        .query_map([expression], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (rank, (id, seq)) in matched.into_iter().enumerate() {
        if let Some(snap) = snapshot(conn, id)? {
            let note = render(&snap, seq);
            out.hits.push(FreshNote {
                reference: note.reference(),
                title: note.chunk_title(),
                body: note.body.clone(),
                meta: note.meta,
                rank,
            });
        }
    }
    Ok(out)
}

/// Check a projected reference against General before ranking, recommending
/// or packing it. Sections share their note's lifecycle. Search and navigation
/// allow unverified notes, while the footer needs an active note. Without a
/// readable store, keep unrelated evidence and omit note recommendations.
pub fn recommendable(
    notes: Option<&Connection>,
    reference: &str,
    include_unverified: bool,
) -> Result<bool> {
    let base = reference
        .split_once('#')
        .map_or(reference, |(base, _)| base);
    let Some(id) = super::parse_ref(base).filter(|_| base.starts_with("note-")) else {
        return Ok(true);
    };
    let Some(notes) = notes else {
        return Ok(false);
    };
    Ok(notes
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE id=?1 AND space_slot=1
                       AND (state='active' OR (?2 AND state='unverified')))",
        )?
        .query_row(params![id, include_unverified], |row| row.get(0))?)
}

/// The store-wide mutation sequence invalidates cached pages, including on
/// dependency changes that leave note revisions untouched.
pub fn stamp(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row("SELECT value FROM note_counter WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(0))
}

/// Whether a general note with this ID exists, in any state.
pub fn exists(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM notes WHERE id=? AND space_slot=1)",
        [id],
        |r| r.get(0),
    )?)
}

/// Similarity is an automatic suggestion. The author's link to the same
/// note and its history remain readable through withdrawal and undo.
#[test]
fn similar_fills_live_slots_through_withdrawal_and_undo() -> Result<()> {
    use crate::notes::{self, Author, Limits, project, spaces_v1, write};

    let dir = tempfile::tempdir()?;
    let mut index = crate::store::writable(&dir.path().join("index.sqlite"))?;
    let mut db = notes::open_writable(&dir.path().join("notes.sqlite"))?;
    let ctx = write::Context {
        redactor: &crate::redact::Redactor::with_key(None)?,
        limits: &Limits::default(),
        index: None,
        now: notes::now_ms(),
        workspace: "demo",
        batch: None,
    };
    let author = Author::cli(123);
    let tx = write::begin(&mut db)?;
    for title in ["Boundary", "North", "South", "West", "Boundary check"] {
        let mut draft = write::Draft {
            category: "fact".into(),
            title: title.into(),
            body: "Each refresh holds one immediate write transaction across the entire build including embedding and indexing.".into(),
            ..Default::default()
        };
        if title == "Boundary check" {
            draft.links.push(write::LinkInput {
                kind: "see".into(),
                target: "note-1".into(),
            });
        }
        write::add(&tx, &ctx, &author, &draft)?;
    }
    tx.commit()?;
    project::fast_path(&mut index, &db, None)?;
    let check = |db: &Connection, live| -> Result<()> {
        let shown = show(db, 5, None)?;
        assert!(shown.contains("see note-1"), "{shown}");
        let similar = shown
            .lines()
            .find(|line| line.starts_with("Similar:"))
            .unwrap_or("");
        assert_eq!(similar.matches("note-").count(), 3, "{shown}");
        assert_eq!(similar.contains("note-1 "), live, "{shown}");
        Ok(())
    };
    check(&db, true)?;
    let caps = json!(spaces_v1::execute(
        &mut db,
        &ctx,
        &author,
        "memory_v1_capabilities",
        json!({"workspace":"demo"})
    ));
    let withdrawal = spaces_v1::execute(
        &mut db,
        &ctx,
        &author,
        "memory_v1_note_withdraw",
        json!({"workspace":"demo","store_id":caps["data"]["store_id"],
            "space_id":caps["data"]["general_space_id"],"note_id":"note-1","expect_revision":1,
            "idempotency_key":"00000000-0000-4000-8000-000000000001"}),
    );
    assert!(withdrawal.ok(), "{withdrawal:?}");
    check(&db, false)?;
    project::fast_path(&mut index, &db, None)?;
    check(&db, false)?;
    assert!(show(&db, 1, None)?.contains("withdraw"));
    let tx = write::begin(&mut db)?;
    let batch = tx.query_row(
        "SELECT batch_id FROM note_journal WHERE op='withdraw'",
        [],
        |r| r.get(0),
    )?;
    let undo = write::undo(&tx, &author, &write::UndoTarget::Batch(batch), ctx.now)?;
    assert_eq!(undo.restored, [1]);
    tx.commit()?;
    check(&db, true)
}

/// A projection committed during dirty-ID selection must not remove the
/// replacement hit until the next search can see the projected note.
#[test]
fn fresh_keeps_the_dirty_snapshot_through_projection() -> Result<()> {
    use crate::notes::{self, Author, Limits, project, write};
    use anyhow::Context as _;
    use rusqlite::functions::FunctionFlags;
    use std::cell::Cell;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    let mut writer = notes::open_writable(&path)?;
    let tx = write::begin(&mut writer)?;
    let note = write::add(
        &tx,
        &write::Context {
            redactor: &crate::redact::Redactor::with_key(None)?,
            limits: &Limits::default(),
            index: None,
            now: notes::now_ms(),
            workspace: "demo",
            batch: None,
        },
        &Author::cli(123),
        &write::Draft {
            category: "fact".into(),
            title: "Importer".into(),
            body: "Wombat rollout".into(),
            ..Default::default()
        },
    )?;
    tx.commit()?;
    let reader = notes::open_readable(&path)?.context("missing notes store")?;
    // The dirty query pins its WAL snapshot before reading the row. Have a
    // separate writer mark that row before the next query starts.
    let writer = Cell::new(Some(writer));
    reader.create_scalar_function(
        "finish_projection",
        2,
        FunctionFlags::SQLITE_UTF8,
        move |row| {
            if let Some(writer) = writer.take() {
                project::mark(&writer, &[(row.get(0)?, row.get(1)?)])
                    .map_err(|error| rusqlite::Error::UserFunctionError(error.into()))?;
            }
            Ok(true)
        },
    )?;
    reader.execute_batch(
        "CREATE TEMP VIEW notes AS SELECT * FROM main.notes WHERE finish_projection(id,seq)",
    )?;
    let overlay = fresh(&reader, "wombat")?;
    let reference = format!("note-{}", note.id);
    assert!(overlay.hidden.contains(&reference));
    assert_eq!(overlay.hits.len(), 1);
    assert_eq!(overlay.hits[0].reference, reference);

    let tx = reader.unchecked_transaction()?;
    let after = fresh(&tx, "wombat")?;
    assert!(after.hidden.is_empty() && after.hits.is_empty());
    tx.commit()?;
    Ok(())
}
