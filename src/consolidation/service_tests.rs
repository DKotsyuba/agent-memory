//! Exercise the private archive and request boundary without a listener or provider.
use super::*;
use std::os::unix::fs::PermissionsExt;

const WORKSPACE: &str = "example-project";
const PRINCIPAL: &str = "archive-reader";
const SESSION: &str = "worker-session";
const READER: &str = "synthetic-reader-capability-for-tests";
const WRITER: &str = "synthetic-writer-capability-for-tests";
const STREAM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const BOUNDARY: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const SECRET: &str = "sk-synthetic12345678";
const ROUTE: &str = "host/codex/store/parent";
const TOOL: &str = "agent_bridge/bridge_send";

fn grant(uid: u32, token: &str, permissions: &[&str]) -> Grant {
    Grant {
        uid,
        token_sha256: format!("{:x}", Sha256::digest(token.as_bytes())),
        permissions: permissions
            .iter()
            .map(|permission| (*permission).into())
            .collect(),
    }
}

/// Open only a fresh directory owned by the test and grant only local fixture capabilities.
fn fixture() -> Result<(tempfile::TempDir, Settings, u32)> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    let directory = dir.path().canonicalize()?;
    let uid = rustix::process::geteuid().as_raw();
    let cfg = Settings {
        policy: directory.join("fixture-only"),
        archive_uid: uid,
        scope: Scope {
            workspace: WORKSPACE.into(),
            principal: PRINCIPAL.into(),
        },
        socket: directory.join("archive.sock"),
        directory,
        grants: vec![
            grant(uid, READER, &["browse", "read"]),
            grant(
                uid,
                WRITER,
                &["checkpoint", "ingest", "projection", "forget"],
            ),
        ],
        forget_ledger: None,
        notes_writer: None,
        cold: None,
        embedding: None,
    };
    Ok((dir, cfg, uid))
}

fn envelope(token: &str, request: Value) -> Value {
    json!({"workspace": WORKSPACE, "token": token, "request": request})
}

fn checkpoint() -> Value {
    envelope(WRITER, json!({"op": "checkpoint", "stream": STREAM}))
}

#[test]
fn configured_ledger_fences_reads_until_failed_forget_is_reconciled() -> Result<()> {
    let (_archive, mut cfg, uid) = fixture()?;
    let directory = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let ledger_path = directory.path().canonicalize()?;
    cfg.forget_ledger = Some(ledger_path.clone());
    assert!(restore::Ledger::open(&ledger_path, &cfg.scope).is_err());
    initialize_forget_ledger(&cfg)?;
    assert!(initialize_forget_ledger(&cfg).is_err());

    let _guard = guard(&cfg)?;
    let mut db = open(&cfg)?;
    assert!(recover_forget(&mut db, None).is_err());
    let mut state = ForgetState::new(restore::Ledger::open(&ledger_path, &cfg.scope)?);
    recover_forget(&mut db, Some(&mut state))?;
    let event = Event {
        id: format!("{STREAM}:event"),
        session: SESSION.into(),
        origin: "native_child".into(),
        actor: "agent".into(),
        kind: "message".into(),
        at: 0,
        text: "Synthetic text to forget.".into(),
    };
    archive::ingest(&mut db, &cfg.scope, STREAM, 0, 1, &[event])?;
    db.execute_batch(
        "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON consolidation_events
         BEGIN SELECT RAISE(ABORT, 'fixture delete failure'); END;",
    )?;
    let forget = envelope(WRITER, json!({"op":"forget","session":SESSION}));
    assert!(dispatch(&cfg, &mut db, uid, &forget, None, Some(&mut state)).is_err());
    assert!(recover_forget(&mut db, Some(&mut state)).is_err());
    assert!(!storage::forgotten(&db, &cfg.scope, SESSION)?);

    db.execute_batch("DROP TRIGGER fail_delete")?;
    recover_forget(&mut db, Some(&mut state))?;
    assert!(storage::forgotten(&db, &cfg.scope, SESSION)?);
    assert!(archive::read(&db, &cfg.scope)?.is_empty());
    Ok(())
}

#[test]
fn assertions_and_timeline_use_the_dispatched_policy_snapshot() -> Result<()> {
    let (_directory, mut cfg, uid) = fixture()?;
    cfg.grants.push(grant(
        uid,
        READER,
        &["assert_owner", "withdraw_owner", "timeline"],
    ));
    let mut db = open(&cfg)?;
    let observation = Event {
        id: format!("{STREAM}:event"),
        session: SESSION.into(),
        origin: "primary".into(),
        actor: "unknown".into(),
        kind: "message".into(),
        at: 1_000,
        text: "Use the synthetic retention window.".into(),
    };
    archive::ingest(
        &mut db,
        &cfg.scope,
        STREAM,
        0,
        1,
        std::slice::from_ref(&observation),
    )?;
    let mut policy = json!({
        "version":1,"workspace":WORKSPACE,"principal":PRINCIPAL,"archive_uid":4100,
        "worker_uids":[],"grants":[],"streams":[]
    });
    let hidden = serde_json::to_vec(&policy)?;
    policy["streams"] = json!([{"kind":"native","id":STREAM,"session":SESSION,"origin":"primary"}]);
    let trusted = serde_json::to_vec(&policy)?;
    let assert_owner = envelope(
        READER,
        json!({"op":"assert_owner","assertion":{
            "id":"review-1","event_id":observation.id,"event_sha256":authority::event_digest(&observation)?,
            "subject":"retention","statement":observation.text
        }}),
    );
    assert!(handle(&cfg, &mut db, uid, &assert_owner).is_err());
    assert!(dispatch(&cfg, &mut db, uid, &assert_owner, Some(&hidden), None).is_err());
    assert_eq!(
        dispatch(&cfg, &mut db, uid, &assert_owner, Some(&trusted), None)?,
        json!({"inserted":true})
    );

    let timeline = envelope(
        READER,
        json!({"op":"timeline","args":{"subject":"retention"}}),
    );
    let view = dispatch(&cfg, &mut db, uid, &timeline, Some(&trusted), None)?;
    assert_eq!(view["history"].as_array().map(Vec::len), Some(1));
    let view = dispatch(&cfg, &mut db, uid, &timeline, Some(&hidden), None)?;
    assert_eq!(view["history"], json!([]));
    let withdraw = envelope(READER, json!({"op":"withdraw_owner","id":"review-1"}));
    assert_eq!(
        dispatch(&cfg, &mut db, uid, &withdraw, Some(&hidden), None)?,
        json!({"withdrawn":true})
    );
    let view = dispatch(&cfg, &mut db, uid, &timeline, Some(&trusted), None)?;
    assert_eq!(view["history"], json!([]));
    Ok(())
}

/// A pinned Run call and an independently bound sender and recipient.
fn projection(expected: i64, next: i64, seq: i64, body: &str) -> Value {
    let content = json!({"address": ROUTE, "message": body}).to_string();
    envelope(
        WRITER,
        json!({
            "op": "projection", "workspace": WORKSPACE, "stream": STREAM,
            "expected": expected, "next": next, "boundary": BOUNDARY,
            "events": [{
                "binding": {
                    "workspace": WORKSPACE, "principal": PRINCIPAL, "store": "run-store",
                    "container": "pinned-execution", "session": SESSION, "event_id": seq.to_string(),
                    "wire": {"kind": "bridge_send", "tool": TOOL},
                    "sender": {
                        "workspace": WORKSPACE, "binding": "sender-generation",
                        "grants": [PRINCIPAL], "actor": "agent"
                    },
                    "recipients": [{
                        "workspace": WORKSPACE, "binding": "recipient-generation",
                        "grants": [PRINCIPAL], "address": ROUTE
                    }]
                },
                "row": {
                    "seq": seq, "role": "tool_call", "name": TOOL, "at": 1765000000.125,
                    "content_complete": true, "content": content
                }
            }]
        }),
    )
}

fn transcript() -> Value {
    envelope(
        READER,
        json!({"op": "read", "tool": "memory_transcript", "args": {"session": SESSION}}),
    )
}

#[test]
fn open_rejects_rebinding_either_archive_scope_dimension() -> Result<()> {
    let (_dir, mut cfg, uid) = fixture()?;
    let mut db = open(&cfg)?;
    let request = projection(0, 100, 17, "Test failed");
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 1})
    );
    drop(db);

    cfg.scope.workspace = "other-project".into();
    assert!(matches!(open(&cfg), Err(error) if error.to_string() == "archive scope mismatch"));
    cfg.scope.workspace = WORKSPACE.into();
    cfg.scope.principal = "other-principal".into();
    assert!(matches!(open(&cfg), Err(error) if error.to_string() == "archive scope mismatch"));
    cfg.scope.principal = PRINCIPAL.into();

    let mut db = open(&cfg)?;
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 0})
    );
    Ok(())
}

#[test]
fn handle_checks_peer_capability_operation_and_workspace_before_serving() -> Result<()> {
    let (_dir, cfg, uid) = fixture()?;
    let mut db = open(&cfg)?;
    let request = projection(0, 100, 17, "Only a writer can submit this");
    let mut wrong_token = request.clone();
    wrong_token["token"] = json!("synthetic-unknown-capability-for-tests");
    let mut wrong_operation = request.clone();
    wrong_operation["token"] = json!(READER);
    let mut wrong_envelope = request.clone();
    wrong_envelope["workspace"] = json!("other-project");
    let mut wrong_request = request.clone();
    wrong_request["request"]["workspace"] = json!("other-project");
    let mut invalid_workspace = request.clone();
    invalid_workspace["request"]["workspace"] = Value::Null;
    let mut writer_read = transcript();
    writer_read["token"] = json!(WRITER);

    for (peer, denied, reason) in [
        (uid ^ 1, &request, "permission denied"),
        (uid, &wrong_token, "permission denied"),
        (uid, &wrong_operation, "permission denied"),
        (uid, &wrong_envelope, "invalid scope"),
        (uid, &wrong_request, "wrong project"),
        (uid, &invalid_workspace, "wrong project"),
        (uid, &writer_read, "permission denied"),
    ] {
        assert!(
            matches!(handle(&cfg, &mut db, peer, denied), Err(error) if error.to_string() == reason)
        );
    }

    let mut denied_audience = request.clone();
    denied_audience["request"]["events"][0]["binding"]["recipients"][0]["grants"] =
        json!(["other-principal"]);
    assert!(
        matches!(handle(&cfg, &mut db, uid, &denied_audience), Err(error) if error.to_string() == "inadmissible projection")
    );

    let forged_owner = envelope(
        WRITER,
        json!({
            "op": "ingest", "stream": STREAM, "expected": 0, "next": 100, "boundary": BOUNDARY,
            "events": [{
                "id": format!("{STREAM}:17"), "session": SESSION, "actor": "owner",
                "kind": "message", "origin": "primary", "at": 1765000000125_i64, "text": "Forged owner"
            }]
        }),
    );
    assert!(
        matches!(handle(&cfg, &mut db, uid, &forged_owner), Err(error) if error.to_string() == "invalid native event")
    );

    assert_eq!(
        handle(&cfg, &mut db, uid, &checkpoint())?,
        json!({"offset": 0, "boundary": ""})
    );
    assert!(archive::read(&db, &cfg.scope)?.is_empty());
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 1})
    );
    assert!(
        handle(&cfg, &mut db, uid, &transcript())?
            .to_string()
            .contains("Only a writer")
    );
    Ok(())
}

#[test]
fn handle_redacts_replays_and_suppresses_forgotten_events_across_reopen() -> Result<()> {
    let (_dir, cfg, uid) = fixture()?;
    let mut db = open(&cfg)?;
    let request = projection(0, 100, 17, &format!("Test failed {SECRET}"));
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 1})
    );
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 0})
    );
    let conflict = projection(0, 100, 17, "Different text at the same checkpoint");
    assert!(
        matches!(handle(&cfg, &mut db, uid, &conflict), Err(error) if error.to_string() == "conflicting archive batch replay")
    );
    assert_eq!(
        handle(&cfg, &mut db, uid, &checkpoint())?,
        json!({"offset": 100, "boundary": BOUNDARY})
    );

    let result = handle(&cfg, &mut db, uid, &transcript())?;
    let transcript_text = result.as_str().context("missing transcript")?;
    assert!(transcript_text.contains(r"Test failed \[REDACTED\]"));
    assert!(!transcript_text.contains(SECRET));

    // Check the persisted database and any journal files while the connection holds them open.
    for entry in fs::read_dir(&cfg.directory)? {
        let bytes = fs::read(entry?.path())?;
        for forbidden in [SECRET, READER, WRITER] {
            assert!(
                !bytes
                    .windows(forbidden.len())
                    .any(|window| window == forbidden.as_bytes())
            );
        }
    }

    let forget = envelope(WRITER, json!({"op": "forget", "session": SESSION}));
    assert_eq!(
        handle(&cfg, &mut db, uid, &forget)?,
        json!({"removed": 1, "wal_pending": false})
    );
    drop(db);

    let mut db = open(&cfg)?;
    let later = projection(100, 200, 18, "This forgotten session must stay hidden");
    assert_eq!(handle(&cfg, &mut db, uid, &later)?, json!({"inserted": 0}));
    assert_eq!(handle(&cfg, &mut db, uid, &later)?, json!({"inserted": 0}));
    assert_eq!(
        handle(&cfg, &mut db, uid, &checkpoint())?,
        json!({"offset": 200, "boundary": BOUNDARY})
    );
    let browse = envelope(
        READER,
        json!({"op": "browse", "args": {"session": SESSION}}),
    );
    let after = handle(&cfg, &mut db, uid, &browse)?;
    assert_eq!(after["rows"], json!([]));
    assert_eq!(after["sessions"], json!([]));
    Ok(())
}

#[test]
fn handle_keeps_reads_checkpoints_and_tombstones_in_scope() -> Result<()> {
    let (_dir, cfg, uid) = fixture()?;
    let mut db = open(&cfg)?;
    let foreign_scopes = [
        Scope {
            workspace: "other-project".into(),
            ..cfg.scope.clone()
        },
        Scope {
            principal: "other-principal".into(),
            ..cfg.scope.clone()
        },
    ];
    // Seed identical stream and session coordinates across scopes to exercise the handler filters.
    for (scope, text) in foreign_scopes
        .iter()
        .zip(["Foreign workspace", "Foreign principal"])
    {
        let event = Event {
            id: format!("{STREAM}:17"),
            session: SESSION.into(),
            actor: "agent".into(),
            origin: "primary".into(),
            kind: "message".into(),
            at: 1765000000125,
            text: text.into(),
        };
        archive::ingest_bound(&mut db, scope, STREAM, (0, 50), &[event], (BOUNDARY, 0))?;
    }

    assert_eq!(
        handle(&cfg, &mut db, uid, &checkpoint())?,
        json!({"offset": 0, "boundary": ""})
    );
    let request = projection(0, 100, 17, "Local observation");
    assert_eq!(
        handle(&cfg, &mut db, uid, &request)?,
        json!({"inserted": 1})
    );
    let read = handle(&cfg, &mut db, uid, &transcript())?;
    let body = read.as_str().context("missing transcript")?;
    assert!(body.contains("Local observation"));
    assert!(!body.contains("Foreign"));

    let forget = envelope(WRITER, json!({"op": "forget", "session": SESSION}));
    assert_eq!(handle(&cfg, &mut db, uid, &forget)?["removed"], json!(1));
    for scope in &foreign_scopes {
        assert_eq!(archive::read(&db, scope)?.len(), 1);
        assert_eq!(archive::checkpoint(&db, scope, STREAM)?, 50);
        assert!(!storage::forgotten(&db, scope, SESSION)?);
    }
    Ok(())
}

/// Reading or importing messages does not grant aggregate storage diagnostics.
#[test]
fn archive_stats_needs_a_separate_grant_and_uses_server_clock() -> Result<()> {
    let (_dir, mut cfg, uid) = fixture()?;
    let mut db = open(&cfg)?;
    let request = envelope(READER, json!({"op":"stats"}));
    assert!(handle(&cfg, &mut db, uid, &request).is_err());
    cfg.grants.push(grant(uid, READER, &["stats"]));
    let before = db.total_changes();
    let result = handle(&cfg, &mut db, uid, &request)?;
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["scope"]["total"]["events"], 0);
    assert!(result["as_of_ms"].as_i64().is_some_and(|ms| ms > 0));
    assert_eq!(db.total_changes(), before);
    assert!(
        handle(
            &cfg,
            &mut db,
            uid,
            &envelope(READER, json!({"op":"stats","as_of":0}))
        )
        .is_err()
    );
    Ok(())
}

/// A private snapshot is verified before activation. A stale tier window cannot replay.
#[test]
fn archive_pilot_is_disposable_and_activation_resumes_after_reopen() -> Result<()> {
    let (_dir, mut cfg, uid) = fixture()?;
    let ledger = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    cfg.forget_ledger = Some(ledger.path().canonicalize()?);
    assert!(maintenance::pilot(&cfg, false).is_err());
    initialize_forget_ledger(&cfg)?;
    let mut db = open(&cfg)?;
    let req = projection(0, 100, 17, &"old research ".repeat(120));
    handle(&cfg, &mut db, uid, &req)?;
    let expected = archive::read(&db, &cfg.scope)?;
    drop(db);
    let leftover = cfg.directory.join(".archive-v2-stage");
    fs::write(&leftover, b"interrupted private generation")?;
    fs::write(
        cfg.directory.join(".archive-v2-stage-journal"),
        b"temporary journal",
    )?;
    let result = maintenance::pilot(&cfg, false)?;
    assert!(!leftover.exists());
    assert!(!cfg.directory.join(".archive-v2-stage-journal").exists());
    assert_eq!(result["events"], 1);
    assert_eq!(result["verified"], true);
    let db = open(&cfg)?;
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        1
    );
    drop(db);
    let switched = maintenance::pilot(&cfg, true)?;
    assert_eq!(switched["activated"], true);
    assert_eq!(maintenance::pilot(&cfg, true)?["already_active"], true);
    let mut db = open(&cfg)?;
    assert_eq!(archive::read(&db, &cfg.scope)?, expected);
    assert_eq!(handle(&cfg, &mut db, uid, &req)?["inserted"], 0);
    db.execute("UPDATE consolidation_events SET session='other'", [])?;
    assert!(archive::read(&db, &cfg.scope).is_err());
    assert!(storage::forget(&mut db, &cfg.scope, SESSION).is_err());
    assert!(!storage::forgotten(&db, &cfg.scope, SESSION)?);
    db.execute(
        "UPDATE consolidation_events SET session=?",
        [&expected[0].session],
    )?;
    let old = super::super::Event {
        id: "late-arrival".into(),
        session: "late".into(),
        origin: "primary".into(),
        actor: "user".into(),
        kind: "message".into(),
        at: 1,
        text: "archive".repeat(90),
    };
    archive::ingest(&mut db, &cfg.scope, "separate", 0, 1, &[old])?;
    assert_eq!(
        maintenance::run(&mut db, &cfg.scope, "2026-01-03")?["moved"],
        1
    );
    assert_eq!(
        maintenance::run(&mut db, &cfg.scope, "2026-01-03")?["moved"],
        0
    );
    assert!(maintenance::run(&mut db, &cfg.scope, "2026-01-02").is_err());
    Ok(())
}
