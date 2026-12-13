//! Report likely overlap between indexed Markdown and current notes during consolidation.

use std::{borrow::Cow, collections::HashMap, io, path::Path};

use agent_memory_core::{
    notes,
    redact::{Redactor, eligible, safe_identifier},
    reference::{FileRef, Labels},
    store,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, params};

const DOC_LIMIT: usize = 2048;
const NOTES_PER_STATE: usize = 512;
const BODY_BYTES: usize = 4096;
const REF_BYTES: usize = 240;
const WARNING_LIMIT: usize = 3;

pub(crate) fn report(
    db: &Path,
    workspace: &str,
    repos: &[&str],
    redactor: &Redactor,
) -> Result<Option<String>> {
    if repos.is_empty() {
        return Ok(None);
    }
    let path = notes::path_for(db);
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => {
            result?;
        }
    }
    // The usual notes reader can migrate an old store. This advisory uses the
    // original columns through a strictly read-only connection.
    store::private_file(&path)?;
    let notes = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let identity: i32 = notes.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if identity == 0 {
        return Ok(None);
    }
    ensure!(
        identity == 0x414D_4E54,
        "unexpected notes database identity"
    );

    let index = store::readable(db)?;
    let snapshot = index.unchecked_transaction()?;
    warnings(&snapshot, &notes, workspace, repos, redactor)
}

struct Note {
    repo: Option<String>,
    title: String,
    id: i64,
    revision: i64,
}

fn warnings(
    index: &Connection,
    notes: &Connection,
    workspace: &str,
    repos: &[&str],
    redactor: &Redactor,
) -> Result<Option<String>> {
    let mut candidates: HashMap<String, Vec<Note>> = HashMap::new();
    let mut current = notes.prepare(
        "SELECT id, revision, repo, title, body FROM (
            SELECT id, revision, repo, title, body, workspace FROM notes
            WHERE state=?1 ORDER BY updated_at DESC, id LIMIT ?2
         )
         WHERE workspace=?3 AND length(CAST(body AS BLOB)) BETWEEN 1 AND ?4
           AND length(CAST(title AS BLOB)) <= ?4",
    )?;
    for state in ["active", "unverified"] {
        let mut rows = current.query(params![
            state,
            NOTES_PER_STATE as i64,
            workspace,
            BODY_BYTES as i64
        ])?;
        while let Some(row) = rows.next()? {
            let body: String = row.get(4)?;
            let body = normalize(&body);
            if meaningful(&body) {
                candidates.entry(body.into_owned()).or_default().push(Note {
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    repo: row.get(2)?,
                    title: row.get(3)?,
                });
            }
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    let labels = Labels::from_snapshot(index)?;
    // Bound the rows read before applying the path and primary-revision checks.
    let mut docs = index.prepare(
        "SELECT ref, body FROM (
            SELECT ref, body FROM chunks WHERE source='doc'
            ORDER BY date DESC, id DESC LIMIT ?1
         )
         WHERE length(CAST(ref AS BLOB)) <= ?2
           AND length(CAST(body AS BLOB)) BETWEEN 1 AND ?3",
    )?;
    let mut rows = docs.query(params![
        DOC_LIMIT as i64,
        REF_BYTES as i64,
        BODY_BYTES as i64
    ])?;
    let mut exact = Vec::new();
    let mut near = Vec::new();
    while let Some(row) = rows.next()? {
        let reference: String = row.get(0)?;
        let Ok(file) = FileRef::parse(&reference) else {
            continue;
        };
        if !repos.contains(&file.repo)
            || !labels.is_primary(file.repo, file.rev)
            || file.lines.is_none()
            || !eligible(file.path)
            || !safe_identifier(redactor, &reference)
            || !file.path.rsplit_once('.').is_some_and(|(_, ext)| {
                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
            })
        {
            continue;
        }
        let body: String = row.get(1)?;
        let body = normalize(&body);
        if !meaningful(&body) {
            continue;
        }
        let find = |body: &str, title: Option<&str>| {
            candidates.get(body)?.iter().find(|note| {
                note.repo.as_deref().is_none_or(|repo| repo == file.repo)
                    && title.is_none_or(|heading| note.title.trim() == heading)
            })
        };
        if let Some(note) = find(&body, None) {
            exact.push(format!(
                "{reference} ↔ note-{}@{} (exact)",
                note.id, note.revision
            ));
            if exact.len() > WARNING_LIMIT {
                break;
            }
        } else if near.len() <= WARNING_LIMIT
            && let Some((heading, prose)) = headed_body(&body)
            && let Some(note) = find(prose, Some(heading))
        {
            near.push(format!(
                "{reference} ↔ note-{}@{} (heading matches note title)",
                note.id, note.revision
            ));
        }
    }
    let more = exact.len() + near.len() > WARNING_LIMIT;
    exact.extend(near);
    exact.truncate(WARNING_LIMIT);
    Ok((!exact.is_empty()).then(|| {
        let suffix = if more {
            " (more candidates in this pass)"
        } else {
            ""
        };
        format!(
            "review Markdown/note duplicates: {}{suffix}",
            exact.join(", ")
        )
    }))
}

/// Ignore boundary blank lines and CRLF while preserving indentation and Markdown syntax.
fn normalize(body: &str) -> Cow<'_, str> {
    let body = body.trim_matches(['\n', '\r']);
    if body.contains("\r\n") {
        Cow::Owned(body.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(body)
    }
}

fn meaningful(body: &str) -> bool {
    !body.contains("[REDACTED]") && body.chars().any(char::is_alphanumeric)
}

/// A Markdown heading may have become the note's title. Require substantial text
/// and exact agreement after removing only the heading and boundary newlines.
fn headed_body(body: &str) -> Option<(&str, &str)> {
    let (heading, prose) = body.split_once('\n')?;
    let syntax = heading.trim_start_matches(' ');
    let title = syntax.trim_start_matches('#');
    let level = syntax.len() - title.len();
    let prose = prose.trim_matches('\n');
    (heading.len() - syntax.len() <= 3
        && (1..=6).contains(&level)
        && title.starts_with([' ', '\t'])
        && !title.trim().is_empty()
        && prose.len() >= 64
        && prose.split_whitespace().take(8).count() == 8)
        .then(|| (title.trim(), prose))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OVERLAY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PROSE: &str = "Rebuild the local fixture after updating the generated schema to keep migrations reproducible.";

    fn fixture() -> Result<(Connection, Connection)> {
        let index = Connection::open_in_memory()?;
        index.execute_batch(
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE chunks (id INTEGER PRIMARY KEY, ref TEXT, source TEXT, date TEXT, body TEXT);
             CREATE INDEX chunk_source_date ON chunks(source, date);",
        )?;
        let snapshot = serde_json::json!({"revisions": {"core": [HEAD, OVERLAY], "peer": [HEAD]}});
        let tx = index.unchecked_transaction()?;
        store::set_meta(&tx, "last_build", &snapshot.to_string())?;
        tx.commit()?;
        let notes = Connection::open_in_memory()?;
        notes.execute_batch(
            "CREATE TABLE notes (
                 id INTEGER PRIMARY KEY, revision INTEGER, repo TEXT, workspace TEXT,
                 title TEXT, body TEXT, state TEXT, updated_at INTEGER
             );
             CREATE INDEX note_state ON notes(state, updated_at DESC);",
        )?;
        Ok((index, notes))
    }

    fn doc(index: &Connection, repo: &str, rev: &str, path: &str, body: &str) -> Result<()> {
        index.execute(
            "INSERT INTO chunks (ref, source, body) VALUES (?1, 'doc', ?2)",
            params![format!("{repo}@{rev}:{path}:1-4"), body],
        )?;
        Ok(())
    }

    #[test]
    fn recommends_exact_and_agreeing_heading_matches_with_scoped_refs() -> Result<()> {
        let (index, notes) = fixture()?;
        notes.execute_batch(
            "INSERT INTO notes VALUES
               (1, 2, 'core', 'atlas', 'Fixture', 'Exact Markdown text.', 'active', 1),
               (2, 4, NULL, 'atlas', 'Rebuild', '', 'unverified', 2),
               (3, 1, 'peer', 'atlas', 'Peer', 'Only in peer.', 'active', 3),
               (4, 1, 'core', 'other', 'Private', 'Other workspace.', 'active', 4),
               (5, 1, 'core', 'atlas', 'Old', 'Superseded text.', 'superseded', 5),
               (6, 1, 'core', 'atlas', 'Secret', 'example [REDACTED]', 'active', 6);",
        )?;
        notes.execute("UPDATE notes SET body=?1 WHERE id=2", [PROSE])?;
        doc(&index, "core", HEAD, "exact.md", "\nExact Markdown text.\n")?;
        doc(
            &index,
            "core",
            HEAD,
            "rebuild.MD",
            &format!("## Rebuild\r\n\r\n{PROSE}\r\n"),
        )?;
        doc(
            &index,
            "core",
            HEAD,
            "wrong-title.md",
            &format!("# Unrelated\n{PROSE}"),
        )?;
        doc(
            &index,
            "core",
            HEAD,
            "changed.md",
            &format!("# Rebuild\nNever {PROSE}"),
        )?;
        doc(
            &index,
            "core",
            HEAD,
            "wrong-extension.txt",
            "Exact Markdown text.",
        )?;
        doc(
            &index,
            "core",
            OVERLAY,
            "overlay.md",
            "Exact Markdown text.",
        )?;
        doc(&index, "peer", HEAD, "outside.md", PROSE)?;
        doc(&index, "core", HEAD, "wrong-note-repo.md", "Only in peer.")?;
        doc(
            &index,
            "core",
            HEAD,
            "wrong-workspace.md",
            "Other workspace.",
        )?;
        doc(&index, "core", HEAD, "old.md", "Superseded text.")?;
        doc(&index, "core", HEAD, "redacted.md", "example [REDACTED]")?;
        assert_eq!(
            warnings(
                &index,
                &notes,
                "atlas",
                &["core"],
                &Redactor::with_key(None)?
            )?,
            Some(format!(
                "review Markdown/note duplicates: core@{HEAD}:exact.md:1-4 ↔ note-1@2 (exact), \
                 core@{HEAD}:rebuild.MD:1-4 ↔ note-2@4 (heading matches note title)"
            )),
        );
        Ok(())
    }

    #[test]
    fn limits_report_refs_and_prioritizes_exact_matches() -> Result<()> {
        let (index, notes) = fixture()?;
        notes.execute(
            "INSERT INTO notes VALUES (1, 1, NULL, 'atlas', 'Rebuild', ?1, 'active', 1)",
            [PROSE],
        )?;
        for i in 0..=WARNING_LIMIT {
            doc(&index, "core", HEAD, &format!("exact-{i}.md"), PROSE)?;
        }
        doc(
            &index,
            "core",
            HEAD,
            "heading.md",
            &format!("# Rebuild\n{PROSE}"),
        )?;
        let report = warnings(
            &index,
            &notes,
            "atlas",
            &["core"],
            &Redactor::with_key(None)?,
        )?
        .unwrap_or_default();
        assert_eq!(report.matches("note-1@1").count(), WARNING_LIMIT);
        assert!(report.ends_with("(more candidates in this pass)"));
        assert!(!report.contains("heading.md"));
        Ok(())
    }
}
