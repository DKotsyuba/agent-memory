//! Side-effect-free read of the restore evidence that a primary SessionStart
//! capture requests, for shadow comparisons that must not capture or write.
//!
//! The request `{"op":"restore_read","session":S}` is authorized exactly like
//! the legacy `{"op":"read","tool":"memory_restore","args":{"limit":4,"session":S}}`
//! request: the same startup `read` permission and the same current policy
//! grant. It never enters the writer guard, staging cleanup or forget recovery,
//! and it refuses while a recovery is pending.

use super::*;

/// Socket operation name. An older daemon denies it as an unknown operation,
/// but only after running its writer guard and staging cleanup.
const OP: &str = "restore_read";
/// The restore page size requested by the legacy SessionStart capture.
const LIMIT: usize = 4;

/// Build the legacy restore read whose grant authorizes this operation.
fn legacy_request(session: &str) -> Value {
    json!({"op":"read","tool":"memory_restore","args":{"limit":LIMIT,"session":session}})
}

/// Return whether an envelope requests this operation and must bypass the writer path.
pub(super) fn requested(envelope: &Value) -> bool {
    envelope["request"]["op"] == OP
}

/// Answer one authenticated peer with the legacy restore page text.
///
/// `authorize` receives the legacy request and the capability digest and must
/// return the normalized request and the exact policy bytes it used. Production
/// passes [`policy::authorize_with_policy`] for the configured policy file.
/// The policy is loaded under the shared operation lease, as for `read_v1`.
/// Every failure is an error, which the transport reports without detail.
pub(super) fn handle(
    cfg: &Settings,
    state: &ArchiveState,
    uid: u32,
    envelope: &Value,
    authorize: impl FnOnce(&Value, &str) -> Result<(Value, Vec<u8>)>,
) -> Result<Value> {
    let input = &envelope["request"];
    ensure!(
        envelope.as_object().is_some_and(|fields| fields.len() == 3)
            && input.as_object().is_some_and(|fields| fields.len() == 2)
            && input["op"] == OP,
        "invalid restore read"
    );
    let session = field(input, "session")?;
    let request = legacy_request(session);
    let digest = capability_digest(&cfg.scope, envelope)?;
    ensure!(
        startup_granted(cfg, uid, &digest, "read"),
        "permission denied"
    );
    let state = state
        .lock()
        .map_err(|_| anyhow::anyhow!("archive unavailable"))?;
    let (db, ledger) = &*state;
    let _lease = operation_lease(cfg, true)?;
    let (normalized, policy_bytes) = authorize(&request, &digest)?;
    ensure!(normalized == request, "archive read request changed");
    ensure!(
        ledger.as_ref().is_none_or(|state| !state.reconcile_pending),
        "archive forget recovery pending"
    );
    let tx = db.unchecked_transaction()?;
    ensure!(
        ledger.is_some() || !ledger_bound(&tx)?,
        "archive requires its separate forget ledger"
    );
    let scope = &cfg.scope;
    let events = archive::read_session(&tx, scope, session, i64::MAX)?;
    let events = visible(scope, &tx, events, Some(&policy_bytes), true)?;
    let body = recall::render(
        &events,
        "memory_restore",
        "",
        Some(session),
        i64::MAX,
        0,
        LIMIT,
    )?;
    tx.commit()?;
    Ok(Value::String(body))
}

#[cfg(test)]
mod tests {
    //! Exercise the handler with a disposable archive, a synthetic policy and
    //! an injected authorizer in place of the root-only policy file.

    use super::*;
    use std::{cell::Cell, os::unix::fs::PermissionsExt};

    const READER: u32 = 4200;
    const TOKEN: &str = "synthetic-restore-reader-fixture-only";
    const STREAM: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SESSION: &str = "selected";

    /// Keep the archive and its independent forget ledger alive across requests.
    struct Fixture {
        cfg: Settings,
        state: ArchiveState,
        policy: Value,
        ledger: PathBuf,
        _root: tempfile::TempDir,
    }

    impl Fixture {
        /// Seed an enrolled primary event, an unenrolled event in the same
        /// session and an event in another session.
        fn new() -> Result<Self> {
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
                    permissions: vec!["read".into()],
                }],
                directory,
                forget_ledger: Some(ledger.clone()),
                notes_writer: None,
                embedding: None,
            };
            let policy = json!({
                "version":1,"workspace":"project","principal":"reader","archive_uid":4100,
                "worker_uids":[READER],
                "grants":[{"uid":READER,"token_sha256":digest,"op":"read","session":SESSION}],
                "streams":[{"kind":"native","id":STREAM,"session":SESSION,"origin":"primary"}]
            });
            initialize_forget_ledger(&cfg)?;
            let _lease = guard(&cfg)?;
            let mut db = open(&cfg)?;
            let mut fence = ForgetState::new(restore::Ledger::open(&ledger, &cfg.scope)?);
            fence.recover(&mut db)?;
            let event = |stream: &str, session: &str, text: &str, at| Event {
                id: format!("{stream}:{at}"),
                session: session.into(),
                origin: "primary".into(),
                actor: "agent".into(),
                kind: "message".into(),
                at,
                text: text.into(),
            };
            for (stream, events) in [
                (
                    STREAM.to_string(),
                    vec![
                        event(STREAM, SESSION, "visible first", 100),
                        event(STREAM, SESSION, "visible second", 200),
                    ],
                ),
                (
                    "c".repeat(64),
                    vec![event(&"c".repeat(64), SESSION, "revoked", 150)],
                ),
                (
                    "d".repeat(64),
                    vec![event(&"d".repeat(64), "other", "foreign", 300)],
                ),
            ] {
                archive::ingest(&mut db, &cfg.scope, &stream, 0, 1, &events)?;
            }
            Ok(Self {
                cfg,
                state: Mutex::new((db, Some(fence))),
                policy,
                ledger,
                _root: root,
            })
        }

        /// Access the stores outside a request, without a second archive connection.
        fn stores(&mut self) -> Result<&mut (Connection, Option<ForgetState>)> {
            self.state
                .get_mut()
                .map_err(|_| anyhow::anyhow!("poisoned fixture"))
        }

        /// Serve one request with this call's exact synthetic policy bytes.
        fn run(&self, envelope: &Value) -> Result<Value> {
            handle(&self.cfg, &self.state, READER, envelope, |request, _| {
                Ok((request.clone(), serde_json::to_vec(&self.policy)?))
            })
        }

        /// Answer the legacy capture request through the existing dispatcher.
        fn legacy(&mut self) -> Result<Value> {
            let bytes = serde_json::to_vec(&self.policy)?;
            let cfg = &self.cfg;
            let (db, fence) = self
                .state
                .get_mut()
                .map_err(|_| anyhow::anyhow!("poisoned fixture"))?;
            dispatch(
                cfg,
                db,
                READER,
                &framed(legacy_request(SESSION)),
                Some(&bytes),
                fence.as_mut(),
            )
        }

        /// Snapshot every archive and ledger file, including the WAL and lock.
        /// SQLite readers may update reader marks in the shared-memory index,
        /// which holds no archive content.
        fn files(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
            let mut files = Vec::new();
            for directory in [&self.cfg.directory, &self.ledger] {
                for entry in fs::read_dir(directory)? {
                    let path = entry?.path();
                    if !path.to_string_lossy().ends_with("-shm") {
                        files.push((path.clone(), fs::read(path)?));
                    }
                }
            }
            files.sort();
            Ok(files)
        }
    }

    /// Frame a request with the client's authenticated envelope.
    fn framed(request: Value) -> Value {
        json!({"workspace":"project","token":TOKEN,"request":request})
    }

    fn get() -> Value {
        framed(json!({"op":OP,"session":SESSION}))
    }

    /// The reply equals the legacy capture read under the same policy snapshot,
    /// including enrollment filtering, and leaves every store byte unchanged.
    #[test]
    fn matches_legacy_restore_without_writes() -> Result<()> {
        let mut f = Fixture::new()?;
        let stage = f.cfg.directory.join(".archive-v2-stage");
        fs::write(&stage, b"fixture")?;
        let before = f.files()?;
        f.stores()?.0.pragma_update(None, "query_only", true)?;
        let changes = f.stores()?.0.total_changes();
        let other_reader = operation_lease(&f.cfg, true)?;

        let seen = Cell::new(None);
        let reply = handle(&f.cfg, &f.state, READER, &get(), |request, digest| {
            seen.set(Some((request.clone(), digest.to_owned())));
            Ok((request.clone(), serde_json::to_vec(&f.policy)?))
        })?;
        assert_eq!(
            seen.take(),
            Some((
                json!({"op":"read","tool":"memory_restore",
                    "args":{"limit":4,"session":SESSION}}),
                f.cfg.grants[0].token_sha256.clone()
            ))
        );
        let text = reply.as_str().context("missing restore text")?;
        assert!(text.starts_with("## Restore evidence\n"));
        assert!(text.contains("visible second") && text.contains("visible first"));
        assert!(!text.contains("revoked") && !text.contains("foreign"));
        assert_eq!(reply, f.legacy()?);
        assert_eq!(f.run(&get())?, reply);

        f.policy["streams"] = json!([]);
        let unenrolled = f.run(&get())?;
        assert!(!unenrolled.to_string().contains("visible"));
        assert_eq!(unenrolled, f.legacy()?);

        drop(other_reader);
        assert_eq!(f.stores()?.0.total_changes(), changes);
        assert_eq!(f.files()?, before);
        Ok(())
    }

    /// Shape, startup grant, envelope identity and the current policy decision
    /// each refuse before any archive read. The policy sees only the legacy request.
    #[test]
    fn refuses_unauthorized_or_malformed_requests() -> Result<()> {
        let mut f = Fixture::new()?;
        let before = f.files()?;
        for (path, value) in [
            ("/extra", json!(true)),
            ("/request/extra", json!(true)),
            ("/request/tool", json!("memory_restore")),
            ("/request/session", json!("")),
            ("/request/session", json!(7)),
            ("/workspace", json!("other")),
            ("/token", json!("x".repeat(32))),
            ("/token", json!("short")),
        ] {
            let mut bad = get();
            let (parent, name) = path.rsplit_once('/').context("invalid fixture")?;
            bad.pointer_mut(parent).context("invalid fixture")?[name] = value;
            let called = Cell::new(false);
            let result = handle(&f.cfg, &f.state, READER, &bad, |request, _| {
                called.set(true);
                Ok((request.clone(), serde_json::to_vec(&f.policy)?))
            });
            assert!(result.is_err() && !called.get(), "{path}");
        }
        let mut legacy = framed(legacy_request(SESSION));
        legacy["request"]["op"] = json!(OP);
        assert!(f.run(&legacy).is_err());

        let unused = |_: &Value, _: &str| -> Result<(Value, Vec<u8>)> {
            unreachable!("startup grant must refuse first")
        };
        assert!(handle(&f.cfg, &f.state, READER + 1, &get(), unused).is_err());
        for permissions in [vec![], vec!["read_v1".into()], vec!["checkpoint".into()]] {
            f.cfg.grants[0].permissions = permissions;
            assert!(handle(&f.cfg, &f.state, READER, &get(), unused).is_err());
        }
        f.cfg.grants[0].permissions = vec!["read".into()];

        let denied = handle(&f.cfg, &f.state, READER, &get(), |_, _| {
            anyhow::bail!("archive permission denied")
        });
        assert!(denied.is_err());
        let widened = handle(&f.cfg, &f.state, READER, &get(), |request, _| {
            let mut changed = request.clone();
            changed["args"]["limit"] = json!(50);
            Ok((changed, serde_json::to_vec(&f.policy)?))
        });
        assert!(widened.is_err());
        assert_eq!(f.files()?, before);
        assert!(f.run(&get()).is_ok());
        Ok(())
    }

    /// A held writer lease, a missing lock, a failed forget and an unledgered
    /// archive all refuse without cleanup, lock creation or recovery.
    #[test]
    fn refuses_while_writer_or_recovery_is_outstanding() -> Result<()> {
        let mut f = Fixture::new()?;
        let stage = f.cfg.directory.join(".archive-v2-stage");
        let lease = guard(&f.cfg)?;
        fs::write(&stage, b"fixture")?;
        assert!(f.run(&get()).is_err());
        assert_eq!(fs::read(&stage)?, b"fixture");
        drop(lease);

        let lock = f.cfg.directory.join("archive.lock");
        let aside = f.cfg.directory.join("held-aside");
        fs::rename(&lock, &aside)?;
        assert!(f.run(&get()).is_err());
        assert!(!lock.exists());
        fs::rename(&aside, &lock)?;
        assert!(f.run(&get()).is_ok());

        let (db, fence) = f.stores()?;
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON consolidation_events
            BEGIN SELECT RAISE(ABORT, 'fixture delete failure'); END;",
        )?;
        let fence = fence.as_mut().context("missing ledger")?;
        assert!(fence.forget(db, SESSION).is_err());
        assert!(fence.reconcile_pending);
        db.execute_batch("DROP TRIGGER fail_delete")?;
        let before = f.files()?;
        let changes = f.stores()?.0.total_changes();
        assert!(f.run(&get()).is_err());
        assert!(f.run(&get()).is_err());
        assert_eq!(f.files()?, before);
        assert_eq!(fs::read(&stage)?, b"fixture");
        let scope = f.cfg.scope.clone();
        let (db, fence) = f.stores()?;
        assert_eq!(db.total_changes(), changes);
        assert!(!storage::forgotten(db, &scope, SESSION)?);
        assert!(fence.as_ref().is_some_and(|fence| fence.reconcile_pending));

        let writer = guard(&f.cfg)?;
        let (db, fence) = f.stores()?;
        recover_forget(db, fence.as_mut())?;
        assert!(storage::forgotten(db, &scope, SESSION)?);
        drop(writer);
        let restored = f.run(&get())?;
        assert!(!restored.to_string().contains("visible"));

        let (_, fence) = f.stores()?;
        *fence = None;
        let before = f.files()?;
        assert!(f.run(&get()).is_err());
        assert_eq!(f.files()?, before);
        Ok(())
    }
}
