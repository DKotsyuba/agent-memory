//! Read-only search coverage left by the retired Markdown migration.
//!
//! Older releases recorded, in the notes database, Markdown file versions whose
//! sections were all verified as current notes. Nothing writes this ledger any
//! more. A recorded file version stays out of text search only while every
//! pinned note revision is still active, current and projected into the index.

use std::collections::BTreeMap;

use agent_memory_core::notes::project::Plan;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Note id and its verified revision, as recorded by the migration.
type Pin = (i64, i64);

#[derive(Debug, Serialize)]
struct Covered {
    digest: String,
    /// Note id and mutation sequence at the verified revision in this read snapshot.
    visible: Vec<(i64, i64)>,
}

/// Covered file versions by repository and path.
#[derive(Debug, Default)]
pub(crate) struct Coverage(BTreeMap<String, BTreeMap<String, Covered>>);

impl Coverage {
    /// Read the coverage ledger and active general-space pins in one notes snapshot.
    /// A notes database without the legacy table has no coverage.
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
                "SELECT seq FROM notes WHERE space_slot=1 AND id=? AND revision=? AND workspace=?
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

    /// The covered digest of one file, if its coverage is still current.
    pub(crate) fn digest(&self, repo: &str, path: &str) -> Option<&str> {
        Some(&self.0.get(repo)?.get(path)?.digest)
    }
}

/// Write one legacy ledger row exactly as older releases stored it.
#[cfg(test)]
pub(crate) fn record_legacy(
    conn: &Connection,
    repo: &str,
    path: &str,
    digest: &str,
    pins: &[Pin],
) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS migration_coverage (
            repo TEXT NOT NULL, path TEXT NOT NULL, digest TEXT NOT NULL, pins TEXT NOT NULL,
            PRIMARY KEY(repo, path)
         ) WITHOUT ROWID;",
    )?;
    conn.execute(
        "INSERT INTO migration_coverage(repo,path,digest,pins) VALUES (?,?,?,?)
         ON CONFLICT(repo,path) DO UPDATE SET digest=excluded.digest,pins=excluded.pins",
        params![repo, path, digest, serde_json::to_string(pins)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One missing, outdated or non-general pin invalidates file coverage.
    #[test]
    fn legacy_coverage_requires_every_current_pin() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE notes(id,revision,workspace,state,seq,stale_since,superseded_by,space_slot);
             INSERT INTO notes VALUES
                (1,2,'ws','active',7,NULL,NULL,1),
                (2,3,'ws','active',8,NULL,NULL,1);",
        )?;
        let current_stamp = || Coverage::load(&conn, "ws")?.stamp();
        assert!(current_stamp()?.is_none());
        record_legacy(&conn, "repo", "docs/plan.md", "digest", &[(1, 2), (2, 3)])?;
        assert!(current_stamp()?.is_some());
        let coverage = Coverage::load(&conn, "ws")?;
        assert_eq!(coverage.digest("repo", "docs/plan.md"), Some("digest"));
        assert_eq!(coverage.digest("repo", "docs/other.md"), None);
        assert!(Coverage::load(&conn, "other")?.stamp()?.is_none());

        conn.execute("UPDATE notes SET space_slot=2 WHERE id=2", [])?;
        assert!(current_stamp()?.is_none());
        conn.execute("UPDATE notes SET space_slot=1,revision=4 WHERE id=2", [])?;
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
        assert!(current_stamp()?.is_some());

        record_legacy(&conn, "repo", "docs/plan.md", "digest", &[])?;
        assert!(current_stamp()?.is_none());
        Ok(())
    }
}
