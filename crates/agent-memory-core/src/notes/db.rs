//! Private `notes.sqlite` connections and migrations.

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

const APPLICATION_ID: i32 = 0x414D_4E54; // AMNT
const VERSION: i32 = 4;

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
    backup_before_upgrade(&conn, path)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Copy a store of an older schema version to `notes.sqlite.v<N>.bak` (mode 0600) before its
/// in-place upgrade, so an older binary can be restored. An existing copy is kept.
fn backup_before_upgrade(conn: &Connection, path: &Path) -> Result<()> {
    let identity: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if identity != APPLICATION_ID || !(1..VERSION).contains(&version) {
        return Ok(());
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".v{version}.bak"));
    let backup = path.with_file_name(name);
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    match options.write(true).create_new(true).open(&backup) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error).context("create the notes store backup"),
    }
    let target = backup
        .to_str()
        .context("notes store backup path is not UTF-8")?;
    if let Err(error) = conn.execute("VACUUM INTO ?", [target]) {
        let _ = fs::remove_file(&backup);
        return Err(error).context("copy the notes store before its upgrade");
    }
    Ok(())
}

/// Open an existing store read-only. Returns `None` when no note was ever written.
///
/// A store of an older schema version is first upgraded in place through a short writable
/// open, because the readers select columns added by later versions (`external_id`, v3;
/// `note_links.label`, v4).
/// Only the store owner reads it directly; other users go through the resident.
pub fn open_readable(path: &Path) -> Result<Option<Connection>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    crate::store::private_file(path)?;
    let mut upgraded = false;
    loop {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let identity: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if identity == 0 && version == 0 {
            // Created but not yet migrated by a concurrent writer.
            return Ok(None);
        }
        ensure!(
            identity == APPLICATION_ID && (1..=VERSION).contains(&version),
            "notes store schema is unsupported (version {version})"
        );
        if version == VERSION || upgraded {
            return Ok(Some(conn));
        }
        drop(conn);
        drop(open_writable(path).context("upgrade the notes store schema")?);
        upgraded = true;
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let identity: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match (identity, version) {
        (0, 0) => {
            let objects: i64 =
                tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
            ensure!(objects == 0, "database belongs to another application");
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute_batch(include_str!("v2.sql"))?;
            tx.execute_batch(include_str!("v3.sql"))?;
            tx.execute_batch(include_str!("v4.sql"))?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        (APPLICATION_ID, version @ 1..VERSION) => {
            // Existing rows keep their values (external_id and link labels are NULL).
            if version < 2 {
                tx.execute_batch(include_str!("v2.sql"))?;
            }
            if version < 3 {
                tx.execute_batch(include_str!("v3.sql"))?;
            }
            tx.execute_batch(include_str!("v4.sql"))?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        (APPLICATION_ID, VERSION) => {}
        _ => bail!("database is not an agent-memory notes store with a supported version"),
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
    if stored.as_deref() == Some(fingerprint.as_str()) {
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
             FROM notes n JOIN note_{name} e ON e.note_id=n.id;",
            name = category.name
        ))?;
    }
    tx.execute_batch(
        "CREATE VIEW IF NOT EXISTS v_unverified AS
         SELECT * FROM notes WHERE state='unverified' ORDER BY updated_at;",
    )?;
    tx.commit()?;
    Ok(())
}
