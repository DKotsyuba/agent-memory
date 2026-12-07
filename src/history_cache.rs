//! Reuse immutable first-parent syntax projections across refreshes.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use agent_memory_core::{
    graph,
    redact::Redactor,
    reference::Lines,
    source::{Change, CommitSource, HistoryProjection, SourcePlugin},
};

type CommitKey = (String, String);

#[derive(Serialize, Deserialize)]
struct Patch {
    revision: String,
    path: String,
    ranges: Vec<Lines>,
    projection: Option<HistoryProjection>,
}

/// Read patches only for cache misses. The cache is disposable and kept out of the retrieval DB.
pub(super) fn collect(
    database: &Path,
    commits: &[CommitSource],
    plugins: &[Box<dyn SourcePlugin + '_>],
    redactor: &Redactor,
) -> Result<(Vec<Change>, usize)> {
    if commits.is_empty() {
        return Ok((Vec::new(), 0));
    }
    match cached(database, commits, plugins, redactor) {
        Ok(result) => Ok(result),
        Err(error) => {
            eprintln!("history cache unavailable: {error:#}");
            Ok((read_history(plugins, commits, redactor)?, commits.len()))
        }
    }
}

fn cached(
    database: &Path,
    commits: &[CommitSource],
    plugins: &[Box<dyn SourcePlugin + '_>],
    redactor: &Redactor,
) -> Result<(Vec<Change>, usize)> {
    let path = database.with_file_name("history-projections.sqlite");
    let mut format = Sha256::new();
    format.update(b"agent-memory/commit-patches/v2");
    format.update(env!("CARGO_PKG_VERSION").as_bytes());
    format.update(fs::read(database.with_file_name("config.toml"))?);
    format.update(serde_json::to_vec(
        &crate::registry::LANGUAGES
            .iter()
            .map(|lang| lang.parser_id())
            .collect::<Vec<_>>(),
    )?);
    if let Some(key) = redactor.key() {
        format.update(key.as_bytes());
    }
    let format = format.finalize();
    let mut cache = open(&path)?;
    let tx = cache.transaction()?;
    tx.execute("DELETE FROM patches WHERE scope<>?", [format.as_slice()])?;
    tx.execute_batch(
        "CREATE TEMP TABLE live (repo TEXT, oid TEXT, PRIMARY KEY(repo,oid)) WITHOUT ROWID;",
    )?;
    let mut hit = HashMap::<CommitKey, Vec<Patch>>::new();
    let mut missing = Vec::new();
    {
        let mut rows = tx.prepare_cached("SELECT payload FROM patches WHERE repo=? AND oid=?")?;
        let mut live = tx.prepare_cached("INSERT INTO live VALUES (?,?)")?;
        for commit in commits {
            let key = (&commit.repo, &commit.rev);
            live.execute(key)?;
            let payload = rows
                .query_row(key, |row| row.get::<_, Vec<u8>>(0))
                .optional()?;
            if let Some(data) = payload {
                hit.insert(
                    (commit.repo.clone(), commit.rev.clone()),
                    serde_json::from_slice(&data)?,
                );
            } else {
                missing.push(CommitSource {
                    repo: commit.repo.clone(),
                    rev: commit.rev.clone(),
                    parent: commit.parent.clone(),
                });
            }
        }
    }
    let new = read_history(plugins, &missing, redactor)?;
    let projected = graph::project_history(&new, crate::registry::LANGUAGES)?;
    let mut by_commit = HashMap::<CommitKey, Vec<Patch>>::new();
    for (row, projection) in new.into_iter().zip(projected) {
        by_commit
            .entry((row.repo, row.commit))
            .or_default()
            .push(Patch {
                revision: row.rev,
                path: row.path,
                ranges: row.ranges,
                projection,
            });
    }
    {
        let mut save = tx.prepare_cached("INSERT INTO patches VALUES (?, ?, ?, ?)")?;
        for commit in &missing {
            let key = (commit.repo.clone(), commit.rev.clone());
            let patches = by_commit.remove(&key).unwrap_or_default();
            save.execute(params![
                key.0,
                key.1,
                format.as_slice(),
                serde_json::to_vec(&patches)?
            ])?;
            hit.insert(key, patches);
        }
    }
    tx.execute(
        "DELETE FROM patches WHERE (repo,oid) NOT IN (SELECT repo,oid FROM live)",
        [],
    )?;
    tx.commit()?;
    let mut result = Vec::new();
    for commit in commits {
        let key = (commit.repo.clone(), commit.rev.clone());
        for patch in hit.remove(&key).unwrap_or_default() {
            result.push(Change {
                repo: commit.repo.clone(),
                commit: commit.rev.clone(),
                rev: patch.revision,
                path: patch.path,
                ranges: patch.ranges,
                body: None,
                projection: patch.projection,
            });
        }
    }
    Ok((result, missing.len()))
}

fn open(path: &Path) -> Result<Connection> {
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
    agent_memory_core::store::private_file(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(2))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS patches(
           repo TEXT NOT NULL, oid TEXT NOT NULL, scope BLOB NOT NULL, payload BLOB NOT NULL,
           PRIMARY KEY(repo,oid)
         ) WITHOUT ROWID;",
    )?;
    Ok(conn)
}

fn read_history(
    plugins: &[Box<dyn SourcePlugin + '_>],
    commits: &[CommitSource],
    redactor: &Redactor,
) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    if !commits.is_empty() {
        for plugin in plugins {
            changes.extend(plugin.history(commits, redactor)?);
        }
    }
    Ok(changes)
}
