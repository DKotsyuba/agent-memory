//! SQLite index initialization, atomic snapshot writes, and read queries.

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, OpenOptions},
    io,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::Serialize;

use crate::chunk::Chunk;

const APPLICATION_ID: i32 = 0x414D454D; // AMEM
/// Highest SQLite state schema written by this release.
pub const SCHEMA_VERSION: i32 = 10;

/// Open or create a private writable index and run the migration hook.
pub fn writable(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    match options.write(true).create_new(true).open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create private index"),
    }
    private_file(path)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    // The v10 copy-and-swap drops the old chunks table; cascades must not fire meanwhile.
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let migrated = migrate(&mut conn);
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let migrated = migrated?;
    if migrated {
        // Reclaim overflow pages from the one-time vector migration.
        let free: i64 = conn.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
        if free > 16_384
            && free > pages / 4
            && let Err(error) = conn.execute_batch("VACUUM")
        {
            eprintln!("index compaction deferred: {error}");
        }
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(conn)
}

/// Open an existing index read-only and require the current schema.
pub fn readable(path: &Path) -> Result<Connection> {
    private_file(path).context("open index; run agent-memory build to create it")?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let identity: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        identity == APPLICATION_ID && (1..=SCHEMA_VERSION).contains(&version),
        "index schema is unsupported (version {version})"
    );
    conn.pragma_update(None, "mmap_size", 1_073_741_824_i64)?;
    conn.set_prepared_statement_cache_capacity(96);
    Ok(conn)
}

/// Apply ordered migrations inside a writer transaction and reject unrelated databases.
fn migrate(conn: &mut Connection) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let identity: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match (identity, version) {
        (0, 0) => {
            let objects: i64 =
                tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
            ensure!(objects == 0, "database belongs to another application");
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.execute_batch(include_str!("graph/v2.sql"))?;
            tx.execute_batch(include_str!("graph/v3.sql"))?;
            tx.execute_batch(include_str!("graph/v4.sql"))?;
            tx.execute_batch(include_str!("graph/v5.sql"))?;
        }
        (APPLICATION_ID, 1) => {
            tx.execute_batch(include_str!("graph/v2.sql"))?;
            tx.execute_batch(include_str!("graph/v3.sql"))?;
            tx.execute_batch(include_str!("graph/v4.sql"))?;
            tx.execute_batch(include_str!("graph/v5.sql"))?;
        }
        (APPLICATION_ID, 2) => {
            tx.execute_batch(include_str!("graph/v3.sql"))?;
            tx.execute_batch(include_str!("graph/v4.sql"))?;
            tx.execute_batch(include_str!("graph/v5.sql"))?;
        }
        (APPLICATION_ID, 3) => {
            tx.execute_batch(include_str!("graph/v4.sql"))?;
            tx.execute_batch(include_str!("graph/v5.sql"))?;
        }
        (APPLICATION_ID, 4) => {
            tx.execute_batch(include_str!("graph/v5.sql"))?;
        }
        (APPLICATION_ID, 5..=9) => {}
        (APPLICATION_ID, SCHEMA_VERSION) => {}
        _ => bail!("database is not an agent-memory index with a supported version ({version})"),
    }
    let updated = version < SCHEMA_VERSION;
    if version < 6 {
        compact_embeddings(&tx)?;
    }
    if version < 7 {
        tx.execute_batch(include_str!("graph/v7.sql"))?;
    }
    if version < 8 {
        tx.execute_batch(include_str!("graph/v8.sql"))?;
    }
    if version < 9 {
        tx.execute_batch(include_str!("graph/v9.sql"))?;
    }
    if version < 10 {
        tx.execute_batch(include_str!("graph/v10.sql"))?;
    }
    if updated {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(version < 6)
}

/// Convert existing exact vectors without modifying chunk IDs or model provenance.
fn compact_embeddings(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("graph/v6.sql"))?;
    {
        let mut select = tx.prepare(
            "SELECT chunk_id,model_id,dimensions,vector FROM embeddings_v5 ORDER BY chunk_id",
        )?;
        let mut rows = select.query([])?;
        let mut insert = tx.prepare("INSERT INTO embeddings VALUES(?,?,?,?)")?;
        while let Some(row) = rows.next()? {
            let raw = row.get_ref(3)?.as_blob()?;
            let dim = row.get::<_, i64>(2)?;
            let vector = crate::embedding::from_blob(raw)?;
            ensure!(
                i64::try_from(vector.len())? == dim,
                "inconsistent legacy vector dimensions"
            );
            let compact = crate::packed::Quantized::new(&vector)?.encode();
            insert.execute(params![
                row.get::<_, i64>(0)?,
                row.get_ref(1)?.as_str()?,
                dim,
                compact
            ])?;
        }
    }
    tx.execute_batch("DROP TABLE embeddings_v5;")?;
    Ok(())
}

/// Start replacing chunk data under an exclusive writer lease. Existing readers see their old snapshot.
pub fn rebuild(conn: &mut Connection) -> Result<Transaction<'_>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::archive::preserve_legacy(&tx)?;
    tx.execute("DELETE FROM chunks", [])?;
    tx.execute("DELETE FROM nodes", [])?;
    Ok(tx)
}

/// Insert a batch of chunks and corresponding model vectors within the rebuild transaction.
pub fn insert(
    tx: &Transaction<'_>,
    chunks: &[Chunk],
    vectors: Option<(&str, &[Vec<f32>])>,
) -> Result<()> {
    if let Some((_, rows)) = vectors {
        ensure!(
            rows.len() == chunks.len(),
            "embedding count does not match chunk count"
        );
    }
    let mut chunk = tx.prepare_cached(
        "INSERT INTO chunks(ref,source,file_kind,record_id,role,repo,rev,path,first_line,last_line,date,title,body)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )?;
    let mut embed = tx.prepare_cached(
        "INSERT INTO embeddings(chunk_id,model_id,dimensions,vector) VALUES (?,?,?,?)",
    )?;
    for (index, row) in chunks.iter().enumerate() {
        let id = chunk.insert(params![
            row.reference,
            row.source.as_str(),
            row.file_kind.map(crate::classify::FileKind::as_str),
            row.record_id,
            row.role,
            row.repo,
            row.rev,
            row.path,
            i64::try_from(row.lines.first)?,
            i64::try_from(row.lines.last)?,
            row.date,
            row.title,
            row.body
        ])?;
        if let Some((model_id, rows)) = vectors {
            let vector = &rows[index];
            let bytes: Vec<u8> = vector
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            embed.execute(params![id, model_id, i64::try_from(vector.len())?, bytes])?;
        }
    }
    Ok(())
}

/// Persist a build property without modifying unrelated metadata.
pub fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute("INSERT INTO metadata(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value])?;
    Ok(())
}

/// Delete a property when a replacement build has no value for it.
pub fn remove_meta(tx: &Transaction<'_>, key: &str) -> Result<()> {
    tx.execute("DELETE FROM metadata WHERE key=?", [key])?;
    Ok(())
}

/// Generate a fresh identity for a published snapshot or archive mutation.
pub fn mark_generation(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES ('generation',lower(hex(randomblob(16))))
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [],
    )?;
    Ok(())
}

/// Read one persisted build property, if present.
pub fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM metadata WHERE key=?", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Searchable fields for one indexed result.
#[derive(Debug, Serialize)]
pub struct Hit {
    /// Stable reference accepted by show.
    pub reference: String,
    /// Indexed source category.
    pub source: String,
    /// Redacted result title.
    pub title: String,
    /// Redacted chunk text.
    pub body: String,
}

/// Decode a hit row projected by either id or ref.
fn hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    Ok(Hit {
        reference: row.get(0)?,
        source: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
    })
}

/// Load a hit by its SQLite id.
pub fn by_id(conn: &Connection, id: i64) -> Result<Hit> {
    Ok(conn
        .prepare_cached("SELECT ref,source,title,body FROM chunks WHERE id=?")?
        .query_row([id], hit)?)
}

/// Load indexed prose by its exact displayed ref.
pub fn by_ref(conn: &Connection, reference: &str) -> Result<Option<Hit>> {
    let mut statement =
        conn.prepare_cached("SELECT ref,source,title,body FROM chunks WHERE ref=?")?;
    if let Some(hit) = statement.query_row([reference], hit).optional()? {
        return Ok(Some(hit));
    }
    let Some(full) = commit_ref(conn, reference)? else {
        return Ok(None);
    };
    let Some(mut found) = statement.query_row([&full], hit).optional()? else {
        return Ok(None);
    };
    if !reference.contains('#') {
        let base = full.split_once('#').map_or(full.as_str(), |(stem, _)| stem);
        let mut stmt=conn.prepare_cached(
            "SELECT body FROM chunks WHERE source='commit' AND ref>=? AND ref<? ORDER BY first_line,id")?;
        found.body = stmt
            .query_map(params![format!("{base}#"), format!("{base}$")], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        found.reference = base.into();
    }
    Ok(Some(found))
}

/// Expand an abbreviated commit chunk only if it identifies one indexed commit.
pub(crate) fn commit_ref(conn: &Connection, reference: &str) -> Result<Option<String>> {
    let Some((repo, commit)) = reference.split_once('@') else {
        return Ok(None);
    };
    let (sha, part) = commit
        .split_once('#')
        .map_or((commit, None), |(sha, part)| (sha, Some(part)));
    if !crate::reference::valid_repo(repo)
        || !crate::reference::valid_oid(sha, 7)
        || part.is_some_and(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Ok(None);
    }
    let lower = format!("{repo}@{}", sha.to_ascii_lowercase());
    let upper = format!("{lower}g");
    let mut stmt=conn.prepare_cached(
        "SELECT min(ref) FROM chunks WHERE ref>=? AND ref<? AND source='commit'
         AND (?3 IS NULL OR substr(ref,instr(ref,'#')+1)=?3) GROUP BY substr(ref,1,instr(ref,'#')-1) LIMIT 2")?;
    let found = stmt
        .query_map(params![lower, upper, part], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(found.len() <= 1, "ambiguous abbreviated commit reference");
    Ok(found.into_iter().next())
}

/// Return FTS5 BM25 rank with deterministic ties.
pub fn lexical(conn: &Connection, expression: &str, limit: usize) -> Result<Vec<i64>> {
    if expression.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare_cached(
        "SELECT rowid FROM lexical WHERE lexical MATCH ? ORDER BY bm25(lexical, 2, 1), rowid LIMIT ?",
    )?;
    Ok(query
        .query_map(params![expression, i64::try_from(limit)?], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Read source from the current pinned snapshot only when redaction policy agrees.
pub fn snapshot_source(
    conn: &Connection,
    reference: &crate::reference::FileRef<'_>,
    redactor: &crate::redact::Redactor,
) -> Result<Option<String>> {
    if reference.rev.len() < 40
        || meta(conn, "source_redaction")?.as_deref() != Some(&redactor.source_tag())
    {
        return Ok(None);
    }
    Ok(conn
        .prepare_cached(
            "SELECT b.body FROM source_files f JOIN source_blobs b ON f.digest=b.digest
         WHERE f.repo=? AND f.rev=? AND f.path=?",
        )?
        .query_row(
            params![reference.repo, reference.rev, reference.path],
            |row| row.get(0),
        )
        .optional()?)
}

/// Refuse symlinks and world-readable state files.
pub fn private_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file(), "workspace state must be a regular file");
    #[cfg(unix)]
    ensure!(
        meta.permissions().mode() & 0o007 == 0,
        "workspace state file must have private permissions"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{Origin, chunks};

    /// Verify private index creation, FTS consistency, vector cascade and failed rebuild rollback.
    #[test]
    fn atomic_rebuild_and_fts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.sqlite");
        let mut writer = writable(&path)?;
        let rows = chunks(Origin::Report { id: "one" }, None, "Heading", "needle");
        let tx = rebuild(&mut writer)?;
        insert(&tx, &rows, Some(("stub", &[vec![1.0, 0.0]])))?;
        tx.commit()?;
        let reader = readable(&path)?;
        let ids = lexical(&reader, "\"needle\"", 10)?;
        assert_eq!(ids.len(), 1);
        assert!(by_ref(&reader, "one#1")?.is_some());
        assert_eq!(
            reader.query_row("SELECT hex(vector) FROM embeddings", [], |row| row
                .get::<_, String>(0))?,
            "0000803F00000000"
        );

        let tx = rebuild(&mut writer)?;
        assert_eq!(lexical(&reader, "needle", 10)?, ids);
        insert(&tx, &rows, None)?;
        assert!(insert(&tx, &rows, None).is_err());
        drop(tx);
        assert_eq!(lexical(&reader, "needle", 10)?, ids);

        rebuild(&mut writer)?.commit()?;
        assert!(lexical(&reader, "needle", 10)?.is_empty());
        assert_eq!(
            reader.query_row("SELECT COUNT(*) FROM embeddings", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    /// Rebuild a Skeleton database whose retained report exists only in old FTS chunks.
    #[test]
    fn migrate_skeleton_reports() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(dir.path())?;
        let path = file.path();
        {
            let conn = Connection::open(path)?;
            conn.execute_batch(include_str!("schema.sql"))?;
            conn.pragma_update(None, "application_id", APPLICATION_ID)?;
            conn.pragma_update(None, "user_version", 1)?;
            conn.execute(
                "INSERT INTO chunks(ref,source,role,first_line,last_line,date,title,body) VALUES(?,?,?,?,?,?,?,?)",
                params!["ag-legacy#1","report","report",1,2,"2026-12-01",
                    "Legacy report — Final answer","durablelegacytext"],
            )?;
        }
        let mut conn = writable(path)?;
        let tx = rebuild(&mut conn)?;
        let archived = crate::archive::get(&tx, crate::archive::RecordSource::Report, "ag-legacy")?
            .context("legacy report was lost during migration")?;
        assert_eq!(archived.state, crate::archive::RecordState::Retired);
        assert!(archived.body.contains("durablelegacytext"));
        assert_eq!(archived.digest_kind, "reconstructed-sha256");
        tx.commit()?;
        Ok(())
    }

    /// Reject a pre-existing SQLite file from a different application.
    #[test]
    fn unrelated_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("other.sqlite");
        let file = tempfile::NamedTempFile::new_in(dir.path())?;
        fs::rename(file.path(), &path)?;
        Connection::open(&path)?.execute("CREATE TABLE unrelated (id INTEGER)", [])?;
        assert!(writable(&path).is_err());
        Ok(())
    }
}
