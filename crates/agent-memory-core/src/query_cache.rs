//! Bounded workspace-local storage of previously verified query embeddings.

use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, path::Path, time::Duration};

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};

const MAX_ROWS: i64 = 4096;

/// Cache independent of the index's read snapshots and refresh transactions.
pub struct QueryCache(Connection);

impl QueryCache {
    /// Open the private cache, creating its schema without touching the index.
    pub fn open(path: &Path) -> Result<Self> {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        crate::store::private_file(path)?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(Duration::from_millis(150))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS query_vectors (
                seq INTEGER PRIMARY KEY,
                model TEXT NOT NULL,
                digest BLOB NOT NULL,
                vector BLOB NOT NULL,
                UNIQUE(model,digest)
             );",
        )?;
        Ok(Self(conn))
    }

    /// Look up the exact provider input. Query strings are never stored in the database.
    pub(crate) fn get(&self, model: &str, query: &str, width: usize) -> Result<Option<Vec<f32>>> {
        let digest = Sha256::digest(query.as_bytes());
        let bytes: Option<Vec<u8>> = self
            .0
            .prepare_cached("SELECT vector FROM query_vectors WHERE model=? AND digest=?")?
            .query_row(params![model, digest.as_slice()], |row| row.get(0))
            .optional()?;
        bytes
            .map(|bytes| {
                let values = crate::embedding::from_blob(&bytes)?;
                ensure!(values.len() == width, "cached query dimensions differ");
                Ok(values)
            })
            .transpose()
    }

    /// Retain the successful provider vector verbatim for exact future normalization.
    pub(crate) fn put(&self, model: &str, query: &str, vector: &[f32]) -> Result<()> {
        let digest = Sha256::digest(query.as_bytes());
        let blob: Vec<_> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
        let tx = self.0.unchecked_transaction()?;
        tx.prepare_cached(
            "INSERT OR REPLACE INTO query_vectors(model,digest,vector) VALUES(?,?,?)",
        )?
        .execute(params![model, digest.as_slice(), blob])?;
        tx.prepare_cached(
            "DELETE FROM query_vectors WHERE seq <= coalesce(
                (SELECT seq FROM query_vectors ORDER BY seq DESC LIMIT 1 OFFSET ?),0
             )",
        )?
        .execute([MAX_ROWS])?;
        tx.commit()?;
        Ok(())
    }
}
