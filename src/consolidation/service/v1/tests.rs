//! Exercise the socket handler with a disposable archive and synthetic policy.
//! Only the kernel peer and privileged policy file loader are supplied by the test.

use super::*;
use std::os::unix::fs::PermissionsExt;

const READER: u32 = 4200;
const TOKEN: &str = "synthetic-archive-reader-fixture-only";
const STREAM: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RESTORE: &str = "memory_v1_restore";

/// Keep the archive and independent forget ledger alive across requests.
struct Fixture {
    cfg: Settings,
    state: ArchiveState,
    policy: Value,
    _root: tempfile::TempDir,
}

impl Fixture {
    /// Seed one enrolled event and a same-session event with no current proof.
    fn new(tiered: bool) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let private = |name| -> Result<PathBuf> {
            let path = root.path().join(name);
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            Ok(path.canonicalize()?)
        };
        let directory = private("archive")?;
        let ledger = private("ledger")?;
        let digest = format!("{:x}", Sha256::digest(TOKEN.as_bytes()));
        let cfg = Settings {
            cold: None,
            archive_uid: 4100,
            policy: directory.join("fixture-policy"),
            socket: directory.join("unused"),
            scope: Scope {
                workspace: "project".into(),
                principal: "reader".into(),
            },
            grants: vec![Grant {
                uid: READER,
                token_sha256: digest.clone(),
                permissions: vec!["read_v1".into()],
            }],
            directory,
            forget_ledger: Some(ledger.clone()),
            notes_writer: None,
            embedding: None,
        };
        let policy = json!({
            "version":1,"workspace":"project","principal":"reader","archive_uid":4100,
            "worker_uids":[READER],
            "grants":[{"uid":READER,"token_sha256":digest,"op":"read_v1","session":"selected"}],
            "streams":[{"kind":"native","id":STREAM,"session":"selected","origin":"native_child"}]
        });
        initialize_forget_ledger(&cfg)?;
        let _lease = guard(&cfg)?;
        let mut db = open(&cfg)?;
        let mut fence = ForgetState::new(restore::Ledger::open(&ledger, &cfg.scope)?);
        fence.recover(&mut db)?;
        if tiered {
            archive_tiers::migrate(&mut db, 100)?;
        }
        for (stream, text) in [(STREAM.to_string(), "visible"), ("c".repeat(64), "revoked")] {
            let event = Event {
                id: format!("{stream}:one"),
                session: "selected".into(),
                origin: "native_child".into(),
                actor: "agent".into(),
                kind: "message".into(),
                at: 100,
                text: text.into(),
            };
            archive::ingest(&mut db, &cfg.scope, &stream, 0, 1, &[event])?;
        }
        Ok(Self {
            cfg,
            state: Mutex::new((db, Some(fence))),
            policy,
            _root: root,
        })
    }

    /// Access the fixture outside a request, without a second archive connection.
    fn stores(&mut self) -> Result<&mut (Connection, Option<ForgetState>)> {
        self.state
            .get_mut()
            .map_err(|_| anyhow::anyhow!("poisoned fixture"))
    }

    /// Replace the root-only policy file with this call's exact synthetic bytes.
    fn run(&self, envelope: &Value) -> Value {
        handle(&self.cfg, &self.state, READER, envelope, |_| {
            Ok(serde_json::to_vec(&self.policy)?)
        })
    }
}

/// Match the authenticated private framing sent by the local client.
fn envelope(method: &str, args: Value) -> Value {
    json!({"workspace":"project","token":TOKEN,"request":{"op":"read_v1","tool":method,"args":args}})
}

/// Discovery and exact reads authenticate independently, honor current stream
/// membership and leave the archive, WAL and reserved migration files alone.
#[test]
fn authorized_snapshot_is_read_only_and_rechecks_grants() -> Result<()> {
    let mut f = Fixture::new(true)?;
    let stage = f.cfg.directory.join(".archive-v2-stage");
    fs::write(&stage, b"fixture")?;
    let wal = f.cfg.directory.join("sessions.sqlite-wal");
    let before = fs::read(&wal)?;
    assert!(!before.is_empty());
    f.stores()?.0.pragma_update(None, "query_only", true)?;
    let changes = f.stores()?.0.total_changes();
    let caps = envelope(DISCOVER, json!({"workspace":"project","scope":"archive"}));
    let list = envelope("memory_v1_sessions", json!({"workspace":"project"}));
    let args = json!({"workspace":"project","session":"selected"});
    let get = envelope(RESTORE, args.clone());
    let other_reader = operation_lease(&f.cfg, true)?;
    let info = f.run(&caps);
    assert!(api::valid_archive_response(
        DISCOVER,
        &caps["request"]["args"],
        &info
    ));
    assert_eq!(
        info["data"]["methods"],
        json!(["memory_v1_transcript", "memory_v1_recall", RESTORE])
    );
    assert!(!info.to_string().contains("selected"));
    assert_eq!(f.run(&list), failure(DENIED));
    let page = checked_reply(RESTORE, &args, f.run(&get)).map_err(anyhow::Error::msg)?;
    assert_eq!(page["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["data"]["items"][0]["text"], "visible");
    assert!(!page.to_string().contains("revoked"));
    assert_eq!(f.run(&get), page);
    let mut wrong = get.clone();
    wrong["request"]["args"]["session"] = json!("foreign");
    assert_eq!(f.run(&wrong), failure(DENIED));
    for path in ["/workspace", "/request/args/workspace", "/token"] {
        let mut wrong = get.clone();
        *wrong.pointer_mut(path).context("invalid fixture")? = json!("x".repeat(32));
        assert_eq!(f.run(&wrong), failure(DENIED));
    }
    assert_eq!(
        handle(&f.cfg, &f.state, READER + 1, &get, |_| {
            Ok(serde_json::to_vec(&f.policy)?)
        }),
        failure(DENIED)
    );
    f.cfg.grants[0].permissions = vec!["read".into()];
    assert_eq!(f.run(&get), failure(DENIED));
    f.cfg.grants[0].permissions = vec!["read_v1".into()];
    f.policy["grants"][0] = json!({"uid":READER,"token_sha256":f.cfg.grants[0].token_sha256,
        "op":"read_v1","owner_wide":true});
    assert_eq!(
        f.run(&list)["data"]["items"],
        json!([{"session":"selected"}])
    );
    f.policy["streams"] = json!([]);
    assert_eq!(f.run(&get)["data"]["items"], json!([]));
    assert_eq!(f.run(&list)["data"]["items"], json!([]));
    f.policy["grants"] = json!([]);
    assert_eq!(f.run(&get), failure(DENIED));
    assert_eq!(f.stores()?.0.total_changes(), changes);
    assert_eq!(fs::read(wal)?, before);
    assert_eq!(fs::read(stage)?, b"fixture");
    drop(other_reader);
    Ok(())
}

/// A durable failed forget must remain fenced even after the underlying fault
/// clears. Only the normal writer recovery path can make forward progress.
#[test]
fn blocked_reads_leave_failed_forget_and_staging_untouched() -> Result<()> {
    let mut f = Fixture::new(true)?;
    let get = envelope(RESTORE, json!({"workspace":"project","session":"selected"}));
    let lease = guard(&f.cfg)?;
    assert_eq!(f.run(&get), failure(BUSY));
    let (db, fence) = f.stores()?;
    db.execute_batch(
        "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON consolidation_events
        BEGIN SELECT RAISE(ABORT, 'fixture delete failure'); END;",
    )?;
    let fence = fence.as_mut().context("missing ledger")?;
    assert!(fence.forget(db, "selected").is_err());
    assert!(fence.reconcile_pending);
    db.execute_batch("DROP TRIGGER fail_delete")?;
    drop(lease);
    let stage = f.cfg.directory.join(".archive-v2-stage");
    fs::write(&stage, b"fixture")?;
    assert_eq!(f.run(&get), failure(BUSY));
    assert_eq!(fs::read(&stage)?, b"fixture");
    let scope = f.cfg.scope.clone();
    let _lease = guard(&f.cfg)?;
    let (db, fence) = f.stores()?;
    assert!(!storage::forgotten(db, &scope, "selected")?);
    recover_forget(db, fence.as_mut())?;
    assert!(storage::forgotten(db, &scope, "selected")?);
    Ok(())
}

/// Reject unknown fields at all three socket levels and refuse an old schema
/// without migrating it or silently using the legacy transcript handler.
#[test]
fn strict_socket_shape_and_explicit_upgrade_required() -> Result<()> {
    let mut f = Fixture::new(false)?;
    let get = envelope(RESTORE, json!({"workspace":"project","session":"selected"}));
    for path in ["", "/request", "/request/args"] {
        let mut bad = get.clone();
        bad.pointer_mut(path).context("invalid fixture")?["extra"] = json!(true);
        assert_eq!(f.run(&bad), failure(INVALID));
    }
    assert_eq!(f.run(&get), failure("unsupported_feature"));
    assert!(!storage::has_tiers(&f.stores()?.0)?);
    let lock = f.cfg.directory.join("archive.lock");
    fs::rename(&lock, f.cfg.directory.join("held-aside"))?;
    assert_eq!(f.run(&get), failure(UNAVAILABLE));
    assert!(!lock.exists());
    Ok(())
}

/// An old peer or malformed page is unavailable, including for an empty scan.
#[test]
fn old_archive_replies_never_become_successful_pages() {
    let args = json!({"workspace":"project","session":"selected"});
    for reply in [
        Value::Null,
        json!("legacy transcript"),
        json!({"ok":false}),
        json!({"ok":true,"data":{"items":[],"next_cursor":null}}),
    ] {
        assert_eq!(checked_reply(RESTORE, &args, reply), Err(UNAVAILABLE));
    }
}
