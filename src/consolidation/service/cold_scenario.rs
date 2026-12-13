//! Exercise local nightly archive maintenance against private on-disk storage.
use super::*;
use std::os::unix::fs::PermissionsExt;

const DAY_MS: i64 = 86_400_000;
const TOKEN: &str = "synthetic-cold-scenario-capability";
const COLD_STREAM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const KEEP_STREAM: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const WARM_STREAM: &str = "9876543210abcdef9876543210abcdef9876543210abcdef9876543210abcdef";

fn event(stream: &str, session: &str, sequence: usize, at: i64) -> Event {
    Event {
        id: format!("{stream}:{sequence:03}"),
        session: session.into(),
        origin: "primary".into(),
        actor: "agent".into(),
        kind: "message".into(),
        at,
        text: format!("Synthetic archive message {sequence}. ").repeat(24),
    }
}

fn batch(stream: &str, expected: i64, next: i64, events: &[Event]) -> Value {
    json!({
        "op": "ingest",
        "stream": stream,
        "expected": expected,
        "next": next,
        "boundary": format!("{next:064x}"),
        "events": events,
    })
}

fn request(
    cfg: &Settings,
    db: &mut Connection,
    ledger: &mut ForgetState,
    input: &Value,
) -> Result<Value> {
    recover_forget(db, Some(ledger))?;
    dispatch(
        cfg,
        db,
        cfg.archive_uid,
        &json!({"workspace": cfg.scope.workspace, "token": TOKEN, "request": input}),
        None,
        Some(ledger),
    )
}

fn window(db: &Connection, scope: &Scope) -> Result<(String, i64, bool)> {
    Ok(db.query_row(
        "SELECT day, started, done FROM archive_window WHERE workspace=? AND principal=?",
        params![scope.workspace, scope.principal],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

fn tiers(db: &Connection, scope: &Scope) -> Result<[i64; 4]> {
    let mut statement = db.prepare(
        "SELECT tier, count(*) FROM consolidation_events
         WHERE workspace=? AND principal=? GROUP BY tier",
    )?;
    let mut counts = [0; 4];
    let mut rows = statement.query(params![scope.workspace, scope.principal])?;
    while let Some(row) = rows.next()? {
        let tier: u8 = row.get(0)?;
        counts[usize::from(tier)] = row.get(1)?;
    }
    Ok(counts)
}

#[test]
fn nightly_batches_resume_and_keep_forgotten_sessions_out() -> Result<()> {
    let private_dir = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    let archive_dir = private_dir()?;
    let ledger_dir = private_dir()?;
    let directory = archive_dir.path().canonicalize()?;
    let ledger_path = ledger_dir.path().canonicalize()?;
    let uid = rustix::process::geteuid().as_raw();
    let cfg = Settings {
        policy: directory.join("fixture-only"),
        archive_uid: uid,
        scope: Scope {
            workspace: "cold-scenario".into(),
            principal: "archive-reader".into(),
        },
        socket: directory.join("archive.sock"),
        directory,
        grants: vec![Grant {
            uid,
            token_sha256: format!("{:x}", Sha256::digest(TOKEN.as_bytes())),
            permissions: ["ingest", "checkpoint", "forget"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }],
        forget_ledger: Some(ledger_path.clone()),
        notes_writer: None,
        cold: None,
        embedding: None,
    };
    initialize_forget_ledger(&cfg)?;
    assert_eq!(maintenance::pilot(&cfg, true)?["activated"], true);
    let scope = &cfg.scope;
    let _guard = guard(&cfg)?;
    let mut db = open(&cfg)?;
    let mut ledger = ForgetState::new(restore::Ledger::open(&ledger_path, scope)?);

    // Event ages have days of margin around the tier thresholds. The synthetic
    // dates below select window identities, while run pins the UTC age clock.
    let now = crate::agents::now_ms();
    let mut doomed: Vec<_> = (0..20)
        .map(|n| event(COLD_STREAM, "discard", n, now - 120 * DAY_MS))
        .collect();
    doomed.push(event(COLD_STREAM, "discard", 20, now));
    let mut kept: Vec<_> = (0..20)
        .map(|n| event(KEEP_STREAM, "retain-cold", n, now - 120 * DAY_MS))
        .collect();
    let warm = [
        event(WARM_STREAM, "retain-warm", 0, now - 45 * DAY_MS),
        event(WARM_STREAM, "retain-warm", 1, now - 15 * DAY_MS),
        event(WARM_STREAM, "retain-warm", 2, now),
    ];
    let keep_batch = batch(KEEP_STREAM, 0, 100, &kept);
    for (input, inserted) in [
        (batch(COLD_STREAM, 0, 100, &doomed), 21),
        (keep_batch.clone(), 20),
        (batch(WARM_STREAM, 0, 100, &warm), 3),
    ] {
        assert_eq!(
            request(&cfg, &mut db, &mut ledger, &input)?,
            json!({"inserted": inserted})
        );
    }
    assert_eq!(tiers(&db, scope)?, [44, 0, 0, 0]);

    let first = "2026-01-03";
    let second = "2026-01-04";
    for invalid in ["2026-1-3", "2026-02-29", "yesterday"] {
        assert!(maintenance::run(&mut db, scope, invalid).is_err());
    }
    assert_eq!(
        maintenance::run(&mut db, scope, first)?,
        json!({"day": first, "moved": 32, "complete": false})
    );
    let pinned = window(&db, scope)?;
    assert_eq!(pinned.0, first);
    assert!(!pinned.2);
    assert_eq!(tiers(&db, scope)?, [12, 0, 0, 32]);

    drop(db);
    drop(ledger);
    let mut db = open(&cfg)?;
    let mut ledger = ForgetState::new(restore::Ledger::open(&ledger_path, scope)?);
    recover_forget(&mut db, Some(&mut ledger))?;
    assert_eq!(window(&db, scope)?, pinned);
    assert_eq!(
        maintenance::run(&mut db, scope, first)?,
        json!({"day": first, "moved": 10, "complete": true})
    );
    assert_eq!(window(&db, scope)?, (first.to_owned(), pinned.1, true));
    assert_eq!(tiers(&db, scope)?, [2, 1, 1, 40]);
    assert_eq!(
        request(&cfg, &mut db, &mut ledger, &keep_batch)?,
        json!({"inserted": 0})
    );
    let mut conflict = keep_batch;
    conflict["events"][0]["text"] = json!("Conflicting replay");
    assert!(request(&cfg, &mut db, &mut ledger, &conflict).is_err());

    // A later import can overlap a compressed event and introduce a new aged
    // event. The completed window leaves that new row for the next day.
    let later = event(KEEP_STREAM, "retain-cold", 20, now - 105 * DAY_MS);
    let input = batch(KEEP_STREAM, 100, 200, &[kept[0].clone(), later.clone()]);
    assert_eq!(
        request(&cfg, &mut db, &mut ledger, &input)?,
        json!({"inserted": 1})
    );
    kept.push(later);
    assert_eq!(
        maintenance::run(&mut db, scope, first)?,
        json!({"day": first, "moved": 0, "complete": true})
    );
    assert_eq!(tiers(&db, scope)?, [3, 1, 1, 40]);
    assert_eq!(
        maintenance::run(&mut db, scope, second)?,
        json!({"day": second, "moved": 1, "complete": true})
    );
    assert!(maintenance::run(&mut db, scope, first).is_err());
    assert_eq!(tiers(&db, scope)?, [2, 1, 1, 41]);

    kept.extend(warm);
    kept.sort_by(|a, b| (&a.at, &a.id).cmp(&(&b.at, &b.id)));
    let mut all = kept.clone();
    all.extend(doomed);
    all.sort_by(|a, b| (&a.at, &a.id).cmp(&(&b.at, &b.id)));
    assert_eq!(archive::read(&db, scope)?, all);
    assert_eq!(
        request(
            &cfg,
            &mut db,
            &mut ledger,
            &json!({"op": "forget", "session": "discard"})
        )?,
        json!({"removed": 21, "wal_pending": false})
    );
    assert_eq!(archive::read(&db, scope)?, kept);

    drop(db);
    drop(ledger);
    let mut db = open(&cfg)?;
    let mut ledger = ForgetState::new(restore::Ledger::open(&ledger_path, scope)?);
    let late = event(COLD_STREAM, "discard", 21, now - 150 * DAY_MS);
    let input = batch(COLD_STREAM, 100, 200, &[late]);
    for _ in 0..2 {
        assert_eq!(
            request(&cfg, &mut db, &mut ledger, &input)?,
            json!({"inserted": 0})
        );
    }
    assert_eq!(
        request(
            &cfg,
            &mut db,
            &mut ledger,
            &json!({"op": "checkpoint", "stream": COLD_STREAM})
        )?,
        json!({"offset": 200, "boundary": format!("{:064x}", 200)})
    );
    let third = "2026-01-05";
    assert_eq!(
        maintenance::run(&mut db, scope, third)?,
        json!({"day": third, "moved": 0, "complete": true})
    );
    assert_eq!(tiers(&db, scope)?, [1, 1, 1, 21]);
    assert_eq!(archive::read(&db, scope)?, kept);
    Ok(())
}
