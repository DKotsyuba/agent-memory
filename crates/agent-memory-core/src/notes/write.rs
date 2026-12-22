//! Journaled note mutations: add, update, supersede, forget and undo.
//!
//! Each public mutation runs inside the caller's `IMMEDIATE` transaction on `notes.sqlite`,
//! writes one batch and its journal rows in that same transaction, and never stores
//! unredacted text.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    Author, Category, FieldKind, Limits, NoteError, State, TargetType, category, category_names,
    document, experiment, normalized, terms,
};
use crate::{
    redact::{Redactor, safe_identifier},
    reference::{FileRef, Labels, valid_oid, valid_repo},
};

const PLACEHOLDER: &str = "[REDACTED]";
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

/// Inputs shared by every mutation.
pub struct Context<'a> {
    /// Credential filter applied to every stored text.
    pub redactor: &'a Redactor,
    /// The served main index, used to resolve link targets; `None` before the first build.
    pub index: Option<&'a Connection>,
    /// Size limits and quotas.
    pub limits: &'a Limits,
    /// Current time in unix milliseconds (injected for tests).
    pub now: i64,
    /// Workspace name recorded on each note.
    pub workspace: &'a str,
    /// An open vacuum or review batch the mutation joins; `None` starts a `write` batch.
    pub batch: Option<&'a str>,
}

/// One requested link: `{kind, target}` with a memory ref as target.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LinkInput {
    /// Link kind from the category's vocabulary.
    pub kind: String,
    /// Memory ref of the target.
    pub target: String,
}

/// A new note as submitted by an author.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Draft {
    /// Category name.
    pub category: String,
    /// One-line claim.
    pub title: String,
    /// Atomic body text.
    pub body: String,
    /// Free-form labels.
    pub labels: Vec<String>,
    /// Links to code, commits, records or notes.
    pub links: Vec<LinkInput>,
    /// Category-specific fields.
    pub fields: Map<String, Value>,
    /// `active` (default) or `unverified`.
    pub state: Option<String>,
    /// Workspace member the note is about.
    pub repo: Option<String>,
    /// Model reported by the author, overriding the identity hint.
    pub model: Option<String>,
    /// Tracker id such as `AB-225` or `!386`; unique among the workspace's live notes.
    pub external_id: Option<String>,
}

/// A refinement of an existing note.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Change {
    /// New title.
    pub title: Option<String>,
    /// New body.
    pub body: Option<String>,
    /// A paragraph to append to the body, separated by a blank line. Rejected with `body`.
    pub append: Option<String>,
    /// Replace all labels.
    pub labels: Option<Vec<String>>,
    /// Add labels.
    pub add_labels: Vec<String>,
    /// Replace all links.
    pub links: Option<Vec<LinkInput>>,
    /// Add links. A new code, file or symbol anchor replaces a `stale`, `gone` or `moved`
    /// link of the same kind on the same file or symbol (re-anchoring), and an identical
    /// target is fingerprinted again.
    pub add_links: Vec<LinkInput>,
    /// Remove links by target ref (any kind).
    pub remove_links: Vec<String>,
    /// Set fields; `null` clears a field.
    pub fields: Option<Map<String, Value>>,
    /// Move the note to another category.
    pub category: Option<String>,
    /// `active` or `unverified`.
    pub state: Option<String>,
    /// Why the note changed (stored as the unverified reason when moving to unverified).
    pub reason: Option<String>,
    /// Optimistic concurrency: the revision the author last read.
    pub expect_revision: Option<i64>,
    /// Set the tracker id; an empty string clears it.
    pub external_id: Option<String>,
    /// Document section slug: `body` replaces that section's text, `append` adds to its end.
    pub section: Option<String>,
}

/// One stored link with its anchor fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRow {
    /// Link kind.
    pub kind: String,
    /// Target family.
    pub target_type: TargetType,
    /// Normalized target ref.
    pub target: String,
    /// Anchor repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Anchor revision (full object id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Anchor path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// First anchored line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_line: Option<i64>,
    /// Last anchored line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_line: Option<i64>,
    /// Innermost enclosing or named declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_key: Option<String>,
    /// Hex sha256 of the whitespace-normalized anchored text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_digest: Option<String>,
    /// Up to five redacted anchored lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_excerpt: Option<String>,
    /// `false` when the anchor exists only in an unmerged worktree.
    pub anchor_base: bool,
    /// `fresh`, `moved`, `stale` or `gone`.
    pub status: String,
    /// Document links: the `mem:` target as written in the body (`mentions`), or the link
    /// text of a web link (`source`). Store v4; absent in older journal snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl LinkRow {
    /// A fresh unanchored link.
    pub fn new(kind: &str, target_type: TargetType, target: String) -> Self {
        Self {
            kind: kind.to_owned(),
            target_type,
            target,
            repo: None,
            rev: None,
            path: None,
            first_line: None,
            last_line: None,
            symbol_key: None,
            anchor_digest: None,
            anchor_excerpt: None,
            anchor_base: true,
            status: "fresh".into(),
            label: None,
        }
    }
}

/// Complete state of one note, as journaled before and after each mutation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Note id.
    pub id: i64,
    /// Category name.
    pub category: String,
    /// Lifecycle state.
    pub state: String,
    /// Withdrawn recommendations are hidden like forgotten notes but retain
    /// storage and tracker reservations until explicit disposal.
    #[serde(default)]
    pub withdrawn: bool,
    /// Redacted title.
    pub title: String,
    /// Redacted body.
    pub body: String,
    /// Member repository.
    pub repo: Option<String>,
    /// Tracker id such as `AB-225` (store v3; absent in older journal snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Claim revision.
    pub revision: i64,
    /// Replacement note.
    pub superseded_by: Option<i64>,
    /// Creation time (unix ms).
    pub created_at: i64,
    /// Last change time (unix ms).
    pub updated_at: i64,
    /// Original author.
    pub author: Author,
    /// Recorded workspace.
    pub workspace: String,
    /// Owner confirmation time.
    pub confirmed_at: Option<i64>,
    /// Owner confirmation actor.
    pub confirmed_by: Option<String>,
    /// Staleness flag time (phase 2).
    pub stale_since: Option<i64>,
    /// First staleness reason (phase 2).
    pub stale_reason: Option<String>,
    /// Why the note is unverified.
    pub unverified_reason: Option<String>,
    /// Category fields.
    pub fields: Map<String, Value>,
    /// Sorted labels.
    pub labels: Vec<String>,
    /// Links in input order.
    pub links: Vec<LinkRow>,
}

impl Snapshot {
    /// Parsed lifecycle state.
    pub fn state(&self) -> State {
        State::parse(&self.state).unwrap_or(State::Forgotten)
    }
}

/// A near-duplicate candidate.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Similar {
    /// Candidate id.
    pub id: i64,
    /// Candidate title.
    pub title: String,
    /// Term overlap (Dice coefficient).
    pub score: f64,
}

/// Quota usage reported to non-exempt authors.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Quota {
    /// Adds in the current hour including this one.
    pub used: u32,
    /// Hourly add limit.
    pub limit: u32,
}

/// Result of a mutation; the front end renders its text and passes this as structured data.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// `added`, `duplicate`, `updated`, `unchanged`, `superseded` or `forgotten`.
    pub action: &'static str,
    /// Affected (or, for supersede, new) note.
    pub id: i64,
    /// Category.
    pub category: String,
    /// Current state.
    pub state: String,
    /// Current revision.
    pub revision: i64,
    /// Title.
    pub title: String,
    /// The note replaced by a supersede.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced: Option<i64>,
    /// Notes merged into this one (now superseded by it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<i64>,
    /// Journal batch of this mutation; empty when nothing was written.
    pub batch: String,
    /// Number of redacted spans in the submitted text.
    pub redacted: usize,
    /// Links after the mutation.
    pub links: Vec<LinkRow>,
    /// Labels after the mutation.
    pub labels: Vec<String>,
    /// Near-duplicate candidates (the note was still written).
    pub similar: Vec<Similar>,
    /// Hourly add quota usage, absent for exempt authors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
    /// Capacity warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Workspace name for display.
    #[serde(skip)]
    pub workspace: String,
}

/// What an undo did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UndoReport {
    /// The new `undo` batch.
    pub batch: String,
    /// Notes restored to their earlier snapshot.
    pub restored: Vec<i64>,
    /// Entries skipped because the note changed later, with the reason.
    pub conflicts: Vec<String>,
}

/// Target of an undo.
#[derive(Debug, Clone)]
pub enum UndoTarget {
    /// Every entry of a batch, newest first.
    Batch(String),
    /// One journal entry.
    Journal(i64),
}

struct Prepared {
    category: &'static Category,
    title: String,
    body: String,
    labels: Vec<String>,
    links: Vec<LinkRow>,
    fields: Map<String, Value>,
    state: State,
    repo: Option<String>,
    external_id: Option<String>,
    redacted: usize,
}

/// Longest accepted tracker id in bytes.
pub const EXTERNAL_ID_MAX_BYTES: usize = 64;

/// Validate a tracker id: 1-64 bytes without whitespace or control characters that holds no
/// credential. Blank input means no id.
pub(crate) fn clean_external_id(ctx: &Context<'_>, text: &str) -> Result<Option<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if !valid_external_id(text) || !safe_identifier(ctx.redactor, text) {
        return Err(NoteError::invalid(
            "external_id",
            format!(
                "a tracker id such as AB-225 or !386: 1-{EXTERNAL_ID_MAX_BYTES} bytes without spaces"
            ),
        )
        .into());
    }
    Ok(Some(text.to_owned()))
}

/// Whether text has the shape of a tracker id (no credential check).
pub fn valid_external_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= EXTERNAL_ID_MAX_BYTES
        && !text.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

/// Find the live or withdrawn holder of a workspace tracker ID, excluding `except`.
pub(crate) fn external_owner(
    tx: &Connection,
    workspace: &str,
    external_id: &str,
    except: Option<i64>,
) -> Result<Option<(i64, String)>> {
    Ok(tx
        .query_row(
            "SELECT id,title FROM notes WHERE workspace=?1 AND external_id=?2 COLLATE NOCASE
               AND (state IN ('active','unverified') OR withdrawn=1) AND id<>?3 ORDER BY id LIMIT 1",
            params![workspace, external_id, except.unwrap_or(0)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Tracker IDs stay project-wide. Only disclose live holders in the selected space.
pub(crate) fn check_external(
    tx: &Connection,
    ctx: &Context<'_>,
    external_id: Option<&str>,
    except: Option<i64>,
    slot: i64,
) -> Result<()> {
    let Some(external_id) = external_id else {
        return Ok(());
    };
    if let Some((id, title)) = external_owner(tx, ctx.workspace, external_id, except)? {
        let visible: bool = tx.query_row(
            "SELECT space_slot=? AND withdrawn=0 FROM notes WHERE id=?",
            [slot, id],
            |r| r.get(0),
        )?;
        if !visible {
            return Err(NoteError::new(
                "note_conflict",
                Some("external_id"),
                "external_id_conflict",
            )
            .into());
        }
        return Err(NoteError::new(
            "note_conflict",
            Some("external_id"),
            format!(
                "live note-{id} already has this external_id ({}); update note-{id} or supersede it instead of adding another note",
                crate::chunk::prefix(&title, 80)
            ),
        )
        .into());
    }
    Ok(())
}

pub(crate) fn redact(ctx: &Context<'_>, text: &str, count: &mut usize) -> String {
    let out = ctx.redactor.text(text);
    *count += out
        .matches(PLACEHOLDER)
        .count()
        .saturating_sub(text.matches(PLACEHOLDER).count());
    out
}

pub(crate) fn clean_title(ctx: &Context<'_>, title: &str, count: &mut usize) -> Result<String> {
    let title = redact(
        ctx,
        &title.split_whitespace().collect::<Vec<_>>().join(" "),
        count,
    );
    if title.is_empty() {
        return Err(NoteError::invalid("title", "must not be empty").into());
    }
    if title.chars().count() > ctx.limits.title_max_chars {
        return Err(NoteError::too_large(
            "title",
            format!("at most {} characters", ctx.limits.title_max_chars),
        )
        .into());
    }
    Ok(title)
}

pub(crate) fn clean_body(
    ctx: &Context<'_>,
    category: &str,
    body: &str,
    count: &mut usize,
) -> Result<String> {
    let body = redact(ctx, body.trim(), count);
    if body.is_empty() {
        return Err(NoteError::invalid("body", "must not be empty").into());
    }
    let max = ctx.limits.body_max_for(category);
    if body.len() > max {
        let size = body.len();
        let over = size - max;
        let reason = if category == document::CATEGORY {
            format!(
                "the body would be {size} bytes, {over} over: at most {max} bytes per document; split it into linked documents"
            )
        } else if category == "task" {
            format!(
                "the body would be {size} bytes, {over} over: at most {max} bytes per task; keep results in their own notes or a document and link them"
            )
        } else {
            format!(
                "the body would be {size} bytes, {over} over: at most {max} bytes; notes are atomic, longer material belongs in a document (category document)"
            )
        };
        return Err(NoteError::too_large("body", reason).into());
    }
    let secret = body.matches(PLACEHOLDER).count() * PLACEHOLDER.len();
    if secret * 2 > body.len() {
        return Err(NoteError::invalid("body", "mostly secret material").into());
    }
    Ok(body)
}

pub(crate) fn clean_labels(ctx: &Context<'_>, labels: &[String]) -> Result<Vec<String>> {
    let mut out = BTreeSet::new();
    for label in labels {
        let label = label.trim().to_ascii_lowercase();
        let valid = (1..=32).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._/-".contains(&b))
            && safe_identifier(ctx.redactor, &label);
        if !valid {
            return Err(NoteError::invalid(
                "labels",
                "each label is 1-32 characters of [a-z0-9._/-]",
            )
            .into());
        }
        out.insert(label);
    }
    if out.len() > ctx.limits.max_labels {
        return Err(NoteError::too_large(
            "labels",
            format!("at most {} labels", ctx.limits.max_labels),
        )
        .into());
    }
    Ok(out.into_iter().collect())
}

pub(crate) fn parse_state(value: Option<&str>, default: State) -> Result<State> {
    match value.map(str::trim) {
        None | Some("") => Ok(default),
        Some("active") => Ok(State::Active),
        Some("unverified") => Ok(State::Unverified),
        Some(_) => Err(NoteError::invalid("state", "use active or unverified").into()),
    }
}

/// Validate fields, restricting parent references to the note's own space.
pub(crate) fn clean_fields(
    ctx: &Context<'_>,
    tx: &Connection,
    category: &Category,
    (base, input): (Map<String, Value>, Option<&Map<String, Value>>),
    defaults: bool,
    (own_id, slot): (Option<i64>, i64),
    count: &mut usize,
) -> Result<Map<String, Value>> {
    let mut fields: Map<String, Value> = base
        .into_iter()
        .filter(|(name, _)| category.field(name).is_some())
        .collect();
    for (name, value) in input.into_iter().flatten() {
        let key = format!("fields.{name}");
        let Some(spec) = category.field(name) else {
            let allowed: Vec<_> = category.fields.iter().map(|f| f.name).collect();
            return Err(NoteError::invalid(
                &key,
                format!(
                    "unknown field for {}; allowed: {}",
                    category.name,
                    allowed.join(", ")
                ),
            )
            .into());
        };
        if value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty()) {
            fields.remove(name);
            continue;
        }
        let stored = match spec.kind {
            FieldKind::Text => {
                let text = value
                    .as_str()
                    .ok_or_else(|| NoteError::invalid(&key, "expected a string"))?;
                let text = redact(ctx, text.trim(), count);
                if text.len() > ctx.limits.field_max_bytes {
                    return Err(NoteError::too_large(
                        &key,
                        format!("at most {} bytes", ctx.limits.field_max_bytes),
                    )
                    .into());
                }
                if let Some(max) = spec.max_chars
                    && text.chars().count() > max
                {
                    return Err(
                        NoteError::too_large(&key, format!("at most {max} characters")).into(),
                    );
                }
                Value::String(text)
            }
            FieldKind::Object => experiment::clean_object(ctx, name, value, count)?,
            FieldKind::Choice(values) => {
                let text = value
                    .as_str()
                    .map(|text| text.trim().to_ascii_lowercase())
                    .filter(|text| values.contains(&text.as_str()))
                    .ok_or_else(|| {
                        NoteError::invalid(&key, format!("use one of {}", values.join(", ")))
                    })?;
                Value::String(text)
            }
            FieldKind::NoteRef(wanted) => {
                let id = value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(super::parse_ref))
                    .ok_or_else(|| {
                        NoteError::invalid(
                            &key,
                            format!("expected note-N of an existing {wanted} note"),
                        )
                    })?;
                let found: Option<String> = tx
                    .query_row(
                        "SELECT category FROM notes WHERE id=? AND space_slot=?",
                        [id, slot],
                        |row| row.get(0),
                    )
                    .optional()?;
                if found.as_deref() != Some(wanted) {
                    return Err(NoteError::invalid(
                        &key,
                        format!("must name an existing {wanted} note"),
                    )
                    .into());
                }
                if let Some(own) = own_id {
                    // Refuse self-references and cycles along the parent chain.
                    let mut cursor = Some(id);
                    for _ in 0..64 {
                        let Some(at) = cursor else { break };
                        if at == own {
                            return Err(NoteError::invalid(&key, "would create a cycle").into());
                        }
                        cursor = tx
                            .query_row(
                                &format!(
                                    "SELECT \"{}\" FROM {} WHERE note_id=?",
                                    spec.name,
                                    category.table()
                                ),
                                [at],
                                |row| row.get::<_, Option<i64>>(0),
                            )
                            .optional()?
                            .flatten();
                    }
                }
                Value::from(id)
            }
        };
        fields.insert(name.clone(), stored);
    }
    if defaults {
        for spec in category.fields {
            if let Some(default) = spec.default {
                fields
                    .entry(spec.name)
                    .or_insert_with(|| Value::String(default.into()));
            }
        }
    }
    if let Some(spec) = category
        .fields
        .iter()
        .find(|spec| spec.required && !fields.contains_key(spec.name))
    {
        let reason = match spec.kind {
            FieldKind::Choice(values) => format!(
                "required for {}: one of {}",
                category.name,
                values.join(", ")
            ),
            _ => format!("required for {}", category.name),
        };
        return Err(NoteError::invalid(&format!("fields.{}", spec.name), reason).into());
    }
    Ok(fields)
}

/// Collapse whitespace per line before fingerprinting anchored text.
pub(crate) fn anchor_digest(lines: &[&str]) -> String {
    let text = lines
        .iter()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn excerpt(ctx: &Context<'_>, lines: &[&str]) -> String {
    let mut ignored = 0;
    lines
        .iter()
        .take(5)
        .map(|line| crate::chunk::prefix(line, 160).to_owned())
        .map(|line| redact(ctx, &line, &mut ignored))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Resolve one link against the served snapshot and capture its anchor fingerprint.
fn resolve_link(
    ctx: &Context<'_>,
    tx: &Connection,
    category: &Category,
    input: &LinkInput,
) -> Result<LinkRow> {
    let kind = input.kind.trim();
    let Some(allowed) = category.link(kind) else {
        let kinds: Vec<_> = category.links.iter().map(|(k, _)| *k).collect();
        let derived = if category.name == document::CATEGORY && document::derived(kind) {
            "; mentions and source links come from mem: and http(s) links in the body"
        } else {
            ""
        };
        return Err(NoteError::invalid(
            "links",
            format!(
                "link kind is not allowed for {}; allowed: {}{derived}",
                category.name,
                kinds.join(", ")
            ),
        )
        .into());
    };
    let mut row = resolve_target(ctx, tx, &input.target)?;
    row.kind = kind.to_owned();
    if !allowed.contains(&row.target_type) {
        let names: Vec<_> = allowed.iter().map(|t| t.as_str()).collect();
        return Err(NoteError::invalid(
            "links",
            format!(
                "{} links accept {} targets, not {}",
                row.kind,
                names.join("/"),
                row.target_type.as_str()
            ),
        )
        .into());
    }
    Ok(row)
}

/// Resolve a legacy ref against General or the served snapshot. Capture code,
/// file and symbol anchor fingerprints without assigning a link kind.
pub(crate) fn resolve_target(ctx: &Context<'_>, tx: &Connection, target: &str) -> Result<LinkRow> {
    let kind = "";
    let target = crate::reference::normalize_copy(target.trim()).into_owned();
    const TARGETS: &str = "repo@rev:path:A-B, repo@rev:path, symbol:<key>, repo@<sha>, repo:<glob>, ag-…, pool-… or note-N";
    if target.is_empty() || target.len() > 1024 || !safe_identifier(ctx.redactor, &target) {
        return Err(NoteError::invalid(
            "links",
            format!("a link target is 1-1024 bytes and holds no credential; use {TARGETS}"),
        )
        .into());
    }
    let mut row = LinkRow::new(kind, TargetType::Note, target.clone());
    let index = || {
        ctx.index.ok_or_else(|| {
            NoteError::unresolved("the workspace index is not built yet; links cannot resolve")
        })
    };
    if let Some(id) = super::parse_ref(&target).filter(|_| target.starts_with("note-")) {
        row.target_type = TargetType::Note;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE id=? AND space_slot=1)",
            [id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(NoteError::unresolved(format!("note-{id} does not exist")).into());
        }
        row.target = format!("note-{id}");
    } else if target.starts_with("ag-") || target.starts_with("pool-") {
        let source = crate::archive::RecordSource::from_reference(&target);
        row.target_type = if source == crate::archive::RecordSource::Pool {
            TargetType::Pool
        } else {
            TargetType::Report
        };
        let id = target.split_once('#').map_or(target.as_str(), |(id, _)| id);
        if !crate::archive::valid_id(id) || crate::archive::get(index()?, source, id)?.is_none() {
            return Err(NoteError::unresolved("report or pool record is not archived").into());
        }
        row.target = id.to_owned();
    } else if let Some(key) = target.strip_prefix("symbol:") {
        row.target_type = TargetType::Symbol;
        let found = index()?
            .query_row(
                "SELECT n.repo,n.rev,n.path,min(s.first_line),max(s.last_line) FROM nodes n
                 LEFT JOIN spans s ON s.node_id=n.id WHERE n.symbol_key=? GROUP BY n.id ORDER BY n.id LIMIT 1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| NoteError::unresolved("symbol is not indexed"))?;
        let (repo, rev, path, first, last) = found;
        row.symbol_key = Some(key.to_owned());
        if let (Some(repo), Some(rev), Some(path), Some(first), Some(last)) =
            (&repo, &rev, &path, first, last)
        {
            let file = FileRef {
                repo,
                rev,
                path,
                lines: None,
                part: None,
            };
            if let Some(body) = crate::store::snapshot_source(index()?, &file, ctx.redactor)? {
                let lines: Vec<_> = body
                    .lines()
                    .skip(first as usize - 1)
                    .take((last - first + 1) as usize)
                    .collect();
                row.anchor_digest = Some(anchor_digest(&lines));
                row.anchor_excerpt = Some(excerpt(ctx, &lines));
            }
            let labels = Labels::from_snapshot(index()?)?;
            row.anchor_base = labels.is_primary(repo, rev);
        }
        (row.repo, row.rev, row.path, row.first_line, row.last_line) =
            (repo, rev, path, first, last);
    } else if target.contains('@') {
        let conn = index()?;
        let labels = Labels::from_snapshot(conn)?;
        let pinned = labels.pin(&target);
        if let Ok(file) = FileRef::parse(&pinned) {
            row.target_type = if file.lines.is_some() {
                TargetType::Code
            } else {
                TargetType::File
            };
            let body = (file.rev.len() >= 40)
                .then(|| crate::store::snapshot_source(conn, &file, ctx.redactor))
                .transpose()?
                .flatten()
                .ok_or_else(|| {
                    NoteError::unresolved(
                        "file is not in the served snapshot; copy a ref from memory_search",
                    )
                })?;
            let all: Vec<&str> = body.lines().collect();
            let (first, last) = match file.lines {
                Some(lines) => (lines.first, lines.last),
                None => (1, all.len().max(1)),
            };
            if first == 0 || last > all.len().max(1) || first > last {
                return Err(NoteError::unresolved("line range is outside the file").into());
            }
            let anchored = &all[(first - 1).min(all.len())..last.min(all.len())];
            row.anchor_digest = Some(anchor_digest(anchored));
            if file.lines.is_some() {
                row.anchor_excerpt = Some(excerpt(ctx, anchored));
                row.first_line = Some(first as i64);
                row.last_line = Some(last as i64);
                row.symbol_key = conn
                    .query_row(
                        "SELECT n.symbol_key FROM nodes n JOIN spans s ON s.node_id=n.id
                         WHERE n.repo=? AND n.rev=? AND n.path=? AND n.symbol_key IS NOT NULL
                           AND s.first_line<=? AND s.last_line>=?
                         ORDER BY s.last_line-s.first_line, n.id LIMIT 1",
                        params![file.repo, file.rev, file.path, first as i64, last as i64],
                        |r| r.get(0),
                    )
                    .optional()?;
            }
            row.anchor_base = labels.is_primary(file.repo, file.rev);
            row.repo = Some(file.repo.to_owned());
            row.rev = Some(file.rev.to_owned());
            row.path = Some(file.path.to_owned());
            row.target = labels.canonical(&pinned);
        } else {
            let (repo, sha) = target.split_once('@').unwrap_or_default();
            let sha = sha.split_once('#').map_or(sha, |(sha, _)| sha);
            if !valid_repo(repo) || !valid_oid(sha, 7) {
                return Err(NoteError::invalid(
                    "links",
                    format!("unrecognized commit target; a commit link is repo@<sha>; other targets: {TARGETS}"),
                )
                .into());
            }
            row.target_type = TargetType::Commit;
            let lower = format!("{repo}@{}", sha.to_ascii_lowercase());
            let found: Vec<String> = conn
                .prepare_cached(
                    "SELECT ref FROM nodes WHERE kind='commit' AND ref>=? AND ref<? ORDER BY ref LIMIT 2",
                )?
                .query_map(params![lower, format!("{lower}g")], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            match found.as_slice() {
                [one] => row.target = one.clone(),
                [] => return Err(NoteError::unresolved("commit is not indexed").into()),
                _ => return Err(NoteError::unresolved("abbreviated commit is ambiguous").into()),
            }
            row.repo = Some(repo.to_owned());
        }
    } else if let Some((repo, glob)) = target.split_once(':') {
        row.target_type = TargetType::PathGlob;
        let valid = valid_repo(repo)
            && !glob.is_empty()
            && glob.len() <= 256
            && !glob.chars().any(char::is_control)
            && globset::Glob::new(glob).is_ok();
        if !valid {
            return Err(NoteError::invalid("links", "path globs use repo:<glob>").into());
        }
        row.repo = Some(repo.to_owned());
        row.path = Some(glob.to_owned());
    } else {
        return Err(NoteError::invalid(
            "links",
            format!("unrecognized link target; use {TARGETS}"),
        )
        .into());
    }
    Ok(row)
}

/// Whether a newly resolved link takes the place of a stored one: the same target, or a
/// broken or moved anchor of the same kind on the same file or symbol.
pub(crate) fn reanchors(known: &LinkRow, link: &LinkRow) -> bool {
    if known.kind != link.kind {
        return false;
    }
    if known.target == link.target {
        return true;
    }
    let anchors = |row: &LinkRow| {
        matches!(
            row.target_type,
            TargetType::Code | TargetType::File | TargetType::Symbol
        )
    };
    anchors(known)
        && anchors(link)
        && known.status != "fresh"
        && match (&known.symbol_key, &link.symbol_key) {
            (Some(a), Some(b)) if known.target_type == TargetType::Symbol => a == b,
            _ => known.repo == link.repo && known.path == link.path,
        }
}

pub(crate) fn resolve_links(
    ctx: &Context<'_>,
    tx: &Connection,
    category: &Category,
    links: &[LinkInput],
) -> Result<Vec<LinkRow>> {
    let mut out: Vec<LinkRow> = Vec::new();
    for link in links {
        let row = resolve_link(ctx, tx, category, link)?;
        if !out
            .iter()
            .any(|known| known.kind == row.kind && known.target == row.target)
        {
            out.push(row);
        }
    }
    if out.len() > ctx.limits.max_links {
        return Err(NoteError::too_large(
            "links",
            format!("at most {} links", ctx.limits.max_links),
        )
        .into());
    }
    Ok(out)
}

pub(crate) fn lookup_category(name: &str) -> Result<&'static Category> {
    category(name.trim()).ok_or_else(|| {
        NoteError::invalid("category", format!("use one of {}", category_names())).into()
    })
}

/// Validate and redact a draft in its destination. Versioned callers supplied frozen defaults.
fn prepare(
    ctx: &Context<'_>,
    tx: &Connection,
    draft: &Draft,
    registry_defaults: bool,
    slot: i64,
) -> Result<Prepared> {
    if !ctx.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    let category = lookup_category(&draft.category)?;
    let mut redacted = 0;
    let title = clean_title(ctx, &draft.title, &mut redacted)?;
    let body = clean_body(ctx, category.name, &draft.body, &mut redacted)?;
    let labels = clean_labels(ctx, &draft.labels)?;
    let mut fields = clean_fields(
        ctx,
        tx,
        category,
        (Map::new(), Some(&draft.fields)),
        registry_defaults,
        (None, slot),
        &mut redacted,
    )?;
    let mut links = resolve_links(ctx, tx, category, &draft.links)?;
    if category.name == document::CATEGORY {
        links.extend(if slot == 1 {
            document::derive_links(ctx, tx, None, &body, &[])?
        } else {
            document::derive_links_in(ctx, tx, None, &body, &[], slot)?
        });
    }
    if category.name == experiment::CATEGORY {
        experiment::validate(tx, ctx, None, &mut fields, &links)?;
    }
    let state = parse_state(draft.state.as_deref(), State::Active)?;
    let external_id = match draft.external_id.as_deref() {
        Some(text) => clean_external_id(ctx, text)?,
        None => None,
    };
    let repo = match draft
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(repo) if valid_repo(repo) => Some(repo.to_owned()),
        Some(_) => return Err(NoteError::invalid("repo", "invalid repository name").into()),
        None => links.iter().find_map(|link| {
            matches!(
                link.target_type,
                TargetType::Code | TargetType::File | TargetType::Symbol | TargetType::PathGlob
            )
            .then(|| link.repo.clone())
            .flatten()
        }),
    };
    Ok(Prepared {
        category,
        title,
        body,
        labels,
        links,
        fields,
        state,
        repo,
        external_id,
        redacted,
    })
}

/// Exact-duplicate digest over normalized category, title and body.
pub(crate) fn text_digest(category: &str, title: &str, body: &str) -> Vec<u8> {
    Sha256::digest(format!("{}\n{}\n{}", category, normalized(title), normalized(body)).as_bytes())
        .to_vec()
}

fn next_seq(tx: &Connection) -> Result<i64> {
    Ok(tx.query_row(
        "UPDATE note_counter SET value=value+1 WHERE id=1 RETURNING value",
        [],
        |r| r.get(0),
    )?)
}

/// The batch a mutation journals into: the context's open batch, or a new `write` batch.
/// A new batch written in migration mode is marked unmetered.
pub(crate) fn batch_for(tx: &Connection, ctx: &Context<'_>, author: &Author) -> Result<String> {
    match ctx.batch {
        Some(batch) => Ok(batch.to_owned()),
        None => {
            let batch = begin_batch(tx, author, "write", ctx.now)?;
            if super::batch::unmetered(ctx.limits, author) {
                super::batch::mark_unmetered(tx, &batch)?;
            }
            Ok(batch)
        }
    }
}

/// The `actor_id` recorded on an author's batches.
pub(crate) fn batch_actor(author: &Author) -> String {
    if author.exempt {
        format!("exempt:{}", author.key())
    } else {
        author.key()
    }
}

/// Start a General journal for a legacy writer or maintenance operation.
pub(crate) fn begin_batch(
    tx: &Connection,
    author: &Author,
    kind: &str,
    now: i64,
) -> Result<String> {
    begin_batch_in(tx, author, kind, now, 1)
}

/// Record the writer's selection before the first item is applied.
pub(super) fn begin_batch_in(
    tx: &Connection,
    author: &Author,
    kind: &str,
    now: i64,
    slot: i64,
) -> Result<String> {
    let id: String = tx.query_row("SELECT 'b-'||lower(hex(randomblob(8)))", [], |r| r.get(0))?;
    let actor = batch_actor(author);
    tx.execute(
        "INSERT INTO note_batches(id,actor_kind,actor_id,kind,started_at,finished_at,space_slot) VALUES(?,?,?,?,?,?,?)",
        params![id, author.kind, actor, kind, now, now, slot],
    )?;
    Ok(id)
}

pub(crate) fn journal(
    tx: &Connection,
    (batch, now): (&str, i64),
    op: &str,
    id: i64,
    reason: Option<&str>,
    before: Option<&Snapshot>,
    after: Option<&Snapshot>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO note_journal(batch_id,at,op,note_id,reason,before,after) VALUES(?,?,?,?,?,?,?)",
        params![
            batch,
            now,
            op,
            id,
            reason,
            before.map(serde_json::to_string).transpose()?,
            after.map(serde_json::to_string).transpose()?
        ],
    )?;
    Ok(())
}

/// Read a General note for a legacy client or the shared projection.
pub fn snapshot(conn: &Connection, id: i64) -> Result<Option<Snapshot>> {
    snapshot_in(conn, id, 1)
}

/// Read a note only after proving membership in the caller's authorized slot.
pub(crate) fn snapshot_in(conn: &Connection, id: i64, slot: i64) -> Result<Option<Snapshot>> {
    let row = conn
        .query_row(
            "SELECT category,state,title,body,repo,revision,superseded_by,created_at,updated_at,
                author_kind,author_id,author_launch,author_model,author_uid,author_verified,client,
                workspace,confirmed_at,confirmed_by,stale_since,stale_reason,unverified_reason,
                external_id,withdrawn
             FROM notes WHERE id=? AND space_slot=?",
            [id, slot],
            |r| {
                Ok(Snapshot {
                    id,
                    category: r.get(0)?,
                    state: r.get(1)?,
                    title: r.get(2)?,
                    body: r.get(3)?,
                    repo: r.get(4)?,
                    external_id: r.get(22)?,
                    withdrawn: r.get(23)?,
                    revision: r.get(5)?,
                    superseded_by: r.get(6)?,
                    created_at: r.get(7)?,
                    updated_at: r.get(8)?,
                    author: Author {
                        kind: r.get(9)?,
                        id: r.get(10)?,
                        launch: r.get(11)?,
                        model: r.get(12)?,
                        uid: r.get(13)?,
                        verified: r.get(14)?,
                        client: r.get(15)?,
                        exempt: false,
                    },
                    workspace: r.get(16)?,
                    confirmed_at: r.get(17)?,
                    confirmed_by: r.get(18)?,
                    stale_since: r.get(19)?,
                    stale_reason: r.get(20)?,
                    unverified_reason: r.get(21)?,
                    fields: Map::new(),
                    labels: Vec::new(),
                    links: Vec::new(),
                })
            },
        )
        .optional()?;
    let Some(mut snap) = row else {
        return Ok(None);
    };
    snap.fields = read_fields(conn, &snap.category, id)?;
    snap.labels = conn
        .prepare_cached("SELECT label FROM note_labels WHERE note_id=? ORDER BY label")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    snap.links = read_links(conn, id, slot)?;
    Ok(Some(snap))
}

/// Category fields of a note as JSON values.
pub(crate) fn read_fields(
    conn: &Connection,
    category: &str,
    id: i64,
) -> Result<Map<String, Value>> {
    let mut fields = Map::new();
    let Some(spec) = super::category(category) else {
        return Ok(fields);
    };
    if spec.fields.is_empty() {
        return Ok(fields);
    }
    let columns: Vec<_> = spec
        .fields
        .iter()
        .map(|f| format!("\"{}\"", f.name))
        .collect();
    let sql = format!(
        "SELECT {} FROM {} WHERE note_id=?",
        columns.join(","),
        spec.table()
    );
    conn.prepare_cached(&sql)?
        .query_row([id], |r| {
            for (i, field) in spec.fields.iter().enumerate() {
                match r.get::<_, rusqlite::types::Value>(i)? {
                    rusqlite::types::Value::Integer(n) => {
                        fields.insert(field.name.into(), n.into());
                    }
                    rusqlite::types::Value::Text(text) if field.kind == FieldKind::Object => {
                        let decoded = serde_json::from_str(&text).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                i,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                        fields.insert(field.name.into(), decoded);
                    }
                    rusqlite::types::Value::Text(text) => {
                        fields.insert(field.name.into(), text.into());
                    }
                    _ => {}
                }
            }
            Ok(())
        })
        .optional()?;
    Ok(fields)
}

/// Read links for a scoped snapshot. Outside note targets and their labels
/// must not enter legacy results or the projection.
fn read_links(conn: &Connection, id: i64, slot: i64) -> Result<Vec<LinkRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind,target_type,target,repo,rev,path,first_line,last_line,symbol_key,
            lower(hex(anchor_digest)),anchor_excerpt,anchor_base,status,label
         FROM note_links WHERE note_id=? AND (target_type<>'note' OR EXISTS(
              SELECT 1 FROM notes t WHERE t.id=CAST(substr(note_links.target,6) AS INTEGER)
                AND t.space_slot=? AND note_links.target='note-'||t.id)) ORDER BY id",
    )?;
    let rows = stmt
        .query_map([id, slot], |r| {
            Ok(LinkRow {
                kind: r.get(0)?,
                target_type: TargetType::parse(r.get_ref(1)?.as_str()?).unwrap_or(TargetType::Note),
                target: r.get(2)?,
                repo: r.get(3)?,
                rev: r.get(4)?,
                path: r.get(5)?,
                first_line: r.get(6)?,
                last_line: r.get(7)?,
                symbol_key: r.get(8)?,
                anchor_digest: r.get::<_, Option<String>>(9)?.filter(|d| !d.is_empty()),
                anchor_excerpt: r.get(10)?,
                anchor_base: r.get(11)?,
                status: r.get(12)?,
                label: r.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Searchable text of the category fields for the FTS `extra` column.
fn extra_text(snap: &Snapshot) -> String {
    let Some(spec) = super::category(&snap.category) else {
        return String::new();
    };
    spec.fields
        .iter()
        .filter(|f| f.searchable)
        .filter_map(|f| snap.fields.get(f.name).and_then(Value::as_str))
        .chain(snap.external_id.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Decode hex digests and cursor data only at valid ASCII byte boundaries.
pub(super) fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    text.len()
        .is_multiple_of(2)
        .then(|| {
            (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
                .collect()
        })
        .flatten()
}

/// Write extension, labels, links, scopes and FTS rows for a snapshot. Preserve
/// note links outside this snapshot's scope when replacing its visible links.
pub(crate) fn write_parts(tx: &Connection, snap: &Snapshot) -> Result<()> {
    let id = snap.id;
    for spec in super::CATEGORIES {
        tx.execute(
            &format!("DELETE FROM {} WHERE note_id=?", spec.table()),
            [id],
        )?;
    }
    let spec = super::category(&snap.category).context("unknown stored category")?;
    let columns: Vec<_> = spec
        .fields
        .iter()
        .map(|f| format!(",\"{}\"", f.name))
        .collect();
    let marks: String = spec.fields.iter().map(|_| ",?").collect();
    let mut values: Vec<rusqlite::types::Value> = vec![id.into()];
    for field in spec.fields {
        values.push(match snap.fields.get(field.name) {
            Some(Value::Number(n)) => n.as_i64().map_or(rusqlite::types::Value::Null, Into::into),
            Some(Value::String(text)) => text.clone().into(),
            Some(value @ Value::Object(_)) if field.kind == FieldKind::Object => {
                value.to_string().into()
            }
            _ => rusqlite::types::Value::Null,
        });
    }
    tx.execute(
        &format!(
            "INSERT INTO {}(note_id{}) VALUES(?{marks})",
            spec.table(),
            columns.concat()
        ),
        rusqlite::params_from_iter(values),
    )?;
    tx.execute("DELETE FROM note_labels WHERE note_id=?", [id])?;
    for label in &snap.labels {
        tx.execute(
            "INSERT OR IGNORE INTO note_labels(note_id,label) VALUES(?,?)",
            params![id, label],
        )?;
    }
    tx.execute(
        "DELETE FROM note_links WHERE note_id=?1 AND (target_type<>'note' OR EXISTS(
             SELECT 1 FROM notes t JOIN notes n ON n.id=?1 AND n.space_slot=t.space_slot
             WHERE t.id=CAST(substr(note_links.target,6) AS INTEGER) AND note_links.target='note-'||t.id))",
        [id],
    )?;
    tx.execute("DELETE FROM note_scopes WHERE note_id=?", [id])?;
    for link in &snap.links {
        tx.execute(
            "INSERT INTO note_links(note_id,kind,target_type,target,repo,rev,path,first_line,last_line,
                symbol_key,anchor_digest,anchor_excerpt,anchor_base,status,label)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                link.kind,
                link.target_type.as_str(),
                link.target,
                link.repo,
                link.rev,
                link.path,
                link.first_line,
                link.last_line,
                link.symbol_key,
                link.anchor_digest.as_deref().and_then(hex_bytes),
                link.anchor_excerpt,
                link.anchor_base,
                link.status,
                link.label
            ],
        )?;
        if snap.category == "convention"
            && link.target_type == TargetType::PathGlob
            && let (Some(repo), Some(glob)) = (&link.repo, &link.path)
        {
            tx.execute(
                "INSERT OR IGNORE INTO note_scopes(note_id,repo,glob) VALUES(?,?,?)",
                params![id, repo, glob],
            )?;
        }
    }
    tx.execute("DELETE FROM notes_fts WHERE rowid=?", [id])?;
    tx.execute(
        "INSERT INTO notes_fts(rowid,title,body,labels,extra) VALUES(?,?,?,?,?)",
        params![
            id,
            snap.title,
            snap.body,
            snap.labels.join(" "),
            extra_text(snap)
        ],
    )?;
    Ok(())
}

/// Store a first revision with immutable membership. Only General needs projection.
fn insert(tx: &Connection, snap: &mut Snapshot, independent: bool, slot: i64) -> Result<i64> {
    let seq = next_seq(tx)?;
    let id: i64 = tx.query_row(
        "INSERT INTO notes(category,state,title,body,repo,revision,superseded_by,text_digest,created_at,
            updated_at,author_kind,author_id,author_launch,author_model,author_uid,author_verified,client,
            workspace,confirmed_at,confirmed_by,stale_since,stale_reason,unverified_reason,seq,
            external_id,independent,space_slot,projected_seq)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        params![
            snap.category,
            snap.state,
            snap.title,
            snap.body,
            snap.repo,
            snap.revision,
            snap.superseded_by,
            text_digest(&snap.category, &snap.title, &snap.body),
            snap.created_at,
            snap.updated_at,
            snap.author.kind,
            snap.author.id,
            snap.author.launch,
            snap.author.model,
            snap.author.uid,
            snap.author.verified,
            snap.author.client,
            snap.workspace,
            snap.confirmed_at,
            snap.confirmed_by,
            snap.stale_since,
            snap.stale_reason,
            snap.unverified_reason,
            seq,
            snap.external_id,
            independent,
            slot,
            if slot == 1 { 0 } else {seq}
        ],
        |r| r.get(0),
    )?;
    snap.id = id;
    write_parts(tx, snap)?;
    revision(tx, snap, &snap.author.kind)?;
    Ok(id)
}

/// Replace a General note from a legacy journal or maintenance snapshot.
pub(crate) fn store(tx: &Connection, snap: &Snapshot) -> Result<()> {
    store_in(tx, snap, 1)
}

/// Replace within a single slot without moving the note or projecting a draft.
pub(super) fn store_in(tx: &Connection, snap: &Snapshot, slot: i64) -> Result<()> {
    let seq = next_seq(tx)?;
    let updated = tx.execute(
        "UPDATE notes SET category=?,state=?,title=?,body=?,repo=?,revision=?,superseded_by=?,text_digest=?,
            created_at=?,updated_at=?,author_kind=?,author_id=?,author_launch=?,author_model=?,author_uid=?,
            author_verified=?,client=?,workspace=?,confirmed_at=?,confirmed_by=?,stale_since=?,stale_reason=?,
            unverified_reason=?,seq=?,external_id=?,withdrawn=?,projected_seq=CASE WHEN space_slot=1 THEN projected_seq ELSE ? END
            WHERE id=? AND space_slot=?",
        params![
            snap.category,
            snap.state,
            snap.title,
            snap.body,
            snap.repo,
            snap.revision,
            snap.superseded_by,
            text_digest(&snap.category, &snap.title, &snap.body),
            snap.created_at,
            snap.updated_at,
            snap.author.kind,
            snap.author.id,
            snap.author.launch,
            snap.author.model,
            snap.author.uid,
            snap.author.verified,
            snap.author.client,
            snap.workspace,
            snap.confirmed_at,
            snap.confirmed_by,
            snap.stale_since,
            snap.stale_reason,
            snap.unverified_reason,
            seq,
            snap.external_id,
            snap.withdrawn,
            seq,
            snap.id,
            slot
        ],
    )?;
    if updated != 1 {
        return Err(NoteError::not_found(snap.id).into());
    }
    write_parts(tx, snap)
}

/// Keep historical revision numbers reserved when undo restores an earlier snapshot.
pub(crate) fn next_revision(tx: &Connection, snap: &Snapshot) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT max(coalesce(max(revision),0),?2)+1 FROM note_revisions WHERE note_id=?1",
        params![snap.id, snap.revision],
        |row| row.get(0),
    )?)
}

/// Persist a first revision or the immutable content of an existing note's new head.
pub(crate) fn revision(tx: &Connection, snap: &Snapshot, actor: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO note_revisions(note_id,revision,at,actor,title,body,fields)
         VALUES(?,?,?,?,?,?,?)",
        params![
            snap.id,
            snap.revision,
            snap.updated_at,
            actor,
            snap.title,
            snap.body,
            serde_json::to_string(&serde_json::json!({
                "category": snap.category,
                "fields": snap.fields,
                "labels": snap.labels,
            }))?
        ],
    )?;
    Ok(())
}

/// Preserve direct evidence from the actual parent revision. An intervening undo
/// can leave newer, abandoned revisions in history. Wording or field changes
/// require rechecking inherited evidence, unlike a metadata-only attachment.
pub(super) fn revision_from(
    tx: &Connection,
    before: &Snapshot,
    after: &Snapshot,
    actor: &str,
) -> Result<()> {
    revision(tx, after, actor)?;
    let derived = before.category != after.category
        || before.title != after.title
        || before.body != after.body
        || before.fields != after.fields;
    tx.execute(
        "INSERT INTO note_publications(note_id,revision,source_id,source_revision,source_slot,
                                       publisher_uid,attached_revision,derived)
         SELECT note_id,?1,source_id,source_revision,source_slot,publisher_uid,attached_revision,derived OR ?2
         FROM note_publications WHERE note_id=?3 AND revision=?4",
        params![after.revision, derived, before.id, before.revision],
    )?;
    Ok(())
}

/// Read up to two matches in the target space to detect ambiguous duplicates.
fn matches_in(
    tx: &Connection,
    slot: i64,
    category: &str,
    title: &str,
    body: &str,
) -> Result<Vec<i64>> {
    Ok(tx
        .prepare_cached(
            "SELECT id FROM notes WHERE space_slot=? AND text_digest=?
         AND state IN ('active','unverified') ORDER BY id LIMIT 2",
        )?
        .query_map(params![slot, text_digest(category, title, body)], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Legacy dedupe skips experiments and must never pick an arbitrary independent ID.
pub(crate) fn duplicate_of(
    tx: &Connection,
    category: &str,
    title: &str,
    body: &str,
) -> Result<Option<i64>> {
    duplicate_in(tx, 1, category, title, body)
}

/// Check a single slot for conflicting text, excluding independent experiments.
fn duplicate_in(
    tx: &Connection,
    slot: i64,
    category: &str,
    title: &str,
    body: &str,
) -> Result<Option<i64>> {
    if category == experiment::CATEGORY {
        return Ok(None);
    }
    match matches_in(tx, slot, category, title, body)?.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(*id)),
        _ => {
            Err(NoteError::conflict("multiple notes record this text; select a note by ID").into())
        }
    }
}

/// Count active, unverified and withdrawn notes across all spaces. The schema
/// keeps these two indexed counts disjoint. Undo and ordinary additions share
/// this storage limit even during migration mode.
pub fn live_note_count(conn: &Connection) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM notes WHERE state IN ('active','unverified'))
              + (SELECT count(*) FROM notes WHERE withdrawn=1)",
        [],
        |r| r.get(0),
    )?)
}

/// Author's metered additions and mutations in the trailing hour.
pub struct HourlyUsage {
    /// All mutations, including additions.
    pub mutations: u32,
    /// Additions alone.
    pub adds: u32,
    oldest_mutation: Option<i64>,
    oldest_add: Option<i64>,
}

/// Count the author's journal and receipt charges, retaining timestamps for reset hints.
pub fn hourly_usage(conn: &Connection, author: &Author, now: i64) -> Result<HourlyUsage> {
    let events = super::batch::metered_mutations_sql(super::SCHEMA_VERSION);
    Ok(conn
        .prepare_cached(&format!(
            "SELECT count(*), min(at), count(*) FILTER (WHERE op='add'),
                min(at) FILTER (WHERE op='add')
             FROM ({events}) WHERE actor_id=? AND at>=?"
        ))?
        .query_row(params![author.key(), now.saturating_sub(HOUR)], |r| {
            Ok(HourlyUsage {
                mutations: r.get(0)?,
                oldest_mutation: r.get(1)?,
                adds: r.get(2)?,
                oldest_add: r.get(3)?,
            })
        })?)
}

/// Count metered additions across the workspace in the trailing day.
pub fn daily_add_count(conn: &Connection, now: i64) -> Result<u32> {
    let metered = super::batch::metered_journal_batch_sql();
    Ok(conn
        .prepare_cached(&format!(
            "SELECT count(*) FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE j.op='add' AND j.at>=? AND b.actor_id NOT LIKE 'exempt:%' AND {metered}"
        ))?
        .query_row([now.saturating_sub(DAY)], |r| r.get(0))?)
}

/// Enforce hourly and workspace quotas. Confirmed migration batches count toward
/// live storage and use separate rate accounting; exempt authors return `None`.
/// Migration mode suspends only the rate quotas and returns `None`.
pub(crate) fn check_quota(
    tx: &Connection,
    ctx: &Context<'_>,
    author: &Author,
    adding: bool,
    warnings: &mut Vec<String>,
) -> Result<Option<Quota>> {
    let limits = ctx.limits;
    let live = live_note_count(tx)?;
    if adding && u64::from(live) * 5 >= u64::from(limits.max_live) * 4 {
        warnings.push(format!(
            "{live} of {} live notes; vacuum or forget outdated notes",
            limits.max_live
        ));
    }
    let full = || {
        NoteError::quota(format!(
            "the workspace holds {} live notes; forget outdated notes first",
            limits.max_live
        ))
    };
    if author.exempt {
        return Ok(None);
    }
    if limits.migration_mode {
        return if adding && live >= limits.max_live {
            Err(full().into())
        } else {
            Ok(None)
        };
    }
    let hourly = hourly_usage(tx, author, ctx.now)?;
    let reset = |oldest: Option<i64>| {
        let minutes = (oldest.unwrap_or(ctx.now) + HOUR - ctx.now).max(0) / 60_000 + 1;
        format!("resets in {minutes} min")
    };
    if hourly.mutations >= limits.mutations_per_hour {
        return Err(NoteError::quota(format!(
            "{} note changes per hour reached for this author; {}",
            limits.mutations_per_hour,
            reset(hourly.oldest_mutation)
        ))
        .into());
    }
    if !adding {
        return Ok(None);
    }
    if hourly.adds >= limits.adds_per_hour {
        return Err(NoteError::quota(format!(
            "{} new notes per hour reached for this author; {}. Update an existing note instead (memory_note_update)",
            limits.adds_per_hour,
            reset(hourly.oldest_add)
        ))
        .into());
    }
    let day = daily_add_count(tx, ctx.now)?;
    if day >= limits.adds_per_day {
        return Err(NoteError::quota(format!(
            "{} new notes per day reached for this workspace",
            limits.adds_per_day
        ))
        .into());
    }
    if live >= limits.max_live {
        return Err(full().into());
    }
    Ok(Some(Quota {
        used: hourly.adds + 1,
        limit: limits.adds_per_hour,
    }))
}

/// Record only similar notes of the same category and space.
fn near_duplicates(tx: &Connection, snap: &Snapshot, now: i64, slot: i64) -> Result<Vec<Similar>> {
    if snap.category == experiment::CATEGORY {
        return Ok(Vec::new());
    }
    let own = terms(&format!("{}\n{}", snap.title, snap.body));
    let expression = own
        .iter()
        .take(32)
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    if expression.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = tx.prepare_cached(
        "SELECT n.id,n.title,n.body FROM notes_fts f JOIN notes n ON n.id=f.rowid
         WHERE notes_fts MATCH ? AND n.category=? AND n.state IN ('active','unverified') AND n.id<>? AND n.space_slot=?
         ORDER BY bm25(notes_fts),n.id LIMIT 5",
    )?;
    let candidates: Vec<(i64, String, String)> = stmt
        .query_map(params![expression, snap.category, snap.id, slot], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, title, body) in candidates {
        let other = terms(&format!("{title}\n{body}"));
        let shared = own.intersection(&other).count();
        let score = 2.0 * shared as f64 / (own.len() + other.len()).max(1) as f64;
        if score >= 0.8 {
            tx.execute(
                "INSERT INTO note_similar(a,b,score,seen_at) VALUES(?,?,?,?)
                 ON CONFLICT(a,b) DO UPDATE SET score=excluded.score,seen_at=excluded.seen_at",
                params![snap.id.min(id), snap.id.max(id), score, now],
            )?;
            out.push(Similar {
                id,
                title,
                score: (score * 100.0).round() / 100.0,
            });
        }
    }
    out.truncate(3);
    Ok(out)
}

pub(crate) fn outcome(
    action: &'static str,
    snap: &Snapshot,
    batch: String,
    redacted: usize,
    ctx: &Context<'_>,
) -> Outcome {
    Outcome {
        action,
        id: snap.id,
        category: snap.category.clone(),
        state: snap.state.clone(),
        revision: snap.revision,
        title: snap.title.clone(),
        replaced: None,
        merged: Vec::new(),
        batch,
        redacted,
        links: snap.links.clone(),
        labels: snap.labels.clone(),
        similar: Vec::new(),
        quota: None,
        warnings: size_warning(ctx, snap).into_iter().collect(),
        workspace: ctx.workspace.to_owned(),
    }
}

/// Name the room left once a body is within a fifth of its limit.
fn size_warning(ctx: &Context<'_>, snap: &Snapshot) -> Option<String> {
    let max = ctx.limits.body_max_for(&snap.category);
    let size = snap.body.len();
    (size > max - max / 5).then(|| {
        format!(
            "body {size} of {max} bytes, {} left",
            max.saturating_sub(size)
        )
    })
}

/// Merge labels and links from an exact duplicate into the existing note.
fn merge_duplicate(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    existing: i64,
    prepared: Prepared,
) -> Result<Outcome> {
    let before = snapshot(tx, existing)?.context("duplicate note vanished")?;
    let mut after = before.clone();
    match (&before.external_id, prepared.external_id) {
        (None, Some(external_id)) => after.external_id = Some(external_id),
        (Some(known), Some(external_id)) if !known.eq_ignore_ascii_case(&external_id) => {
            return Err(NoteError::new(
                "note_conflict",
                Some("external_id"),
                format!(
                    "note-{existing} already records this text under another external_id; update note-{existing} instead"
                ),
            )
            .into());
        }
        _ => {}
    }
    for label in prepared.labels {
        if !after.labels.contains(&label) {
            after.labels.push(label);
        }
    }
    after.labels.sort();
    for link in prepared.links {
        // The same body already holds the same document links.
        if after.category == document::CATEGORY && document::derived(&link.kind) {
            continue;
        }
        if !after
            .links
            .iter()
            .any(|known| known.kind == link.kind && known.target == link.target)
        {
            after.links.push(link);
        }
    }
    let explicit = after
        .links
        .iter()
        .filter(|link| !(after.category == document::CATEGORY && document::derived(&link.kind)))
        .count();
    if after.labels.len() > ctx.limits.max_labels || explicit > ctx.limits.max_links {
        return Err(NoteError::too_large(
            "labels",
            "merging into the duplicate would exceed the label or link limit",
        )
        .into());
    }
    let batch = if after == before {
        String::new()
    } else {
        after.revision = next_revision(tx, &before)?;
        after.updated_at = ctx.now;
        let batch = batch_for(tx, ctx, author)?;
        store(tx, &after)?;
        revision_from(tx, &before, &after, &author.kind)?;
        super::dependencies::inherit_exact_duplicate(tx, &before, &after)?;
        journal(
            tx,
            (&batch, ctx.now),
            "update",
            existing,
            Some("exact duplicate merged"),
            Some(&before),
            Some(&after),
        )?;
        batch
    };
    Ok(outcome("duplicate", &after, batch, prepared.redacted, ctx))
}

fn new_snapshot(
    ctx: &Context<'_>,
    author: &Author,
    prepared: &Prepared,
    model: Option<&str>,
) -> Snapshot {
    let mut author = author.clone();
    if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) {
        author.model = Some(crate::chunk::prefix(model, 64).to_owned());
    }
    author.exempt = false;
    Snapshot {
        id: 0,
        category: prepared.category.name.to_owned(),
        state: prepared.state.as_str().to_owned(),
        withdrawn: false,
        title: prepared.title.clone(),
        body: prepared.body.clone(),
        repo: prepared.repo.clone(),
        external_id: prepared.external_id.clone(),
        revision: 1,
        superseded_by: None,
        created_at: ctx.now,
        updated_at: ctx.now,
        author,
        workspace: ctx.workspace.to_owned(),
        confirmed_at: None,
        confirmed_by: None,
        stale_since: None,
        stale_reason: None,
        unverified_reason: None,
        fields: prepared.fields.clone(),
        labels: prepared.labels.clone(),
        links: prepared.links.clone(),
    }
}

/// Legacy creation may merge into a unique live duplicate in General.
pub fn add(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    draft: &Draft,
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let prepared = prepare(ctx, tx, draft, true, 1)?;
    let duplicate = duplicate_of(tx, prepared.category.name, &prepared.title, &prepared.body)?;
    check_external(tx, ctx, prepared.external_id.as_deref(), duplicate, 1)?;
    if let Some(existing) = duplicate {
        check_quota(tx, ctx, author, false, &mut Vec::new())?;
        return merge_duplicate(tx, ctx, author, existing, prepared);
    }
    create(tx, ctx, author, &prepared, draft.model.as_deref(), false, 1)
}

/// Explicit create semantics for independent notes. No policy merges records.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum OnDuplicate {
    #[default]
    Reject,
    Create,
    ReturnExisting,
}

/// A permitted match for a caller who must explicitly choose a duplicate policy.
#[derive(Debug)]
pub(super) struct Duplicate(pub i64);

impl std::fmt::Display for Duplicate {
    /// Name only the conflicting ID within the selected space.
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "note-{} already records this text", self.0)
    }
}

impl std::error::Error for Duplicate {}

/// Both add and publication may reuse a target only if every significant
/// prepared field, including its verification state, matches the stored note.
fn equivalent(old: &Snapshot, prepared: &Prepared) -> bool {
    old.category == prepared.category.name
        && old.state == prepared.state.as_str()
        && old.title == prepared.title
        && old.body == prepared.body
        && old.fields == prepared.fields
        && old.external_id == prepared.external_id
        && old.repo == prepared.repo
        && old.labels == prepared.labels
        && old.links == prepared.links
}

/// Publication onto a pinned target cannot create on a miss or choose between
/// duplicates. The caller checks the revision while holding the same writer lock.
pub(super) fn publication_target(
    tx: &Connection,
    ctx: &Context<'_>,
    draft: &Draft,
    slot: i64,
    id: i64,
) -> Result<Snapshot> {
    let old = live_in(tx, id, "publish", slot)?;
    let prepared = prepare(ctx, tx, draft, false, slot)?;
    let matches = matches_in(
        tx,
        slot,
        prepared.category.name,
        &prepared.title,
        &prepared.body,
    )?;
    if matches != [id] || !equivalent(&old, &prepared) {
        return Err(Duplicate(id).into());
    }
    Ok(old)
}

/// Apply duplicate policy in the selected open space after validating the draft.
pub(super) fn add_independent(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    draft: &Draft,
    policy: OnDuplicate,
    slot: i64,
) -> Result<Outcome> {
    let prepared = prepare(ctx, tx, draft, false, slot)?;
    if policy != OnDuplicate::Create {
        let matches = matches_in(
            tx,
            slot,
            prepared.category.name,
            &prepared.title,
            &prepared.body,
        )?;
        if let Some(&id) = matches.first() {
            if policy == OnDuplicate::ReturnExisting && matches.len() == 1 {
                let old = live_in(tx, id, "return_existing", slot)?;
                if equivalent(&old, &prepared) {
                    return Ok(outcome(
                        "duplicate",
                        &old,
                        String::new(),
                        prepared.redacted,
                        ctx,
                    ));
                }
            }
            return Err(Duplicate(id).into());
        }
    }
    check_external(tx, ctx, prepared.external_id.as_deref(), None, slot)?;
    create(tx, ctx, author, &prepared, None, true, slot)
}

/// Charge shared quota and persist a scoped addition with its revision and journal.
fn create(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    prepared: &Prepared,
    model: Option<&str>,
    independent: bool,
    slot: i64,
) -> Result<Outcome> {
    let mut warnings = Vec::new();
    let quota = check_quota(tx, ctx, author, true, &mut warnings)?;
    let mut snap = new_snapshot(ctx, author, prepared, model);
    let batch = batch_for(tx, ctx, author)?;
    let id = insert(tx, &mut snap, independent, slot)?;
    journal(tx, (&batch, ctx.now), "add", id, None, None, Some(&snap))?;
    let similar = near_duplicates(tx, &snap, ctx.now, slot)?;
    let mut result = outcome("added", &snap, batch, prepared.redacted, ctx);
    result.similar = similar;
    result.quota = quota;
    result.warnings.extend(warnings);
    Ok(result)
}

/// Load a live General note for a legacy action.
pub(crate) fn live(tx: &Connection, id: i64, action: &str) -> Result<Snapshot> {
    live_in(tx, id, action, 1)
}

/// Check membership before disclosing the lifecycle state.
fn live_in(tx: &Connection, id: i64, action: &str, slot: i64) -> Result<Snapshot> {
    let snap = snapshot_in(tx, id, slot)?.ok_or_else(|| NoteError::not_found(id))?;
    if !snap.state().live() {
        return Err(NoteError::invalid(
            "id",
            format!(
                "note-{id} is {}; {action} applies to active or unverified notes",
                snap.state
            ),
        )
        .into());
    }
    Ok(snap)
}

/// Refine one ID. Vacuum rewrites must pin the revision that was read, regardless
/// of how the note was created. Ordinary legacy callers may omit the revision.
pub fn update(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    change: &Change,
) -> Result<Outcome> {
    update_as(tx, ctx, author, id, change, "update")
}

/// Journal a General update as update, reanchor, unstale or fix.
pub(crate) fn update_as(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    change: &Change,
    op: &str,
) -> Result<Outcome> {
    update_in(tx, ctx, author, id, change, op, 1)
}

/// Refine a live note within the selected space, checking the revision and
/// preserving the note's original membership under the writer lock.
pub(super) fn update_in(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    change: &Change,
    op: &str,
    slot: i64,
) -> Result<Outcome> {
    if !ctx.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let before = live_in(tx, id, "update", slot)?;
    if author.kind == "vacuum" && change.expect_revision.is_none() {
        return Err(NoteError::invalid(
            "expect_revision",
            "read the note and supply its revision before a vacuum update",
        )
        .into());
    }
    if let Some(expected) = change.expect_revision
        && expected != before.revision
    {
        return Err(NoteError::conflict(format!(
            "note-{id} is at revision {}, not {expected}; re-read it with memory_show note-{id}",
            before.revision
        ))
        .into());
    }
    let mut redacted = 0;
    let mut after = before.clone();
    let category = match &change.category {
        Some(name) => lookup_category(name)?,
        None => lookup_category(&before.category)?,
    };
    let moved = category.name != before.category;
    if moved && (category.name == experiment::CATEGORY || before.category == experiment::CATEGORY) {
        return Err(NoteError::invalid(
            "category",
            "experiments have their own run identity; create a separate experiment or explicitly supersede the existing note",
        )
        .into());
    }
    if moved && (category.name == document::CATEGORY || before.category == document::CATEGORY) {
        return Err(NoteError::invalid(
            "category",
            "a note cannot become a document or stop being one; use memory_note_supersede with the new category",
        )
        .into());
    }
    if let Some(title) = &change.title {
        after.title = clean_title(ctx, title, &mut redacted)?;
    }
    let section = change
        .section
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(section) = section {
        if before.category != document::CATEGORY {
            return Err(NoteError::invalid(
                "section",
                format!(
                    "note-{id} is a {}; only documents have sections",
                    before.category
                ),
            )
            .into());
        }
        let edited = document::edit_section(
            &before.body,
            section,
            change.body.as_deref(),
            change.append.as_deref(),
        )?;
        after.body = clean_body(ctx, category.name, &edited, &mut redacted)?;
    }
    match (&change.body, &change.append) {
        _ if section.is_some() => {}
        (Some(_), Some(_)) => {
            return Err(NoteError::invalid(
                "append",
                "use either body or append, not both: append keeps the existing paragraphs",
            )
            .into());
        }
        (Some(body), None) => after.body = clean_body(ctx, category.name, body, &mut redacted)?,
        (None, Some(append)) => {
            let append = append.trim();
            if append.is_empty() {
                return Err(NoteError::invalid(
                    "append",
                    "must not be empty; pass the paragraph to add",
                )
                .into());
            }
            let body = if after.body.trim().is_empty() {
                append.to_owned()
            } else {
                format!("{}\n\n{append}", after.body.trim_end())
            };
            after.body = clean_body(ctx, category.name, &body, &mut redacted)?;
        }
        // A move to a smaller category must still fit its limit.
        (None, None) if moved => {
            after.body = clean_body(ctx, category.name, &after.body, &mut redacted)?;
        }
        (None, None) => {}
    }
    let reworded = after.title != before.title || after.body != before.body;
    if reworded
        && before.category == "decision"
        && before.fields.get("status").and_then(Value::as_str) == Some("accepted")
    {
        return Err(NoteError::invalid(
            "body",
            "an accepted decision keeps its wording on record; use memory_note_supersede for a changed decision",
        )
        .into());
    }
    after.category = category.name.to_owned();
    let base = if moved {
        Map::new()
    } else {
        before.fields.clone()
    };
    after.fields = clean_fields(
        ctx,
        tx,
        category,
        (base, change.fields.as_ref()),
        moved,
        (Some(id), slot),
        &mut redacted,
    )?;
    let mut labels = change
        .labels
        .clone()
        .unwrap_or_else(|| before.labels.clone());
    labels.extend(change.add_labels.iter().cloned());
    after.labels = clean_labels(ctx, &labels)?;
    // Document `mentions` and `source` links follow the body; the others are the author's.
    let (derived, explicit): (Vec<LinkRow>, Vec<LinkRow>) =
        before.links.iter().cloned().partition(|link| {
            before.category == document::CATEGORY && document::derived(&link.kind)
        });
    let mut links = match &change.links {
        Some(links) => resolve_links(ctx, tx, category, links)?,
        None => explicit,
    };
    let removed: Vec<String> = change
        .remove_links
        .iter()
        .map(|target| crate::reference::normalize_copy(target.trim()).into_owned())
        .collect();
    links.retain(|link| !removed.contains(&link.target));
    for link in resolve_links(ctx, tx, category, &change.add_links)? {
        match links.iter().position(|known| reanchors(known, &link)) {
            Some(at) => links[at] = link,
            None => links.push(link),
        }
    }
    if moved {
        for link in &links {
            let accepted = category
                .link(&link.kind)
                .is_some_and(|targets| targets.contains(&link.target_type));
            if !accepted {
                return Err(NoteError::invalid(
                    "links",
                    format!(
                        "{} links are not allowed for {}; allowed kinds: {} (replace links when changing the category)",
                        link.kind,
                        category.name,
                        category.links.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
                    ),
                )
                .into());
            }
        }
    }
    if links.len() > ctx.limits.max_links {
        return Err(NoteError::too_large(
            "links",
            format!("at most {} links", ctx.limits.max_links),
        )
        .into());
    }
    if category.name == document::CATEGORY {
        if after.body == before.body {
            links.extend(derived);
        } else {
            links.extend(document::derive_links_in(
                ctx,
                tx,
                Some(id),
                &after.body,
                &derived,
                slot,
            )?);
        }
    }
    if category.name == experiment::CATEGORY {
        experiment::validate(tx, ctx, Some(id), &mut after.fields, &links)?;
        if author.kind == "vacuum"
            && (after.fields != before.fields || links != before.links || reworded)
        {
            return Err(NoteError::forbidden(
                "the vacuum may flag an experiment for review but cannot rewrite its evidence",
            )
            .into());
        }
    }
    after.links = links;
    if let Some(text) = change.external_id.as_deref() {
        after.external_id = clean_external_id(ctx, text)?;
        if after.external_id != before.external_id {
            check_external(tx, ctx, after.external_id.as_deref(), Some(id), slot)?;
        }
    }
    super::stale::after_edit(&before, &mut after, ctx.limits, ctx.now);
    let state = parse_state(change.state.as_deref(), before.state())?;
    after.state = state.as_str().to_owned();
    if state == State::Unverified && before.state() != State::Unverified {
        let mut ignored = 0;
        after.unverified_reason = change
            .reason
            .as_deref()
            .map(|reason| redact(ctx, crate::chunk::prefix(reason.trim(), 300), &mut ignored));
    } else if state == State::Active {
        after.unverified_reason = None;
    }
    if after == before {
        return Ok(outcome("unchanged", &before, String::new(), redacted, ctx));
    }
    if (moved || reworded)
        && let Some(other) = duplicate_in(tx, slot, &after.category, &after.title, &after.body)?
        && other != id
    {
        return Err(NoteError::conflict(format!(
            "note-{other} already records this text; forget one of them instead"
        ))
        .into());
    }
    check_quota(tx, ctx, author, false, &mut Vec::new())?;
    after.revision = next_revision(tx, &before)?;
    after.updated_at = ctx.now;
    let batch = batch_for(tx, ctx, author)?;
    store_in(tx, &after, slot)?;
    revision_from(tx, &before, &after, &author.kind)?;
    super::dependencies::inherit(tx, &after, &[(&before).into()])?;
    let mut ignored = 0;
    let reason = change
        .reason
        .as_deref()
        .map(|reason| redact(ctx, crate::chunk::prefix(reason.trim(), 300), &mut ignored));
    journal(
        tx,
        (&batch, ctx.now),
        op,
        id,
        reason.as_deref(),
        Some(&before),
        Some(&after),
    )?;
    Ok(outcome("updated", &after, batch, redacted, ctx))
}

/// Replace a General note with another General note and supersede the original ID.
pub fn supersede(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    draft: &Draft,
    reason: Option<&str>,
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let before = live(tx, id, "supersede")?;
    let mut draft = draft.clone();
    if draft.category.trim().is_empty() {
        draft.category = before.category.clone();
    }
    let mut prepared = prepare(ctx, tx, &draft, true, 1)?;
    if author.kind == "vacuum"
        && (before.category == experiment::CATEGORY
            || prepared.category.name == experiment::CATEGORY)
    {
        return Err(NoteError::forbidden("the vacuum cannot supersede an experiment").into());
    }
    if let Some(other) = duplicate_of(tx, prepared.category.name, &prepared.title, &prepared.body)?
        && other != id
    {
        return Err(NoteError::conflict(format!(
            "note-{other} already records the new text; supersede note-{id} with a different text or forget it"
        ))
        .into());
    }
    // The replacement keeps the tracker id unless it names its own.
    if draft.external_id.is_none() {
        prepared.external_id.clone_from(&before.external_id);
    }
    check_external(tx, ctx, prepared.external_id.as_deref(), Some(id), 1)?;
    let mut warnings = Vec::new();
    let quota = check_quota(tx, ctx, author, true, &mut warnings)?;
    let batch = batch_for(tx, ctx, author)?;
    let mut ignored = 0;
    let reason = reason.map(|r| redact(ctx, crate::chunk::prefix(r.trim(), 300), &mut ignored));
    // The old note leaves the live set first, so an unchanged text may be restated.
    let mut old = before.clone();
    old.state = State::Superseded.as_str().to_owned();
    old.updated_at = ctx.now;
    if old.category == document::CATEGORY {
        old.fields
            .insert("status".into(), Value::String("superseded".into()));
    }
    store(tx, &old)?;
    let mut snap = new_snapshot(ctx, author, &prepared, draft.model.as_deref());
    let new_id = insert(tx, &mut snap, false, 1)?;
    journal(
        tx,
        (&batch, ctx.now),
        "add",
        new_id,
        reason.as_deref(),
        None,
        Some(&snap),
    )?;
    old.superseded_by = Some(new_id);
    store(tx, &old)?;
    journal(
        tx,
        (&batch, ctx.now),
        "supersede",
        id,
        reason.as_deref(),
        Some(&before),
        Some(&old),
    )?;
    let mut result = outcome("superseded", &snap, batch, prepared.redacted, ctx);
    result.replaced = Some(id);
    result.similar = near_duplicates(tx, &snap, ctx.now, 1)?
        .into_iter()
        .filter(|s| s.id != id)
        .collect();
    result.quota = quota;
    result.warnings.extend(warnings);
    Ok(result)
}

/// Dispose of a General note, retaining show and journal access. An explicit
/// forget releases a withdrawn note's storage and tracker reservations.
pub fn forget(
    tx: &Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    id: i64,
    reason: &str,
) -> Result<Outcome> {
    super::spaces_v1::verify_workspace_binding(tx, ctx.workspace)?;
    let mut ignored = 0;
    let reason = redact(ctx, crate::chunk::prefix(reason.trim(), 300), &mut ignored);
    if reason.is_empty() {
        return Err(NoteError::invalid("reason", "say why the note is forgotten").into());
    }
    let before = snapshot(tx, id)?.ok_or_else(|| NoteError::not_found(id))?;
    if before.state() == State::Forgotten && (!before.withdrawn || author.kind == "vacuum") {
        return Err(NoteError::invalid("id", format!("note-{id} is already forgotten")).into());
    }
    check_quota(tx, ctx, author, false, &mut Vec::new())?;
    let mut after = before.clone();
    after.state = State::Forgotten.as_str().to_owned();
    after.withdrawn = false;
    after.updated_at = ctx.now;
    let batch = batch_for(tx, ctx, author)?;
    store(tx, &after)?;
    journal(
        tx,
        (&batch, ctx.now),
        "forget",
        id,
        Some(&reason),
        Some(&before),
        Some(&after),
    )?;
    Ok(outcome("forgotten", &after, batch, 0, ctx))
}

/// Legacy undo accepts only canonical parent IDs and General relationships.
/// Historic dangling metadata stays untouched.
fn check_restore(tx: &Connection, note: i64, restored: &Snapshot) -> Result<()> {
    super::spaces_v1::verify_workspace_binding(tx, &restored.workspace)?;
    if restored.id != note {
        return Err(NoteError::conflict("journal note identity mismatch").into());
    }
    // SQLite's INTEGER affinity would turn a string like "1" into an ID after
    // validation. Only the integer form emitted by the journal can name a parent.
    let parent = match restored.fields.get("parent") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| NoteError::conflict("invalid journal parent"))?,
        ),
    };
    let links = restored
        .links
        .iter()
        .filter(|link| link.target_type == TargetType::Note)
        .filter_map(|link| super::parse_ref(&link.target));
    for target in restored
        .superseded_by
        .into_iter()
        .chain(parent)
        .chain(links)
    {
        let foreign: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE id=? AND space_slot<>1)",
            [target],
            |r| r.get(0),
        )?;
        if foreign {
            return Err(NoteError::conflict("journal reference outside General").into());
        }
    }
    Ok(())
}

/// Revert a General batch (newest entry first) or one General entry. A snapshot cannot
/// introduce a conflicting workspace label. Entries whose note changed
/// afterwards are skipped and reported as conflicts. The undo is itself a batch.
pub fn undo(
    tx: &Transaction<'_>,
    author: &Author,
    target: &UndoTarget,
    now: i64,
) -> Result<UndoReport> {
    type Entry = (i64, i64, String, Option<String>, Option<String>);
    let read = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Entry> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    };
    let (entries, label, original): (Vec<Entry>, String, Option<String>) = match target {
        UndoTarget::Batch(batch) => {
            let undone: Option<Option<String>> = tx
                .query_row(
                    "SELECT undone_by FROM note_batches b WHERE b.id=? AND b.space_slot=1
                     AND NOT EXISTS(SELECT 1 FROM note_journal j JOIN notes n ON n.id=j.note_id
                                    WHERE j.batch_id=b.id AND n.space_slot<>1)",
                    [batch],
                    |r| r.get(0),
                )
                .optional()?;
            match undone {
                None => {
                    return Err(NoteError::invalid("batch", "no such journal batch").into());
                }
                Some(Some(by)) => {
                    return Err(NoteError::conflict(format!(
                        "batch {batch} was already undone by {by}; undo {by} to redo it"
                    ))
                    .into());
                }
                Some(None) => {}
            }
            // Undoing an open vacuum batch ends it first, so no later action joins it.
            let vacuum: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM vacuum_batches WHERE batch_id=?)",
                [batch],
                |r| r.get(0),
            )?;
            if vacuum {
                super::vacuum::close(tx, batch, now, "undone", None)?;
            }
            let entries = tx
                .prepare(
                    "SELECT id,note_id,op,before,after FROM note_journal WHERE batch_id=? ORDER BY id DESC",
                )?
                .query_map([batch], read)?
                .collect::<rusqlite::Result<_>>()?;
            (entries, batch.clone(), Some(batch.clone()))
        }
        UndoTarget::Journal(id) => {
            let entry = tx
                .query_row(
                    "SELECT j.id,j.note_id,j.op,j.before,j.after FROM note_journal j
                     JOIN note_batches b ON b.id=j.batch_id AND b.space_slot=1
                     JOIN notes n ON n.id=j.note_id AND n.space_slot=1 WHERE j.id=?",
                    [id],
                    read,
                )
                .optional()?
                .ok_or_else(|| NoteError::invalid("journal", "no such journal entry"))?;
            (vec![entry], format!("j-{id}"), None)
        }
    };
    let batch = begin_batch(tx, author, "undo", now)?;
    let mut report = UndoReport {
        batch: batch.clone(),
        ..UndoReport::default()
    };
    // An entry whose restored state would collide with a still-live note (same text or
    // tracker id) is retried once after the others, so undoing a supersede brings the old
    // note back after its replacement left the live set.
    let mut deferred = Vec::new();
    for (pass, list) in [entries, Vec::new()].into_iter().enumerate() {
        let list = if pass == 0 {
            list
        } else {
            std::mem::take(&mut deferred)
        };
        for (entry, note, op, before, after) in list {
            let current = snapshot(tx, note)?;
            let expected: Option<Snapshot> =
                after.as_deref().map(serde_json::from_str).transpose()?;
            // Anchor positions and the stale flag belong to refreshes, not to the entry.
            let unchanged = match (&current, &expected) {
                (Some(current), Some(expected)) => {
                    super::stale::untracked(current) == super::stale::untracked(expected)
                }
                _ => false,
            };
            if !unchanged {
                let later: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT op,at FROM note_journal WHERE note_id=? AND id>? ORDER BY id DESC LIMIT 1",
                        params![note, entry],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                report.conflicts.push(match later {
                    Some((op, at)) => format!(
                        "note-{note}: changed after this entry by {op} at {}",
                        super::date(at)
                    ),
                    None => format!("note-{note}: current state differs from the journal"),
                });
                continue;
            }
            let Some(current) = current else { continue };
            let restored = match before.as_deref() {
                Some(json) => serde_json::from_str::<Snapshot>(json)?,
                None => {
                    let mut gone = current.clone();
                    gone.state = State::Forgotten.as_str().to_owned();
                    gone.withdrawn = false;
                    gone.updated_at = now;
                    gone
                }
            };
            check_restore(tx, note, &restored)?;
            tx.execute_batch("SAVEPOINT undo_entry")?;
            let applied = store(tx, &restored).and_then(|()| {
                journal(
                    tx,
                    (&batch, now),
                    "undo",
                    note,
                    Some(&format!("undo {label}")),
                    Some(&current),
                    Some(&restored),
                )
            });
            match applied {
                Ok(()) => {
                    tx.execute_batch("RELEASE undo_entry")?;
                    report.restored.push(note);
                }
                Err(error)
                    if error.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
                        e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
                    }) =>
                {
                    tx.execute_batch("ROLLBACK TO undo_entry; RELEASE undo_entry")?;
                    if pass == 0 {
                        deferred.push((entry, note, op, before, after));
                    } else {
                        report.conflicts.push(format!(
                            "note-{note}: restoring it would duplicate a live note"
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    tx.execute(
        "UPDATE note_batches SET summary=? WHERE id=?",
        params![
            format!(
                "undo {label}: {} restored, {} conflicts",
                report.restored.len(),
                report.conflicts.len()
            ),
            batch
        ],
    )?;
    if let Some(original) = original {
        tx.execute(
            "UPDATE note_batches SET undone_by=? WHERE id=?",
            params![batch, original],
        )?;
    }
    Ok(report)
}

/// Open an `IMMEDIATE` write transaction on the notes store.
pub fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?)
}
