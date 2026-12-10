//! The project memory brief: a compact, deterministic digest of the notes an agent should not
//! lose after a context compaction or in a fresh session.
//!
//! Pure SQLite reads of `notes.sqlite`; no index and no embedding calls. The text is plain
//! English, bounded by a byte budget, and carries a digest of what it includes so a deliverer
//! can skip a brief it already showed.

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

const TITLE_CHARS: usize = 100;
const GOTCHAS: usize = 5;
const FACTS: usize = 5;
const DECISION_DAYS: i64 = 7;
const MORE: &str = "More: memory_note_list(category=…) / memory_search.";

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

/// One note in a section.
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
    #[serde(skip)]
    revision: i64,
    #[serde(skip)]
    line: String,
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

struct Section {
    name: &'static str,
    entries: Vec<Entry>,
    /// Lines kept after budget trimming.
    keep: usize,
    /// Dropped entirely, marker included, when even the markers do not fit.
    hidden: bool,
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
        Section::new("Conventions", conventions(conn)?),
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
    let review = review_line(unverified, stale);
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
    let review_bytes = review.as_ref().map_or(0, |line| line.len() + 1);
    let mut keep_review = review.is_some();

    // Trim from the bottom section upward, one line at a time, until the text fits.
    let size = |sections: &[Section], keep_review: bool| {
        fixed
            + sections.iter().map(Section::size).sum::<usize>()
            + if keep_review { review_bytes } else { 0 }
    };
    while size(&sections, keep_review) > options.budget {
        if keep_review {
            keep_review = false;
        } else if let Some(section) = sections.iter_mut().rev().find(|s| s.keep > 0) {
            section.keep -= 1;
        } else {
            break;
        }
    }
    // A section with every line trimmed still announces what it holds, if that fits.
    // Otherwise the marker-only sections drop out from the bottom.
    while size(&sections, keep_review) > options.budget {
        match sections.iter_mut().rev().find(|s| s.keep == 0 && s.shown()) {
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
        let kept = &section.entries[..section.keep];
        for entry in kept {
            let _ = writeln!(body, "{}", entry.line);
            hasher.update(format!(":{}@{}", entry.id, entry.revision));
        }
        let trimmed = section.entries.len() - section.keep;
        if trimmed > 0 {
            let _ = writeln!(body, "(+{trimmed} more)");
            hasher.update(format!("+{trimmed}"));
        }
        if !kept.is_empty() {
            object.insert(section.name.to_owned(), serde_json::to_value(kept)?);
        }
    }
    if keep_review && let Some(line) = &review {
        let _ = writeln!(body, "{line}");
        hasher.update(format!("review {unverified} {stale}"));
        object.insert(
            "Review".to_owned(),
            json!([{"unverified": unverified, "stale": stale}]),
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

impl Section {
    fn new(name: &'static str, entries: Vec<Entry>) -> Self {
        let keep = entries.len();
        Self {
            name,
            entries,
            keep,
            hidden: false,
        }
    }

    /// Whether the section appears: it has lines or a trimmed-lines marker.
    fn shown(&self) -> bool {
        !self.hidden && !self.entries.is_empty()
    }

    /// Bytes the section adds to the text.
    fn size(&self) -> usize {
        if !self.shown() {
            return 0;
        }
        let lines: usize = self.entries[..self.keep]
            .iter()
            .map(|e| e.line.len() + 1)
            .sum();
        let marker = match self.entries.len() - self.keep {
            0 => 0,
            trimmed => format!("(+{trimmed} more)\n").len(),
        };
        self.name.len() + 2 + lines + marker
    }
}

/// `Review:` line of the unverified and stale counts, when either is above zero.
fn review_line(unverified: i64, stale: i64) -> Option<String> {
    let mut parts = Vec::new();
    if unverified > 0 {
        parts.push(format!("{unverified} unverified"));
    }
    if stale > 0 {
        parts.push(format!("{stale} stale"));
    }
    (!parts.is_empty()).then(|| format!("Review: {}", parts.join(", ")))
}

/// One line of at most [`TITLE_CHARS`] characters.
fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= TITLE_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(TITLE_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

fn entry(id: i64, revision: i64, title: &str, line: impl FnOnce(&str) -> String) -> Entry {
    let title = one_line(title);
    Entry {
        id: format!("note-{id}"),
        line: line(&title),
        title,
        strength: None,
        workaround: None,
        status: None,
        priority: None,
        assignee: None,
        severity: None,
        revision,
    }
}

/// All active conventions, `must` before `should`, then oldest first.
fn conventions(conn: &Connection) -> Result<Vec<Entry>> {
    let mut statement = conn.prepare_cached(
        "SELECT n.id,n.revision,n.title,c.strength FROM notes n
         JOIN note_convention c ON c.note_id=n.id WHERE n.state='active'
         ORDER BY (c.strength='must') DESC, n.id",
    )?;
    let rows = statement.query_map([], |r| {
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
        let mut item = entry(id, revision, &title, |t| format!("- {t} [note-{id}]"));
        item.strength = strength;
        out.push(item);
    }
    Ok(out)
}

/// Top gotchas: high severity first, then newest. With a repo: that repo's and the
/// workspace-wide ones.
fn gotchas(conn: &Connection, repo: Option<&str>) -> Result<Vec<Entry>> {
    let mut statement = conn.prepare_cached(
        "SELECT n.id,n.revision,n.title,g.workaround,g.severity FROM notes n
         JOIN note_gotcha g ON g.note_id=n.id
         WHERE n.state='active' AND (?1 IS NULL OR n.repo IS NULL OR n.repo=?1)
         ORDER BY CASE g.severity WHEN 'high' THEN 0 WHEN 'med' THEN 1 WHEN 'low' THEN 2 ELSE 3 END,
                  n.updated_at DESC, n.id DESC
         LIMIT ?2",
    )?;
    let rows = statement.query_map(params![repo, GOTCHAS as i64], |r| {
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
        let workaround = workaround
            .map(|text| one_line(&text))
            .filter(|text| !text.is_empty());
        let mut item = entry(id, revision, &title, |t| match &workaround {
            Some(fix) => format!("- {t} [note-{id}] → {fix}"),
            None => format!("- {t} [note-{id}]"),
        });
        item.workaround = workaround;
        item.severity = severity;
        out.push(item);
    }
    Ok(out)
}

/// Active tasks matching `filter`, most urgent first.
fn tasks(conn: &Connection, filter: &str) -> Result<Vec<Entry>> {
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
        let assignee = assignee
            .map(|text| one_line(&text))
            .filter(|text| !text.is_empty());
        let state = status.clone().unwrap_or_default();
        let mut item = entry(id, revision, &title, |t| {
            let who = assignee
                .as_deref()
                .map(|a| format!(", {a}"))
                .unwrap_or_default();
            format!("- note-{id} {t} ({state}{who})")
        });
        item.status = status;
        item.priority = priority;
        item.assignee = assignee;
        out.push(item);
    }
    Ok(out)
}

/// Decisions accepted in the last week, newest first.
fn decisions(conn: &Connection, since: i64) -> Result<Vec<Entry>> {
    let mut statement = conn.prepare_cached(
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_decision d ON d.note_id=n.id
         WHERE n.state='active' AND coalesce(d.status,'accepted')='accepted' AND n.created_at>=?1
         ORDER BY n.created_at DESC, n.id DESC",
    )?;
    let rows = statement.query_map([since], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title) = row?;
        out.push(entry(id, revision, &title, |t| {
            format!("- {t} [note-{id}]")
        }));
    }
    Ok(out)
}

/// Owner-confirmed facts, and facts anchored in the caller's repo; newest first.
fn facts(conn: &Connection, repo: Option<&str>) -> Result<Vec<Entry>> {
    let mut statement = conn.prepare_cached(
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_fact f ON f.note_id=n.id
         WHERE n.state='active' AND (n.confirmed_at IS NOT NULL
            OR (?1 IS NOT NULL AND (n.repo=?1
                OR EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo=?1))))
         ORDER BY n.updated_at DESC, n.id DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![repo, FACTS as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title) = row?;
        out.push(entry(id, revision, &title, |t| {
            format!("- {t} [note-{id}]")
        }));
    }
    Ok(out)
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
    let (open, in_progress, blocked) = (
        count("note_task", "open")?,
        count("note_task", "in_progress")?,
        count("note_task", "blocked")?,
    );
    let todo = count("note_todo", "open")?;
    let digest = hex(&Sha256::digest(format!(
        "{workspace}\0{open}\0{in_progress}\0{blocked}\0{todo}\0{unverified}\0{stale}"
    )))[..16]
        .to_owned();
    let mut text = format!(
        "Memory · {workspace}: tasks {open} open / {in_progress} in progress / {blocked} blocked"
    );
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
