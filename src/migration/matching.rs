//! Classify plan entries against a read-only snapshot of current memory.
//! A duplicate requires exact coverage of the source and proposal by a single
//! eligible note. Approximate, ambiguous, and pending matches require review.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap},
    ops::RangeInclusive,
};

use agent_memory_core::notes::document::headings;
use anyhow::{Result, ensure};
use rusqlite::Connection;

use super::{Entry, Match, Proposal, Section, Source};

/// Match an entire preview. Fresh previews may use the verbatim title of a
/// standalone checklist item. Applying a reviewed plan reuses its saved title.
pub(super) fn resolve(
    conn: &Connection,
    sources: &[Source],
    mut proposals: Vec<Proposal>,
    derive_titles: bool,
) -> Result<Vec<Entry>> {
    let sections = sections(sources, &proposals)?;
    if derive_titles {
        let title_limit = agent_memory_core::notes::Limits::default().title_max_chars;
        for proposal in &mut proposals {
            let (_, section) = sections[proposal.key.as_str()];
            if let Some(title) = standalone_task_title(proposal, section, title_limit) {
                proposal.title = title.into();
            }
        }
    }
    let inputs: Vec<_> = proposals
        .iter()
        .map(|proposal| {
            let (source, section) = sections[proposal.key.as_str()];
            Input {
                repo: &source.repo,
                document_path: (proposal.category == "document" && section.line > 1)
                    .then_some(source.path.as_str()),
                source: Text::new(&section.heading, &section.body),
                proposed: Text::new(&proposal.title, &proposal.body),
                ambiguous_task: ambiguous_task(proposal, section),
            }
        })
        .collect();
    if inputs.is_empty() {
        return Ok(Vec::new());
    }

    let notes = load_notes(conn)?;
    let note_index = Index::new(notes.iter().enumerate().flat_map(|(owner, note)| {
        note.texts
            .iter()
            .enumerate()
            .map(move |(position, text)| IndexedText {
                owner,
                scope: note.repo.as_deref(),
                whole: position == 0,
                text,
            })
    }));
    let pending = Index::new(inputs.iter().enumerate().flat_map(|(owner, input)| {
        [&input.source, &input.proposed].map(|text| IndexedText {
            owner,
            scope: Some(input.repo),
            whole: true,
            text,
        })
    }));
    Ok(proposals
        .into_iter()
        .enumerate()
        .map(|(index, proposal)| {
            let matched = classify(&proposal, &inputs, index, &pending, &notes, &note_index);
            Entry { proposal, matched }
        })
        .collect())
}

fn sections<'a>(
    sources: &'a [Source],
    proposals: &[Proposal],
) -> Result<BTreeMap<&'a str, (&'a Source, &'a Section)>> {
    let mut sections = BTreeMap::new();
    for source in sources {
        for section in &source.sections {
            ensure!(
                sections
                    .insert(section.key.as_str(), (source, section))
                    .is_none(),
                "duplicate migration section key {:?}",
                section.key
            );
        }
    }

    let mut seen = BTreeSet::new();
    for proposal in proposals {
        ensure!(
            sections.contains_key(proposal.key.as_str()),
            "unknown migration proposal key {:?}",
            proposal.key
        );
        ensure!(
            seen.insert(proposal.key.as_str()),
            "multiple proposals for migration section {:?}",
            proposal.key
        );
    }
    ensure!(seen.len() == sections.len(), "missing migration proposal");
    Ok(sections)
}

struct Input<'a> {
    repo: &'a str,
    document_path: Option<&'a str>,
    source: Text,
    proposed: Text,
    ambiguous_task: bool,
}

struct Text {
    title: String,
    body: String,
    shingles: [u64; 8],
    shingle_count: usize,
}

impl Text {
    fn new(title: &str, body: &str) -> Self {
        // Canonicalize line endings and surrounding empty Markdown lines.
        // Leave indentation, interior blank lines and trailing spaces intact,
        // including inside fenced and indented code blocks.
        let body = body.replace("\r\n", "\n");
        let body = body.trim_matches('\n').to_owned();
        let shingles = shingles(&body);
        let shingle_count = shingles.iter().map(|bits| bits.count_ones() as usize).sum();
        Self {
            title: normalized_title(title),
            shingles,
            shingle_count,
            body,
        }
    }

    fn exact(&self, other: &Self) -> bool {
        !self.body.is_empty() && self.body == other.body
    }

    fn same_title(&self, other: &Self) -> bool {
        !self.title.is_empty() && self.title == other.title
    }

    fn near(&self, other: &Self) -> bool {
        let mut common = 0;
        let mut total = 0;
        for (left, right) in self.shingles.iter().zip(other.shingles) {
            common += (left & right).count_ones();
            total += (left | right).count_ones();
        }
        // Word pairs reduce matches on common prose. Only review uses this
        // lossy signature, and it examines at most the first 96 word pairs.
        common >= 5 && common * 4 >= total * 3
    }

    fn overlaps(&self, other: &Self, comparable_title: bool) -> bool {
        (comparable_title && self.same_title(other)) || self.exact(other) || self.near(other)
    }
}

struct IndexedText<'a> {
    owner: usize,
    scope: Option<&'a str>,
    whole: bool,
    text: &'a Text,
}

const SHINGLE_SLOTS: usize = 512;

struct Index<'a> {
    rows: Vec<IndexedText<'a>>,
    bodies: HashMap<&'a str, Vec<usize>>,
    titles: HashMap<(&'a str, Option<&'a str>), Vec<usize>>,
    prefixes: [BTreeMap<usize, Vec<usize>>; SHINGLE_SLOTS],
    frequency: [usize; SHINGLE_SLOTS],
}

impl<'a> Index<'a> {
    /// Index exact bodies, scoped titles and rare shingle prefixes in owner order.
    fn new(rows: impl Iterator<Item = IndexedText<'a>>) -> Self {
        let rows: Vec<_> = rows.collect();
        let mut frequency = [0; SHINGLE_SLOTS];
        for row in &rows {
            for slot in slots(&row.text.shingles) {
                frequency[slot] += 1;
            }
        }
        let mut index = Self {
            rows,
            bodies: HashMap::new(),
            titles: HashMap::new(),
            prefixes: std::array::from_fn(|_| BTreeMap::new()),
            frequency,
        };
        for (position, row) in index.rows.iter().enumerate() {
            if !row.text.body.is_empty() {
                index
                    .bodies
                    .entry(&row.text.body)
                    .or_default()
                    .push(position);
            }
            if !row.text.title.is_empty() {
                index
                    .titles
                    .entry((&row.text.title, row.scope))
                    .or_default()
                    .push(position);
            }
            for slot in prefix(row.text, &index.frequency) {
                index.prefixes[slot]
                    .entry(row.text.shingle_count)
                    .or_default()
                    .push(position);
            }
        }
        index
    }

    /// Retrieve all exact nonempty bodies, irrespective of title and scope.
    fn exact(&self, text: &Text) -> impl Iterator<Item = &IndexedText<'a>> {
        self.bodies
            .get(text.body.as_str())
            .into_iter()
            .flatten()
            .map(|&position| &self.rows[position])
    }

    /// Verify candidates in original order so the first conflict retains its pin.
    fn overlaps<'s>(&'s self, input: &'s Input<'_>) -> impl Iterator<Item = &'s IndexedText<'a>> {
        let mut candidates = Candidates::default();
        let texts = [&input.source, &input.proposed];
        for text in texts {
            if let Some(matches) = self.bodies.get(text.body.as_str()) {
                candidates.add(matches);
            }
            for scope in [None, Some(input.repo)] {
                if let Some(matches) = self.titles.get(&(text.title.as_str(), scope)) {
                    candidates.add(matches);
                }
            }
            for slot in prefix(text, &self.frequency) {
                for (_, matches) in self.prefixes[slot].range(near_counts(text)) {
                    candidates.add(matches);
                }
            }
        }
        candidates
            .map(|position| &self.rows[position])
            .filter(move |row| {
                let comparable_title = row.scope.is_none_or(|repo| repo == input.repo);
                texts
                    .iter()
                    .any(|text| text.overlaps(row.text, comparable_title))
            })
    }
}

/// Enumerate set bit positions in a fixed-size shingle signature.
fn slots(signature: &[u64; 8]) -> impl Iterator<Item = usize> + '_ {
    signature.iter().enumerate().flat_map(|(word, &bits)| {
        let mut remaining = bits;
        std::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let bit = remaining.trailing_zeros() as usize;
            remaining &= remaining - 1;
            Some(word * 64 + bit)
        })
    })
}

/// If two signatures are near, their first common bit occurs in both prefixes.
/// Near requires at least five common bits and at least three quarters of each
/// signature, so neither suffix can hold all the required common bits.
fn prefix(text: &Text, frequency: &[usize; SHINGLE_SLOTS]) -> Vec<usize> {
    let mut bits: Vec<_> = slots(&text.shingles).collect();
    if bits.len() < 5 {
        return Vec::new();
    }
    let required = (3 * bits.len()).div_ceil(4).max(5);
    bits.sort_unstable_by_key(|&slot| (frequency[slot], slot));
    bits.truncate(bits.len() - required + 1);
    bits
}

/// The intersection cannot exceed the smaller count, and the union cannot be
/// smaller than the larger count. Ignore size classes that cannot be near.
fn near_counts(text: &Text) -> RangeInclusive<usize> {
    let count = text.shingle_count;
    (3 * count).div_ceil(4).max(5)..=(4 * count) / 3
}

/// Merge sorted postings lazily and yield each matching position once.
#[derive(Default)]
struct Candidates<'a> {
    postings: Vec<&'a [usize]>,
    next: BinaryHeap<Reverse<(usize, usize)>>,
    previous: Option<usize>,
}

impl<'a> Candidates<'a> {
    /// Start a stream only when the posting has at least one match.
    fn add(&mut self, posting: &'a [usize]) {
        if let Some((&first, rest)) = posting.split_first() {
            self.next.push(Reverse((first, self.postings.len())));
            self.postings.push(rest);
        }
    }
}

impl Iterator for Candidates<'_> {
    type Item = usize;

    /// Advance the lowest posting and suppress repeated positions.
    fn next(&mut self) -> Option<usize> {
        while let Some(Reverse((position, posting))) = self.next.pop() {
            if let Some((&next, rest)) = self.postings[posting].split_first() {
                self.next.push(Reverse((next, posting)));
                self.postings[posting] = rest;
            }
            if self.previous != Some(position) {
                self.previous = Some(position);
                return Some(position);
            }
        }
        None
    }
}

fn normalized_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn shingles(body: &str) -> [u64; 8] {
    let mut bits = [0; 8];
    let mut previous: Option<u64> = None;
    for word in body
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(97)
    {
        let hash = word
            .chars()
            .flat_map(char::to_lowercase)
            .fold(0xcbf2_9ce4_8422_2325u64, |hash, ch| {
                (hash ^ u64::from(ch)).wrapping_mul(0x100_0000_01b3)
            });
        if let Some(previous) = previous {
            let slot = (previous.rotate_left(17) ^ hash) as usize & 511;
            bits[slot / 64] |= 1u64 << (slot % 64);
        }
        previous = Some(hash);
    }
    bits
}

/// Derive a verbatim title only when the whole source is one checklist item
/// with matching status, optionally preceded by an ATX heading.
fn standalone_task_title<'a>(
    proposal: &Proposal,
    section: &'a Section,
    title_limit: usize,
) -> Option<&'a str> {
    if proposal.review || !matches!(proposal.category.as_str(), "task" | "todo") {
        return None;
    }
    let checked = match proposal.status.as_deref() {
        Some("open") => false,
        Some("done") => true,
        _ => return None,
    };
    let mut lines = section
        .body
        .lines()
        .filter(|line| !line.trim_matches([' ', '\t']).is_empty());
    let first = lines.next()?;
    let item = match lines.next() {
        None => first,
        Some(second) if lines.next().is_none() && !headings(first).is_empty() => second,
        Some(_) => return None,
    };
    let content = item.trim_start_matches(' ');
    if item.len() - content.len() > 3 || content.starts_with('\t') {
        return None;
    }
    let (marker, _) = content.split_once([' ', '\t'])?;
    // CommonMark's ordered marker accepts up to nine digits and punctuation.
    if marker.len() > 10 {
        return None;
    }
    let (mark, label) = checklist_item(content)?;
    let title = label.trim();
    (mark == checked
        && title.chars().count() <= title_limit
        && !title.chars().any(char::is_control))
    .then_some(title)
}

fn ambiguous_task(proposal: &Proposal, section: &Section) -> bool {
    if !matches!(proposal.category.as_str(), "task" | "todo") {
        return false;
    }
    let checked = match proposal.status.as_deref() {
        Some("done") => true,
        None | Some("open") => false,
        _ => return true,
    };
    let mut fence = None;
    let mut label = None;
    for line in section.body.lines() {
        let content = line.trim_start_matches(' ');
        if line.len() - content.len() > 3 || content.starts_with('\t') {
            continue;
        }
        if let Some(marker @ (b'`' | b'~')) = content.as_bytes().first().copied() {
            let width = content.bytes().take_while(|byte| *byte == marker).count();
            if width >= 3 {
                match fence {
                    None => fence = Some((marker, width)),
                    Some((open, minimum))
                        if open == marker
                            && width >= minimum
                            && content[width..].trim().is_empty() =>
                    {
                        fence = None;
                    }
                    Some(_) => {}
                }
                continue;
            }
        }
        if fence.is_none() {
            match checklist_item(content) {
                Some((mark, item)) if mark == checked && label.is_none() => label = Some(item),
                Some(_) => return true,
                None => {}
            }
        }
    }
    label.is_none_or(|label| normalized_title(label) != normalized_title(&proposal.title))
}

fn checklist_item(line: &str) -> Option<(bool, &str)> {
    let (marker, item) = line.split_once([' ', '\t'])?;
    if !matches!(marker, "-" | "*" | "+")
        && !marker.strip_suffix(['.', ')']).is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let item = item.trim_start();
    let (checked, label) = match item.as_bytes().get(..4)? {
        b"[ ] " => (false, &item[4..]),
        b"[x] " | b"[X] " => (true, &item[4..]),
        _ => return None,
    };
    (!label.trim().is_empty()).then_some((checked, label))
}

struct Note {
    pin: (i64, i64),
    current: bool,
    category: String,
    repo: Option<String>,
    status: Option<String>,
    texts: Vec<Text>,
}

/// Read every potentially overlapping note in the order used to break ties.
fn load_notes(conn: &Connection) -> Result<Vec<Note>> {
    let mut statement = conn.prepare(
        "SELECT n.id, n.revision, n.state, n.stale_since IS NULL
                    AND n.superseded_by IS NULL
                    AND d.status IS NOT 'superseded', n.category, n.repo,
                n.title, n.body,
                CASE n.category WHEN 'task' THEN coalesce(t.status, 'open')
                    WHEN 'todo' THEN coalesce(o.status, 'open')
                    WHEN 'decision' THEN coalesce(c.status, 'accepted')
                    WHEN 'document' THEN d.doc_kind ELSE NULL END
         FROM notes n
         LEFT JOIN note_task t ON t.note_id=n.id
         LEFT JOIN note_todo o ON o.note_id=n.id
         LEFT JOIN note_document d ON d.note_id=n.id
         LEFT JOIN note_decision c ON c.note_id=n.id
         WHERE n.state IN ('active', 'unverified')
         ORDER BY n.id",
    )?;
    let mut rows = statement.query([])?;
    let mut notes = Vec::new();
    while let Some(row) = rows.next()? {
        let state = row.get_ref(2)?.as_str()?;
        let title = row.get_ref(6)?.as_str()?;
        let body = row.get_ref(7)?.as_str()?;
        let category: String = row.get(4)?;
        let mut texts = vec![Text::new(title, body)];
        if category == "document" {
            for heading in headings(body) {
                let ends = [
                    Some(heading.own_end),
                    (heading.end != heading.own_end).then_some(heading.end),
                ];
                for end in ends.into_iter().flatten() {
                    let section = &body[heading.content..end];
                    if section.trim().is_empty() {
                        continue;
                    }
                    texts.push(Text::new(&heading.title, section));
                }
            }
        }
        let pin: (i64, i64) = (row.get(0)?, row.get(1)?);
        notes.push(Note {
            pin,
            current: state == "active" && row.get::<_, bool>(3)? && pin.1 > 0,
            category,
            repo: row.get(5)?,
            status: row.get(8)?,
            texts,
        });
    }
    Ok(notes)
}

/// Exact duplicates must agree on category and status, or be eligible document evidence.
fn compatible(note: &Note, proposal: &Proposal) -> bool {
    if note.category == proposal.category {
        let default = match note.category.as_str() {
            "task" | "todo" => Some("open"),
            "decision" => Some("accepted"),
            _ => None,
        };
        note.status.as_deref() == proposal.status.as_deref().or(default)
    } else {
        note.category == "document"
            && proposal.status.is_none()
            && !matches!(proposal.category.as_str(), "task" | "todo")
    }
}

/// Check whole-note matches and titled subsections before selecting any conflict.
fn classify(
    proposal: &Proposal,
    inputs: &[Input<'_>],
    index: usize,
    pending: &Index<'_>,
    notes: &[Note],
    note_index: &Index<'_>,
) -> Match {
    let input = &inputs[index];
    if proposal.review || input.ambiguous_task {
        return review(
            if proposal.review {
                "proposal requires review"
            } else {
                "source does not establish the proposed task status"
            },
            None,
        );
    }
    let mut exact = None;
    if input.source.exact(&input.proposed) {
        for row in note_index.exact(&input.source) {
            let note = &notes[row.owner];
            if exact != Some(row.owner)
                && row.scope.is_none_or(|repo| repo == input.repo)
                && note.current
                && (row.whole
                    || row.text.same_title(&input.source)
                    || row.text.same_title(&input.proposed))
                && compatible(note, proposal)
                && exact.replace(row.owner).is_some()
            {
                return review("multiple current notes match the source exactly", None);
            }
        }
    }

    if let Some(row) = note_index
        .overlaps(input)
        .find(|row| Some(row.owner) != exact)
    {
        let note = &notes[row.owner];
        let reason = if note.current {
            "existing memory overlaps without a compatible exact match"
        } else {
            "similar memory is stale or unverified"
        };
        return review(reason, note.current.then_some(note.pin));
    }

    let pin = exact.map(|owner| notes[owner].pin);
    if pending.overlaps(input).any(|row| {
        if row.owner == index {
            return false;
        }
        let other = &inputs[row.owner];
        // Repeated template headings in different documents do not identify
        // the same content. Keep body matches and shared model-specific titles.
        if let (Some(a), Some(b)) = (input.document_path, other.document_path)
            && a != b
            && input.source.same_title(&other.source)
        {
            return input.source.overlaps(row.text, false)
                || input
                    .proposed
                    .overlaps(row.text, !input.source.same_title(&input.proposed));
        }
        true
    }) {
        return review("another pending section contains overlapping material", pin);
    }
    if let Some(pin) = pin {
        return result(
            "duplicate",
            "current memory covers the exact source and proposal",
            Some(pin),
        );
    }
    result(
        "add",
        "no overlapping current memory or pending section found",
        None,
    )
}

fn review(reason: &str, pin: Option<(i64, i64)>) -> Match {
    result("review", reason, pin)
}

fn result(action: &str, reason: &str, pin: Option<(i64, i64)>) -> Match {
    Match {
        action: action.to_owned(),
        note: pin.map(|(id, _)| id),
        revision: pin.map(|(_, revision)| revision),
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE notes (
                 id INTEGER PRIMARY KEY, revision INTEGER, state TEXT DEFAULT 'active',
                 stale_since INTEGER, superseded_by INTEGER, category TEXT, repo TEXT,
                 title TEXT, body TEXT
             );
             CREATE TABLE note_task (note_id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE note_todo (note_id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE note_document (note_id INTEGER PRIMARY KEY, status TEXT, doc_kind TEXT);
             CREATE TABLE note_decision (note_id INTEGER PRIMARY KEY, status TEXT);",
        )?;
        Ok(conn)
    }

    fn input(id: u8, title: &str, body: &str) -> (Source, Proposal) {
        let key = format!("{id:064x}");
        (
            Source {
                repo: "example".into(),
                path: format!("docs/{id}.md"),
                head: "synthetic".into(),
                digest: "0".repeat(64),
                protected: Vec::new(),
                sections: vec![Section {
                    key: key.clone(),
                    heading: title.into(),
                    body: body.into(),
                    line: 1,
                }],
            },
            Proposal {
                key,
                category: "fact".into(),
                title: title.into(),
                body: body.into(),
                status: None,
                reason: "Synthetic fixture".into(),
                review: false,
            },
        )
    }

    #[test]
    fn oversized_section_keeps_other_sections_eligible() -> Result<()> {
        let conn = db()?;
        let (large, mut oversized) = input(1, "Large Appendix", &"Appendix.\n".repeat(15_000));
        oversized.review = true;
        oversized.reason = "The full section exceeds the classifier input limit.".into();
        let (small, small_proposal) = input(2, "Port choice", "HTTPS listens on port 443.");
        let found = resolve(
            &conn,
            &[large, small],
            vec![oversized, small_proposal],
            true,
        )?;
        assert_eq!(found[0].matched.action, "review");
        assert_eq!(
            found[0].proposal.reason,
            "The full section exceeds the classifier input limit."
        );
        assert_eq!(found[1].matched.action, "add");
        Ok(())
    }

    #[test]
    fn large_workspace_keeps_late_notes_and_cross_page_sections() -> Result<()> {
        let conn = db()?;
        conn.execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<8500)
             INSERT INTO notes(id, revision, category, title, body)
             SELECT n, 3, 'fact', 'Memory ' || n, 'note' || n FROM seq;",
        )?;
        let document = (0..640)
            .map(|n| format!("# Appendix {n}\n\nappendix{n}\n\n"))
            .collect::<String>();
        conn.execute(
            "INSERT INTO notes(id, revision, category, title, body)
             VALUES (8501, 4, 'document', 'Reference', ?)",
            [&document],
        )?;
        let (mut source, template) = input(1, "Guide", "Document");
        source.sections.clear();
        let mut proposals = Vec::new();
        for n in 0..10_000 {
            let key = format!("section-{n}");
            let (title, body) = match n {
                8_500 => ("Memory 8500".into(), "note8500".into()),
                8_501 => ("Appendix 639".into(), "appendix639".into()),
                0 | 9_999 => ("Repeated".into(), "pendingduplicate".into()),
                _ => (format!("Section {n}"), format!("source{n}")),
            };
            source.sections.push(Section {
                key: key.clone(),
                heading: title.clone(),
                body: body.clone(),
                line: n + 1,
            });
            proposals.push(Proposal {
                key,
                title,
                body,
                ..template.clone()
            });
        }
        let found = resolve(&conn, &[source], proposals, true)?;
        assert_eq!(found.len(), 10_000);
        assert_eq!(found[1].matched.action, "add");
        assert_eq!(found[8_500].matched.action, "duplicate");
        assert_eq!(found[8_500].matched.note, Some(8_500));
        assert_eq!(found[8_501].matched.action, "duplicate");
        assert_eq!(found[8_501].matched.note, Some(8_501));
        assert_eq!(found[0].matched.action, "review");
        assert_eq!(found[9_999].matched.action, "review");
        Ok(())
    }

    #[test]
    fn shared_prefixes_skip_size_classes_that_cannot_overlap() {
        let text = |size| Text {
            title: String::new(),
            body: format!("Template with {size} shingles"),
            shingles: [(1u64 << size) - 1, 0, 0, 0, 0, 0, 0, 0],
            shingle_count: size,
        };
        let long = text(40);
        let short = Input {
            document_path: None,
            repo: "example",
            source: text(6),
            proposed: text(6),
            ambiguous_task: false,
        };
        let index = Index::new((0..4_096).map(|owner| IndexedText {
            owner,
            scope: None,
            whole: true,
            text: &long,
        }));
        let shared = prefix(&short.source, &index.frequency);
        assert_eq!(shared, [0, 1]);
        for slot in shared {
            assert_eq!(index.prefixes[slot][&40].len(), 4_096);
            assert_eq!(
                index.prefixes[slot]
                    .range(near_counts(&short.source))
                    .count(),
                0
            );
        }
        assert_eq!(index.overlaps(&short).count(), 0);

        let boundary = text(8);
        let at_threshold = Index::new(std::iter::once(IndexedText {
            owner: 0,
            scope: None,
            whole: true,
            text: &boundary,
        }));
        assert!(short.source.near(&boundary));
        assert_eq!(at_threshold.overlaps(&short).count(), 1);
    }

    /// Full scan oracle independent of exact and shingle postings.
    fn brute(
        proposal: &Proposal,
        input: &Input<'_>,
        index: usize,
        inputs: &[Input<'_>],
        notes: &[Note],
    ) -> Match {
        if proposal.review {
            return review("proposal requires review", None);
        }
        if input.ambiguous_task {
            return review("source does not establish the proposed task status", None);
        }
        let mut exact = None;
        let mut conflict = None;
        for note in notes {
            let same_scope = note.repo.as_deref().is_none_or(|repo| repo == input.repo);
            let mut overlaps = false;
            let mut covers = false;
            for (position, text) in note.texts.iter().enumerate() {
                covers |= text.exact(&input.source)
                    && text.exact(&input.proposed)
                    && (position == 0
                        || text.same_title(&input.source)
                        || text.same_title(&input.proposed));
                overlaps |= text.overlaps(&input.source, same_scope)
                    || text.overlaps(&input.proposed, same_scope);
            }
            if !overlaps {
                continue;
            }
            if covers && same_scope && compatible(note, proposal) && note.current {
                if exact.replace(note.pin).is_some() {
                    return review("multiple current notes match the source exactly", None);
                }
            } else {
                let reason = if note.current {
                    "existing memory overlaps without a compatible exact match"
                } else {
                    "similar memory is stale or unverified"
                };
                conflict.get_or_insert((reason, note.current.then_some(note.pin)));
            }
        }
        if let Some((reason, pin)) = conflict {
            return review(reason, pin);
        }
        if inputs.iter().enumerate().any(|(other_index, other)| {
            index != other_index
                && [&input.source, &input.proposed].into_iter().any(|text| {
                    text.overlaps(&other.source, input.repo == other.repo)
                        || text.overlaps(&other.proposed, input.repo == other.repo)
                })
        }) {
            return review(
                "another pending section contains overlapping material",
                exact,
            );
        }
        if let Some(pin) = exact {
            return result(
                "duplicate",
                "current memory covers the exact source and proposal",
                Some(pin),
            );
        }
        result(
            "add",
            "no overlapping current memory or pending section found",
            None,
        )
    }

    #[test]
    fn indexed_matching_agrees_with_full_scan() -> Result<()> {
        let conn = db()?;
        let near = "The scheduler starts deferred jobs when the queue drains and then records runtime results in the local ledger.";
        for (id, repo, state, category, title, body) in [
            (1, None, "unverified", "fact", "Earlier", near.to_owned()),
            (
                2,
                Some("other"),
                "active",
                "fact",
                "Scope title",
                "scope".into(),
            ),
            (3, None, "active", "fact", "Any title", "exact".into()),
            (4, None, "active", "fact", "Another title", "exact".into()),
            (
                5,
                Some("example"),
                "active",
                "fact",
                "New title",
                near.to_owned(),
            ),
            (
                6,
                None,
                "active",
                "document",
                "Reference",
                "# Parent\n\n## Leaf\n\nproof\n\n## Appendix\n\nmore".into(),
            ),
            (
                7,
                None,
                "superseded",
                "fact",
                "Independent",
                "independent".into(),
            ),
        ] {
            conn.execute(
                "INSERT INTO notes(id, revision, repo, state, category, title, body)
                 VALUES (?, 2, ?, ?, ?, ?, ?)",
                params![id, repo, state, category, title, body],
            )?;
        }
        let (sources, mut proposals): (Vec<_>, Vec<_>) = [
            ("Different title", near.replace("local", "shared")),
            ("Scope title", "scopeother".into()),
            ("Present", "exact".into()),
            ("Leaf", "\r\nproof\r\n".into()),
            ("Independent", "independent".into()),
            ("New title", "pending".into()),
            ("Other", "unique".into()),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (title, body))| input(index as u8, title, &body))
        .unzip();
        proposals[6].body = "pending".into();
        let inputs: Vec<_> = sources
            .iter()
            .zip(&proposals)
            .map(|(source, proposal)| Input {
                document_path: None,
                repo: &source.repo,
                source: Text::new(&source.sections[0].heading, &source.sections[0].body),
                proposed: Text::new(&proposal.title, &proposal.body),
                ambiguous_task: false,
            })
            .collect();
        let notes = load_notes(&conn)?;
        let expected = proposals
            .iter()
            .zip(&inputs)
            .enumerate()
            .map(|(index, (proposal, input))| brute(proposal, input, index, &inputs, &notes))
            .collect::<Vec<_>>();
        let found = resolve(&conn, &sources, proposals, false)?;
        for (entry, expected) in found.iter().zip(expected) {
            assert_eq!(
                serde_json::to_value(&entry.matched)?,
                serde_json::to_value(expected)?,
                "{}",
                entry.proposal.title,
            );
        }
        Ok(())
    }

    fn one(conn: &Connection, source: &Source, proposal: Proposal) -> Result<Match> {
        Ok(
            resolve(conn, std::slice::from_ref(source), vec![proposal], true)?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("missing match"))?
                .matched,
        )
    }

    #[test]
    fn exact_document_section_pins_revision_and_retains_code_spaces() -> Result<()> {
        let conn = db()?;
        let body = "```py\nif ready:\n    commit()\n```";
        conn.execute(
            "INSERT INTO notes(id, revision, category, title, body)
             VALUES (19, 7, 'document', 'Reference', ?)",
            [format!("# Workflow\n\n{body}\n\n# Appendix\nOther\n")],
        )?;
        conn.pragma_update(None, "query_only", true)?;
        let (source, proposal) = input(
            1,
            "Workflow",
            &format!("\r\n{}", body.replace('\n', "\r\n")),
        );
        let matched = one(&conn, &source, proposal)?;
        assert_eq!(
            (matched.action.as_str(), matched.note, matched.revision),
            ("duplicate", Some(19), Some(7))
        );

        let (source, proposal) = input(1, "Workflow", &body.replace("    commit", "  commit"));
        let matched = one(&conn, &source, proposal)?;
        assert_eq!(
            (matched.action.as_str(), matched.note, matched.revision),
            ("review", Some(19), Some(7))
        );
        Ok(())
    }

    #[test]
    fn near_match_with_different_title_and_stale_exact_have_different_pins() -> Result<()> {
        let conn = db()?;
        let body = "The scheduler starts deferred jobs when the queue drains and then records runtime results in the local ledger.";
        conn.execute(
            "INSERT INTO notes(id, revision, category, title, body)
             VALUES (9, 3, 'fact', 'Scheduler basics', ?)",
            [body],
        )?;
        let changed = body.replace("local", "shared");
        let (source, proposal) = input(1, "Execution overview", &changed);
        let matched = one(&conn, &source, proposal)?;
        assert_eq!((matched.action.as_str(), matched.note), ("review", Some(9)));

        conn.execute("UPDATE notes SET stale_since=1 WHERE id=9", [])?;
        let (source, proposal) = input(1, "Scheduler basics", body);
        let matched = one(&conn, &source, proposal)?;
        assert_eq!(
            (matched.action.as_str(), matched.note, matched.revision),
            ("review", None, None)
        );
        Ok(())
    }

    #[test]
    fn repeated_document_heading_requires_content_overlap_across_files() -> Result<()> {
        let conn = db()?;
        let (mut first, mut a) = input(
            1,
            "Results",
            "## Results\n\nThe cache saved twelve seconds.",
        );
        let (mut second, mut b) = input(2, "Results", "## Results\n\nFive compiler errors remain.");
        for source in [&mut first, &mut second] {
            source.sections[0].line = 4;
        }
        for proposal in [&mut a, &mut b] {
            proposal.category = "document".into();
            proposal.status = Some("research".into());
        }
        let run = |source: &Source, proposal: &Proposal| {
            resolve(
                &conn,
                &[first.clone(), source.clone()],
                vec![a.clone(), proposal.clone()],
                true,
            )
        };
        assert!(run(&second, &b)?.iter().all(|e| e.matched.action == "add"));
        second.sections[0].line = 1;
        assert!(
            run(&second, &b)?
                .iter()
                .all(|e| e.matched.action == "review")
        );
        second.sections[0].line = 4;
        second.sections[0].body.clone_from(&a.body);
        b.body.clone_from(&a.body);
        assert!(
            run(&second, &b)?
                .iter()
                .all(|e| e.matched.action == "review")
        );
        Ok(())
    }

    #[test]
    fn pending_overlap_preserves_both_entries_and_validates_coverage() -> Result<()> {
        let conn = db()?;
        let (first, a) = input(1, "Checklist", "Use the archived configuration.");
        let (second, b) = input(2, " checklist ", "Use the current configuration.");
        let sources = vec![first, second];
        assert!(resolve(&conn, &sources, vec![a.clone()], true).is_err());
        assert!(resolve(&conn, &sources, vec![a.clone(), a.clone()], true).is_err());
        let entries = resolve(&conn, &sources, vec![b.clone(), a.clone()], true)?;
        assert_eq!(entries[0].proposal.key, b.key);
        assert_eq!(entries[1].proposal.key, a.key);
        assert!(entries.iter().all(|entry| {
            entry.matched.action == "review"
                && entry.matched.note.is_none()
                && entry.matched.revision.is_none()
        }));
        Ok(())
    }

    #[test]
    fn open_work_requires_source_evidence_and_respects_existing_status() -> Result<()> {
        let conn = db()?;
        let (source, mut proposal) = input(
            1,
            "Refresh ledger",
            "Next maintenance window:\n- [ ] Refresh ledger",
        );
        proposal.category = "task".into();
        proposal.status = Some("done".into());
        assert_eq!(one(&conn, &source, proposal.clone())?.action, "review");
        proposal.status = Some("open".into());
        assert_eq!(one(&conn, &source, proposal.clone())?.action, "add");

        conn.execute(
            "INSERT INTO notes(id, revision, category, title, body) VALUES (9, 3, 'task', ?, ?)",
            params![proposal.title, proposal.body],
        )?;
        conn.execute("INSERT INTO note_task VALUES (9, 'done')", [])?;
        assert_eq!(one(&conn, &source, proposal.clone())?.action, "review");

        let (source, mut proposal) = input(2, "Inspect logs", "```md\n- [ ] Inspect logs\n```");
        proposal.category = "todo".into();
        assert_eq!(one(&conn, &source, proposal)?.action, "review");
        Ok(())
    }

    #[test]
    fn fresh_preview_uses_the_standalone_checkbox_title() -> Result<()> {
        let conn = db()?;
        for (body, status) in [
            (
                "- [ ] Add archival metrics to the disposable service.\n",
                "open",
            ),
            (
                "## Maintenance\r\n\r\n1. [X] Add archival metrics to the disposable service.\r\n",
                "done",
            ),
        ] {
            let (source, mut proposal) = input(1, "Add archival metrics", body);
            proposal.category = "todo".into();
            proposal.status = Some(status.into());
            let saved = resolve(
                &conn,
                std::slice::from_ref(&source),
                vec![proposal.clone()],
                false,
            )?;
            assert_eq!(saved[0].matched.action, "review");
            assert_eq!(saved[0].proposal.title, proposal.title);

            let entries = resolve(&conn, &[source], vec![proposal], true)?;
            let entry = &entries[0];
            assert_eq!(entry.matched.action, "add");
            assert_eq!(
                entry.proposal.title,
                "Add archival metrics to the disposable service."
            );
            assert_eq!(entry.proposal.body, body);
            assert_eq!(entry.proposal.status.as_deref(), Some(status));
        }
        Ok(())
    }

    #[test]
    fn derives_no_title_from_ambiguous_or_unconfirmed_checklists() -> Result<()> {
        let conn = db()?;
        let over_limit = format!("- [ ] {}", "a".repeat(121));
        for (body, status, review) in [
            ("- [ ] Confirm payment", None, false),
            ("- [ ] Confirm payment", Some("done"), false),
            ("- [ ] Confirm payment", Some("open"), true),
            (
                "- [ ] Confirm payment\n- [ ] Fund account",
                Some("open"),
                false,
            ),
            (
                "- [ ] Confirm payment\n  except cancelled invoices",
                Some("open"),
                false,
            ),
            (
                "An example follows:\n- [ ] Confirm payment",
                Some("open"),
                false,
            ),
            ("```md\n- [ ] Confirm payment\n```", Some("open"), false),
            ("> - [ ] Confirm payment", Some("open"), false),
            ("    - [ ] Confirm payment", Some("open"), false),
            ("1234567890. [ ] Confirm payment", Some("open"), false),
            (&over_limit, Some("open"), false),
        ] {
            let (source, mut proposal) = input(1, "Confirm", body);
            proposal.category = "task".into();
            proposal.status = status.map(str::to_owned);
            proposal.review = review;
            let entries = resolve(&conn, &[source], vec![proposal], true)?;
            assert_eq!(entries[0].matched.action, "review");
            assert_eq!(entries[0].proposal.title, "Confirm");
        }
        Ok(())
    }

    #[test]
    fn document_proposal_status_is_the_document_kind() -> Result<()> {
        let conn = db()?;
        let (source, mut proposal) =
            input(1, "Investigation", "Evidence from the archived ledger.");
        proposal.category = "document".into();
        proposal.status = Some("research".into());
        conn.execute(
            "INSERT INTO notes(id, revision, category, title, body) VALUES (9, 3, 'document', ?, ?)",
            params![proposal.title, proposal.body],
        )
        ?;
        conn.execute(
            "INSERT INTO note_document VALUES (9, 'draft', 'research')",
            [],
        )?;
        assert_eq!(one(&conn, &source, proposal.clone())?.action, "duplicate");
        conn.execute("UPDATE note_document SET status='superseded'", [])?;
        let matched = one(&conn, &source, proposal)?;
        assert_eq!((matched.action.as_str(), matched.note), ("review", None));
        Ok(())
    }
}
