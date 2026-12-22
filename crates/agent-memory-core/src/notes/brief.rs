//! The general-space memory brief: a compact, deterministic digest of the notes an agent should not
//! lose after a context compaction or in a fresh session.
//!
//! Pure SQLite reads of `notes.sqlite`; no index and no embedding calls. The text is plain
//! English, bounded by a byte budget, and carries a digest of what it includes so a deliverer
//! can skip a brief it already showed.
//!
//! The general brief shows few entries with whole titles and drops entries rather than cutting
//! them further. A brief focused by task, repository or path puts owner decisions and critical
//! constraints before task evidence and shortens detail before dropping entries. Both count
//! dependency warnings omitted for space.

use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

mod focus;
mod topic;
pub use focus::Focus;
use focus::valid_path;
pub use topic::{FileFocus, TOPIC_BUDGET};

/// Default byte budget of the brief.
pub const DEFAULT_BUDGET: usize = 1800;
/// Smallest budget that still holds the header and the pointer line.
pub const MIN_BUDGET: usize = 256;
/// Largest budget a caller may ask for.
pub const MAX_BUDGET: usize = 16_384;

/// Longest title of the general brief; note titles are limited to 120 characters.
const GENERAL_TITLE_CHARS: usize = 120;
/// Longest shown title of a focused brief, and the shorter limit applied before items are
/// dropped.
const TITLE_CHARS: usize = 100;
const SHORT_TITLE_CHARS: usize = 80;
/// Items every non-empty section keeps while the budget allows anything at all.
const FLOOR: usize = 2;
const DECISION_DAYS: i64 = 7;
/// Last line of the general brief: how to get the notes of one task, with or without MCP.
pub const MORE: &str = "For your task: memory_brief(query=\"…\", files=[…]) or `agent-memory brief \"…\" --file <path>`.";

/// Heading of the stale notes a focused brief names, and how many it names at most.
const STALE_HEADING: &str = "Stale notes for this focus (check before relying):";
const STALE_SHOWN: usize = 5;

/// Most items each section shows by default.
const CAPS: [(&str, usize); 7] = [
    ("Conventions", 4),
    ("Gotchas", 2),
    ("Tasks in progress", 4),
    ("Urgent open tasks", 2),
    ("Recent decisions", 2),
    ("Facts", 2),
    ("Task focus", 12),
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
    /// Explicit focus, if one is available.
    pub focus: Focus<'a>,
    /// Branch checked out in the caller's directory, when it is a topic branch.
    pub branch: Option<&'a str>,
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
    /// Reason this note was selected for an explicit focus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Recorded origin and freshness of the evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    /// Active dependency warnings shown with the entry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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
    /// The focus that was applied, absent for the general brief.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<Value>,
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
    reason: Option<&'static str>,
    provenance: Option<String>,
    warnings: Vec<String>,
    warning_count: usize,
    /// Cut text between words, as the general brief does.
    words: bool,
    /// A `must` rule that applies to the caller's repository.
    mandatory: bool,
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
            reason: None,
            provenance: None,
            warnings: Vec::new(),
            warning_count: 0,
            words: false,
            mandatory: false,
        }
    }

    /// At most `limit` characters of a text of this item.
    fn cut(&self, text: &str, limit: usize) -> String {
        if self.words {
            cut_words(text, limit)
        } else {
            cut(text, limit)
        }
    }

    /// The text line with titles cut to `limit` characters.
    fn line(&self, limit: usize) -> String {
        let title = self.cut(&self.title, limit);
        let id = self.id;
        let mut line = match self.kind {
            Kind::Rule => format!("- {title} [note-{id}]"),
            Kind::Gotcha => match &self.workaround {
                Some(fix) => format!(
                    "- {title} [note-{id}] → {}",
                    self.cut(fix, limit.saturating_mul(3) / 4)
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
        };
        if let (Some(reason), Some(provenance)) = (self.reason, &self.provenance) {
            let _ = write!(line, " · {reason} · {}", cut(provenance, limit));
        }
        for warning in &self.warnings {
            let _ = write!(line, "\n  ! {}", self.cut(warning, limit.max(64)));
        }
        line
    }

    fn entry(&self, limit: usize) -> Entry {
        Entry {
            id: format!("note-{}", self.id),
            title: self.cut(&self.title, limit),
            strength: self.strength.clone(),
            workaround: self
                .workaround
                .as_deref()
                .map(|fix| self.cut(fix, limit.saturating_mul(3) / 4)),
            status: self.status.clone(),
            priority: self.priority.clone(),
            assignee: self.assignee.clone(),
            severity: self.severity.clone(),
            reason: self.reason,
            provenance: self.provenance.as_deref().map(|text| cut(text, limit)),
            warnings: self
                .warnings
                .iter()
                .map(|warning| self.cut(warning, limit.max(64)))
                .collect(),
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
    /// What the section says about the entries it does not show.
    omitted: Omitted,
}

/// How a section accounts for entries that did not fit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Omitted {
    /// A `(+K more)` line, even without a shown entry.
    Counted,
    /// A `(+K more)` line after shown entries. A section without any gives up its place, and
    /// gets the bare count back only when space is left.
    Trailing,
    /// The count and the exact way to list the category: rules and decisions must not
    /// disappear unnoticed.
    Listed(&'static str),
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
            omitted: Omitted::Counted,
        }
    }

    /// A section of the general brief: whole words, and the count of omitted rules and
    /// decisions names the command that lists them.
    fn general(name: &'static str, mut items: Vec<Item>) -> Self {
        for item in &mut items {
            item.words = true;
        }
        Self {
            omitted: match name {
                "Conventions" => Omitted::Listed("convention"),
                "Recent decisions" => Omitted::Listed("decision"),
                _ => Omitted::Trailing,
            },
            ..Self::new(name, items)
        }
    }

    /// Whether the section appears: it has notes (shown or counted in its marker).
    fn shown(&self) -> bool {
        !self.hidden
            && !self.items.is_empty()
            && (self.omitted != Omitted::Trailing || self.keep > 0)
    }

    /// The line after the shown items that counts the others.
    fn marker(&self) -> Option<String> {
        match (self.items.len() - self.keep, self.omitted) {
            (0, _) => None,
            (more, Omitted::Counted | Omitted::Trailing) => Some(format!("(+{more} more)")),
            (more, Omitted::Listed(category)) => Some(format!(
                "(+{more} more: memory_note_list(category={category}) or \
                 `agent-memory notes list --category {category}`)"
            )),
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

/// Build the brief, or `None` when general has no live notes. A focus with a phrase or files,
/// or a task asked for its page, gives the task brief instead, which says so when no note is
/// relevant.
pub fn build(conn: &Connection, options: &Options<'_>) -> Result<Option<Brief>> {
    let Focus {
        query,
        files,
        task,
        task_page,
        ..
    } = options.focus;
    if query.is_some_and(|query| !query.trim().is_empty()) || !files.is_empty() {
        return topic::build(conn, options).map(Some);
    }
    if task_page && task.is_some() {
        return topic::task(conn, options).map(Some);
    }
    let live: i64 = conn.query_row(
        "SELECT count(*) FROM notes WHERE space_slot=1 AND state IN ('active','unverified')",
        [],
        |r| r.get(0),
    )?;
    if live == 0 {
        return Ok(None);
    }
    let repo = options.repo;
    let since = options.now - DECISION_DAYS * 86_400_000;
    let selection = focus::select(conn, options)?;
    let focused = selection.is_some();
    // A focused brief names its own stale notes; workspace-wide counts would repeat for
    // changes that do not concern it.
    let mut stale_lines = Vec::new();
    let mut sections = if let Some(selection) = selection {
        for &id in selection.stale.iter().take(STALE_SHOWN) {
            stale_lines.push((id, topic::stale_line(conn, id)?));
        }
        selection.sections
    } else {
        let (working, linked) = tasks(conn, "e.status='in_progress'", repo, options.branch)?;
        let rules = conventions(conn, repo)?;
        // Age alone must not push a mandatory rule off the page: every one that applies here
        // is kept while the budget allows.
        let mandatory = rules.iter().filter(|rule| rule.mandatory).count();
        let mut ruled = Section::general("Conventions", rules);
        ruled.keep = ruled.keep.max(mandatory);
        let mut sections = vec![
            ruled,
            Section::general("Gotchas", gotchas(conn, repo)?),
            Section::general("Tasks in progress", working),
            Section::general(
                "Urgent open tasks",
                tasks(
                    conn,
                    "e.status='open' AND e.priority IN ('p0','p1')",
                    repo,
                    options.branch,
                )?
                .0,
            ),
            Section::general("Recent decisions", decisions(conn, since)?),
            Section::general("Facts", facts(conn, repo)?),
        ];
        // Work in progress that concerns the caller leads.
        if linked {
            sections[..3].rotate_right(1);
        }
        sections
    };
    for section in &mut sections {
        for item in &mut section.items[..section.keep] {
            let warnings = super::dependencies::warning_lines(conn, item.id)?;
            item.warning_count = warnings.len();
            item.warnings = warnings
                .iter()
                .take(2)
                .map(|warning| flat(warning))
                .collect();
            if warnings.len() > 2 {
                item.warnings.push(format!(
                    "+{} warnings; see note-{}",
                    warnings.len() - 2,
                    item.id
                ));
            }
        }
    }
    let repo = if focused {
        options.focus.repo.or(repo)
    } else {
        repo
    };
    let scope = repo.unwrap_or("all repos");
    // The digest is fixed-width, so the header can be sized before the digest is known.
    let head = |digest: &str| {
        format!(
            "Project memory brief — {} ({scope}) · {live} notes · digest {digest}\n",
            options.workspace
        )
    };
    let tail = if focused {
        "More: memory_show(note-N) or `agent-memory show note-N`.\n".to_owned()
    } else {
        format!("{MORE}\n")
    };
    let fixed = head(&"0".repeat(16)).len() + tail.len();
    let mut limit = if focused {
        TITLE_CHARS
    } else {
        GENERAL_TITLE_CHARS
    };
    let stale_size = |count: usize| {
        if count == 0 {
            0
        } else {
            STALE_HEADING.len()
                + 1
                + stale_lines[..count]
                    .iter()
                    .map(|(_, line)| line.len() + 1)
                    .sum::<usize>()
        }
    };
    let mut stale_kept = stale_lines.len();
    let size = |sections: &[Section], limit: usize| {
        fixed
            + sections.iter().map(|s| s.size(limit)).sum::<usize>()
            + omitted_warning_line(sections).map_or(0, |line| line.len() + 1)
    };
    // The stale list gives up lines before any note loses its place.
    while stale_kept > 0
        && size(&sections, SHORT_TITLE_CHARS) + stale_size(stale_kept) > options.budget
    {
        stale_kept = if stale_kept > 3 { 3 } else { 0 };
        stale_kept = stale_kept.min(stale_lines.len());
    }
    let stale_bytes = stale_size(stale_kept);
    let size = |sections: &[Section], limit: usize| size(sections, limit) + stale_bytes;

    // 1. Shorter titles in a focused brief, before any item goes. General titles stay whole.
    if focused && size(&sections, limit) > options.budget {
        limit = SHORT_TITLE_CHARS;
    }
    // 2. Items from the bottom section up, never below the floor.
    let warned = sections.iter().any(|section| {
        section.items[..section.keep]
            .iter()
            .any(|item| !item.warnings.is_empty())
    });
    if (focused || warned) && size(&sections, limit) > options.budget {
        // Fit the required entries and warnings before spending context on optional detail.
        for compact_limit in [48, 24] {
            if focused && size(&sections, limit) > options.budget {
                limit = compact_limit;
            }
        }
        for section in sections.iter_mut().rev() {
            section.items[..section.keep].sort_by_key(|item| item.warnings.is_empty());
        }
        while size(&sections, limit) > options.budget {
            let candidate = sections.iter_mut().rev().find(|section| {
                section.keep > 0
                    && !matches!(
                        section.name,
                        "Required context" | "Conventions" | "Recent decisions"
                    )
                    && section.items[section.keep - 1].warnings.is_empty()
            });
            if let Some(section) = candidate {
                section.keep -= 1;
            } else if let Some(section) = sections.iter_mut().rev().find(|section| section.keep > 0)
            {
                section.keep -= 1;
            } else {
                break;
            }
        }
    } else {
        // Entries go from the bottom up, never below a floor. In the general brief the rules
        // give way only after the other sections are down to one entry, work in progress
        // keeping two until then.
        let steps: &[(bool, usize, usize)] = if focused {
            &[(false, FLOOR, FLOOR), (false, 1, 1), (false, 0, 0)]
        } else {
            &[
                (false, FLOOR, FLOOR),
                (false, 1, FLOOR),
                (true, FLOOR, FLOOR),
                (false, 1, 1),
                (false, 0, 0),
                (true, 0, 0),
            ]
        };
        for &(rules, floor, working) in steps {
            while size(&sections, limit) > options.budget {
                let candidate = sections.iter_mut().rev().find(|section| {
                    let floor = match section.name {
                        "Tasks in progress" => working,
                        _ => floor,
                    };
                    (focused || (section.name == "Conventions") == rules)
                        && section.keep > floor.min(section.items.len())
                });
                match candidate {
                    Some(section) => section.keep -= 1,
                    None => break,
                }
            }
        }
    }
    // 3. Not even the markers fit: drop sections from the bottom.
    while size(&sections, limit) > options.budget {
        match sections.iter_mut().rev().find(|s| s.shown()) {
            Some(section) => section.hidden = true,
            None => break,
        }
    }

    // 4. Space left over names the sections that lost every entry.
    for at in 0..sections.len() {
        if sections[at].omitted == Omitted::Trailing && sections[at].keep == 0 {
            sections[at].omitted = Omitted::Counted;
            if size(&sections, limit) > options.budget {
                sections[at].omitted = Omitted::Trailing;
            }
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
            if focused || !item.warnings.is_empty() {
                hasher.update(item.line(limit));
            }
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
    if stale_kept > 0 {
        let _ = writeln!(body, "{STALE_HEADING}");
        let lines = &stale_lines[..stale_kept];
        for (_, line) in lines {
            let _ = writeln!(body, "{line}");
            hasher.update(line);
        }
        object.insert(
            "Stale".to_owned(),
            lines
                .iter()
                .map(|(id, line)| json!({"id": format!("note-{id}"), "line": line}))
                .collect(),
        );
    }
    let omitted = omitted_warning_line(&sections);
    if let Some(line) = &omitted {
        let _ = writeln!(body, "{line}");
        hasher.update(line);
    }
    let digest = hex(&hasher.finalize())[..16].to_owned();
    let mut text = format!("{}{body}{tail}", head(&digest));
    if text.len() > options.budget
        && let Some(line) = omitted
    {
        // With an exceptionally small budget or long header, retain the safety notice first.
        text = format!("{line}\n{tail}");
    }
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
        focus: focused.then(|| json!({"task": options.focus.task, "repo": options.focus.repo, "path": options.focus.path})),
        text,
    }))
}

/// Keep the total visible even if every warned note was dropped to satisfy the budget.
fn omitted_warning_line(sections: &[Section]) -> Option<String> {
    let count: usize = sections
        .iter()
        .map(|section| {
            let first = if section.hidden { 0 } else { section.keep };
            section.items[first..]
                .iter()
                .map(|item| item.warning_count)
                .sum::<usize>()
        })
        .sum();
    (count > 0).then(|| format!("Warnings omitted: {count}. Open relevant notes to review."))
}

/// Whitespace collapsed to single spaces: one line.
pub(super) fn flat(text: &str) -> String {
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

/// At most `limit` characters, cut between words and ending in `…` when cut. A single word
/// longer than half the limit is cut inside.
fn cut_words(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit.saturating_sub(1)).collect();
    let next_is_space = text
        .chars()
        .nth(limit.saturating_sub(1))
        .is_some_and(char::is_whitespace);
    let end = match kept.rfind(char::is_whitespace) {
        Some(space) if !next_is_space && space > kept.len() / 2 => space,
        _ => kept.len(),
    };
    format!("{}…", kept[..end].trim_end())
}

/// Whether a note belongs to the caller's repository: its `repo`, or a label of that name.
const MATCHES_REPO: &str = "(?1 IS NOT NULL AND (n.repo=?1
    OR EXISTS(SELECT 1 FROM note_labels l WHERE l.note_id=n.id AND l.label=lower(?1))))";

/// Rank active general conventions by strength, repository match and recency.
/// Rules scoped to another repository come last.
fn conventions(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT n.id,n.revision,n.title,c.strength,
                c.strength='must' AND (?1 IS NULL OR n.repo IS NULL OR n.repo=?1)
         FROM notes n
         JOIN note_convention c ON c.note_id=n.id WHERE n.space_slot=1 AND n.state='active'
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
            r.get::<_, Option<bool>>(4)?.unwrap_or(false),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title, strength, mandatory) = row?;
        let mut item = Item::new(Kind::Rule, id, revision, &title);
        item.strength = strength;
        item.mandatory = mandatory;
        out.push(item);
    }
    Ok(out)
}

/// Rank general gotchas by repository match, severity and recency. A repository
/// selection includes workspace-wide gotchas.
fn gotchas(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT n.id,n.revision,n.title,g.workaround,g.severity FROM notes n
         JOIN note_gotcha g ON g.note_id=n.id
         WHERE n.space_slot=1 AND n.state='active' AND (?1 IS NULL OR n.repo IS NULL OR n.repo=?1)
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

/// Active general tasks matching `filter`: those that name the caller's branch, then those of
/// the caller's repository, each most urgent first. Also whether any task is so linked.
fn tasks(
    conn: &Connection,
    filter: &str,
    repo: Option<&str>,
    branch: Option<&str>,
) -> Result<(Vec<Item>, bool)> {
    let mut statement = conn.prepare(&format!(
        "SELECT n.id,n.revision,n.title,e.status,e.priority,e.assignee,
                (?2 IS NOT NULL AND instr(lower(n.title || ' ' || n.body), lower(?2))>0)
                  AS on_branch,
                coalesce({MATCHES_REPO}
                  OR EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo=?1), 0)
                  AS in_repo
         FROM notes n JOIN note_task e ON e.note_id=n.id
         WHERE n.space_slot=1 AND n.state='active' AND {filter}
         ORDER BY on_branch DESC, in_repo DESC,
                  CASE e.priority WHEN 'p0' THEN 0 WHEN 'p1' THEN 1 WHEN 'p2' THEN 2
                  WHEN 'p3' THEN 3 ELSE 4 END, n.id"
    ))?;
    let mut linked = false;
    let rows = statement.query_map(params![repo, branch], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, bool>(6)? || r.get::<_, bool>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, revision, title, status, priority, assignee, concerns) = row?;
        linked |= concerns;
        let mut item = Item::new(Kind::Task, id, revision, &title);
        item.status = status;
        item.priority = priority;
        item.assignee = assignee
            .map(|text| flat(&text))
            .filter(|text| !text.is_empty());
        out.push(item);
    }
    Ok((out, linked))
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

/// General decisions accepted in the last week, newest first.
fn decisions(conn: &Connection, since: i64) -> Result<Vec<Item>> {
    rules(
        conn,
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_decision d ON d.note_id=n.id
         WHERE n.space_slot=1 AND n.state='active' AND coalesce(d.status,'accepted')='accepted' AND n.created_at>=?1
         ORDER BY n.created_at DESC, n.id DESC",
        [since],
    )
}

/// General facts confirmed by the owner or anchored in the caller's repo, newest first.
fn facts(conn: &Connection, repo: Option<&str>) -> Result<Vec<Item>> {
    rules(
        conn,
        "SELECT n.id,n.revision,n.title FROM notes n
         JOIN note_fact f ON f.note_id=n.id
         WHERE n.space_slot=1 AND n.state='active' AND (n.confirmed_at IS NOT NULL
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
    /// Sixteen hex digits naming the workspace's line. It does not follow the counts, so a
    /// deliverer that skips a digest it already showed prints the line once per context.
    pub digest: String,
    /// The one line.
    pub text: String,
}

/// Count tasks, todos and the review queue, or `None` when general has no live notes. The line
/// shows tasks and todos only: review totals name nothing, and a focused brief lists the stale
/// notes that concern its reader. The digest identifies the workspace, not the totals, which
/// change with every agent's writes and say nothing about the one reading.
pub fn counts(conn: &Connection, workspace: &str) -> Result<Option<Counts>> {
    let (live, unverified, stale): (i64, i64, i64) = conn.query_row(
        "SELECT count(*),coalesce(sum(state='unverified'),0),
                coalesce(sum(stale_since IS NOT NULL),0)
         FROM notes WHERE space_slot=1 AND state IN ('active','unverified')",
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
                 WHERE n.space_slot=1 AND n.state='active' AND e.status=?"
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
    let digest = hex(&Sha256::digest(format!("counts\0{workspace}")))[..16].to_owned();
    let mut text = format!(
        "Memory · {workspace}: tasks {open} open / {in_progress} in progress / {blocked} blocked"
    );
    if backlog > 0 {
        let _ = write!(text, " / {backlog} backlog");
    }
    if todo > 0 {
        let _ = write!(text, " · todo {todo} open");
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
