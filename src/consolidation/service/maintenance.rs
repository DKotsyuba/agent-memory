//! Offline migration rehearsal and bounded, model-independent nightly archive work.
use super::super::{archive_scan, archive_tiers};
use super::*;

/// Hash length-delimited events in a fixed order, checking catalog integrity as we read.
fn fingerprint(db: &Connection, scope: &Scope) -> Result<(u64, [u8; 32])> {
    let mut digest = Sha256::new();
    let mut count = 0u64;
    archive_scan::visit(
        db,
        scope,
        archive_scan::Direction::Ascending,
        archive_scan::PageLimits {
            events: 128,
            bytes: 32 * 1024 * 1024,
        },
        |event, len| {
            let raw = serde_json::to_vec(&event)?;
            ensure!(len == raw.len(), "noncanonical event length");
            digest.update((len as u64).to_le_bytes());
            digest.update(&raw);
            count += 1;
            Ok(())
        },
    )?;
    Ok((count, digest.finalize().into()))
}

const STAGE: &str = ".archive-v2-stage";

/// Remove only the reserved migration database and SQLite sidecars while holding
/// the archive lock. A crash before publication must not outlive a later forget.
pub(super) fn cleanup(dir: &Path) -> Result<()> {
    let mut removed = false;
    for suffix in ["-wal", "-shm", "-journal", ""] {
        let path = dir.join(format!("{STAGE}{suffix}"));
        match fs::symlink_metadata(&path) {
            Ok(m) => {
                ensure!(
                    m.is_file() && m.nlink() == 1 && m.uid() == rustix::process::geteuid().as_raw(),
                    "invalid archive staging file"
                );
                fs::remove_file(path)?;
                removed = true;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    if removed {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Verify all SQLite constraints and compare the entire logical stream on a private copy.
fn rehearse(
    source: &Connection,
    scope: &Scope,
    dir: &Path,
    now: i64,
) -> Result<(Value, tempfile::NamedTempFile)> {
    let before = fingerprint(source, scope)?;
    let tmp = tempfile::Builder::new()
        .prefix(STAGE)
        .rand_bytes(0)
        .tempfile_in(dir)?;
    source.execute(
        "VACUUM INTO ?",
        [tmp.path()
            .to_str()
            .context("invalid private archive path")?],
    )?;
    let mut copy = Connection::open_with_flags(
        tmp.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    copy.execute_batch(
        "PRAGMA foreign_keys=ON;PRAGMA trusted_schema=OFF;PRAGMA temp_store=MEMORY;",
    )?;
    let old_bytes = tmp.as_file().metadata()?.len();
    archive_tiers::migrate(&mut copy, now)?;
    copy.execute_batch("VACUUM")?;
    ensure!(
        copy.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))? == "ok",
        "archive integrity failure"
    );
    ensure!(
        !copy.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "archive reference failure"
    );
    ensure!(
        fingerprint(&copy, scope)? == before,
        "archive content mismatch"
    );
    let mut tiers = Vec::new();
    let mut statement=copy.prepare("SELECT tier,count(*),sum(original_len),sum(length(body)) FROM consolidation_events WHERE workspace=? AND principal=? GROUP BY tier ORDER BY tier")?;
    let mut rows = statement.query(params![scope.workspace, scope.principal])?;
    while let Some(row) = rows.next()? {
        tiers.push(json!({"tier":row.get::<_,i64>(0)?,"events":row.get::<_,i64>(1)?,"raw_bytes":row.get::<_,i64>(2)?,"stored_bytes":row.get::<_,i64>(3)?}));
    }
    let new_bytes = tmp.as_file().metadata()?.len();
    Ok((
        json!({"pilot":true,"events":before.0,"layers":tiers,"compact_v1_bytes":old_bytes,"compact_v2_bytes":new_bytes,"verified":true}),
        tmp,
    ))
}

/// Reconcile existing forget obligations before taking a disposable snapshot.
pub(super) fn pilot(cfg: &Settings, activate: bool) -> Result<Value> {
    let _guard = guard(cfg)?;
    ensure!(
        !cfg.socket.try_exists()?,
        "stop the archive service before rehearsal"
    );
    ensure!(
        cfg.directory.join("sessions.sqlite").is_file(),
        "existing archive required"
    );
    let mut ledger = restore::Ledger::open(
        cfg.forget_ledger
            .as_deref()
            .context("independent forget ledger required")?,
        &cfg.scope,
    )?;
    let mut db = open(cfg)?;
    ensure!(ledger_bound(&db)?, "archive has no bound forget ledger");
    ledger.reconcile(&mut db)?;
    ensure!(!wal_pending(&db)?, "pending forget checkpoint");
    if activate && storage::has_tiers(&db)? {
        let (count, _) = fingerprint(&db, &cfg.scope)?;
        fs::File::open(&cfg.directory)?.sync_all()?;
        return Ok(json!({"activated":true,"already_active":true,"events":count}));
    }
    let version = || db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
    let before = version()?;
    let (mut result, tmp) = rehearse(&db, &cfg.scope, &cfg.directory, crate::agents::now_ms())?;
    if activate {
        ensure!(!wal_pending(&db)?, "archive still busy");
        ensure!(before == version()?, "archive changed during migration");
        db.close().map_err(|(_, err)| err)?;
        for name in [
            "sessions.sqlite-wal",
            "sessions.sqlite-shm",
            "sessions.sqlite-journal",
        ] {
            ensure!(
                !cfg.directory.join(name).try_exists()?,
                "archive has active sidecars"
            );
        }
        ensure!(!cfg.socket.try_exists()?, "archive service restarted");
        tmp.as_file().sync_all()?;
        tmp.persist(cfg.directory.join("sessions.sqlite"))?;
        fs::File::open(&cfg.directory).and_then(|d| d.sync_all()).context("v2 published, directory durability uncertain; retry archive-upgrade before starting the service")?;
        result["activated"] = json!(true);
    }
    cleanup(&cfg.directory)?;
    Ok(result)
}

/// Pin the local window's first server timestamp and resume at most one batch per tick.
/// Each movement commits its tier atomically, making retries after a crash idempotent.
pub(super) fn run(db: &mut Connection, scope: &Scope, day: &str) -> Result<Value> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    ensure!(date.to_string() == day, "invalid maintenance day");
    ensure!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?
            == archive_tiers::SCHEMA_VERSION,
        "tiering needs a migrated archive"
    );
    db.execute_batch("CREATE TABLE IF NOT EXISTS archive_window(workspace TEXT NOT NULL,principal TEXT NOT NULL,day TEXT NOT NULL,started INTEGER NOT NULL,done INTEGER NOT NULL,PRIMARY KEY(workspace,principal)) STRICT;")?;
    db.execute("INSERT INTO archive_window VALUES(?,?,?,?,0) ON CONFLICT(workspace,principal) DO UPDATE SET day=excluded.day,started=excluded.started,done=0 WHERE day<excluded.day",params![scope.workspace,scope.principal,day,crate::agents::now_ms()])?;
    let (now, done): (i64, bool) = db.query_row(
        "SELECT started,done FROM archive_window WHERE workspace=? AND principal=? AND day=?",
        params![scope.workspace, scope.principal, day],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    const LIMIT: usize = 32;
    let moved = if done {
        0
    } else {
        archive_tiers::advance(db, scope, now, LIMIT)?
    };
    if !done && moved < LIMIT {
        db.execute(
            "UPDATE archive_window SET done=1 WHERE workspace=? AND principal=? AND day=?",
            params![scope.workspace, scope.principal, day],
        )?;
    }
    Ok(json!({"day":day,"moved":moved,"complete":moved<LIMIT}))
}
