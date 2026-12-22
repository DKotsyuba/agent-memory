//! The brief for one task: the few live notes that match a free phrase or a list of files,
//! with their text.
//!
//! Selection reads only `notes.sqlite`: the notes FTS index, stored links and symbol anchors.
//! It never fills the page with general notes. A note qualifies when it matches enough of the
//! phrase, is anchored to one of the files, or is named explicitly.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::super::stale::{Shown, outdated_by};
use super::{Brief, Options, cut_words, flat, hex, valid_path};

/// Default byte budget of a brief for a phrase or files. It is larger than the general one:
/// the caller asked for the text of the notes.
pub const TOPIC_BUDGET: usize = 4000;
/// Most notes one brief shows.
const NOTES: usize = 5;
/// Most stale notes named, inline and listed together.
const STALE: usize = 5;
/// Longest phrase read, in characters.
const PHRASE_CHARS: usize = 1000;
/// Most distinct words of a phrase that are searched.
const TERMS: usize = 24;
/// Most files of one brief.
const FILES: usize = 32;
/// Longest shown title.
const TITLE_CHARS: usize = 160;
/// Weight cap of a phrase word that no note contains, so one unknown word cannot hide a
/// good match.
const UNKNOWN_WEIGHT: f64 = 4.0;
/// Smallest share of the phrase weight a match must cover: with two words in the title or
/// labels, with one, and with words in the body only.
const TITLE_COVERAGE: f64 = 0.2;
const HEAD_COVERAGE: f64 = 0.35;
const BODY_COVERAGE: f64 = 0.45;
/// A rule or decision found by text alone leads the page only with this much coverage or a
/// word in its title.
const LEADING_COVERAGE: f64 = 0.6;
/// Most documents chosen by their text alone: they are long reference reading.
const DOCUMENTS: usize = 2;
/// A body longer than this qualifies on its text alone only when a passage holds the words.
const LONG_BODY: i64 = 1500;
/// Lines that make one passage.
const PASSAGE_LINES: usize = 3;
/// A text-only match this far below the best one is dropped.
const CUTOFF: f64 = 0.25;

/// Words that say nothing about the subject of a task.
const STOP_WORDS: &str = "a about add after again all also an and any are as at be been before \
    being but by can change changes code could do does done each file files fix for from get \
    had has have how if implement in into is it its make may more must need needs new no not \
    of on once one only or other our out over please should so some such support task than \
    that the their them then there these they this those to too up update use used using was \
    we were what when where which while who why will with would you your \
    again always each every keep keeps just never now often same still than \
    без более бы был была были было быть вам вас весь во вот все всего всех всё вы где для до \
    его ее её если есть еще ещё же за задача здесь из или им их как код когда кто ли либо мне \
    может мы на над надо наш не него нее неё нет ни них но нужно ну об однако он она они оно \
    от очень по под после при про раз с сделать со так также такой там те тем то того тоже \
    той только том ты уже файл файлы хотя чего чей чем что чтобы чье эта эти это этот этом \
    добавить изменить исправить сделай сделайте почему зачем где какой какая какие каждый \
    каждая каждое снова опять";

/// A file of the focus, as resolved by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFocus<'a> {
    /// Member repository that holds the file, when it is known.
    pub repo: Option<&'a str>,
    /// Repository-relative file or directory.
    pub path: &'a str,
}

/// One searchable word of the phrase.
struct Term {
    word: String,
    /// What a lowercased text must contain to count as a match.
    stem: String,
    /// FTS5 expression for the word and its inflections.
    expression: String,
}

/// What a live note is, without its text.
struct Meta {
    category: String,
    repo: Option<String>,
    body_chars: i64,
    owner: bool,
    stale: bool,
    updated: i64,
    status: Option<String>,
    priority: Option<String>,
    severity: Option<String>,
    strength: Option<String>,
    unverified: bool,
}

impl Meta {
    /// Finished and replaced records are history, not guidance.
    fn closed(&self) -> bool {
        matches!(
            (self.category.as_str(), self.status.as_deref()),
            ("task", Some("done" | "cancelled"))
                | ("todo", Some("done"))
                | ("document", Some("superseded"))
        )
    }

    /// Owner decisions and mandatory conventions, listed before other matches.
    fn binding(&self) -> bool {
        match self.category.as_str() {
            "decision" => {
                self.owner
                    && !self.unverified
                    && self.status.as_deref().unwrap_or("accepted") == "accepted"
            }
            "convention" => !self.unverified && self.strength.as_deref() == Some("must"),
            _ => false,
        }
    }

    /// Kind, status and origin, as shown on the note line.
    fn label(&self) -> String {
        let mut parts = vec![self.category.clone()];
        match self.category.as_str() {
            "task" => parts.extend(
                [self.status.clone(), self.priority.clone()]
                    .into_iter()
                    .flatten(),
            ),
            "convention" => parts.extend(self.strength.clone()),
            "gotcha" => parts.extend(self.severity.as_ref().map(|s| format!("severity {s}"))),
            _ => parts.extend(self.status.clone()),
        }
        if self.owner {
            parts.push("owner".to_owned());
        }
        if self.unverified {
            parts.push("unverified".to_owned());
        }
        parts.join(", ")
    }

    /// Records that warn or constrain weigh a little more than plain history.
    fn weight(&self) -> f64 {
        match self.category.as_str() {
            "gotcha" | "decision" => 1.5,
            "convention" => 1.0,
            "task" | "howto" => 0.5,
            _ => 0.0,
        }
    }
}

/// Why a note was chosen and how strongly.
#[derive(Default)]
struct Match {
    /// Indexes of the phrase words found in the note.
    terms: BTreeSet<usize>,
    /// Those also found in its title or labels.
    head: BTreeSet<usize>,
    /// Strength of the best file, symbol or explicit evidence.
    anchor: f64,
    /// Named by the caller or a prerequisite of the named task.
    explicit: bool,
}

/// A qualified note.
struct Candidate {
    id: i64,
    score: f64,
    /// The note is named, anchored or clearly about the phrase, so a binding one leads.
    sure: bool,
    /// Its title names the subject: the relative cutoff does not drop it.
    titled: bool,
}

/// A note ready to lay out.
struct Card {
    id: i64,
    revision: i64,
    category: String,
    label: String,
    date: String,
    title: String,
    /// Lines of the key text, whitespace collapsed, never empty strings.
    text: Vec<String>,
    file: Option<String>,
    stale: Option<String>,
    warnings: Vec<String>,
    matched: Vec<String>,
}

impl Card {
    /// At most `allowance` characters of the note's text. What binds or warns is read from its
    /// start; a longer record starts where the phrase is answered.
    fn excerpt(&self, terms: &[Term], allowance: usize) -> String {
        let from_start = matches!(self.category.as_str(), "decision" | "convention" | "gotcha");
        passage(&self.text, if from_start { &[] } else { terms }, allowance)
    }

    /// The note with at most `allowance` characters of its text.
    fn render(&self, terms: &[Term], allowance: usize) -> String {
        let mut out = format!(
            "- note-{} [{}] {}: {}",
            self.id,
            self.label,
            self.date,
            cut_words(&self.title, TITLE_CHARS)
        );
        let text = self.excerpt(terms, allowance);
        if !text.is_empty() {
            let _ = write!(out, "\n  {text}");
        }
        if let Some(stale) = &self.stale {
            let _ = write!(out, "\n  stale: {stale}");
        }
        if let Some(file) = &self.file {
            let _ = write!(out, "\n  file: {file}");
        }
        for warning in &self.warnings {
            let _ = write!(out, "\n  ! {}", cut_words(warning, 160));
        }
        out
    }

    /// The JSON form, with the same cuts as the text.
    fn entry(&self, terms: &[Term], allowance: usize) -> Value {
        json!({
            "id": format!("note-{}", self.id),
            "kind": self.category,
            "status": self.label,
            "date": self.date,
            "title": cut_words(&self.title, TITLE_CHARS),
            "text": self.excerpt(terms, allowance),
            "file": self.file,
            "stale": self.stale,
            "matched": self.matched,
            "warnings": self.warnings,
        })
    }
}

/// Build the brief for the phrase and files of `options.focus`.
pub(super) fn build(conn: &Connection, options: &Options<'_>) -> Result<Brief> {
    let focus = options.focus;
    let mut phrase: String = focus
        .query
        .unwrap_or_default()
        .chars()
        .take(PHRASE_CHARS)
        .collect();
    let repo = focus.repo.or(options.repo);
    let metas = metas(conn)?;
    let mut matches: HashMap<i64, Match> = HashMap::new();
    let mut files: Vec<(Option<String>, String)> = Vec::new();
    let mut ignored = 0_usize;
    for file in focus.files.iter().take(FILES) {
        // A colon here is a repository this workspace does not have.
        if valid_path(file.path) && !file.path.contains(':') {
            files.push((file.repo.map(str::to_owned), file.path.to_owned()));
        } else {
            ignored += 1;
        }
    }
    ignored += focus.files.len().saturating_sub(FILES);
    if let Some(path) = focus.path.filter(|path| valid_path(path)) {
        files.push((repo.map(str::to_owned), path.to_owned()));
    }

    // Notes the caller names: `note-N` words of the phrase, the task and its prerequisites.
    for word in phrase.split(|c: char| !(c.is_alphanumeric() || c == '-')) {
        if let Some(id) = word.strip_prefix("note-").and_then(super::super::parse_ref) {
            explicit(&mut matches, id, &metas);
        }
    }
    let task = match focus.task {
        Some(task) => named_task(conn, options.workspace, task)?.ok(),
        None => None,
    };
    if let Some(task) = task {
        explicit(&mut matches, task, &metas);
        for id in prerequisites(conn, task)? {
            explicit(&mut matches, id, &metas);
        }
        let title: String =
            conn.query_row("SELECT title FROM notes WHERE id=?1", [task], |r| r.get(0))?;
        phrase = format!("{phrase} {title}");
    }

    let terms = terms(&phrase);
    let live = metas.len();
    let weights = search_terms(conn, &terms, &metas, &mut matches)?;
    search_symbols(conn, &phrase, &metas, &mut matches)?;
    search_files(conn, &files, &metas, &mut matches)?;
    let found = choose(conn, &terms, &weights, &matches, &metas, &files, repo)?;
    let cards = &found.cards;

    let scope = repo.unwrap_or("all repos");
    let workspace = options.workspace;
    let head = |digest: &str, shown: usize| {
        format!("Task brief — {workspace} ({scope}) · {shown} of {live} notes · digest {digest}\n")
    };
    let tail = "Full note: memory_show(note-N) or `agent-memory show note-N`.\n";
    let mut notice = String::new();
    if ignored > 0 {
        let _ = writeln!(
            notice,
            "Ignored {ignored} file argument(s): pass paths inside a member repository, at most {FILES}."
        );
    }
    if cards.is_empty() {
        let why = if terms.is_empty() && files.is_empty() && matches.is_empty() {
            "The phrase has no searchable words. Pass specific words or the task's files."
        } else {
            "No recorded note matched these words or files. A note may use other words, or the \
             subject may not be recorded: try `memory_search` or `agent-memory search`."
        };
        notice.push_str(why);
        notice.push('\n');
    }

    let room = {
        let fixed = head(&"0".repeat(16), cards.len()).len() + notice.len() + tail.len();
        options.budget.saturating_sub(fixed)
    };
    let mut body = notice;
    let mut sections = Map::new();
    let mut hasher = Sha256::new();
    hasher.update(format!("{workspace}\0{scope}\0"));
    let shown = found.lay(&terms, room, &mut body, &mut sections, &mut hasher);
    hasher.update(&body);
    let digest = hex(&hasher.finalize())[..16].to_owned();
    let mut text = format!("{}{body}{tail}", head(&digest, shown));
    if text.len() > options.budget {
        let end = text.floor_char_boundary(options.budget);
        text.truncate(end);
    }
    Ok(Brief {
        workspace: workspace.to_owned(),
        repo: repo.map(str::to_owned),
        digest,
        bytes: text.len(),
        notes: live,
        sections,
        focus: Some(json!({
            "query": focus.query,
            "files": files.iter().map(|(repo, path)| match repo {
                Some(repo) => format!("{repo}:{path}"),
                None => path.clone(),
            }).collect::<Vec<_>>(),
            "task": focus.task,
        })),
        text,
    })
}

/// The chosen notes of a task brief and the stale ones that did not make the page.
struct Found {
    cards: Vec<Card>,
    stale: Vec<(i64, String)>,
}

impl Found {
    /// Append the notes that fit within `room` bytes to the text, its JSON form and digest.
    /// Returns how many notes the page shows.
    fn lay(
        &self,
        terms: &[Term],
        room: usize,
        body: &mut String,
        sections: &mut Map<String, Value>,
        hasher: &mut Sha256,
    ) -> usize {
        let Self { cards, stale } = self;
        let layout = fit(cards, stale, terms, room);
        let shown = &cards[..layout.notes];
        for card in shown {
            let _ = writeln!(body, "{}", card.render(terms, layout.allowance));
            hasher.update(format!(":{}@{}", card.id, card.revision));
        }
        if !shown.is_empty() {
            sections.insert(
                "Notes".to_owned(),
                shown
                    .iter()
                    .map(|card| card.entry(terms, layout.allowance))
                    .collect(),
            );
        }
        if layout.stale && !stale.is_empty() {
            body.push_str("Also relevant but stale (check before relying):\n");
            for (id, line) in stale {
                let _ = writeln!(body, "{line}");
                hasher.update(format!(":stale {id}"));
            }
            sections.insert(
                "Stale".to_owned(),
                stale
                    .iter()
                    .map(|(id, line)| json!({"id": format!("note-{id}"), "line": line}))
                    .collect(),
            );
        }
        if layout.notes < cards.len() {
            let ids: Vec<String> = cards[layout.notes..]
                .iter()
                .map(|card| format!("note-{}", card.id))
                .collect();
            let _ = writeln!(body, "Also relevant, no room here: {}", ids.join(", "));
        }
        layout.notes
    }
}

/// Rank the matched notes and load the ones to show.
fn choose(
    conn: &Connection,
    terms: &[Term],
    weights: &[(f64, usize)],
    matches: &HashMap<i64, Match>,
    metas: &BTreeMap<i64, Meta>,
    files: &[(Option<String>, String)],
    repo: Option<&str>,
) -> Result<Found> {
    // The caller works in its own repository and in those of the files it names.
    let repos: BTreeSet<&str> = repo
        .into_iter()
        .chain(files.iter().filter_map(|(repo, _)| repo.as_deref()))
        .collect();
    let ranked = rank(conn, terms, weights, matches, metas, &repos)?;
    let mut cards = Vec::new();
    let mut listed = Vec::new();
    let mut documents = 0;
    for candidate in &ranked {
        let unanchored_document = metas
            .get(&candidate.id)
            .is_some_and(|meta| meta.category == "document")
            && matches.get(&candidate.id).is_some_and(|m| m.anchor == 0.0);
        if unanchored_document {
            documents += 1;
            if documents > DOCUMENTS {
                continue;
            }
        }
        if cards.len() < NOTES {
            let matched = matches.get(&candidate.id).map_or_else(Vec::new, |m| {
                m.terms.iter().map(|&i| terms[i].word.clone()).collect()
            });
            if let Some(card) = card(conn, candidate.id, metas, files, matched)? {
                cards.push(card);
            }
        } else if metas.get(&candidate.id).is_some_and(|meta| meta.stale) {
            listed.push(candidate.id);
        }
    }
    let inline = cards.iter().filter(|card| card.stale.is_some()).count();
    let mut stale = Vec::new();
    for id in listed.into_iter().take(STALE.saturating_sub(inline)) {
        stale.push((id, stale_line(conn, id)?));
    }
    Ok(Found { cards, stale })
}

/// Text allowances of the named task, richest first: its opening, then its latest entry.
const TASK_ALLOWANCES: [(usize, usize); 6] = [
    (600, 900),
    (400, 600),
    (250, 400),
    (150, 250),
    (80, 120),
    (0, 0),
];

/// The named task as it heads its page: the note line, what it is and where it stands.
fn task_head(card: &Card, latest: Option<&str>, allowance: (usize, usize)) -> String {
    let mut out = card.render(&[], 0);
    let mut extra = String::new();
    let opening = cut_words(&card.text.join(" "), allowance.0);
    if allowance.0 > 0 && !card.text.is_empty() {
        let _ = write!(extra, "\n  {opening}");
    }
    if let Some(latest) = latest
        && allowance.1 > 0
    {
        let _ = write!(extra, "\n  Latest: {}", cut_words(latest, allowance.1));
    }
    // The text follows the note line, before the stale, file and warning lines.
    let at = out.find('\n').unwrap_or(out.len());
    out.insert_str(at, &extra);
    out
}

/// Resolve `note-N` or a tracker id to a live task or experiment. The error says what the
/// reference is instead.
fn named_task(
    conn: &Connection,
    workspace: &str,
    reference: &str,
) -> Result<std::result::Result<i64, String>> {
    let reference = reference.trim();
    let row = if let Some(id) = reference
        .strip_prefix("note-")
        .and_then(super::super::parse_ref)
    {
        conn.query_row(
            "SELECT id,category FROM notes
             WHERE id=?1 AND space_slot=1 AND state IN ('active','unverified')",
            [id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT id,category FROM notes
             WHERE space_slot=1 AND workspace=?1 AND external_id=?2 COLLATE NOCASE
               AND state IN ('active','unverified')",
            [workspace, reference],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    };
    // The reference is caller text: one short line of it is echoed.
    let shown: String = flat(reference).chars().take(80).collect();
    Ok(match row {
        Some((id, category)) if matches!(category.as_str(), "task" | "experiment") => Ok(id),
        Some((id, category)) => Err(format!(
            "note-{id} is a {category}, not a task or experiment: open it with \
             memory_show(note-{id}) or `agent-memory show note-{id}`."
        )),
        None => Err(format!(
            "No live task or experiment `{shown}` in this workspace. Ask with a phrase \
             instead: memory_brief(query=\"…\") or `agent-memory brief \"…\"`."
        )),
    })
}

/// Notes the task links to or that link to it, its parent and subtasks. Returns the strength
/// of each tie: a document that only mentions the task says little.
fn linked_notes(conn: &Connection, task: i64) -> Result<Vec<(i64, f64)>> {
    let mut statement = conn.prepare_cached(
        "SELECT target.id,k.kind FROM note_links k
           JOIN notes target ON target.space_slot=1 AND k.target='note-' || target.id
           WHERE k.note_id=?1 AND k.target_type='note'
         UNION ALL
         SELECT k.note_id,k.kind FROM note_links k
           WHERE k.target_type='note' AND k.target='note-' || ?1
         UNION ALL
         SELECT note_id,'subtask' FROM note_task WHERE parent=?1
         UNION ALL
         SELECT parent,'parent' FROM note_task WHERE note_id=?1 AND parent IS NOT NULL",
    )?;
    let rows = statement.query_map([task], |r| {
        let kind: String = r.get(1)?;
        Ok((
            r.get::<_, i64>(0)?,
            if kind == "mentions" { 3.0 } else { 50.0 },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The files and globs a note is anchored to.
fn touched_files(conn: &Connection, id: i64) -> Result<Vec<(Option<String>, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT DISTINCT repo,path FROM note_links
         WHERE note_id=?1 AND path IS NOT NULL
           AND target_type IN ('code','file','symbol','path_glob') ORDER BY repo,path",
    )?;
    let rows = statement.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The brief of one named task: the task itself, then the notes tied to it by its links, its
/// files and its title, with the rules that apply to them. It shows no other mandatory rules
/// and never falls back to the general brief.
pub(super) fn task(conn: &Connection, options: &Options<'_>) -> Result<Brief> {
    let focus = options.focus;
    let workspace = options.workspace;
    let repo = focus.repo.or(options.repo);
    let scope = repo.unwrap_or("all repos");
    let metas = metas(conn)?;
    let live = metas.len();
    let applied = json!({"task": focus.task, "repo": focus.repo, "path": focus.path});
    let head = |digest: &str| {
        format!("Task brief — {workspace} ({scope}) · {live} notes · digest {digest}\n")
    };
    let finish = |body: String, mut hasher: Sha256, sections: Map<String, Value>| {
        hasher.update(&body);
        let digest = hex(&hasher.finalize())[..16].to_owned();
        let mut text = format!("{}{body}", head(&digest));
        if text.len() > options.budget {
            let end = text.floor_char_boundary(options.budget);
            text.truncate(end);
        }
        Brief {
            workspace: workspace.to_owned(),
            repo: repo.map(str::to_owned),
            digest,
            bytes: text.len(),
            notes: live,
            sections,
            focus: Some(applied.clone()),
            text,
        }
    };
    let mut hasher = Sha256::new();
    hasher.update(format!("{workspace}\0{scope}\0"));
    let reference = focus.task.unwrap_or_default();
    let id = match named_task(conn, workspace, reference)? {
        Ok(id) => id,
        Err(why) => return Ok(finish(format!("{why}\n"), hasher, Map::new())),
    };

    let mut files = touched_files(conn, id)?;
    files.truncate(FILES);
    if let Some(path) = focus.path.filter(|path| valid_path(path)) {
        files.push((repo.map(str::to_owned), path.to_owned()));
    }
    let Some(card) = card(conn, id, &metas, &files, Vec::new())? else {
        let why = format!("note-{id} cannot be read.\n");
        return Ok(finish(why, hasher, Map::new()));
    };
    let (title, body): (String, String) =
        conn.query_row("SELECT title,body FROM notes WHERE id=?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    // A task body is a journal: `append` adds paragraphs after the description.
    let paragraphs: Vec<String> = body
        .split("\n\n")
        .map(flat)
        .filter(|paragraph| !paragraph.is_empty())
        .collect();
    let latest = paragraphs
        .last()
        .filter(|_| paragraphs.len() > 1)
        .map(String::as_str);
    let mut card = card;
    card.text = paragraphs.first().cloned().into_iter().collect();

    let mut matches: HashMap<i64, Match> = HashMap::new();
    for (other, strength) in linked_notes(conn, id)? {
        if metas.contains_key(&other) {
            let entry = matches.entry(other).or_default();
            entry.anchor = entry.anchor.max(strength);
        }
    }
    let terms = terms(&title);
    let weights = search_terms(conn, &terms, &metas, &mut matches)?;
    search_symbols(conn, &title, &metas, &mut matches)?;
    search_files(conn, &files, &metas, &mut matches)?;
    matches.remove(&id);
    let found = choose(conn, &terms, &weights, &matches, &metas, &files, repo)?;

    let tail = "Full note: memory_show(note-N) or `agent-memory show note-N`.\n";
    let fixed = head(&"0".repeat(16)).len() + tail.len();
    let room = options.budget.saturating_sub(fixed);
    // The task takes at most half of the page while related notes have something to say.
    let share = if found.cards.is_empty() {
        room
    } else {
        room / 2
    };
    let heading = TASK_ALLOWANCES
        .iter()
        .map(|&allowance| task_head(&card, latest, allowance))
        .find(|text| text.len() < share)
        .unwrap_or_else(|| task_head(&card, latest, (0, 0)));
    let mut sections = Map::new();
    let (opening, newest) = TASK_ALLOWANCES[0];
    let mut entry = card.entry(&[], opening);
    entry["latest"] = latest.map(|latest| cut_words(latest, newest)).into();
    sections.insert("Task".to_owned(), Value::Array(vec![entry]));
    let mut body = format!("{heading}\n");
    hasher.update(format!(":task {}@{}", card.id, card.revision));
    if found.cards.is_empty() {
        body.push_str("No other note matched this task's links, files or title.\n");
    } else {
        body.push_str("Related:\n");
        let room = room.saturating_sub(body.len());
        found.lay(&terms, room, &mut body, &mut sections, &mut hasher);
    }
    body.push_str(tail);
    Ok(finish(body, hasher, sections))
}

/// How much of the cards fits: notes, characters of text per note and the stale list.
struct Layout {
    notes: usize,
    allowance: usize,
    stale: bool,
}

/// The richest layout within `room` bytes. Text shrinks before notes go, and three notes
/// stay as long as anything can be said about them.
fn fit(cards: &[Card], stale: &[(i64, String)], terms: &[Term], room: usize) -> Layout {
    let stale_bytes: usize = match stale {
        [] => 0,
        lines => 50 + lines.iter().map(|(_, line)| line.len() + 1).sum::<usize>(),
    };
    let steps: [(usize, &[usize], bool); 5] = [
        (NOTES, &[900, 600, 450, 320, 220], true),
        (4, &[320, 220], true),
        (3, &[220, 160, 100], true),
        (3, &[100, 50, 0], false),
        (2, &[160, 80, 0], false),
    ];
    for (notes, allowances, with_stale) in steps.iter().copied().chain([(1, &[160, 0][..], false)])
    {
        let notes = notes.min(cards.len());
        for &allowance in allowances {
            let mut bytes: usize = cards[..notes]
                .iter()
                .map(|card| card.render(terms, allowance).len() + 1)
                .sum();
            if with_stale {
                bytes += stale_bytes;
            }
            if notes < cards.len() {
                bytes += 40 + 12 * (cards.len() - notes);
            }
            if bytes <= room {
                return Layout {
                    notes,
                    allowance,
                    stale: with_stale,
                };
            }
        }
    }
    Layout {
        notes: 0,
        allowance: 0,
        stale: false,
    }
}

/// The searchable words of a phrase, in order, without repeats and filler.
fn terms(phrase: &str) -> Vec<Term> {
    let stop: BTreeSet<&str> = STOP_WORDS.split_whitespace().collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    // `note-N` names a note, not the words `note` and `N`.
    let words = phrase
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .filter(|word| {
            word.strip_prefix("note-")
                .and_then(super::super::parse_ref)
                .is_none()
        });
    for raw in words.flat_map(|word| word.split('-')) {
        let chars = raw.chars().count();
        let acronym = chars == 2
            && raw
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if chars < 3 && !acronym {
            continue;
        }
        let word = raw.to_lowercase();
        if stop.contains(word.as_str()) {
            continue;
        }
        let (stem, expression) = stem(&word);
        if seen.insert(stem.clone()) {
            out.push(Term {
                word,
                stem,
                expression,
            });
        }
        if out.len() == TERMS {
            break;
        }
    }
    out
}

/// A light stem that covers common endings without a language model: English suffixes, and
/// the last one or two letters of longer words in other alphabets.
fn stem(word: &str) -> (String, String) {
    let chars = word.chars().count();
    if word.chars().all(|c| c.is_ascii_digit()) {
        return (word.to_owned(), format!("\"{word}\""));
    }
    let stem = if word.is_ascii() {
        ["ings", "ing", "ies", "ed", "es", "s"]
            .iter()
            .filter_map(|suffix| word.strip_suffix(suffix))
            .find(|stem| stem.len() >= 4)
            .unwrap_or(word)
            .to_owned()
    } else {
        let keep = match chars {
            0..=4 => chars,
            5 => 4,
            _ => chars - 2,
        };
        word.chars().take(keep).collect()
    };
    // A very short word matches itself and its plural only; a prefix would match too much.
    let expression = if stem.chars().count() < 4 || (word.is_ascii() && chars <= 4) {
        format!("\"{word}\" OR \"{word}s\"")
    } else {
        format!("\"{stem}\"*")
    };
    (stem, expression)
}

/// Every live general note, keyed by id.
fn metas(conn: &Connection) -> Result<BTreeMap<i64, Meta>> {
    let mut statement = conn.prepare_cached(
        "SELECT n.id,n.category,n.state,n.repo,length(n.body),
                n.author_kind='owner' OR n.confirmed_at IS NOT NULL
                  OR coalesce(d.decided_by,'')='owner',
                n.stale_since IS NOT NULL,n.updated_at,
                coalesce(t.status,d.status,o.status,doc.status),t.priority,g.severity,c.strength
         FROM notes n
         LEFT JOIN note_task t ON t.note_id=n.id
         LEFT JOIN note_decision d ON d.note_id=n.id
         LEFT JOIN note_todo o ON o.note_id=n.id
         LEFT JOIN note_document doc ON doc.note_id=n.id
         LEFT JOIN note_gotcha g ON g.note_id=n.id
         LEFT JOIN note_convention c ON c.note_id=n.id
         WHERE n.space_slot=1 AND n.state IN ('active','unverified')",
    )?;
    let rows = statement.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            Meta {
                category: r.get(1)?,
                unverified: r.get::<_, String>(2)? == "unverified",
                repo: r.get(3)?,
                body_chars: r.get(4)?,
                owner: r.get(5)?,
                stale: r.get(6)?,
                updated: r.get(7)?,
                status: r.get(8)?,
                priority: r.get(9)?,
                severity: r.get(10)?,
                strength: r.get(11)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Record a note the caller asked for by name.
fn explicit(matches: &mut HashMap<i64, Match>, id: i64, metas: &BTreeMap<i64, Meta>) {
    if metas.contains_key(&id) {
        let entry = matches.entry(id).or_default();
        entry.explicit = true;
        entry.anchor = entry.anchor.max(100.0);
    }
}

/// Live prerequisites of a task.
fn prerequisites(conn: &Connection, task: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare_cached(
        "SELECT target.id FROM note_links k
         JOIN notes target ON target.space_slot=1 AND k.target='note-' || target.id
         WHERE k.note_id=?1 AND k.target_type='note' AND k.kind IN ('blocked_by','requires')
           AND target.state IN ('active','unverified')",
    )?;
    let ids = statement.query_map([task], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Match every term against the notes index and return each term's weight: rarer words weigh
/// more.
fn search_terms(
    conn: &Connection,
    terms: &[Term],
    metas: &BTreeMap<i64, Meta>,
    matches: &mut HashMap<i64, Match>,
) -> Result<Vec<(f64, usize)>> {
    let mut statement =
        conn.prepare_cached("SELECT rowid FROM notes_fts WHERE notes_fts MATCH ?1")?;
    #[expect(
        clippy::cast_precision_loss,
        reason = "note counts are far below the precision of f64"
    )]
    let live = metas.len() as f64;
    let mut weights = Vec::new();
    for (index, term) in terms.iter().enumerate() {
        let mut found = 0_usize;
        for id in statement.query_map([&term.expression], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if metas.contains_key(&id) {
                matches.entry(id).or_default().terms.insert(index);
                found += 1;
            }
        }
        let head = format!("{{title labels}} : ({})", term.expression);
        for id in statement.query_map([head], |r| r.get::<_, i64>(0))? {
            if let Some(entry) = matches.get_mut(&id?) {
                entry.head.insert(index);
            }
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "note counts are far below the precision of f64"
        )]
        let count = found as f64;
        let weight = (1.0 + (live - count + 0.5) / (count + 0.5)).ln();
        weights.push((
            if found == 0 {
                weight.min(UNKNOWN_WEIGHT)
            } else {
                weight
            },
            found,
        ));
    }
    Ok(weights)
}

/// Identifiers of the phrase (`nudge_hint`, `Focus::select`, `BriefArgs`) matched against
/// symbol anchors.
fn search_symbols(
    conn: &Connection,
    phrase: &str,
    metas: &BTreeMap<i64, Meta>,
    matches: &mut HashMap<i64, Match>,
) -> Result<()> {
    let identifiers: Vec<String> = phrase
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_')))
        .filter(|word| {
            let mixed = word
                .chars()
                .zip(word.chars().skip(1))
                .any(|(a, b)| a.is_lowercase() && b.is_uppercase());
            word.len() >= 5 && (word.contains('_') || word.contains("::") || mixed)
        })
        .take(8)
        .map(str::to_lowercase)
        .collect();
    if identifiers.is_empty() {
        return Ok(());
    }
    let mut statement = conn.prepare_cached(
        "SELECT note_id FROM note_links
         WHERE symbol_key IS NOT NULL AND instr(lower(symbol_key), ?1)>0",
    )?;
    for identifier in identifiers {
        for id in statement.query_map([&identifier], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if metas.contains_key(&id) {
                let entry = matches.entry(id).or_default();
                entry.anchor = entry.anchor.max(8.0);
            }
        }
    }
    Ok(())
}

/// Basenames too common to identify a file without its directory.
const GENERIC_NAMES: [&str; 8] = [
    "mod.rs",
    "lib.rs",
    "main.rs",
    "__init__.py",
    "index.ts",
    "index.js",
    "README.md",
    "AGENTS.md",
];

/// Notes anchored to a file of the focus, then notes that only mention its name.
fn search_files(
    conn: &Connection,
    files: &[(Option<String>, String)],
    metas: &BTreeMap<i64, Meta>,
    matches: &mut HashMap<i64, Match>,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let globs: Vec<Option<globset::GlobMatcher>> = files
        .iter()
        .map(|(_, path)| {
            globset::Glob::new(path)
                .ok()
                .map(|glob| glob.compile_matcher())
        })
        .collect();
    let mut statement = conn.prepare_cached(
        "SELECT note_id,kind,target_type,repo,path FROM note_links
         WHERE path IS NOT NULL AND target_type IN ('code','file','symbol','path_glob')",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        if !metas.contains_key(&id) {
            continue;
        }
        let kind: String = row.get(1)?;
        let target: String = row.get(2)?;
        let repo: Option<String> = row.get(3)?;
        let path: String = row.get(4)?;
        let glob = (target == "path_glob")
            .then(|| globset::Glob::new(&path).ok())
            .flatten()
            .map(|glob| glob.compile_matcher());
        let mut best = 0.0_f64;
        for ((file_repo, file), matcher) in files.iter().zip(&globs) {
            if let (Some(wanted), Some(actual)) = (file_repo, &repo)
                && wanted != actual
            {
                continue;
            }
            let strength = if let Some(glob) = &glob {
                if glob.is_match(file) || inside(&path, file) {
                    10.0
                } else {
                    continue;
                }
            } else if path == *file || matcher.as_ref().is_some_and(|m| m.is_match(&path)) {
                12.0
            } else if path.ends_with(&format!("/{file}")) {
                11.0
            } else if inside(&path, file) {
                7.0
            } else {
                continue;
            };
            best = best.max(strength);
        }
        if best > 0.0 {
            // Documents link every file their text names; that says less than a chosen anchor.
            if kind == "mentions" {
                best = 3.0;
            }
            let entry = matches.entry(id).or_default();
            entry.anchor = entry.anchor.max(best);
        }
    }
    let mut mentions =
        conn.prepare_cached("SELECT rowid FROM notes_fts WHERE notes_fts MATCH ?1")?;
    for (_, file) in files {
        let mut segments: Vec<&str> = file.rsplit('/').take(2).collect();
        let name = segments[0];
        if !name.contains('.') {
            continue;
        }
        if !GENERIC_NAMES.contains(&name) {
            segments.truncate(1);
        } else if segments.len() < 2 {
            continue;
        }
        segments.reverse();
        let words = segments
            .join(" ")
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        for id in mentions.query_map([format!("\"{words}\"")], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if metas.contains_key(&id) {
                let entry = matches.entry(id).or_default();
                entry.anchor = entry.anchor.max(5.0);
            }
        }
    }
    Ok(())
}

/// Whether `path` lies below the directory `dir`.
fn inside(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The qualified notes, best first: up to three binding ones, then the rest by score.
fn rank(
    conn: &Connection,
    terms: &[Term],
    weights: &[(f64, usize)],
    matches: &HashMap<i64, Match>,
    metas: &BTreeMap<i64, Meta>,
    repos: &BTreeSet<&str>,
) -> Result<Vec<Candidate>> {
    let total: f64 = weights.iter().map(|(weight, _)| weight).sum();
    // A word in more than three of ten notes does not tell notes apart.
    let common = (metas.len() * 3 / 10).max(5);
    let need = match terms.len() {
        0 | 1 => 1,
        count => count.div_ceil(4).max(2),
    };
    let distinctive = weights.iter().filter(|(_, found)| *found <= common).count();
    let mut anchored = Vec::new();
    let mut textual = Vec::new();
    for (&id, found) in matches {
        let Some(meta) = metas.get(&id) else { continue };
        if !found.explicit && meta.closed() {
            continue;
        }
        let other_repo =
            !repos.is_empty() && meta.repo.as_deref().is_some_and(|own| !repos.contains(own));
        // A rule of another repository does not apply, unless it is anchored to a named file.
        if other_repo && meta.category == "convention" && found.anchor == 0.0 {
            continue;
        }
        let penalty = if meta.body_chars > 3000 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "body lengths are far below the precision of f64"
            )]
            let chars = meta.body_chars as f64;
            (3000.0 / chars).max(0.5)
        } else {
            1.0
        };
        let mut text = 0.0;
        let mut covered = 0.0;
        for &index in &found.terms {
            let weight = weights[index].0;
            covered += weight;
            text += weight
                * if found.head.contains(&index) {
                    2.5
                } else {
                    penalty
                };
        }
        let specific = found
            .terms
            .iter()
            .filter(|&&index| weights[index].1 <= common)
            .count();
        // With only common words in the phrase, they are all there is to go by.
        let counted = if distinctive < need {
            found.terms.len()
        } else {
            specific
        };
        let share = if total > 0.0 { covered / total } else { 0.0 };
        let floor = match found.head.len() {
            0 => BODY_COVERAGE,
            1 => HEAD_COVERAGE,
            _ => TITLE_COVERAGE,
        };
        // Two telling words in the title or labels name the subject, however long the phrase.
        let titled = found
            .head
            .iter()
            .filter(|&&index| weights[index].1 <= common)
            .count()
            >= 2;
        let textual_match =
            !found.terms.is_empty() && (titled || (counted >= need && share >= floor));
        if found.anchor == 0.0 && !textual_match {
            continue;
        }
        if found.anchor == 0.0
            && found.head.is_empty()
            && meta.body_chars > LONG_BODY
            && !has_passage(conn, id, terms)?
        {
            continue;
        }
        // Covering more of the phrase counts for more than repeating one part of it.
        let mut score = found.anchor + text * share + meta.weight() * share.max(0.5);
        // A document is reference reading and long ones mention almost anything.
        if meta.category == "document" {
            score *= 0.7;
        }
        if other_repo {
            score *= 0.5;
        }
        let candidate = Candidate {
            id,
            score,
            sure: found.anchor > 0.0 || !found.head.is_empty() || share >= LEADING_COVERAGE,
            titled,
        };
        if found.anchor > 0.0 {
            anchored.push(candidate);
        } else {
            textual.push(candidate);
        }
    }
    let best = textual.iter().map(|c| c.score).fold(0.0, f64::max);
    textual.retain(|candidate| candidate.titled || candidate.score >= best * CUTOFF);
    anchored.append(&mut textual);
    let order = |a: &Candidate, b: &Candidate| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| metas[&b.id].updated.cmp(&metas[&a.id].updated))
            .then_with(|| b.id.cmp(&a.id))
    };
    anchored.sort_by(order);
    let (mut first, rest): (Vec<_>, Vec<_>) = anchored.into_iter().partition(|c| {
        matches.get(&c.id).is_some_and(|m| m.explicit) || (c.sure && metas[&c.id].binding())
    });
    // Explicit notes always lead; binding ones take at most three of the five places.
    first.sort_by(|a, b| {
        let named = |c: &Candidate| matches.get(&c.id).is_some_and(|m| m.explicit);
        named(b).cmp(&named(a)).then_with(|| order(a, b))
    });
    let mut others = first.split_off(first.len().min(3));
    others.extend(rest);
    others.sort_by(order);
    first.extend(others);
    Ok(first)
}

/// Whether a few neighbouring lines of the body hold at least half of the phrase words.
/// Words scattered over a long record say little about it.
fn has_passage(conn: &Connection, id: i64, terms: &[Term]) -> Result<bool> {
    let body: String = conn
        .prepare_cached("SELECT body FROM notes WHERE id=?1")?
        .query_row([id], |r| r.get(0))?;
    let need = terms.len().div_ceil(2).max(2).min(terms.len());
    let lines: Vec<String> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_lowercase)
        .collect();
    Ok((0..lines.len()).any(|start| {
        let window = &lines[start..lines.len().min(start + PASSAGE_LINES)];
        terms
            .iter()
            .filter(|term| window.iter().any(|line| line.contains(&term.stem)))
            .count()
            >= need
    }))
}

/// Load the text of a chosen note.
fn card(
    conn: &Connection,
    id: i64,
    metas: &BTreeMap<i64, Meta>,
    files: &[(Option<String>, String)],
    matched: Vec<String>,
) -> Result<Option<Card>> {
    let Some(meta) = metas.get(&id) else {
        return Ok(None);
    };
    let row = conn
        .prepare_cached(
            "SELECT n.revision,n.title,n.body,n.stale_since,n.stale_reason,
                    d.rationale,g.symptom,g.workaround,h.command,doc.summary
             FROM notes n
             LEFT JOIN note_decision d ON d.note_id=n.id
             LEFT JOIN note_gotcha g ON g.note_id=n.id
             LEFT JOIN note_howto h ON h.note_id=n.id
             LEFT JOIN note_document doc ON doc.note_id=n.id
             WHERE n.id=?1",
        )?
        .query_row([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        })
        .optional()?;
    let Some((
        revision,
        title,
        body,
        since,
        reason,
        rationale,
        symptom,
        workaround,
        command,
        summary,
    )) = row
    else {
        return Ok(None);
    };
    let filled = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    let mut key = Vec::new();
    match meta.category.as_str() {
        // The body is the decision itself: its prohibitions and figures come before the reason.
        "decision" => {
            key.push(body.clone());
            key.extend(
                filled(rationale)
                    .filter(|text| text.trim() != body.trim())
                    .map(|text| format!("Why: {text}")),
            );
        }
        "gotcha" => {
            key.extend(filled(symptom).map(|text| format!("Symptom: {text}")));
            key.extend(filled(workaround).map(|text| format!("Workaround: {text}")));
            key.push(body.clone());
        }
        "howto" => {
            key.extend(filled(command).map(|text| format!("Command: {text}")));
            key.push(body.clone());
        }
        "document" => key.push(filled(summary).unwrap_or_else(|| body.clone())),
        _ => key.push(body.clone()),
    }
    let text = key
        .iter()
        .flat_map(|part| part.lines())
        .map(flat)
        .filter(|line| !line.is_empty())
        .collect();
    // An unreadable link gives no warning rather than no brief.
    let mut warnings: Vec<String> = outdated_by(conn, Shown::Note(id))
        .ok()
        .flatten()
        .map(|newer| newer.to_string())
        .into_iter()
        .collect();
    warnings.extend(
        super::super::dependencies::warning_lines(conn, id)?
            .iter()
            .take(2)
            .map(|warning| flat(warning)),
    );
    Ok(Some(Card {
        id,
        revision,
        category: meta.category.clone(),
        label: meta.label(),
        date: super::super::date(meta.updated),
        title: flat(&title),
        text,
        file: linked_file(conn, id, files)?,
        stale: since.map(|since| stale_reason(since, reason.as_deref())),
        warnings,
        matched,
    }))
}

/// The linked file to show: one of the focus files when the note has it, else its first.
fn linked_file(
    conn: &Connection,
    id: i64,
    files: &[(Option<String>, String)],
) -> Result<Option<String>> {
    let mut statement = conn.prepare_cached(
        "SELECT repo,path,status FROM note_links
         WHERE note_id=?1 AND path IS NOT NULL ORDER BY id",
    )?;
    let links = statement
        .query_map([id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let chosen = links
        .iter()
        .find(|(_, path, _)| {
            files
                .iter()
                .any(|(_, file)| path == file || inside(path, file))
        })
        .or_else(|| links.first());
    Ok(chosen.map(|(repo, path, status)| {
        let mut out = match repo {
            Some(repo) => format!("{repo}:{path}"),
            None => path.clone(),
        };
        if status != "fresh" {
            let _ = write!(out, " ({status})");
        }
        out
    }))
}

/// Why and since when a note is stale.
pub(super) fn stale_reason(since: i64, reason: Option<&str>) -> String {
    let reason = match reason {
        Some("unverified-age") => "not re-verified for a long time",
        Some(reason) => reason,
        None => "its anchored code changed",
    };
    format!("{reason}, since {}", super::super::date(since))
}

/// One line of the stale list.
pub(super) fn stale_line(conn: &Connection, id: i64) -> Result<String> {
    let (title, since, reason): (String, Option<i64>, Option<String>) = conn.query_row(
        "SELECT title,stale_since,stale_reason FROM notes WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(format!(
        "- note-{id} {} — {}",
        cut_words(&flat(&title), 100),
        stale_reason(since.unwrap_or_default(), reason.as_deref())
    ))
}

/// At most `allowance` characters of the text. A longer text starts at the line that matches
/// the most phrase words, so the part that answers the task is the part shown.
fn passage(lines: &[String], terms: &[Term], allowance: usize) -> String {
    if allowance == 0 || lines.is_empty() {
        return String::new();
    }
    let all = lines.join(" ");
    if all.chars().count() <= allowance {
        return all;
    }
    let hits = |line: &String| {
        let lower = line.to_lowercase();
        terms
            .iter()
            .filter(|term| lower.contains(&term.stem))
            .count()
    };
    let mut start = 0;
    let mut most = 0;
    for (index, line) in lines.iter().enumerate() {
        let count = hits(line);
        if count > most {
            (start, most) = (index, count);
        }
    }
    // A match near the top needs no jump.
    let before: usize = lines[..start].iter().map(|line| line.chars().count()).sum();
    if before < allowance / 2 {
        return cut_words(&all, allowance);
    }
    let rest = lines[start..].join(" ");
    format!("…{}", cut_words(&rest, allowance.saturating_sub(1)))
}
