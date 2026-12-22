//! Private `notes.sqlite` connections and migrations.

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

const APPLICATION_ID: i32 = 0x414D_4E54; // AMNT
/// Highest supported notes schema, including direct read-only quota queries.
pub const VERSION: i32 = 6;

/// The notes store that belongs to a workspace index.
pub fn path_for(index: &Path) -> PathBuf {
    index.with_file_name("notes.sqlite")
}

/// Open or create the private writable store (WAL, mode 0600) and run migrations.
pub fn open_writable(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    match options.write(true).create_new(true).open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create private notes store"),
    }
    crate::store::private_file(path)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&mut conn, path)?;
    Ok(conn)
}

/// Compare two ordered queries one row at a time without materializing note bodies.
fn same_rows(source: &Connection, copy: &Connection, sql: &str) -> Result<bool> {
    let mut left = source.prepare(sql)?;
    let mut right = copy.prepare(sql)?;
    let columns = left.column_count();
    if columns != right.column_count() {
        return Ok(false);
    }
    let mut left = left.query([])?;
    let mut right = right.query([])?;
    loop {
        match (left.next()?, right.next()?) {
            (None, None) => return Ok(true),
            (Some(a), Some(b)) => {
                for column in 0..columns {
                    if a.get_ref(column)? != b.get_ref(column)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
}

/// Compare logical schema and contents, including FTS shadow tables and ID sequences.
/// VACUUM and SQLite backups can change header bytes, page numbers and implicit rowids.
fn same_snapshot(source: &Connection, copy: &Connection) -> Result<bool> {
    if !same_rows(
        source,
        copy,
        "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name",
    )? {
        return Ok(false);
    }
    let mut tables = source.prepare(
        "SELECT name FROM pragma_table_list WHERE schema='main'
         AND type IN ('table','shadow') AND name<>'sqlite_schema'",
    )?;
    for name in tables.query_map([], |r| r.get::<_, String>(0))? {
        let name = name?;
        // Use the primary key order where available. Tables without a primary
        // key (e.g. sqlite_sequence) need all columns to order equal row sets.
        let order: String = source.query_row(
            "SELECT coalesce(group_concat(cid+1 ORDER BY pk) FILTER (WHERE pk>0),
                             group_concat(cid+1 ORDER BY cid)) FROM pragma_table_info(?)",
            [&name],
            |r| r.get(0),
        )?;
        let quoted = name.replace('"', "\"\"");
        let sql = format!("SELECT * FROM main.\"{quoted}\" ORDER BY {order}");
        if !same_rows(source, copy, &sql)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Validate the rollback copy against the source held under BEGIN IMMEDIATE.
fn validate_backup(source: &Connection, path: &Path, version: i32) -> Result<()> {
    crate::store::private_file(path)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let copy = conn.transaction()?;
    let app: i32 = copy.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let schema: i32 = copy.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let check: String = copy.pragma_query_value(None, "quick_check", |r| r.get(0))?;
    ensure!(
        app == APPLICATION_ID && schema == version && check == "ok",
        "invalid notes backup for schema {version}"
    );
    copy.prepare("SELECT id, revision FROM notes LIMIT 1")?;
    if version == 5 {
        ensure!(
            same_snapshot(source, &copy)?,
            "stale notes backup for schema 5: stop writers, preserve the old backup separately and retry the upgrade on the current store"
        );
    }
    Ok(())
}

/// The caller holds BEGIN IMMEDIATE. Reuse only an independent regular file,
/// or publish a verified VACUUM INTO snapshot without replacing a previous backup.
fn backup_before_upgrade(source: &Connection, path: &Path, version: i32) -> Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".v{version}.bak"));
    let backup = path.with_file_name(name);
    match fs::symlink_metadata(&backup) {
        Ok(meta) => {
            ensure!(meta.is_file(), "notes backup must be a regular file");
            #[cfg(unix)]
            {
                let original = fs::symlink_metadata(path)?;
                ensure!(
                    (meta.dev(), meta.ino()) != (original.dev(), original.ino()),
                    "notes backup is the same file as the source; preserve it separately before upgrading"
                );
            }
            return validate_backup(source, &backup, version);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect notes backup"),
    }
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    let reader = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    reader.execute(
        "VACUUM INTO ?",
        [tmp.path().to_str().context("non-UTF8 backup path")?],
    )?;
    validate_backup(source, tmp.path(), version)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&backup)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Read both header values and schema presence together. Version zero denotes
/// only a pristine database, including a rolled-back first migration. Every
/// supported version must provide the original note and metadata columns.
pub(super) fn schema_version(conn: &Connection) -> Result<i32> {
    let (identity, version, empty): (i32, i32, bool) = conn
        .prepare_cached(
            "SELECT application_id,user_version,NOT EXISTS(SELECT 1 FROM main.sqlite_schema)
             FROM pragma_application_id(),pragma_user_version()",
        )?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    match (identity, version, empty) {
        (0, 0, true) => Ok(0),
        (APPLICATION_ID, 1..=VERSION, false) => {
            conn.prepare_cached(
                "SELECT n.id,n.workspace,n.revision,m.key,m.value
                 FROM main.notes n,main.note_meta m LIMIT 0",
            )?;
            Ok(version)
        }
        _ => bail!("notes store schema is unsupported (version {version})"),
    }
}

/// Open an existing store read-only. A missing or pristine store returns `None`.
///
/// A store of an older schema version is first upgraded in place through a short writable
/// open, because the readers select columns added by later versions (`external_id`, v3;
/// `note_links.label`, v4). [`open_current`] refuses such a store instead.
/// Only the store owner reads it directly; other users go through the resident.
pub fn open_readable(path: &Path) -> Result<Option<Connection>> {
    let mut upgraded = false;
    loop {
        let Some(conn) = open_existing(path)? else {
            return Ok(None);
        };
        conn.busy_timeout(Duration::from_secs(5))?;
        let version = schema_version(&conn)?;
        if version == 0 {
            return Ok(None);
        }
        if version == VERSION || upgraded {
            return Ok(Some(conn));
        }
        drop(conn);
        drop(open_writable(path).context("upgrade the notes store schema")?);
        upgraded = true;
    }
}

/// A notes store of an older schema, which only a writable open would upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpgradeRequired;

impl std::fmt::Display for UpgradeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the notes store needs a schema upgrade")
    }
}

impl std::error::Error for UpgradeRequired {}

/// Pin a read-only transaction before checking the schema. Keep the connection in this
/// transaction through authorization and rendering, then drop it to release the snapshot.
/// Missing or pristine stores return `None`, old schemas fail with [`UpgradeRequired`],
/// and lock contention fails immediately. SQLite may initialize WAL coordination files.
pub fn open_current(path: &Path) -> Result<Option<Connection>> {
    let Some(conn) = open_existing(path)? else {
        return Ok(None);
    };
    conn.busy_timeout(Duration::ZERO)?;
    conn.execute_batch("BEGIN")?;
    match schema_version(&conn)? {
        VERSION => Ok(Some(conn)),
        0 => Ok(None),
        _ => Err(UpgradeRequired.into()),
    }
}

/// Open a private store read-only, returning `None` if missing. The caller chooses the
/// timeout and transaction boundary before the first schema read.
fn open_existing(path: &Path) -> Result<Option<Connection>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    crate::store::private_file(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    Ok(Some(conn))
}

/// Initialize only pristine files, back up older stores, and rebuild the
/// general-only legacy views when migrating or changing the category registry.
fn migrate(conn: &mut Connection, path: &Path) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = schema_version(&tx)?;
    if version == 0 {
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    } else if version < VERSION {
        backup_before_upgrade(&tx, path, version)?;
    }
    if version < 2 {
        tx.execute_batch(include_str!("v2.sql"))?;
    }
    if version < 3 {
        tx.execute_batch(include_str!("v3.sql"))?;
    }
    if version < 4 {
        tx.execute_batch(include_str!("v4.sql"))?;
    }
    if version < 5 {
        tx.execute_batch(include_str!("v5_dependencies.sql"))?;
        tx.execute_batch(include_str!("v5_experiments.sql"))?;
        tx.execute_batch(include_str!("v5_receipts.sql"))?;
    }
    if version < 6 {
        tx.execute_batch(include_str!("v6.sql"))?;
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    // Derived from the category registry, so a registry change needs no SQL migration.
    let fingerprint: String = super::CATEGORIES
        .iter()
        .map(|c| {
            let fields: Vec<_> = c.fields.iter().map(|f| f.name).collect();
            let links: Vec<_> = c.links.iter().map(|(k, _)| *k).collect();
            format!("{}[{}]({});", c.name, fields.join(","), links.join(","))
        })
        .collect();
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM note_meta WHERE key='registry'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if version == VERSION && stored.as_deref() == Some(fingerprint.as_str()) {
        tx.commit()?;
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO note_meta(key,value) VALUES('registry',?)",
        [&fingerprint],
    )?;
    tx.execute("DELETE FROM link_kinds", [])?;
    for category in super::CATEGORIES {
        for (kind, _) in category.links {
            tx.execute(
                "INSERT INTO link_kinds(category,kind) VALUES(?,?)",
                [category.name, kind],
            )?;
        }
        let columns: String = category
            .fields
            .iter()
            .map(|field| format!(",e.\"{}\"", field.name))
            .collect();
        tx.execute_batch(&format!(
            "DROP VIEW IF EXISTS v_{name}; CREATE VIEW v_{name} AS SELECT n.*{columns}
             FROM notes n JOIN note_{name} e ON e.note_id=n.id WHERE n.space_slot=1;",
            name = category.name
        ))?;
    }
    tx.execute_batch(
        "DROP VIEW IF EXISTS v_unverified;
         CREATE VIEW v_unverified AS
         SELECT * FROM notes WHERE space_slot=1 AND state='unverified' ORDER BY updated_at;",
    )?;
    tx.commit()?;
    Ok(())
}
