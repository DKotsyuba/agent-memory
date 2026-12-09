//! Line-preserving Markdown, prose, and code chunking.

use crate::{
    classify::FileKind,
    reference::{FileRef, Lines},
};

/// Source type stored alongside each chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Documentation from a tracked file.
    Doc,
    /// A Git commit message.
    Commit,
    /// A verified agent report.
    Report,
    /// A durable Agent Pool record.
    Pool,
    /// Tracked source, configuration, migration, or schema text.
    Code,
    /// An agent-written note projected from `notes.sqlite`.
    Note,
}

impl Source {
    /// The stable SQLite and CLI spelling for the source.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Doc => "doc",
            Self::Commit => "commit",
            Self::Report => "report",
            Self::Pool => "pool",
            Self::Code => "code",
            Self::Note => "note",
        }
    }

    /// Default role for a chunk, reserving graph role tagging for later.
    fn role(self, path: Option<&str>) -> &'static str {
        match self {
            Self::Code
                if path.is_some_and(|path| {
                    path.split('/')
                        .any(|p| matches!(p, "test" | "tests" | "__tests__"))
                        || [".test.", ".spec.", "_test."]
                            .iter()
                            .any(|part| path.contains(part))
                }) =>
            {
                "test"
            }
            Self::Code => "production",
            Self::Pool => "report",
            _ => self.as_str(),
        }
    }
}

/// Origin information needed to form a stable reference and retain lookup coordinates.
#[derive(Debug)]
pub enum Origin<'a> {
    /// A file pinned to a Git commit.
    GitFile {
        /// Repository name within the workspace.
        repo: &'a str,
        /// Commit object ID.
        rev: &'a str,
        /// Path relative to the repository root.
        path: &'a str,
        /// Configured classification of this file.
        kind: FileKind,
    },
    /// A Git commit message.
    Commit {
        /// Repository name within the workspace.
        repo: &'a str,
        /// Commit object ID.
        rev: &'a str,
    },
    /// A verified agent report.
    Report {
        /// External execution ID.
        id: &'a str,
    },
    /// An archived Agent Pool decision, completion, or chat overview.
    Pool {
        /// Stable archive ID.
        id: &'a str,
    },
}

impl Origin<'_> {
    /// Derive the source category so refs cannot disagree with indexed provenance.
    fn source(&self) -> Source {
        match self {
            Self::GitFile {
                kind: FileKind::Doc,
                ..
            } => Source::Doc,
            Self::GitFile { .. } => Source::Code,
            Self::Commit { .. } => Source::Commit,
            Self::Report { .. } => Source::Report,
            Self::Pool { .. } => Source::Pool,
        }
    }

    /// Encode chunk coordinates or prose ordinal in a retrievable reference.
    fn reference(&self, lines: Lines, index: usize, repeated: bool) -> String {
        match self {
            Self::GitFile {
                repo, rev, path, ..
            } => FileRef {
                repo,
                rev,
                path,
                lines: Some(lines),
                part: repeated.then_some(index),
            }
            .to_string(),
            Self::Commit { repo, rev } => format!("{repo}@{rev}#{index}"),
            Self::Report { id } | Self::Pool { id } => format!("{id}#{index}"),
        }
    }

    /// Return the optional indexed Git coordinates for filters and future graph lookups.
    fn coordinates(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        match *self {
            Self::GitFile {
                repo, rev, path, ..
            } => (Some(repo), Some(rev), Some(path)),
            Self::Commit { repo, rev } => (Some(repo), Some(rev), None),
            Self::Report { .. } | Self::Pool { .. } => (None, None, None),
        }
    }
}

/// A redacted searchable record with exact source provenance.
#[derive(Debug)]
pub struct Chunk {
    /// Canonical CLI lookup reference.
    pub reference: String,
    /// Broad source category.
    pub source: Source,
    /// Configured classification for tracked files.
    pub file_kind: Option<FileKind>,
    /// Durable source record row when this chunk belongs to an archived payload.
    pub record_id: Option<i64>,
    /// Repository name when there is Git provenance.
    pub repo: Option<String>,
    /// Immutable Git revision when present.
    pub rev: Option<String>,
    /// Repository-relative file path when present.
    pub path: Option<String>,
    /// Inclusive, one-based chunk coordinates.
    pub lines: Lines,
    /// Index role used for role filtering.
    pub role: &'static str,
    /// ISO date for commits and reports when known.
    pub date: Option<String>,
    /// Redacted title and optional section heading.
    pub title: String,
    /// Redacted source text.
    pub body: String,
}

struct Section<'a> {
    heading: &'a str,
    body: String,
    lines: Lines,
}

/// Split redacted content into bounded chunks with one-based source lines.
pub fn chunks(origin: Origin<'_>, date: Option<&str>, title: &str, body: &str) -> Vec<Chunk> {
    let source = origin.source();
    let sections = sections(
        body,
        matches!(source, Source::Doc | Source::Report | Source::Pool),
    );
    let (repo, rev, path) = origin.coordinates();
    let file_kind = match origin {
        Origin::GitFile { kind, .. } => Some(kind),
        _ => None,
    };
    let mut previous = None;
    sections
        .into_iter()
        .enumerate()
        .map(|(index, section)| {
            let repeated = previous == Some(section.lines);
            previous = Some(section.lines);
            Chunk {
                reference: origin.reference(section.lines, index + 1, repeated),
                source,
                file_kind,
                record_id: None,
                repo: repo.map(str::to_owned),
                rev: rev.map(str::to_owned),
                path: path.map(str::to_owned),
                lines: section.lines,
                role: source.role(path),
                date: date.map(str::to_owned),
                title: if section.heading.is_empty() {
                    title.to_owned()
                } else {
                    format!("{title} — {}", prefix(section.heading, 512))
                },
                body: section.body,
            }
        })
        .collect()
}

/// Build sections along headings and split each at a line and UTF-8 byte budget.
fn sections(body: &str, markdown: bool) -> Vec<Section<'_>> {
    const BYTES: usize = 3600;
    const LINES: usize = 55;
    let mut result = Vec::new();
    let mut section = Section {
        heading: "",
        body: String::new(),
        lines: Lines { first: 1, last: 1 },
    };
    let mut fence: Option<(u8, usize)> = None;
    for (index, line) in body.lines().enumerate() {
        let number = index + 1;
        if markdown
            && let Some(syntax) = line
                .strip_prefix("   ")
                .or_else(|| (!line.starts_with('\t')).then(|| line.trim_start_matches(' ')))
                .filter(|syntax| line.len() - syntax.len() <= 3)
        {
            let marker = syntax.as_bytes().first().copied();
            if let Some(ch @ (b'\x60' | b'~')) = marker {
                let count = syntax.bytes().take_while(|byte| *byte == ch).count();
                if count >= 3 {
                    match fence {
                        Some((open, width))
                            if open == ch
                                && count >= width
                                && syntax[count..].trim().is_empty() =>
                        {
                            fence = None
                        }
                        None => fence = Some((ch, count)),
                        _ => {}
                    }
                }
            } else if fence.is_none() && marker == Some(b'#') {
                let count = syntax.bytes().take_while(|byte| *byte == b'#').count();
                if count <= 6 && syntax[count..].starts_with([' ', '\t']) {
                    flush(&mut result, &mut section);
                    section.heading = syntax[count..].trim();
                }
            }
        }
        let mut rest = line;
        loop {
            let piece = prefix(rest, BYTES - 1);
            if !section.body.is_empty()
                && (section.body.len() + piece.len() + 1 > BYTES
                    || number - section.lines.first >= LINES)
            {
                flush(&mut result, &mut section);
            }
            if section.body.is_empty() {
                section.lines.first = number;
            }
            section.lines.last = number;
            section.body.push_str(piece);
            section.body.push('\n');
            rest = &rest[piece.len()..];
            if rest.is_empty() {
                break;
            }
            flush(&mut result, &mut section);
        }
    }
    flush(&mut result, &mut section);
    result
}

/// Preserve nonblank sections and reset the body buffer.
fn flush<'a>(out: &mut Vec<Section<'a>>, section: &mut Section<'a>) {
    let body = std::mem::take(&mut section.body);
    if !body.trim().is_empty() {
        out.push(Section {
            heading: section.heading,
            body,
            lines: section.lines,
        });
    }
}

/// Take a UTF-8 prefix bounded by bytes.
pub fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(text.len().min(limit))]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Preserve literal headings inside fences and coordinates across UTF-8 line splits.
    #[test]
    fn markdown_and_long_code_lines() {
        let docs = chunks(
            Origin::GitFile {
                repo: "r",
                rev: "1234567",
                path: "guide.md",
                kind: FileKind::Doc,
            },
            None,
            "guide",
            "# Outer\n~~~rs\n# Literal heading\n~~~\n## Next\nbody",
        );
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].lines.last, 4);
        assert!(docs[0].body.contains("# Literal heading"));
        assert!(docs[1].title.ends_with("Next"));
        let long = "界".repeat(3000);
        let code = chunks(
            Origin::GitFile {
                repo: "r",
                rev: "1234567",
                path: "test.rs",
                kind: FileKind::Code,
            },
            None,
            "code",
            &long,
        );
        assert_eq!(code.len(), 3);
        assert_eq!(
            code.iter().map(|c| c.body.trim_end()).collect::<String>(),
            long
        );
        assert_eq!(code[2].reference, "r@1234567:test.rs:1-1#3");
    }
}
