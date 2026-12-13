//! Clock-driven offline rehearsal. Only unit tests may simulate device diversity.
use super::*;
use std::os::unix::fs::PermissionsExt;

fn private() -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?)
}

#[test]
fn cold_nights_recovery_and_offline_forget() -> Result<()> {
    let root = private()?;
    let book = private()?;
    let a = private()?;
    let b = private()?;
    let target = |d: &tempfile::TempDir, medium: &str, offsite| Target {
        directory: d.path().to_owned(),
        medium: medium.to_owned(),
        offsite,
    };
    let mut config = Config {
        replicas: vec![target(&a, "disk", false), target(&b, "tape", true)],
        pin_sessions: vec![],
        simulated: false,
    };
    let scope = Scope {
        workspace: "cold-lab".into(),
        principal: "reader".into(),
    };
    let mut db = storage::open(root.path())?;
    let mut ledger = Ledger::initialize(book.path(), &scope)?;
    ledger.reconcile(&mut db)?;
    let one = "a".repeat(64);
    let two = "b".repeat(64);
    let pol = |streams: Value| {
        serde_json::to_vec(
            &json!({"version":1,"workspace":scope.workspace,"principal":scope.principal,"archive_uid":4100,"worker_uids":[],"grants":[],"streams":streams}),
        )
    };
    let stream = |id: &str, session: &str| json!({"kind":"native","id":id,"session":session,"origin":"primary"});
    let policy = pol(json!([stream(&one, "rates"), stream(&two, "obsolete")]))?;
    let now = 20000 * DAY;
    let text = "pub fn synthetic_rate(points: u64) -> u64 { points / 100 }".repeat(30);
    let event = |prefix: &str, session: &str, age: i64| Event {
        id: format!("{prefix}:1"),
        session: session.into(),
        origin: "primary".into(),
        actor: "agent".into(),
        kind: "message".into(),
        text: text.clone(),
        at: now - age,
    };
    let first = event(&one, "rates", 365 * DAY);
    let other = event(&two, "obsolete", 1094 * DAY);
    archive::ingest(
        &mut db,
        &scope,
        "rates",
        0,
        2,
        &[first.clone(), other.clone()],
    )?;
    archive_tiers::migrate(&mut db, now - 30 * DAY)?;
    let tick = |ledger: &mut Ledger, at| config.run(&db, &scope, ledger, &policy, at, || Ok(()));
    assert_eq!(tick(&mut ledger, now - 1)?["checked"], 0);
    assert_eq!(tick(&mut ledger, now)?["checked"], 2);
    assert_eq!(tick(&mut ledger, now)?["checked"], 0);
    assert_eq!(tick(&mut ledger, now + DAY)?["degraded"], 2);
    assert_eq!(fs::read_dir(a.path())?.count(), 0);
    let empty = private()?;
    let mut skipped = storage::open(empty.path())?;
    ledger.reconcile(&mut skipped)?;
    assert_eq!(
        config.recover(&mut skipped, &scope, &mut ledger, &policy, || Ok(()))?,
        0
    );
    config.simulated = true;
    let night =
        |ledger: &mut Ledger, d| config.run(&db, &scope, ledger, &policy, now + DAY * d, || Ok(()));
    let report = night(&mut ledger, 2)?;
    assert_eq!(report["degraded"], 0);
    let level = |ledger: &mut Ledger, s: &str| -> Result<i64> {
        Ok(ledger.cold_db(&db, &scope)?.query_row(
            "SELECT level FROM cold_manifest WHERE session=?",
            [s],
            |r| r.get(0),
        )?)
    };
    assert_eq!(level(&mut ledger, "rates")?, 4);
    assert_eq!(level(&mut ledger, "obsolete")?, 5);
    assert_eq!(fs::read_dir(a.path())?.count(), 2);
    assert_eq!(fs::read_dir(b.path())?.count(), 1);
    drop(ledger);
    let mut ledger = Ledger::open(book.path(), &scope)?;
    night(&mut ledger, 729)?;
    assert_eq!(level(&mut ledger, "rates")?, 4);
    night(&mut ledger, 730)?;
    assert_eq!(level(&mut ledger, "rates")?, 5);
    let object: String = ledger.cold_db(&db, &scope)?.query_row(
        "SELECT object FROM cold_manifest WHERE session='rates'",
        [],
        |r| r.get(0),
    )?;
    let stale = pol(json!([]))?;
    assert!(
        config
            .run(
                &db,
                &scope,
                &mut ledger,
                &stale,
                now + 731 * DAY,
                || anyhow::bail!("policy changed")
            )
            .is_err()
    );
    assert_eq!(level(&mut ledger, "rates")?, 5);
    let path = a.path().join(&object);
    let second = b.path().join(&object);
    let bytes = fs::read(&path)?;
    assert!(!bytes.windows(9).any(|s| s == b"synthetic"));
    fs::write(&path, b"damage")?;
    let backup = private()?;
    let mut restored = storage::open(backup.path())?;
    ledger.reconcile(&mut restored)?;
    assert_eq!(
        config.recover(&mut restored, &scope, &mut ledger, &policy, || Ok(()))?,
        2
    );
    assert_eq!(
        archive::read(&restored, &scope)?,
        archive::read(&db, &scope)?
    );
    assert!(
        config
            .recover(&mut restored, &scope, &mut ledger, &policy, || Ok(()))
            .is_err()
    );
    fs::write(&second, b"damage")?;
    let clean = private()?;
    let mut destination = storage::open(clean.path())?;
    ledger.reconcile(&mut destination)?;
    assert!(
        config
            .recover(&mut destination, &scope, &mut ledger, &policy, || Ok(()))
            .is_err()
    );
    assert!(archive::read(&destination, &scope)?.is_empty());
    assert_eq!(night(&mut ledger, 731)?["degraded"], 0);
    assert_ne!(fs::read(&path)?, b"damage");
    assert_ne!(fs::read(&second)?, b"damage");
    assert_eq!(
        config.recover(
            &mut destination,
            &scope,
            &mut ledger,
            &pol(json!([]))?,
            || Ok(())
        )?,
        0
    );
    let disconnected = private()?;
    let offline = disconnected.path().join("offline");
    fs::rename(b.path(), &offline)?;
    let before = receipt(ledger.cold_db(&db, &scope)?)?;
    assert_eq!(ledger.forget(&mut db, "obsolete")?, 1);
    let fresh = receipt(ledger.cold_db(&db, &scope)?)?;
    assert!(fresh.starts_with("1-"));
    assert_ne!(before, fresh);
    let remaining: i64 =
        ledger
            .cold_db(&db, &scope)?
            .query_row("SELECT count(*) FROM cold_keys", [], |r| r.get(0))?;
    assert_eq!(remaining, 1);
    let pending = config.run(
        &db,
        &scope,
        &mut ledger,
        &policy,
        now + 732 * DAY,
        || Ok(()),
    )?;
    fs::rename(&offline, b.path())?;
    assert_eq!(pending["pending_delete"], 1);
    ledger.reconcile(&mut destination)?;
    assert_eq!(
        config.recover(&mut destination, &scope, &mut ledger, &policy, || Ok(()))?,
        1
    );
    assert_eq!(archive::read(&destination, &scope)?, vec![first]);
    let report = config.run(
        &db,
        &scope,
        &mut ledger,
        &policy,
        now + 733 * DAY,
        || Ok(()),
    )?;
    assert_eq!(report["pending_delete"], 0);
    assert_eq!(fs::read_dir(b.path())?.count(), 1);
    Ok(())
}

#[test]
fn cold_window_resume_and_mount_replacement() -> Result<()> {
    let source = private()?;
    let book = private()?;
    let mount = private()?;
    let location = mount.path().join("replica");
    let other = mount.path().join("detached");
    let provision = || -> Result<()> {
        fs::create_dir(&location)?;
        fs::set_permissions(&location, fs::Permissions::from_mode(0o700))?;
        Ok(())
    };
    provision()?;
    let config = Config {
        replicas: vec![Target {
            directory: location.clone(),
            medium: "disk".into(),
            offsite: false,
        }],
        pin_sessions: vec!["rates".to_string()],
        simulated: true,
    };
    let scope = Scope {
        workspace: "cold-lab".into(),
        principal: "reader".into(),
    };
    let mut db = storage::open(source.path())?;
    let mut ledger = Ledger::initialize(book.path(), &scope)?;
    ledger.reconcile(&mut db)?;
    let prefix = "b".repeat(64);
    let policy = serde_json::to_vec(
        &json!({"version":1,"workspace":scope.workspace,"principal":scope.principal,"archive_uid":4100,"worker_uids":[],"grants":[],"streams":[{"kind":"native","id":prefix,"session":"rates","origin":"primary"}]}),
    )?;
    let now = 20000 * DAY;
    let items: Vec<_> = (0..33)
        .map(|i| Event {
            id: format!("{prefix}:{i}"),
            session: "rates".into(),
            origin: "primary".into(),
            actor: "agent".into(),
            kind: "message".into(),
            at: now - 31 * DAY,
            text: format!("Synthetic rate {i}"),
        })
        .collect();
    archive::ingest(&mut db, &scope, "rates", 0, 33, &items)?;
    archive_tiers::migrate(&mut db, now - 30 * DAY)?;
    let tick =
        |ledger: &mut Ledger, n| config.run(&db, &scope, ledger, &policy, now + n * DAY, || Ok(()));
    assert_eq!(tick(&mut ledger, 0)?["complete"], false);
    assert_eq!(tick(&mut ledger, 0)?["checked"], 1);
    assert_eq!(tick(&mut ledger, 1)?["checked"], 32);
    assert_eq!(tick(&mut ledger, 1)?["checked"], 1);
    assert_eq!(tick(&mut ledger, 1)?["checked"], 0);
    assert_eq!(fs::read_dir(&location)?.count(), 33);
    let stats = report(ledger.cold_db(&db, &scope)?)?;
    assert_eq!(stats["manifest"][0]["level"], 4);
    assert_eq!(stats["manifest"][0]["events"], 33);
    fs::rename(&location, &other)?;
    provision()?;
    ledger.forget(&mut db, "rates")?;
    let cleanup =
        |ledger: &mut Ledger| config.run(&db, &scope, ledger, &policy, now + 2 * DAY, || Ok(()));
    assert_eq!(cleanup(&mut ledger)?["pending_delete"], 33);
    fs::remove_dir(&location)?;
    fs::rename(&other, &location)?;
    assert_eq!(cleanup(&mut ledger)?["pending_delete"], 1);
    assert_eq!(cleanup(&mut ledger)?["pending_delete"], 0);
    assert_eq!(fs::read_dir(&location)?.count(), 0);
    Ok(())
}
