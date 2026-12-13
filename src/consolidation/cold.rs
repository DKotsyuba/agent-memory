//! Nightly encrypted per-session backups. The primary remains readable as L3.
//! The independent forget ledger owns keys, annual manifests and retry state.
use super::{
    Event, Scope, archive, archive_tiers, cold_cipher as cipher, cold_replica::Replica,
    restore::Ledger, revocation, storage,
};
use anyhow::{Context, Result, ensure};
use chrono::Datelike;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, os::unix::fs::MetadataExt, path::PathBuf};

const DAY: i64 = 86_400_000;
const LIMIT: usize = 32;

/// Operators attest media and placement. Device diversity is checked locally.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    directory: PathBuf,
    medium: String,
    offsite: bool,
}

/// Ordered targets, pinned once a catalog exists. No implicit destinations.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    replicas: Vec<Target>,
    /// Early retention requests are scoped to exact session IDs.
    #[serde(default)]
    pin_sessions: Vec<String>,
    #[cfg(test)]
    #[serde(skip)]
    simulated: bool,
}

/// Metadata authenticated with each immutable encrypted object.
#[derive(Serialize)]
struct Identity<'a> {
    scope: &'a Scope,
    year: i32,
    session: &'a str,
    id: &'a str,
    object: &'a str,
    digest: &'a str,
}

/// Bind both the proof and exact stored event, independent of compression.
fn digest(raw: &[u8], proof: Option<&str>) -> String {
    format!(
        "{:x}",
        Sha256::new()
            .chain_update((raw.len() as u64).to_be_bytes())
            .chain_update(raw)
            .chain_update([u8::from(proof.is_some())])
            .chain_update(proof.unwrap_or_default())
            .finalize()
    )
}

/// Authorize the decoded row against current native enrollment or projection pins.
fn allowed(policy: &[u8], scope: &Scope, event: &Event, proof: Option<&str>) -> Result<bool> {
    let mut pins = HashMap::new();
    if let Some(p) = proof {
        pins.insert(event.id.clone(), p.to_owned());
    }
    Ok(!revocation::filter_pinned(policy, scope, vec![event.clone()], &pins)?.is_empty())
}

/// Initialize durable intent tracking before any publication. A forget intent
/// destroys its key in the same commit, even if all targets are unavailable.
fn init(db: &Connection, binding: &str) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS cold_keys(session TEXT PRIMARY KEY,secret BLOB NOT NULL CHECK(length(secret)=32)) STRICT;
 CREATE TABLE IF NOT EXISTS cold_manifest(id TEXT PRIMARY KEY,session TEXT NOT NULL,year INTEGER NOT NULL,object TEXT NOT NULL UNIQUE,digest TEXT NOT NULL,first_day INTEGER NOT NULL,pinned INTEGER NOT NULL DEFAULT 0,level INTEGER NOT NULL DEFAULT 3,verified INTEGER,revoked INTEGER NOT NULL DEFAULT 0) STRICT;
 CREATE INDEX IF NOT EXISTS cold_session ON cold_manifest(session);
 CREATE INDEX IF NOT EXISTS cold_age ON cold_manifest(year,level);
 CREATE TRIGGER IF NOT EXISTS cold_forget AFTER INSERT ON forget_intents BEGIN
 DELETE FROM cold_keys WHERE session=new.session;
 UPDATE cold_manifest SET revoked=1,level=3 WHERE session=new.session;
 END;
 CREATE TABLE IF NOT EXISTS cold_mount(slot INTEGER PRIMARY KEY,identity TEXT NOT NULL) STRICT;
 CREATE TABLE IF NOT EXISTS cold_window(slot INTEGER PRIMARY KEY CHECK(slot=1),binding TEXT NOT NULL,day INTEGER NOT NULL DEFAULT -1,cursor INTEGER NOT NULL DEFAULT 0,done INTEGER NOT NULL DEFAULT 0) STRICT;")?;
    db.execute(
        "INSERT OR IGNORE INTO cold_window(slot,binding) VALUES(1,?)",
        [binding],
    )?;
    check_binding(db, binding)
}

/// Never interpret a changed or missing mount configuration as a completed purge.
fn check_binding(db: &Connection, binding: &str) -> Result<()> {
    ensure!(
        db.query_row(
            "SELECT binding=? FROM cold_window WHERE slot=1",
            [binding],
            |r| r.get::<_, bool>(0)
        )?,
        "cold target configuration changed"
    );
    Ok(())
}

/// Retry bounded physical deletion; partial success never retires the receipt.
fn purge(db: &Connection, targets: &[Option<Replica>]) -> Result<i64> {
    let mut query =
        db.prepare("SELECT object FROM cold_manifest WHERE revoked=1 ORDER BY rowid LIMIT 32")?;
    let ids = query
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        let mut complete = true;
        for replica in targets {
            complete &= replica.as_ref().is_some_and(|r| r.remove(&id).is_ok());
        }
        if complete {
            db.execute(
                "DELETE FROM cold_manifest WHERE object=? AND revoked=1",
                [id],
            )?;
        }
    }
    Ok(db.query_row(
        "SELECT count(*) FROM cold_manifest WHERE revoked=1",
        [],
        |r| r.get(0),
    )?)
}

/// Verify existing ciphertext or repair it using a checked primary. Reopen
/// after publishing; a successful filesystem write alone is not a receipt.
fn replicate(
    replica: &Replica,
    identity: &Identity<'_>,
    key: &[u8; 32],
    raw: &[u8],
    proof: Option<&str>,
) -> Result<()> {
    let aad = serde_json::to_vec(identity)?;
    let valid = || -> Result<()> {
        let (bytes, p) = cipher::open(key, &aad, &replica.read(identity.object)?)?;
        ensure!(
            raw == bytes && p.as_deref() == proof,
            "cold readback mismatch"
        );
        Ok(())
    };
    if valid().is_err() {
        let sealed = cipher::seal(key, &aad, raw, proof)?;
        replica.remove(identity.object)?;
        replica.put(identity.object, &sealed)?;
        valid()?;
    }
    Ok(())
}

/// Compare a restore with the last independently retained deletion receipt.
/// The tuple covers both the ledger identity and ordered set of revoked sessions.
pub(super) fn receipt(keys: &Connection) -> Result<String> {
    let identity: Vec<u8> =
        keys.query_row("SELECT identity FROM ledger_identity WHERE id=1", [], |r| {
            r.get(0)
        })?;
    let mut hash = Sha256::new()
        .chain_update(b"memory-forget-v1")
        .chain_update(identity);
    let mut statement = keys.prepare("SELECT session FROM forget_intents ORDER BY session")?;
    let mut rows = statement.query([])?;
    let mut total = 0_u64;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        hash.update((id.len() as u64).to_be_bytes());
        hash.update(id.as_bytes());
        total += 1;
    }
    Ok(format!("{total}-{:x}", hash.finalize()))
}

/// Return the latest observed placements without opening or probing any mount.
pub(super) fn report(keys: &Connection) -> Result<Value> {
    if !keys.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='cold_manifest')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(json!({"initialized":false,"forget_receipt":receipt(keys)?}));
    }
    let pending: i64 = keys.query_row(
        "SELECT count(*) FROM cold_manifest WHERE revoked=1",
        [],
        |r| r.get(0),
    )?;
    let mut statement = keys.prepare(
        "SELECT year,level,count(*),min(verified),max(verified)
        FROM cold_manifest WHERE revoked=0 GROUP BY year,level ORDER BY year,level LIMIT 128",
    )?;
    let manifest=statement.query_map([],|r|Ok(json!({
        "year":r.get::<_,i32>(0)?,"level":r.get::<_,i32>(1)?,"events":r.get::<_,i64>(2)?,
        "oldest_verified_ms":r.get::<_,Option<i64>>(3)?,"newest_verified_ms":r.get::<_,Option<i64>>(4)?
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(
        json!({"initialized":true,"forget_receipt":receipt(keys)?,"pending_delete":pending,"manifest":manifest}),
    )
}

impl Config {
    /// Reject nested paths and shared devices, including an unmounted backup
    /// directory falling back to the primary filesystem.
    fn targets(&self, db: &Connection, keys: &Connection) -> Result<Vec<Option<Replica>>> {
        ensure!(
            (1..=2).contains(&self.replicas.len()),
            "expected one or two cold replicas"
        );
        let mut roots = Vec::new();
        let mut devices = Vec::new();
        for conn in [db, keys] {
            let file = fs::canonicalize(conn.path().context("missing archive path")?)?;
            devices.push(fs::metadata(&file)?.dev());
            roots.push(
                file.parent()
                    .context("invalid database location")?
                    .to_owned(),
            );
        }
        let mut result = Vec::new();
        for (slot, target) in self.replicas.iter().enumerate() {
            ensure!(
                target.directory.is_absolute()
                    && !target.medium.trim().is_empty()
                    && roots
                        .iter()
                        .all(|p| !p.starts_with(&target.directory)
                            && !target.directory.starts_with(p)),
                "invalid cold placement"
            );
            roots.push(target.directory.clone());
            let mut opened = Replica::open(&target.directory).ok();
            #[cfg(test)]
            let simulated = self.simulated;
            #[cfg(not(test))]
            let simulated = false;
            if let Some(r) = &opened {
                let identity = r.identity()?;
                let slot = i64::try_from(slot)?;
                if !simulated && (devices[0] == devices[1] || devices.contains(&r.device())) {
                    opened = None;
                } else {
                    keys.execute(
                        "INSERT OR IGNORE INTO cold_mount VALUES(?,?)",
                        params![slot, identity],
                    )?;
                    if keys.query_row(
                        "SELECT identity=? FROM cold_mount WHERE slot=?",
                        params![identity, slot],
                        |r| r.get::<_, bool>(0),
                    )? {
                        devices.push(r.device());
                    } else {
                        opened = None;
                    }
                }
            }
            result.push(opened);
        }
        Ok(result)
    }

    /// Process a bounded sequence page, with a second successful UTC night
    /// required before the first copy. Older backlog resumes across midnight.
    pub(super) fn run(
        &self,
        db: &Connection,
        scope: &Scope,
        ledger: &mut Ledger,
        policy: &[u8],
        now: i64,
        check: impl Fn() -> Result<()>,
    ) -> Result<Value> {
        ensure!(
            storage::has_tiers(db)? && now >= 0,
            "cold maintenance requires v2"
        );
        let keys = ledger.cold_db(db, scope)?;
        check()?;
        ensure!(
            self.pin_sessions.len() <= 1024
                && self
                    .pin_sessions
                    .iter()
                    .all(|id| !id.trim().is_empty() && id.len() <= 512),
            "invalid cold session pins"
        );
        let binding = serde_json::to_string(&self.replicas)?;
        init(keys, &binding)?;
        let targets = self.targets(db, keys)?;
        let pending = purge(keys, &targets)?;
        let day = now / DAY;
        let (previous, cursor, done): (i64, i64, bool) =
            keys.query_row("SELECT day,cursor,done FROM cold_window", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        ensure!(day >= previous, "cold archive clock moved backwards");
        let mut last = if done && day > previous { 0 } else { cursor };
        let mut count = 0;
        let mut degraded = 0;
        if !done || day > previous {
            // A removed early pin stops enrolling new rows. Previously pinned
            // rows keep their verification and repair schedule indefinitely.
            let mut session_query=keys.prepare("SELECT DISTINCT session FROM cold_manifest WHERE pinned=1 AND revoked=0 LIMIT 1025")?;
            let historical = session_query
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut sessions = std::collections::BTreeSet::from_iter(self.pin_sessions.iter());
            sessions.extend(historical.iter());
            ensure!(sessions.len() <= 1024, "too many retained session pins");
            let mut query = db.prepare(&format!(
                "SELECT {},e.id,e.at,e.seq,p.proof,e.tier FROM consolidation_events e
                 LEFT JOIN consolidation_evidence p USING(workspace,principal,id)
                 WHERE e.workspace=? AND e.principal=? AND e.at<=? AND
                 ((e.tier=3 AND e.at<=?) OR e.session IN (SELECT value FROM json_each(?)))
                 AND e.received_at BETWEEN 0 AND ? AND e.seq>? ORDER BY e.seq LIMIT ?",
                archive::body_columns(true)
            ))?;
            let mut rows = query.query(params![
                scope.workspace,
                scope.principal,
                now,
                now - 365 * DAY,
                serde_json::to_string(&sessions)?,
                now - 30 * DAY,
                last,
                i64::try_from(LIMIT)?
            ])?;
            while let Some(row) = rows.next()? {
                let raw = archive::read_body(row, true)?;
                let event: Event = serde_json::from_slice(&raw)?;
                ensure!(
                    event.id == row.get_ref(4)?.as_str()?
                        && event.at == row.get::<_, i64>(5)?
                        && serde_json::to_vec(&event)? == raw,
                    "invalid cold event"
                );
                let proof: Option<String> = row.get(7)?;
                let proof = proof.as_deref();
                let session = &event.session;
                let id = &event.id;
                ensure!(
                    !keys.query_row(
                        "SELECT EXISTS(SELECT 1 FROM forget_intents WHERE session=?)",
                        [session],
                        |r| r.get::<_, bool>(0)
                    )?,
                    "forgotten event in primary"
                );
                let ordinary = row.get::<_, u8>(8)? == 3 && event.at <= now - 365 * DAY;
                if !ordinary && !self.pin_sessions.contains(session) && !keys.query_row(
                    "SELECT EXISTS(SELECT 1 FROM cold_manifest WHERE id=? AND pinned=1 AND revoked=0)",[id],|r|r.get::<_,bool>(0))?{
                    last=row.get(6)?;
                    count+=1;
                    continue;
                }
                check()?;
                if allowed(policy, scope, &event, proof)? {
                    let year = chrono::DateTime::from_timestamp_millis(event.at)
                        .context("invalid cold date")?
                        .year();
                    let sum = digest(&raw, proof);
                    let candidate = format!("{:x}", Sha256::digest(cipher::key()?));
                    keys.execute(
                        "INSERT OR IGNORE INTO cold_manifest(id,session,year,object,digest,first_day)
                         VALUES(?,?,?,?,?,?)",params![id,session,year,candidate,sum,day])?;
                    let (object, first): (String, i64) = keys.query_row(
                        "SELECT object,first_day FROM cold_manifest
                         WHERE id=? AND session=? AND year=? AND digest=? AND revoked=0",
                        params![id, session, year, sum],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    if self.pin_sessions.contains(session) {
                        keys.execute("UPDATE cold_manifest SET pinned=1 WHERE id=?", [id])?;
                    }
                    if first < day {
                        check()?;
                        keys.execute(
                            "INSERT OR IGNORE INTO cold_keys SELECT ?1,?2 WHERE NOT EXISTS(
                                SELECT 1 FROM cold_manifest WHERE session=?1 AND verified IS NOT NULL)",
                            params![session, cipher::key()?],
                        )?;
                        let key: [u8; 32] = keys.query_row(
                            "SELECT secret FROM cold_keys WHERE session=?",
                            [session],
                            |r| r.get(0),
                        )?;
                        let identity = Identity {
                            scope,
                            year,
                            session,
                            id,
                            object: &object,
                            digest: &sum,
                        };
                        let deep = event.at <= now - 1095 * DAY
                            || keys.query_row(
                                "SELECT pinned FROM cold_manifest WHERE id=?",
                                [id],
                                |r| r.get::<_, bool>(0),
                            )?;
                        let mut copies = 0;
                        for replica in targets.iter().take(if deep { 2 } else { 1 }).flatten() {
                            check()?;
                            if replicate(replica, &identity, &key, &raw, proof).is_ok() {
                                copies += 1;
                                keys.execute(
                                    "UPDATE cold_manifest SET verified=?,level=4 WHERE id=?",
                                    params![now, id],
                                )?;
                            }
                        }
                        let level = if copies == 2
                            && self.replicas.iter().any(|t| t.offsite)
                            && self.replicas[0].medium != self.replicas[1].medium
                        {
                            5
                        } else if copies > 0 {
                            4
                        } else {
                            3
                        };
                        if level < if deep { 5 } else { 4 } {
                            degraded += 1;
                        }
                        keys.execute(
                            "UPDATE cold_manifest SET level=? WHERE id=?",
                            params![level, id],
                        )?;
                    }
                } else {
                    // A temporarily absent grant is not a permanent forget instruction.
                    keys.execute("UPDATE cold_manifest SET level=3 WHERE id=?", [id])?;
                }
                last = row.get(6)?;
                count += 1;
                keys.execute(
                    "UPDATE cold_window SET day=?,cursor=?,done=0",
                    params![day, last],
                )?;
            }
        }
        let complete = count < LIMIT;
        keys.execute(
            "UPDATE cold_window SET day=?,cursor=?,done=?",
            params![day, last, complete],
        )?;
        let mut summary = report(keys)?;
        summary["complete"] = json!(complete && pending == 0);
        summary["checked"] = json!(count);
        summary["degraded"] = json!(degraded);
        summary["unavailable"] = json!(targets.iter().filter(|r| r.is_none()).count());
        Ok(summary)
    }

    /// Restore only authenticated rows into an empty offline database. Fail the
    /// entire restore on missing keys or unreadable objects, never skip damage.
    pub(super) fn recover(
        &self,
        db: &mut Connection,
        scope: &Scope,
        ledger: &mut Ledger,
        policy: &[u8],
        check: impl FnOnce() -> Result<()>,
    ) -> Result<usize> {
        let keys = ledger.cold_db(db, scope)?;
        check_binding(keys, &serde_json::to_string(&self.replicas)?)?;
        let targets = self.targets(db, keys)?;
        ensure!(
            db.query_row("SELECT count(*) FROM consolidation_events", [], |r| r
                .get::<_, i64>(0))?
                == 0,
            "recovery requires an empty archive"
        );
        if !storage::has_tiers(db)? {
            archive_tiers::migrate(db, crate::agents::now_ms())?;
        }
        let tx = db.transaction()?;
        let mut query = keys.prepare(
            "SELECT m.id,m.session,m.year,m.object,m.digest,k.secret
             FROM cold_manifest m LEFT JOIN cold_keys k USING(session)
             WHERE revoked=0 AND verified IS NOT NULL AND NOT EXISTS(
               SELECT 1 FROM forget_intents f WHERE f.session=m.session
             ) ORDER BY year,id",
        )?;
        let mut rows = query.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            let session = row.get_ref(1)?.as_str()?;
            let year = row.get(2)?;
            let object = row.get_ref(3)?.as_str()?;
            let sum = row.get_ref(4)?.as_str()?;
            let key: [u8; 32] = row.get(5)?;
            let aad = serde_json::to_vec(&Identity {
                scope,
                year,
                session,
                id,
                object,
                digest: sum,
            })?;
            let (raw, proof) = targets
                .iter()
                .flatten()
                .find_map(|r| cipher::open(&key, &aad, &r.read(object).ok()?).ok())
                .context("no valid cold replica")?;
            let event: Event = serde_json::from_slice(&raw)?;
            ensure!(
                event.id == id && event.session == session && digest(&raw, proof.as_deref()) == sum,
                "invalid recovered event"
            );
            ensure!(
                !storage::forgotten(&tx, scope, session)?,
                "forgotten event in recovery"
            );
            if !allowed(policy, scope, &event, proof.as_deref())? {
                continue;
            }
            tx.execute("INSERT INTO consolidation_events(workspace,principal,id,at,body) VALUES(?,?,?,?,?)",params![scope.workspace,scope.principal,id,event.at,raw])?;
            if let Some(p) = proof {
                tx.execute("INSERT INTO consolidation_evidence(workspace,principal,id,proof) VALUES(?,?,?,?)",params![scope.workspace,scope.principal,id,p])?;
            }
            count += 1;
        }
        check()?;
        tx.commit()?;
        Ok(count)
    }
}
#[cfg(test)]
mod tests;
