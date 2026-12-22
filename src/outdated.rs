//! Warnings next to a shown document or note that a newer accepted decision affects. Only
//! declared `affects` and `about` links count, see [`outdated_by`]. A link may also say the
//! decision governs the text, so the warning asks to check and claims nothing more.

use std::fmt::Write as _;

use agent_memory_core::{
    notes::{
        document::parse_section_ref,
        parse_ref,
        stale::{Shown, outdated_by, prose},
    },
    reference::{FileRef, Labels},
};
use anyhow::Result;
use rusqlite::{Connection, params};

/// Most warnings added to one answer.
const MAX_WARNINGS: usize = 3;

/// One warning and the shown item it belongs to.
struct Warning {
    /// `note-N`, or `repo@` and `:path` of a document.
    note: Option<String>,
    file: Option<(String, String)>,
    text: String,
}

/// Warnings for the shown references of one answer.
pub(crate) struct Warnings(Vec<Warning>);

/// The day of the last indexed commit that changes a shown file, when the index covers
/// one. Commits older than the indexed history window are not covered.
fn last_changed(index: &Connection, reference: &str) -> Result<Option<String>> {
    let pinned = Labels::from_snapshot(index)?.pin(reference);
    let file = FileRef::parse(&pinned)?;
    Ok(index
        .prepare_cached(
            "SELECT max(c.date) FROM nodes f
             JOIN edges e ON e.dst=f.id AND e.type='changes'
             JOIN nodes k ON k.id=e.src
             JOIN chunks c ON c.repo=f.repo AND c.rev=substr(k.ref, instr(k.ref,'@')+1)
                  AND c.source='commit'
             WHERE f.repo=?1 AND f.rev>=?2 AND f.rev<?2||'g' AND f.path=?3 AND f.kind='file'",
        )?
        .query_row(params![file.repo, file.rev, file.path], |row| row.get(0))?)
}

impl Warnings {
    /// Look up the shown refs. A notes store that cannot be read gives no warnings and
    /// never fails the answer.
    pub(crate) fn find<'a>(
        notes: Option<&Connection>,
        index: Option<&Connection>,
        refs: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut found: Vec<Warning> = Vec::new();
        let Some(notes) = notes else {
            return Self(found);
        };
        for reference in refs {
            if found.len() == MAX_WARNINGS {
                break;
            }
            let note = parse_ref(reference)
                .filter(|_| reference.starts_with("note-"))
                .or_else(|| parse_section_ref(reference).map(|(id, _)| id));
            let file = FileRef::parse(reference).ok();
            let shown = match (note, &file) {
                (Some(id), _) => Shown::Note(id),
                (None, Some(file)) if prose(file.path) => Shown::File {
                    repo: file.repo,
                    path: file.path,
                    lines: file.lines,
                },
                _ => continue,
            };
            let outdating = match outdated_by(notes, shown) {
                Ok(Some(outdating)) => outdating,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!("decision warnings unavailable: {error:#}");
                    break;
                }
            };
            // A file changed on or after the decision day has had its chance to follow it.
            let followed = note.is_none()
                && index.is_some_and(|index| {
                    last_changed(index, reference)
                        .ok()
                        .flatten()
                        .is_some_and(|day| day >= outdating.date)
                });
            if followed {
                continue;
            }
            let text = format!(
                "newer decision note-{} ({}) concerns this, check it",
                outdating.decision, outdating.date
            );
            let note = note.map(|id| format!("note-{id}"));
            let file = file
                .filter(|_| note.is_none())
                .map(|file| (file.repo.to_owned(), file.path.to_owned()));
            if !found.iter().any(|w| w.note == note && w.file == file) {
                found.push(Warning { note, file, text });
            }
        }
        Self(found)
    }

    /// Upper bound of the bytes [`Warnings::insert`] adds.
    pub(crate) fn bytes(&self) -> usize {
        self.0
            .iter()
            .map(|warning| {
                let subject = warning.note.as_ref().map_or_else(
                    || {
                        warning
                            .file
                            .as_ref()
                            .map_or(0, |(repo, path)| repo.len() + path.len() + 1)
                    },
                    String::len,
                );
                warning.text.len() + subject + 16
            })
            .sum()
    }

    /// Put each warning under the result line that shows its subject, or first when the
    /// page has no such line.
    pub(crate) fn insert(&self, page: &mut String) {
        let mut top = String::new();
        for warning in &self.0 {
            let mut at = 0;
            let after = page.split_inclusive('\n').find_map(|line| {
                at += line.len();
                (line.ends_with('\n') && warning.heads(line)).then_some(at)
            });
            match after {
                Some(after) => page.insert_str(after, &format!("   ! {}\n", warning.text)),
                None => {
                    let subject = match (&warning.note, &warning.file) {
                        (Some(note), _) => note.clone(),
                        (None, Some((repo, path))) => format!("{repo}:{path}"),
                        (None, None) => continue,
                    };
                    let _ = writeln!(top, "! {subject}: {}", warning.text);
                }
            }
        }
        page.insert_str(0, &top);
    }
}

impl Warning {
    /// Whether this line is the heading of the warned result: a numbered search hit, a pack
    /// section or a note's first line.
    fn heads(&self, line: &str) -> bool {
        let heading = line.starts_with(|c: char| c.is_ascii_digit()) && line.contains(". [")
            || line.starts_with('⟨')
            || line.starts_with("note-");
        if !heading {
            return false;
        }
        match (&self.note, &self.file) {
            (Some(note), _) => {
                line.starts_with(&format!("{note} ")) || line.contains(&format!("] {note} "))
            }
            (None, Some((repo, path))) => {
                let path = format!(":{path}");
                line.contains(&format!("{repo}@"))
                    && line
                        .match_indices(&path)
                        .any(|(at, _)| line[at + path.len()..].starts_with([':', ' ', '⟩', '\n']))
            }
            (None, None) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warnings() -> Warnings {
        Warnings(vec![
            Warning {
                note: None,
                file: Some(("repo".into(), "docs/stand.md".into())),
                text: "old guide".into(),
            },
            Warning {
                note: Some("note-12".into()),
                file: None,
                text: "old note".into(),
            },
        ])
    }

    #[test]
    fn warnings_follow_their_heading_or_lead_the_page() {
        let mut page = "1. [doc] repo@origin/main:docs/stand.md:1-4\n    1  # Stand\n\
                        2. [note:fact] note-12 Stand works\n3. [note:fact] note-120 other\n"
            .to_owned();
        let bytes = page.len();
        warnings().insert(&mut page);
        assert!(
            page.contains("docs/stand.md:1-4\n   ! old guide\n"),
            "{page}"
        );
        assert!(
            page.contains("note-12 Stand works\n   ! old note\n"),
            "{page}"
        );
        assert!(page.len() <= bytes + warnings().bytes());

        let mut shown = "    1  # Stand\n".to_owned();
        warnings().insert(&mut shown);
        assert!(
            shown.starts_with("! repo:docs/stand.md: old guide\n! note-12: old note\n"),
            "{shown}"
        );
    }
}
