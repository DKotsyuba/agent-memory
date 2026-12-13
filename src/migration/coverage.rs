//! Exact source coverage recorded after the migration note revisions have been verified.

use std::collections::{BTreeMap, BTreeSet};

use agent_memory_core::{
    notes::{document, project::Plan},
    reference,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Entry, Source};

type Pin = (i64, i64);

/// Record exact search coverage after migration verifies all note revisions.
/// Cleanup retains every protection, including protections unrelated to search.
/// A renewed review replaces older coverage.
pub(crate) fn record(conn: &Connection, sources: &[Source], verified: &[Entry]) -> Result<()> {
    let mut entries = BTreeMap::new();
    for entry in verified {
        ensure!(
            entries.insert(entry.proposal.key.as_str(), entry).is_none(),
            "duplicate verified migration section"
        );
    }

    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS migration_coverage (
            repo TEXT NOT NULL, path TEXT NOT NULL, digest TEXT NOT NULL, pins TEXT NOT NULL,
            PRIMARY KEY(repo, path)
         ) WITHOUT ROWID;",
    )?;
    let mut files = BTreeSet::new();
    let mut sections = BTreeSet::new();
    for source in sources {
        ensure!(
            reference::valid_repo(&source.repo)
                && reference::valid_path(&source.path)
                && files.insert((&source.repo, &source.path)),
            "invalid or repeated migration source path"
        );
        for section in &source.sections {
            ensure!(
                sections.insert(&section.key),
                "repeated migration section key"
            );
        }
        let pins = source
            .sections
            .iter()
            .map(|section| {
                let entry = entries.get(section.key.as_str())?;
                let matched = &entry.matched;
                let (note, revision) = (matched.note?, matched.revision?);
                (!entry.proposal.review
                    && entry.proposal.body == section.body
                    && matches!(matched.action.as_str(), "added" | "duplicate")
                    && note > 0
                    && revision > 0)
                    .then_some((note, revision))
            })
            .collect::<Option<BTreeSet<Pin>>>();
        if let Some(pins) = pins
            && !pins.is_empty()
            && exact_search_source(&tx, source, &entries)?
        {
            tx.execute(
                "INSERT INTO migration_coverage(repo,path,digest,pins) VALUES (?,?,?,?)
                 ON CONFLICT(repo,path) DO UPDATE SET digest=excluded.digest,pins=excluded.pins",
                params![
                    source.repo,
                    source.path,
                    source.digest,
                    serde_json::to_string(&pins)?
                ],
            )?;
        } else {
            tx.execute(
                "DELETE FROM migration_coverage WHERE repo=? AND path=?",
                params![source.repo, source.path],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Allow link and build protections that concern removal only. Require the
/// sections to reconstruct the pinned file so omissions leave it searchable.
fn exact_search_source(
    conn: &Connection,
    source: &Source,
    entries: &BTreeMap<&str, &Entry>,
) -> Result<bool> {
    if !source.protected.iter().all(|reason| {
        matches!(
            reason.as_str(),
            "incoming tracked reference"
                | "incomplete incoming reference inspection"
                | "documentation build dependency"
                | "external link"
        )
    }) {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    for section in &source.sections {
        digest.update(section.body.as_bytes());
    }
    if format!("{:x}", digest.finalize()) != source.digest {
        return Ok(false);
    }

    // Document chunks can omit lines (for example, an empty heading) or trim
    // long ones. Check the actual pinned document even for typed proposals.
    let mut document_body = conn.prepare_cached(
        "SELECT id,body FROM notes WHERE id=? AND revision=? AND category='document'",
    )?;
    for section in &source.sections {
        let matched = &entries[section.key.as_str()].matched;
        let document = document_body
            .query_row(params![matched.note, matched.revision], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        if let Some((id, body)) = document
            && !document_covers_search(id, &body, &section.body)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Require a document's indexed text to retain every nonblank source line.
fn document_covers_search(id: i64, document: &str, section: &str) -> bool {
    let (preamble, parts) = document::parts(id, document);
    let lines: BTreeSet<_> = preamble
        .lines()
        .chain(parts.iter().flat_map(|part| part.body.lines()))
        .map(str::trim)
        .collect();
    section
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .all(|line| lines.contains(line))
}

#[derive(Debug, Serialize)]
struct Covered {
    digest: String,
    /// Note id and mutation sequence at the verified revision in this read snapshot.
    visible: Vec<(i64, i64)>,
}

#[derive(Debug, Default)]
pub(crate) struct Coverage(BTreeMap<String, BTreeMap<String, Covered>>);

impl Coverage {
    /// Read the coverage ledger and active, current revision pins in one notes snapshot.
    pub(crate) fn load(conn: &Connection, workspace: &str) -> Result<Self> {
        let tx = conn.unchecked_transaction()?;
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='migration_coverage' AND type='table')",
            [],
            |row| row.get(0),
        )?;
        if !present {
            return Ok(Self::default());
        }
        let mut files = BTreeMap::<_, BTreeMap<_, _>>::new();
        {
            let mut candidates =
                tx.prepare("SELECT repo,path,digest,pins FROM migration_coverage")?;
            let mut candidates = candidates.query([])?;
            let mut live = tx.prepare(
                "SELECT seq FROM notes WHERE id=? AND revision=? AND workspace=?
                 AND state='active' AND stale_since IS NULL AND superseded_by IS NULL",
            )?;
            while let Some(row) = candidates.next()? {
                let pins: Vec<Pin> = serde_json::from_str(row.get_ref(3)?.as_str()?)?;
                if pins.is_empty() {
                    continue;
                }
                let expected = pins.len();
                let mut visible = Vec::with_capacity(expected);
                for (id, revision) in pins {
                    let Some(seq) = live
                        .query_row(params![id, revision, workspace], |row| row.get(0))
                        .optional()?
                    else {
                        break;
                    };
                    visible.push((id, seq));
                }
                if visible.len() == expected {
                    files.entry(row.get(0)?).or_default().insert(
                        row.get(1)?,
                        Covered {
                            digest: row.get(2)?,
                            visible,
                        },
                    );
                }
            }
        }
        tx.commit()?;
        Ok(Self(files))
    }

    /// Include the active coverage in refresh comparisons even when Git is unchanged.
    pub(crate) fn stamp(&self) -> Result<Option<String>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&self.0)?)
        )))
    }

    /// Require each pinned version to be in the actual search projection for this build.
    pub(crate) fn retain_projected(&mut self, plan: &Plan) {
        if self.0.is_empty() {
            return;
        }
        let projected: BTreeMap<_, _> = plan
            .live
            .iter()
            .filter(|note| !note.meta.closed())
            .map(|note| (note.id, note.meta.seq))
            .collect();
        self.0.retain(|_, files| {
            files.retain(|_, file| {
                file.visible
                    .iter()
                    .all(|(id, seq)| projected.get(id) == Some(seq))
            });
            !files.is_empty()
        });
    }

    pub(crate) fn digest(&self, repo: &str, path: &str) -> Option<&str> {
        Some(&self.0.get(repo)?.get(path)?.digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::{Match, Proposal, Section};

    #[test]
    fn coverage_requires_every_section_and_current_pin() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE notes(id,revision,workspace,state,seq,stale_since,superseded_by,category,body);
             INSERT INTO notes VALUES
                (1,2,'ws','active',7,NULL,NULL,'fact',''),
                (2,3,'ws','active',8,NULL,NULL,'document','A migrated section');",
        )?;
        assert!(Coverage::load(&conn, "ws")?.stamp()?.is_none());
        let keys = ["a".repeat(64), "b".repeat(64)];
        let body = "A migrated section\n";
        let mut source = Source {
            repo: "repo".into(),
            path: "docs/plan.md".into(),
            head: "a".repeat(40),
            digest: format!("{:x}", Sha256::digest(body.repeat(keys.len()))),
            protected: Vec::new(),
            sections: keys
                .iter()
                .map(|key| Section {
                    key: key.clone(),
                    heading: "Heading".into(),
                    body: body.into(),
                    line: 1,
                })
                .collect(),
        };
        let entry = |index: usize, action: &str, note, revision| Entry {
            proposal: Proposal {
                key: keys[index].clone(),
                category: "fact".into(),
                title: "Heading".into(),
                body: body.into(),
                status: None,
                reason: String::new(),
                review: false,
            },
            matched: Match {
                action: action.into(),
                note,
                revision,
                reason: String::new(),
            },
        };
        let added = entry(0, "added", Some(1), Some(2));
        let duplicate = entry(1, "duplicate", Some(2), Some(3));
        let unpinned = entry(1, "duplicate", Some(2), None);
        let review = entry(1, "review", Some(2), Some(3));
        let mut changed = duplicate.clone();
        changed.proposal.body.push_str("Additional text");
        let current_stamp = || Coverage::load(&conn, "ws")?.stamp();
        let record_one = |source: &Source, entries: &[Entry]| {
            record(&conn, std::slice::from_ref(source), entries)
        };

        record_one(&source, &[added.clone(), duplicate.clone()])?;
        assert!(current_stamp()?.is_some());
        assert!(Coverage::load(&conn, "other")?.stamp()?.is_none());
        conn.execute("UPDATE notes SET revision=4 WHERE id=2", [])?;
        assert!(current_stamp()?.is_none());
        for state in ["forgotten", "unverified"] {
            conn.execute("UPDATE notes SET revision=3,state=? WHERE id=2", [state])?;
            assert!(current_stamp()?.is_none());
        }
        conn.execute("UPDATE notes SET state='active' WHERE id=2", [])?;
        assert!(current_stamp()?.is_some());
        conn.execute("UPDATE notes SET stale_since=1 WHERE id=2", [])?;
        assert!(current_stamp()?.is_none());
        conn.execute(
            "UPDATE notes SET stale_since=NULL,superseded_by=1 WHERE id=2",
            [],
        )?;
        assert!(current_stamp()?.is_none());
        conn.execute("UPDATE notes SET superseded_by=NULL WHERE id=2", [])?;

        for entries in [
            vec![added.clone()],
            vec![added.clone(), unpinned],
            vec![added.clone(), review],
            vec![added.clone(), changed],
        ] {
            record_one(&source, &[added.clone(), duplicate.clone()])?;
            record_one(&source, &entries)?;
            assert!(current_stamp()?.is_none());
        }
        let complete = [added, duplicate];
        source.protected = [
            "incoming tracked reference",
            "incomplete incoming reference inspection",
            "documentation build dependency",
            "external link",
        ]
        .map(str::to_owned)
        .to_vec();
        record_one(&source, &complete)?;
        assert!(current_stamp()?.is_some());
        for reason in [
            "required project documentation",
            "ambiguous Markdown basename",
            "ambiguous Markdown structure or path",
            "Markdown frontmatter",
            "owner review",
        ] {
            source.protected.push(reason.into());
            record_one(&source, &complete)?;
            assert!(current_stamp()?.is_none());
            source.protected.pop();
        }
        source.sections.pop();
        record_one(&source, &complete[..1])?;
        assert!(current_stamp()?.is_none());
        Ok(())
    }

    #[test]
    fn document_coverage_requires_full_lines_in_search() {
        let exact = "# Covered\n\nFull line.";
        assert!(document_covers_search(1, exact, exact));
        let long = format!("# Long line\n\n{} unique suffix", "x".repeat(4_000));
        assert!(!document_covers_search(1, &long, &long));
        let heading = "# Heading without a body";
        assert!(!document_covers_search(1, heading, heading));
    }
}
