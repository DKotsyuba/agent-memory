//! Version-pinned research provenance and warnings in general. Authored content and
//! lifecycle state live in the regular notes tables, independently of this graph.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap},
    fmt,
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction, params};
use serde::Serialize;

use crate::{
    redact::{Redactor, safe_identifier},
    reference::{FileRef, Lines, valid_oid, valid_repo},
};

/// An exact note revision. Rechecking this revision leaves its downstream consumers
/// and other revisions of the same note untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoteVersion {
    /// The note's workspace-local ID.
    pub id: i64,
    /// The note's immutable revision number.
    pub revision: i64,
}

impl FromStr for NoteVersion {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (note, revision) = text.split_once('@').context("expected note-N@REVISION")?;
        ensure!(note.starts_with("note-"), "expected note-N@REVISION");
        let id = super::note_id(note)?;
        let revision = revision.parse()?;
        ensure!(revision > 0, "revision must be positive");
        Ok(Self { id, revision })
    }
}

impl fmt::Display for NoteVersion {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "note-{}@{}", self.id, self.revision)
    }
}

/// A version-bound target. A question mark explicitly marks an unknown artifact
/// version in an existing dependency declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A result stored in Memory.
    Note(NoteVersion),
    /// Code at an immutable Git revision, optionally narrowed to inclusive lines.
    Code {
        /// Workspace member repository.
        repo: String,
        /// Full Git object ID when known.
        version: Option<String>,
        /// Repository-relative source path.
        path: String,
        /// Lines used or affected. Omitted means the whole file.
        lines: Option<Lines>,
    },
    /// A workspace-local dataset version, optionally narrowed to inclusive rows.
    Data {
        /// Stable dataset identifier.
        dataset: String,
        /// Immutable dataset version when known.
        version: Option<String>,
        /// Rows used or affected. Omitted means the whole dataset.
        rows: Option<Lines>,
    },
}

impl FromStr for Target {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        ensure!(text.len() <= 1024, "dependency target exceeds 1024 bytes");
        if let Some(code) = text.strip_prefix("code:") {
            let unknown = code.split_once("@?:");
            let placeholder = unknown.map(|(repo, tail)| format!("{repo}@HEAD:{tail}"));
            let file = FileRef::parse(placeholder.as_deref().unwrap_or(code))?;
            ensure!(
                file.part.is_none(),
                "dependency target does not accept a chunk part"
            );
            ensure!(
                unknown.is_some() || matches!(file.rev.len(), 40 | 64) && valid_oid(file.rev, 40),
                "use a full Git object ID or ? for an unknown dependency version"
            );
            return Ok(Self::Code {
                repo: file.repo.to_owned(),
                version: unknown.is_none().then(|| file.rev.to_ascii_lowercase()),
                path: file.path.to_owned(),
                lines: file.lines,
            });
        }
        if let Some(data) = text.strip_prefix("data:") {
            let (dataset, binding) = data.split_once('@').context("expected data:ID@VERSION")?;
            let (version, rows) = match binding.split_once(':') {
                Some((version, rows)) => (version, Some(rows.parse()?)),
                None => (binding, None),
            };
            ensure!(valid_repo(dataset), "invalid dataset identifier");
            ensure!(
                version == "?" || valid_repo(version),
                "invalid dataset version"
            );
            return Ok(Self::Data {
                dataset: dataset.to_owned(),
                version: (version != "?").then(|| version.to_owned()),
                rows,
            });
        }
        Ok(Self::Note(text.parse()?))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let range = match self {
            Self::Note(note) => return write!(out, "{note}"),
            Self::Code {
                repo,
                version,
                path,
                lines,
            } => {
                let version = version.as_deref().unwrap_or("?");
                write!(out, "code:{repo}@{version}:{path}")?;
                lines
            }
            Self::Data {
                dataset,
                version,
                rows,
            } => {
                let version = version.as_deref().unwrap_or("?");
                write!(out, "data:{dataset}@{version}")?;
                rows
            }
        };
        if let Some(range) = range {
            write!(out, ":{}-{}", range.first, range.last)?;
        }
        Ok(())
    }
}

impl Target {
    /// Member repository when this is a code target.
    pub fn repo(&self) -> Option<&str> {
        match self {
            Self::Code { repo, .. } => Some(repo),
            _ => None,
        }
    }

    fn key(&self) -> Resource<'_> {
        match self {
            Self::Note(note) => Resource::Note(*note),
            Self::Code { repo, path, .. } => Resource::Code(repo, path),
            Self::Data { dataset, .. } => Resource::Data(dataset),
        }
    }

    fn artifact(&self) -> Option<(Option<&str>, Option<Lines>)> {
        match self {
            Self::Note(_) => None,
            Self::Code { version, lines, .. } => Some((version.as_deref(), *lines)),
            Self::Data { version, rows, .. } => Some((version.as_deref(), *rows)),
        }
    }

    // Called after indexing by Resource. An unknown version can suggest a match.
    fn matches(&self, issue: &Self) -> Option<bool> {
        let (Some((version, range)), Some((affected_version, affected_range))) =
            (self.artifact(), issue.artifact())
        else {
            return Some(false);
        };
        if version.is_some() && version != affected_version {
            return None;
        }
        if let (Some(left), Some(right)) = (range, affected_range)
            && (left.last < right.first || right.last < left.first)
        {
            return None;
        }
        Some(version.is_none())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Resource<'a> {
    Note(NoteVersion),
    Code(&'a str, &'a str),
    Data(&'a str),
}

/// The semantics of an explicit research link. Existing note links and markdown
/// mentions stay in their ordinary graph and never enter this traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Uses an artifact version.
    UsesVersion,
    /// Draws a conclusion from a specific note revision.
    BasedOn,
    /// Describes a correction.
    Corrects,
    /// Describes a replacement.
    Replaces,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::UsesVersion => "uses_version",
            Self::BasedOn => "based_on",
            Self::Corrects => "corrects",
            Self::Replaces => "replaces",
        }
    }
}

impl FromStr for Kind {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(match text {
            "uses_version" => Self::UsesVersion,
            "based_on" => Self::BasedOn,
            "corrects" => Self::Corrects,
            "replaces" => Self::Replaces,
            _ => anyhow::bail!("use uses_version, based_on, corrects or replaces"),
        })
    }
}

/// Reject missing and non-general revisions alike before reading or mutating the graph.
fn require_note(conn: &Connection, workspace: &str, note: NoteVersion) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_revisions r JOIN notes n ON n.id=r.note_id
            WHERE n.space_slot=1 AND n.workspace=? AND r.note_id=? AND r.revision=?)",
        params![workspace, note.id, note.revision],
        |r| r.get(0),
    )?;
    ensure!(exists, "{note} does not exist in this workspace");
    Ok(())
}

fn checked_target(
    conn: &Connection,
    workspace: &str,
    redactor: &Redactor,
    target: &Target,
) -> Result<String> {
    let text = target.to_string();
    ensure!(
        safe_identifier(redactor, &text),
        "invalid dependency identifier"
    );
    // Parse the canonical form even for a Target constructed by a library caller.
    ensure!(
        &text.parse::<Target>()? == target,
        "invalid dependency target"
    );
    if let Target::Note(note) = target {
        require_note(conn, workspace, *note)?;
    }
    Ok(text)
}

fn checked_reason(redactor: &Redactor, reason: &str) -> Result<String> {
    let reason = redactor.text(
        reason
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str(),
    );
    ensure!(
        !reason.is_empty() && reason.len() <= 512,
        "supply a reason of 1–512 bytes"
    );
    Ok(reason)
}

/// Register or correct a declaration on an existing note revision. Reconciliation
/// is in the caller's write transaction, so readers never observe half an update.
pub fn set_link(
    tx: &Transaction<'_>,
    workspace: &str,
    redactor: &Redactor,
    note: NoteVersion,
    kind: Kind,
    target: &Target,
    present: bool,
) -> Result<()> {
    require_note(tx, workspace, note)?;
    match kind {
        Kind::UsesVersion => ensure!(
            target.artifact().is_some(),
            "uses_version requires code or data"
        ),
        Kind::BasedOn => ensure!(
            matches!(target, Target::Note(_)),
            "based_on requires a note revision"
        ),
        Kind::Corrects | Kind::Replaces => {}
    }
    let target = checked_target(tx, workspace, redactor, target)?;
    let changes = if present {
        tx.execute(
            "INSERT OR IGNORE INTO research_dependencies(workspace,note_id,revision,kind,target)
             VALUES(?,?,?,?,?)",
            params![workspace, note.id, note.revision, kind.as_str(), target],
        )?
    } else {
        let traced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_warnings w, json_each(w.trace) step
               WHERE w.workspace=? AND step.value->>'source'=? AND step.value->>'kind'=?
               AND step.value->>'target'=?)",
            params![workspace, note.to_string(), kind.as_str(), target],
            |r| r.get(0),
        )?;
        ensure!(
            !traced,
            "this link is part of a recorded warning; review the affected cause"
        );
        tx.execute(
            "DELETE FROM research_dependencies WHERE workspace=? AND note_id=? AND revision=?
               AND kind=? AND target=?",
            params![workspace, note.id, note.revision, kind.as_str(), target],
        )?
    };
    if changes > 0 {
        reconcile(tx, workspace)?;
    }
    Ok(())
}

/// Register an issue against an exact artifact or note revision. Repeating the
/// same target and reason returns the existing cause ID.
pub fn register_issue(
    tx: &Transaction<'_>,
    workspace: &str,
    redactor: &Redactor,
    target: &Target,
    reason: &str,
    now: i64,
) -> Result<i64> {
    ensure!(
        !target
            .artifact()
            .is_some_and(|(version, _)| version.is_none()),
        "issue registration requires an exact affected version"
    );
    let target = checked_target(tx, workspace, redactor, target)?;
    let reason = checked_reason(redactor, reason)?;
    let changes = tx.execute(
        "INSERT OR IGNORE INTO research_issues(workspace,target,reason,registered_at) VALUES(?,?,?,?)",
        params![workspace, target, reason, now],
    )?;
    let id = tx.query_row(
        "SELECT id FROM research_issues WHERE workspace=? AND target=? AND reason=?",
        params![workspace, target, reason],
        |r| r.get(0),
    )?;
    if changes > 0 {
        reconcile(tx, workspace)?;
    }
    Ok(id)
}

/// Withdraw a mistaken registration or restore a withdrawn cause. Its reason,
/// trace and per-note reviews remain available for restoration.
pub fn set_issue_status(
    tx: &Transaction<'_>,
    workspace: &str,
    redactor: &Redactor,
    issue: i64,
    restore: bool,
    reason: &str,
    now: i64,
) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM research_issues WHERE id=? AND workspace=?)",
        params![issue, workspace],
        |r| r.get(0),
    )?;
    ensure!(exists, "unknown issue-{issue} in this workspace");
    let reason = checked_reason(redactor, reason)?;
    tx.execute(
        "INSERT INTO research_issue_actions(issue_id,restored,reason,changed_at)
         VALUES(?,?,?,?)",
        params![issue, restore, reason, now],
    )?;
    mark_projection_changed(tx)
}

fn mark_projection_changed(tx: &Connection) -> Result<()> {
    // The resident keys note and search pages by this sequence.
    tx.execute("UPDATE note_counter SET value=value+1 WHERE id=1", [])?;
    Ok(())
}

/// An independent review of one cause for one affected revision.
#[derive(Debug, Clone, Copy)]
pub enum Review {
    /// Evidence of a rerun or other recheck, stored as its own note revision.
    Rechecked(NoteVersion),
    /// A reasoned exclusion for this affected result.
    Excluded,
    /// Undo a prior clearance.
    Reopened,
}

/// Record a review without rewriting the affected note or changing downstream
/// warnings. An exclusion or recheck must carry an explanation.
pub fn review(
    tx: &Transaction<'_>,
    workspace: &str,
    redactor: &Redactor,
    affected: (NoteVersion, i64),
    action: Review,
    reason: &str,
    now: i64,
) -> Result<()> {
    let (note, issue) = affected;
    require_note(tx, workspace, note)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM research_warnings
         WHERE workspace=? AND note_id=? AND revision=? AND issue_id=?)",
        params![workspace, note.id, note.revision, issue],
        |r| r.get(0),
    )?;
    ensure!(exists, "{note} has no dependency warning for issue-{issue}");
    let reason = checked_reason(redactor, reason)?;
    let (action, evidence) = match action {
        Review::Rechecked(evidence) => {
            ensure!(
                evidence != note,
                "recheck evidence must be a separate revision"
            );
            require_note(tx, workspace, evidence)?;
            ("rechecked", Some(evidence.to_string()))
        }
        Review::Excluded => ("excluded", None),
        Review::Reopened => ("reopened", None),
    };
    tx.execute(
        "INSERT INTO research_reviews(issue_id,note_id,revision,action,reason,evidence,reviewed_at)
         VALUES(?,?,?,?,?,?,?)",
        params![issue, note.id, note.revision, action, reason, evidence, now],
    )?;
    mark_projection_changed(tx)
}

#[derive(Debug)]
struct Edge {
    source: NoteVersion,
    kind: String,
    target: Target,
}

/// One step of the stored trace, in dependent-to-source order.
#[derive(Debug, Clone, serde::Deserialize, Serialize, PartialEq, Eq)]
pub struct Step {
    /// Exact dependent note revision.
    pub source: String,
    /// Typed dependency relation.
    pub kind: String,
    /// Pinned dependency target as declared.
    pub target: String,
}

struct Path {
    possible: bool,
    steps: Vec<Step>,
}

/// Rebuild general warnings after a graph change or during maintenance.
/// Exact paths outrank possible paths, then shorter paths win. Review history is
/// independent of this projection and survives repeated reconciliation.
pub fn reconcile(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    let issues: Vec<(i64, String)> = tx
        .prepare_cached("SELECT id,target FROM research_issues WHERE workspace=? ORDER BY id")?
        .query_map([workspace], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if issues.is_empty() {
        return mark_projection_changed(tx);
    }
    let mut notes = tx.prepare_cached(
        "SELECT d.note_id,d.revision,d.kind,d.target
         FROM research_dependencies d JOIN notes n ON n.id=d.note_id AND n.workspace=d.workspace
         WHERE n.space_slot=1 AND d.workspace=?1 AND d.kind IN ('uses_version','based_on')
         UNION ALL
         SELECT m.note_id,m.revision,'same_result','note-' || m.note_id || '@' || m.previous_revision
         FROM research_metadata_revisions m JOIN notes n
           ON n.id=m.note_id AND n.workspace=m.workspace
         WHERE n.space_slot=1 AND m.workspace=?1
         ORDER BY 1,2,3,4",
    )?;
    let mut edges = Vec::new();
    for row in notes.query_map([workspace], |r| {
        Ok((
            NoteVersion {
                id: r.get(0)?,
                revision: r.get(1)?,
            },
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })? {
        let (source, kind, target) = row?;
        let target = target.parse()?;
        if let Target::Note(note) = &target {
            require_note(tx, workspace, *note)?;
        }
        edges.push(Edge {
            source,
            kind,
            target,
        });
    }
    let mut reverse: HashMap<Resource<'_>, Vec<&Edge>> = HashMap::new();
    for edge in &edges {
        reverse.entry(edge.target.key()).or_default().push(edge);
    }
    let mut save = tx.prepare_cached(
        "INSERT INTO research_warnings(workspace,note_id,revision,issue_id,possible,trace)
         VALUES(?,?,?,?,?,?)",
    )?;
    tx.execute(
        "DELETE FROM research_warnings WHERE workspace=?
         AND note_id IN (SELECT id FROM notes WHERE space_slot=1)",
        [workspace],
    )?;
    for (id, target) in issues {
        let target: Target = target.parse()?;
        for (note, path) in walk(&reverse, &target) {
            save.execute(params![
                workspace,
                note.id,
                note.revision,
                id,
                path.possible,
                serde_json::to_string(&path.steps)?
            ])?;
        }
    }
    mark_projection_changed(tx)
}

fn walk(
    reverse: &HashMap<Resource<'_>, Vec<&Edge>>,
    target: &Target,
) -> BTreeMap<NoteVersion, Path> {
    let mut paths = BTreeMap::new();
    let mut queue = BinaryHeap::new();
    let visit = |queue: &mut BinaryHeap<Reverse<(bool, usize, NoteVersion)>>,
                 paths: &mut BTreeMap<NoteVersion, Path>,
                 edge: &Edge,
                 rest: &[Step],
                 possible| {
        let depth = rest.len() + 1;
        if paths
            .get(&edge.source)
            .is_some_and(|known| (known.possible, known.steps.len()) <= (possible, depth))
        {
            return;
        }
        let mut steps = Vec::with_capacity(depth);
        steps.push(Step {
            source: edge.source.to_string(),
            kind: edge.kind.clone(),
            target: edge.target.to_string(),
        });
        steps.extend_from_slice(rest);
        paths.insert(edge.source, Path { possible, steps });
        queue.push(Reverse((possible, depth, edge.source)));
    };
    if let Target::Note(note) = target {
        paths.insert(
            *note,
            Path {
                possible: false,
                steps: Vec::new(),
            },
        );
        queue.push(Reverse((false, 0, *note)));
    } else if let Some(dependents) = reverse.get(&target.key()) {
        for edge in dependents {
            if let Some(possible) = edge.target.matches(target) {
                visit(&mut queue, &mut paths, edge, &[], possible);
            }
        }
    }
    while let Some(Reverse((possible, depth, note))) = queue.pop() {
        let path = &paths[&note];
        if (path.possible, path.steps.len()) != (possible, depth) {
            continue;
        }
        if let Some(dependents) = reverse.get(&Resource::Note(note)) {
            let rest = path.steps.clone();
            for edge in dependents {
                visit(&mut queue, &mut paths, edge, &rest, possible);
            }
        }
    }
    paths
}

pub(crate) fn inherit(
    tx: &Transaction<'_>,
    note: &super::write::Snapshot,
    sources: &[NoteVersion],
) -> Result<()> {
    let mut copied = 0;
    for source in sources {
        copied += copy_links(tx, note, *source)?;
    }
    if copied > 0 {
        reconcile(tx, &note.workspace)?;
    }
    Ok(())
}

fn copy_links(
    tx: &Transaction<'_>,
    note: &super::write::Snapshot,
    source: NoteVersion,
) -> Result<usize> {
    Ok(tx.execute(
        "INSERT OR IGNORE INTO research_dependencies(workspace,note_id,revision,kind,target)
         SELECT workspace,?1,?2,kind,target FROM research_dependencies
         WHERE workspace=?3 AND note_id=?4 AND revision=?5",
        params![
            note.id,
            note.revision,
            note.workspace,
            source.id,
            source.revision
        ],
    )?)
}

/// Exact-duplicate ingestion can revise metadata on the same result. Keep its explicit
/// provenance and existing rechecks, and let a defect registered against the older
/// revision reach the unchanged result without rewriting other notes' pinned references.
pub(crate) fn inherit_exact_duplicate(
    tx: &Transaction<'_>,
    before: &super::write::Snapshot,
    after: &super::write::Snapshot,
) -> Result<()> {
    copy_links(tx, after, before.into())?;
    tx.execute(
        "INSERT INTO research_metadata_revisions(workspace,note_id,revision,previous_revision)
         VALUES(?,?,?,?)",
        params![after.workspace, after.id, after.revision, before.revision],
    )?;
    tx.execute(
        "INSERT INTO research_reviews(issue_id,note_id,revision,action,reason,evidence,reviewed_at)
         SELECT review.issue_id,review.note_id,?1,review.action,review.reason,
                review.evidence,review.reviewed_at
         FROM research_reviews review
         JOIN research_issues issue ON issue.id=review.issue_id AND issue.workspace=?2
         WHERE review.note_id=?3 AND review.revision=?4 AND review.id=(
            SELECT latest.id FROM research_reviews latest
            WHERE latest.issue_id=review.issue_id
              AND latest.note_id=review.note_id AND latest.revision=review.revision
            ORDER BY latest.id DESC LIMIT 1
         )",
        params![after.revision, after.workspace, before.id, before.revision],
    )?;
    reconcile(tx, &after.workspace)
}

impl From<&super::write::Snapshot> for NoteVersion {
    fn from(note: &super::write::Snapshot) -> Self {
        Self {
            id: note.id,
            revision: note.revision,
        }
    }
}

/// One declared relation as written on a particular revision.
#[derive(Debug, Clone, Serialize)]
pub struct Link {
    /// Explicit relation type.
    pub kind: String,
    /// Pinned dependency target.
    pub target: String,
}

/// Declared relations on one general revision.
pub fn links(conn: &Connection, note: NoteVersion) -> Result<Vec<Link>> {
    Ok(conn
        .prepare_cached(
            "SELECT d.kind,d.target FROM notes n JOIN research_dependencies d
         ON d.workspace=n.workspace AND d.note_id=n.id
         WHERE n.space_slot=1 AND n.id=? AND d.revision=?
           AND (d.target NOT LIKE 'note-%' OR EXISTS (
             SELECT 1 FROM notes target
             WHERE target.id=CAST(substr(d.target,6) AS INTEGER) AND target.space_slot=1
               AND target.workspace=n.workspace))
         ORDER BY d.kind,d.target",
        )?
        .query_map(params![note.id, note.revision], |r| {
            Ok(Link {
                kind: r.get(0)?,
                target: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn write_warnings(out: &mut String, conn: &Connection, note: NoteVersion) -> Result<()> {
    use std::fmt::Write as _;
    for warning in warnings(conn, note.id, Some(note.revision))? {
        let _ = writeln!(out, "{}", warning.detail());
    }
    Ok(())
}

pub(crate) fn write_links(out: &mut String, conn: &Connection, note: NoteVersion) -> Result<()> {
    use std::fmt::Write as _;
    for link in links(conn, note)? {
        let _ = writeln!(out, "Dependency · {} · {}", link.kind, link.target);
    }
    Ok(())
}

/// One unresolved issue affecting the selected revision.
#[derive(Debug, Clone, Serialize)]
pub struct Warning {
    /// Issue ID, accepted by the review action.
    pub issue: i64,
    /// An unknown artifact version makes this a candidate for review.
    pub possible: bool,
    /// Exact issue target.
    pub target: String,
    /// Redacted registration reason.
    pub reason: String,
    /// Traversal towards the issue.
    pub trace: Vec<Step>,
}

impl Warning {
    /// A compact line for a list, search result, or brief.
    pub fn line(&self) -> String {
        let label = self.label();
        fn shorten(text: &str, budget: usize) -> String {
            let prefix = crate::chunk::prefix(text, budget);
            if prefix.len() == text.len() {
                prefix.to_owned()
            } else {
                format!("{prefix}…")
            }
        }
        format!(
            "{label} · issue-{} · {} · {}",
            self.issue,
            shorten(&self.target, 130),
            shorten(&self.reason, 110)
        )
    }

    /// The pinned provenance trail from the affected note back to the cause.
    pub fn detail(&self) -> String {
        let label = self.label();
        let mut text = format!(
            "{label} · issue-{} · {} · {}",
            self.issue, self.target, self.reason
        );
        for step in &self.trace {
            use std::fmt::Write as _;
            let _ = write!(text, "\n  {} {} {}", step.source, step.kind, step.target);
        }
        text
    }

    fn label(&self) -> &'static str {
        if self.possible {
            "Possible dependency"
        } else {
            "Needs recheck"
        }
    }
}

/// General-space causes on one revision, or the note's current revision when omitted.
pub fn warnings(conn: &Connection, id: i64, revision: Option<i64>) -> Result<Vec<Warning>> {
    // Checkpoint evidence can pin a read-only v5 snapshot without migrating it.
    // Every note in that schema belongs to general.
    let scope = if !conn.is_autocommit()
        && conn
            .prepare_cached("PRAGMA user_version")?
            .query_row([], |r| r.get::<_, i32>(0))?
            == 5
    {
        ""
    } else {
        "AND n.space_slot=1"
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT i.id,w.possible,i.target,i.reason,w.trace
         FROM notes n
         JOIN research_warnings w ON w.workspace=n.workspace AND w.note_id=n.id
            AND w.revision=coalesce(?2,n.revision)
         JOIN research_issues i ON i.id=w.issue_id AND i.workspace=w.workspace
         WHERE n.id=?1 {scope} AND {ACTIVE_WARNING}
         ORDER BY w.possible,i.id"
    ))?;
    let mut out = Vec::new();
    for row in stmt.query_map(params![id, revision], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get::<_, String>(4)?,
        ))
    })? {
        let (issue, possible, target, reason, trace) = row?;
        out.push(Warning {
            issue,
            possible,
            target,
            reason,
            trace: serde_json::from_str(&trace)?,
        });
    }
    Ok(out)
}

/// A compact line per active cause on the current revision.
pub fn warning_lines(conn: &Connection, note_id: i64) -> Result<Vec<String>> {
    Ok(warnings(conn, note_id, None)?
        .iter()
        .map(Warning::line)
        .collect())
}

// These projections use the same definition of an active warning.
pub(crate) const ACTIVE_WARNING: &str = "coalesce((SELECT r.action FROM research_reviews r
      WHERE r.issue_id=w.issue_id AND r.note_id=w.note_id AND r.revision=w.revision
      ORDER BY r.id DESC LIMIT 1),'reopened')='reopened'
      AND coalesce((SELECT a.restored FROM research_issue_actions a
        WHERE a.issue_id=w.issue_id ORDER BY a.id DESC LIMIT 1),1)=1";

pub(crate) fn affected_clause() -> String {
    format!(
        "EXISTS(SELECT 1 FROM research_warnings w WHERE w.workspace=n.workspace
        AND w.note_id=n.id AND w.revision=n.revision AND {ACTIVE_WARNING})"
    )
}

/// Current affected general note refs. Consumers can omit these from automatic evidence.
pub fn affected_refs(conn: &Connection, workspace: &str) -> Result<Vec<String>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT 'note-' || n.id FROM notes n WHERE n.space_slot=1 AND n.workspace=?
            AND n.state IN ('active','unverified') AND {}",
            affected_clause()
        ))?
        .query_map([workspace], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Count visible affected general notes in the workspace.
pub fn affected_count(conn: &Connection, workspace: &str) -> Result<i64> {
    Ok(conn.query_row(
        &format!(
            "SELECT count(*) FROM notes n WHERE n.space_slot=1 AND n.workspace=?
            AND n.state IN ('active','unverified') AND {}",
            affected_clause()
        ),
        [workspace],
        |r| r.get(0),
    )?)
}
