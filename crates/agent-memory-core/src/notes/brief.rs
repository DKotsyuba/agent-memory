//! The project memory brief: a compact, deterministic digest of the notes an agent should not
//! lose after a context compaction or in a fresh session.
//!
//! Pure SQLite reads of `notes.sqlite`; no index and no embedding calls. The text is plain
//! English, bounded by a byte budget, and carries a digest of what it includes so a deliverer
//! can skip a brief it already showed.
//!
//! Every section has a cap and a floor, so a long list in one section cannot starve the
//! others: a section shows at most its cap and, however tight the budget, at least its top
//! two items. Over budget, titles are shortened first, then the review line goes, then
//! the bottom sections shrink toward their floors.

use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Default byte budget of the brief.
pub const DEFAULT_BUDGET: usize = 1800;
/// Smallest budget that still holds the header and the pointer line.
pub const MIN_BUDGET: usize = 256;
/// Largest budget a caller may ask for.
pub const MAX_BUDGET: usize = 16_384;

/// Longest shown title, and the shorter limit applied before items are dropped.
const TITLE_CHARS: usize = 100;
const SHORT_TITLE_CHARS: usize = 80;
/// Items every non-empty section keeps while the budget allows anything at all.
const FLOOR: usize = 2;
const DECISION_DAYS: i64 = 7;
const MORE: &str = "More: memory_note_list(category=…) / memory_search.";
/// Shown once in the full brief, under the `Review:` line, only when stale notes are counted.
pub const STALE_HINT: &str = "Stale: live notes whose anchored code changed since they were written. Triage with memory_note_list(state=stale), then re-anchor with memory_note_update add_links, or supersede or forget them.";

/// Most items each section shows by default.
const CAPS: [(&str, usize); 6] = [
    ("Conventions", 6),
    ("Gotchas", 3),
    ("Tasks in progress", 4),
    ("Urgent open tasks", 3),
    ("Recent decisions", 3),
    ("Facts", 3),
];

/// What to brief.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Workspace name for the header.
    pub workspace: &'a str,
    /// Member repository of the caller's working directory, when it has one.
    pub repo: Option<&'a str>,
    /// Maximum text size in bytes.
    pub budget: usize,
    /// Current unix time in milliseconds (injected for tests).
    pub now: i64,
}

/// One note in a section, as returned in the JSON form.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    /// `note-N`.
    pub id: String,
    /// Title as shown (truncated).
    pub title: String,
    /// Convention strength.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<String>,
    /// Gotcha workaround as shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workaround: Option<String>,
    /// Task status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Task priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Task assignee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Gotcha severity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
}

/// A finished brief.
#[derive(Debug, Clone, Serialize)]
pub struct Brief {
    /// Workspace name.
    pub workspace: String,
    /// Member repository of the caller's directory.
    pub repo: Option<String>,
    /// Sixteen hex digits identifying what the brief includes.
    pub digest: String,
    /// Size of `text` in bytes.
    pub bytes: usize,
    /// Live notes in the workspace.
    pub notes: usize,
    /// Included notes per section, in text order; sections without notes are absent.
    pub sections: Map<String, Value>,
    /// The brief as plain text.
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `- <title> [note-N]`
    Rule,
    /// `- <title> [note-N] → <workaround>`
    Gotcha,
    /// `- note-N <title> (<status>, <assignee>)`
    Task,
}

/// A selected note before its line is laid out.
struct Item {
    kind: Kind,
    id: i64,
    revision: i64,
    title: String,
    workaround: Option<String>,
    strength: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    assignee: Option<String>,
    severity: Option<String>,
}

impl Item {
    fn new(kind: Kind, id: i64, revision: i64, title: &str) -> Self {
        Self {
            kind,
            id,
            revision,
            title: flat(title),
            workaround: None,
            strength: None,
            status: None,
            priority: None,
            assignee: None,
            severity: None,
        }
    }

    /// The text line with titles cut to `limit` characters.
    fn line(&self, limit: usize) -> String {
        let title = cut(&self.title, limit);
        let id = self.id;
        match self.kind {
            Kind::Rule => format!("- {title} [note-{id}]"),
            Kind::Gotcha => match &self.workaround {
                Some(fix) => format!(
                    "- {title} [note-{id}] → {}",
                    cut(fix, limit.saturating_mul(3) / 4)
                ),
                None => format!("- {title} [note-{id}]"),
            },
            Kind::Task => {
                let status = self.status.as_deref().unwrap_or_default();
                match self.assignee.as_deref() {
                    Some(who) => format!("- note-{id} {title} ({status}, {who})"),
                    None => format!("- note-{id} {title} ({status})"),
                }
            }
        }
    }

    fn entry(&self, limit: usize) -> Entry {
        Entry {
            id: format!("note-{}", self.id),
            title: cut(&self.title, limit),
            strength: self.strength.clone(),
            workaround: self
                .workaround
                .as_deref()
                .map(|fix| cut(fix, limit.saturating_mul(3) / 4)),
            status: self.status.clone(),
            priority: self.priority.clone(),
            assignee: self.assignee.clone(),
            severity: self.severity.clone(),
        }
    }
}

struct Section {
    name: &'static str,
    items: Vec<Item>,
    /// Items shown; starts at the section cap.
    keep: usize,
    /// Dropped entirely when even the marker does not fit.
    hidden: bool,
}

impl Section {
    fn new(name: &'static str, items: Vec<Item>) -> Self {
        let cap = CAPS
            .iter()
            .find(|(section, _)| *section == name)
            .map_or(usize::MAX, |(_, cap)| *cap);
        Self {
            name,
            keep: items.len().min(cap),
            items,
            hidden: false,
        }
    }

    /// Whether the section appears: it has notes (shown or counted in its marker).
    fn shown(&self) -> bool {
        !self.hidden && !self.items.is_empty()
    }

    /// The `(+K more)` line, after the shown items.
    fn marker(&self) -> Option<String> {
        match self.items.len() - self.keep {
            0 => None,
            more => Some(format!("(+{more} more)")),
        }
    }

    /// Bytes the section adds to the text with titles cut to `limit`.
    fn size(&self, limit: usize) -> usize {
        if !self.shown() {
            return 0;
        }
        let lines: usize = self.items[..self.keep]
            .iter()
            .map(|item| item.line(limit).len() + 1)
            .sum();
        self.name.len() + 2 + lines + self.marker().map_or(0, |marker| marker.len() + 1)
    }
}

/// Build the brief, or `None` when the workspace has no live notes.
pub fn build(conn: &Connection, options: &Options<'_>) -> Result<Option<Brief>> {
    let live: i64 = conn.query_row(
        "SELECT count(*) FROM notes WHERE state IN ('active','unverified')",
        [],
        |r| r.get(0),
    )?;
    if live == 0 {
        return Ok(None);
    }
    let repo = options.repo;
    let since = options.now - DECISION_DAYS * 86_400_000;
    let mut sections = vec![
        Section::new("Conventions", conventions(conn, repo)?),
        Section::new("Gotchas", gotchas(conn, repo)?),
        Section::new("Tasks in progress", tasks(conn, "e.status='in_progress'")?),
        Section::new(
            "Urgent open tasks",
            tasks(conn, "e.status='open' AND e.priority IN ('p0','p1')")?,
        ),
        Section::new("Recent decisions", decisions(conn, since)?),
        Section::new("Facts", facts(conn, repo)?),
    ];
    let (unverified, stale): (i64, i64) = conn.query_row(
        "SELECT coalesce(sum(state='unverified'),0),
                coalesce(sum(stale_since IS NOT NULL),0)
         FROM notes WHERE state IN ('active','unverified')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let backlog: i64 = conn.query_row(
        "SELECT count(*) FROM notes n JOIN note_task e ON e.note_id=n.id
         WHERE n.state='active' AND e.status='backlog'",
        [],
        |r| r.get(0),
    )?;
    let review = review_line(unverified, stale, backlog);
    // The stale hint belongs to the review line: both go together when the budget is tight.
    let hint = (stale > 0).then_some(STALE_HINT);
    let scope = repo.unwrap_or("all repos");
    // The digest is fixed-width, so the header can be sized before the digest is known.
    let head = |digest: &str| {
        format!(
            "Project memory brief — {} ({scope}) · {live} notes · digest {digest}\n",
            options.workspace
        )
    };
    let tail = format!("{MORE}\n");
    let fixed = head(&"0".repeat(16)).len() + tail.len();
    let review_bytes =
        review.as_ref().map_or(0, |line| line.len() + 1) + hint.map_or(0, |hint| hint.len() + 1);
    let mut keep_review = review.is_some();
    let mut limit = TITLE_CHARS;
    let size = |sections: &[Section], keep_review: bool, limit: usize| {
        fixed
            + sections.iter().map(|s| s.size(limit)).sum::<usize>()
            + if keep_review { review_bytes } else { 0 }
    };

    // 1. Shorter titles, before any item goes.
    if size(&sections, keep_review, limit) > options.budget {
        limit = SHORT_TITLE_CHARS;
    }
    // 2. The review line, then items from the bottom section up, never below the floor.
    if size(&sections, keep_review, limit) > options.budget {
        keep_review = false;
    }
    for floor in [FLOOR, 1, 0] {
        while size(&sections, keep_review, limit) > options.budget {
            match sections
                .iter_mut()
                .rev()
                .find(|section| section.keep > floor.min(section.items.len()))
            {
                Some(section) => section.keep -= 1,
                None => break,
            }
        }
    }
    // 3. Not even the markers fit: drop sections from the bottom.
    while size(&sections, keep_review, limit) > options.budget {
        match sections.iter_mut().rev().find(|s| s.shown()) {
            Some(section) => section.hidden = true,
            None => break,
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(format!("{}\0{scope}\0{live}\0", options.workspace));
    let mut object = Map::new();
    let mut body = String::new();
    for section in sections.iter().filter(|s| s.shown()) {
        let _ = writeln!(body, "{}:", section.name);
        hasher.update(section.name);
        let kept = &section.items[..section.keep];
        for item in kept {
            let _ = writeln!(body, "{}", item.line(limit));
            hasher.update(format!(":{}@{}", item.id, item.revision));
        }
        if let Some(marker) = section.marker() {
            let _ = writeln!(body, "{marker}");
            hasher.update(marker);
        }
        if !kept.is_empty() {
            let entries: Vec<Entry> = kept.iter().map(|item| item.entry(limit)).collect();
            object.insert(section.name.to_owned(), serde_json::to_value(entries)?);
        }
    }
    if keep_review && let Some(line) = &review {
        let _ = writeln!(body, "{line}");
        hasher.update(format!("review {unverified} {stale} {backlog}"));
        if let Some(hint) = hint {
            let _ = writeln!(body, "{hint}");
        }
        object.insert(
            "Review".to_owned(),
            json!([{"unverified": unverified, "stale": stale, "backlog": backlog}]),
        );
    }
    let digest = hex(&hasher.finalize())[..16].to_owned();
    let mut text = format!("{}{body}{tail}", head(&digest));
    if text.len() > options.budget {
        // Not even the header and pointer fit: keep a valid prefix.
        let end = text.floor_char_boundary(options.budget);
        text.truncate(end);
    }
    Ok(Some(Brief {
        workspace: options.workspace.to_owned(),
        repo: repo.map(str::to_owned),
        digest,
        bytes: text.len(),
        notes: usize::try_from(live)?,
        sections: object,
        text,
    }))
}

/// `Review:` line of the unverified and stale counts, with the backlog task count as a
/// one-line pointer (backlog tasks are never listed). `None` when all three are zero.
fn review_line(unverified: i64, stale: i64, backlog: i64) -> Option<String> {
    let mut parts = Vec::new();
    if unverified > 0 {
        parts.push(format!("{unverified} unverified"));
    }
    if stale > 0 {
        parts.push(format!("{stale} stale"));
    }
    let review = (!parts.is_empty()).then(|| format!("Review: {}", parts.join(", ")));
    match (review, backlog > 0) {
        (Some(review), true) => Some(format!("{review} · Backlog: {backlog} tasks")),
        (None, true) => Some(format!("Backlog: {backlog} tasks")),
        (review, false) => review,
    }
}

/// Whitespace collapsed to single spaces: one line.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `limit` characters, ending in `…` when cut.
fn cut(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// Whether a note belongs to the caller's repository: its `repo`, or a label of that name.
const MATCHES_REPO: &str = "(?1 IS NOT NULL AND (n.repo=?1
    OR EXISTS(SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label=lower(?1))))";

/// Active conventions: `must` before `should`, then the caller's repo, then newest. Rules
/// scoped to another repository come last.
fn conventions(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT n.id,n.revision,n.title,c.strength FROM notes n
         JOIN note_convention c ON c.note_id=n.id WHERE n.state='active'
         ORDER BY (?1 IS NOT NULL AND n.repo IS NOT NULL AND n.repo<>?1) ASC,
                  (c.strength='must') DESC, {MATCHES_REPO} DESC,
                  n.updated_at DESC, n.id DESC"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let rows = statement.query_map(params![repo], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title, strength) = row?;
        let mut item = Item::new(Kind::Rule, id, revision, &title);
        item.strength = strength;
        out.push(item);
    }
    Ok(out)
}

/// Gotchas: the caller's repo first, then high severity first, then newest. With a repo:
/// that repo's and the workspace-wide ones.
fn gotchas(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT n.id,n.revision,n.title,g.workaround,g.severity FROM notes n
         JOIN note_gotcha g ON g.note_id=n.id
         WHERE n.state='active' AND (?1 IS NULL OR n.repo IS NULL OR n.repo=?1)
         ORDER BY {MATCHES_REPO} DESC,
                  CASE g.severity WHEN 'high' THEN 0 WHEN 'med' THEN 1 WHEN 'low' THEN 2 ELSE 3 END,
                  n.updated_at DESC, n.id DESC"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let rows = statement.query_map(params![repo], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title, workaround, severity) = row?;
        let mut item = Item::new(Kind::Gotcha, id, revision, &title);
        item.workaround = workaround
            .map(|text| flat(&text))
            .filter(|text| !text.is_empty());
        item.severity = severity;
        out.push(item);
    }
    Ok(out)
}

/// Active tasks matching `filter`, most urgent first.
fn tasks(conn: &Connection, filter: &str) -> Result<Vec<Item>> {
    let mut statement = conn.prepare(&format!(
        "SELECT n.id,n.revision,n.title,e.status,e.priority,e.assignee FROM notes n
         JOIN note_task e ON e.note_id=n.id WHERE n.state='active' AND {filter}
         ORDER BY CASE e.priority WHEN 'p0' THEN 0 WHEN 'p1' THEN 1 WHEN 'p2' THEN 2
                  WHEN 'p3' THEN 3 ELSE 4 END, n.id"
    ))?;
    let rows = statement.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title, status, priority, assignee) = row?;
        let mut item = Item::new(Kind::Task, id, revision, &title);
        item.status = status;
        item.priority = priority;
        item.assignee = assignee
            .map(|text| flat(&text))
            .filter(|text| !text.is_empty());
        out.push(item);
    }
    Ok(out)
}

/// Titles of the simple kinds: id, revision and title.
fn rules(conn: &Connection, sql: &str, bind: impl rusqlite::Params) -> Result<Vec<Item>> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(bind, |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title) = row?;
        out.push(Item::new(Kind::Rule, id, revision, &title));
    }
    Ok(out)
}

/// Decisions accepted in the last week, newest first.
fn decisions(conn: &Connection, since: i64) -> Result<Vec<Item>> {
    rules(
        conn,
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_decision d ON d.note_id=n.id
         WHERE n.state='active' AND coalesce(d.status,'accepted')='accepted' AND n.created_at>=?1
         ORDER BY n.created_at DESC, n.id DESC",
        [since],
    )
}

/// Owner-confirmed facts, and facts anchored in the caller's repo; newest first.
fn facts(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    rules(
        conn,
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_fact f ON f.note_id=n.id
         WHERE n.state='active' AND (n.confirmed_at IS NOT NULL
            OR (?1 IS NOT NULL AND (n.repo=?1
                OR EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo=?1))))
         ORDER BY n.updated_at DESC, n.id DESC",
        params![repo],
    )
}

/// The note counts behind the one-line summary for orchestrator sessions.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Counts {
    /// Workspace name.
    pub workspace: String,
    /// Active tasks with status `open`.
    pub open: i64,
    /// Active tasks with status `in_progress`.
    pub in_progress: i64,
    /// Active tasks with status `blocked`.
    pub blocked: i64,
    /// Active tasks with status `backlog` (recorded wishes, not yet decided).
    pub backlog: i64,
    /// Active todos with status `open`.
    pub todo: i64,
    /// Notes waiting for review.
    pub unverified: i64,
    /// Live notes whose anchored code changed.
    pub stale: i64,
    /// Sixteen hex digits of the counts alone.
    pub digest: String,
    /// The one line.
    pub text: String,
}

/// Count tasks, todos and the review queue, or `None` when the workspace has no live notes.
pub fn counts(conn: &Connection, workspace: &str) -> Result<Option<Counts>> {
    let (live, unverified, stale): (i64, i64, i64) = conn.query_row(
        "SELECT count(*),coalesce(sum(state='unverified'),0),
                coalesce(sum(stale_since IS NOT NULL),0)
         FROM notes WHERE state IN ('active','unverified')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if live == 0 {
        return Ok(None);
    }
    let count = |table: &str, status: &str| -> Result<i64> {
        Ok(conn.query_row(
            &format!(
                "SELECT count(*) FROM notes n JOIN {table} e ON e.note_id=n.id
                 WHERE n.state='active' AND e.status=?"
            ),
            [status],
            |r| r.get(0),
        )?)
    };
    let (open, in_progress, blocked, backlog) = (
        count("note_task", "open")?,
        count("note_task", "in_progress")?,
        count("note_task", "blocked")?,
        count("note_task", "backlog")?,
    );
    let todo = count("note_todo", "open")?;
    let digest = hex(&Sha256::digest(format!(
        "{workspace}\0{open}\0{in_progress}\0{blocked}\0{backlog}\0{todo}\0{unverified}\0{stale}"
    )))[..16]
        .to_owned();
    let mut text = format!(
        "Memory · {workspace}: tasks {open} open / {in_progress} in progress / {blocked} blocked"
    );
    if backlog > 0 {
        let _ = write!(text, " / {backlog} backlog");
    }
    if todo > 0 {
        let _ = write!(text, " · todo {todo} open");
    }
    if unverified > 0 {
        let _ = write!(text, " · unverified {unverified}");
    }
    if stale > 0 {
        let _ = write!(text, " · stale {stale}");
    }
    let _ = write!(text, " · digest {digest}");
    text.push('\n');
    Ok(Some(Counts {
        workspace: workspace.to_owned(),
        open,
        in_progress,
        blocked,
        backlog,
        todo,
        unverified,
        stale,
        digest,
        text,
    }))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
