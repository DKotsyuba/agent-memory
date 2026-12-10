//! Hermetic fake-observer tests for Pool source health and workspace linking.

use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use agent_memory_core::{
    redact::Redactor,
    source::{SourceBatch, SourcePlugin},
    work::{PoolBinding, PoolHealth, PoolMember, RunWindow, SourceState},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{PoolSource, same_store};

const STORE: &str = "5997de61-3afd-4295-bb94-e41b9cefb26f";
const RUN_SPELLING: &str = "store_5997de613afd4295bb94e41b9cefb26f";

/// Answer one JSON line per connection until `stop` is set; each reply is `(kind, body)`.
fn serve(
    listener: &UnixListener,
    stop: &AtomicBool,
    mut reply: impl FnMut(&str, &Value) -> (&'static str, Value),
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        let request: Value = serde_json::from_str(&line)?;
        let operation = request["operation"].as_str().context("operation")?;
        let (kind, data) = reply(operation, &request["params"]);
        let body = if data["error"].is_object() {
            json!({"schema_version":1,"kind":kind,"error":data["error"]})
        } else {
            json!({"schema_version":1,"kind":kind,"data":data})
        };
        serde_json::to_writer(&mut stream, &body)?;
        stream.write_all(b"\n")?;
    }
    Ok(())
}

fn row(id: &str, closed: bool, roster: &Value) -> Value {
    json!({"kind":"chat","pool":{"pool_id":id,"name":id,"purpose":"Discuss","closed":closed,"revision":3},
        "roster":roster})
}

/// An observer with the given pools; history is empty so only linking is exercised.
fn observer(pools: Vec<Value>) -> impl FnMut(&str, &Value) -> (&'static str, Value) {
    move |operation, params| match operation {
        "inventory_snapshot" => (
            "inventory_snapshot",
            json!({"source":{"store_id":STORE,"read_epoch":"e","revision":"9"},
                "has_more":false,"returned":pools.len(),"pools":pools}),
        ),
        "get" => (
            "pool_detail",
            json!({"section":"history","cursor":"0","has_more":false,
                "view":{"pool":{"pool_id":params["pool_id"]},"events":[]}}),
        ),
        _ => ("error", json!({"error":{"code":"invalid"}})),
    }
}

fn state(bindings: Vec<(&str, &str, &str)>) -> SourceState {
    SourceState {
        runs: vec![RunWindow {
            execution: "execution".into(),
            lineage: "lineage".into(),
            workdir: "/workspace".into(),
            repo: None,
            started: 0.0,
            finished: None,
            cursor: 0,
        }],
        pool_bindings: bindings
            .into_iter()
            .map(|(store, pool, member)| PoolBinding {
                store: store.into(),
                member: PoolMember {
                    pool: pool.into(),
                    member: member.into(),
                    lineage: "lineage".into(),
                },
            })
            .collect(),
        ..SourceState::default()
    }
}

fn collect(
    socket: &Path,
    listener: &UnixListener,
    ids: &[&str],
    known: &SourceState,
    pools: Vec<Value>,
) -> Result<SourceBatch> {
    let ids: BTreeSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    let source = PoolSource {
        socket,
        peer_uid: None,
        auto: true,
        pool_ids: &ids,
        excluded_ids: &BTreeSet::new(),
    };
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let server = scope.spawn(|| serve(listener, &stop, observer(pools)));
        let batch = source.collect_work(&Redactor::with_key(None)?, known);
        stop.store(true, Ordering::Relaxed);
        server
            .join()
            .map_err(|_| anyhow::anyhow!("fake observer panicked"))??;
        batch
    })
}

fn listen(temp: &tempfile::TempDir) -> Result<(std::path::PathBuf, UnixListener)> {
    let socket = temp.path().join("o");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    Ok((socket, listener))
}

/// Run records a chat seat's store as `store_<hex>`, the observer as a UUID.
#[test]
fn store_spellings_compare_by_identity() {
    assert!(same_store(RUN_SPELLING, STORE));
    assert!(same_store(STORE, STORE));
    assert!(same_store(
        &RUN_SPELLING.to_uppercase().replace("STORE_", "store_"),
        STORE
    ));
    assert!(!same_store("store_00000000000000000000000000000001", STORE));
    assert!(!same_store("", ""));
}

/// A closed chat pool exposes no roster; its Run `store_<hex>` admission must still link it.
#[test]
fn closed_chat_pool_links_through_run_admission_and_reports_health() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("h").tempdir()?;
    let (socket, listener) = listen(&temp)?;
    let known = state(vec![
        (RUN_SPELLING, "closed", "seat-1"),
        (
            "store_00000000000000000000000000000001",
            "foreign",
            "seat-2",
        ),
        (RUN_SPELLING, "gone", "seat-3"),
    ]);
    let pools = vec![
        row("closed", true, &json!([])),
        row("foreign", true, &json!([])),
        row("pinned", true, &json!([])),
    ];
    let batch = collect(&socket, &listener, &["pinned"], &known, pools)?;
    assert_eq!(batch.work_members.len(), 1);
    assert_eq!(batch.work_members[0].pool, "closed");
    assert_eq!(batch.work_members[0].member, "seat-1");
    assert_eq!(batch.work_members[0].lineage, "lineage");
    assert_eq!(
        batch.work_pool_health,
        Some(PoolHealth {
            reachable: true,
            pools_seen: 3,
            pools_in_scope: 2,
            pools_linked: 1,
            seats_linked: 1,
            run_attestations: 3,
            run_attestations_other_store: 1,
            run_attestations_missing_pool: 1,
        })
    );
    Ok(())
}

/// With no evidence tying any pool to the workspace, health says so instead of staying silent.
#[test]
fn unlinked_inventory_is_reported_not_hidden() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("h").tempdir()?;
    let (socket, listener) = listen(&temp)?;
    let pools = (0..12)
        .map(|n| row(&format!("pool-{n}"), true, &json!([])))
        .collect();
    let batch = collect(&socket, &listener, &[], &state(vec![]), pools)?;
    let health = batch.work_pool_health.context("missing health")?;
    assert_eq!(health.pools_seen, 12);
    assert_eq!((health.pools_in_scope, health.pools_linked), (0, 0));
    assert_eq!(health.run_attestations, 0);
    assert!(health.reachable);
    assert!(batch.work_members.is_empty());
    Ok(())
}

/// An open pool's roster ties a Run lineage without any admission metadata.
#[test]
fn open_pool_roster_links_by_run_agent() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("h").tempdir()?;
    let (socket, listener) = listen(&temp)?;
    let roster = json!([{"member_id":"seat-9","run_agent_id":"execution"}]);
    let batch = collect(
        &socket,
        &listener,
        &[],
        &state(vec![]),
        vec![row("open", false, &roster)],
    )?;
    let health = batch.work_pool_health.context("missing health")?;
    assert_eq!(
        (
            health.pools_in_scope,
            health.pools_linked,
            health.seats_linked
        ),
        (1, 1, 1)
    );
    Ok(())
}

/// A refused observer fails the read with an actionable, credential-free message.
#[test]
fn denied_observer_is_an_error() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("h").tempdir()?;
    let (socket, listener) = listen(&temp)?;
    let ids = BTreeSet::new();
    let source = PoolSource {
        socket: &socket,
        peer_uid: None,
        auto: true,
        pool_ids: &ids,
        excluded_ids: &BTreeSet::new(),
    };
    let stop = AtomicBool::new(false);
    let error = thread::scope(|scope| {
        let server = scope.spawn(|| {
            serve(&listener, &stop, |_, _| {
                (
                    "inventory_snapshot",
                    json!({"error":{"code":"unauthorized"}}),
                )
            })
        });
        let result = source.collect_work(&Redactor::with_key(None)?, &SourceState::default());
        stop.store(true, Ordering::Relaxed);
        server
            .join()
            .map_err(|_| anyhow::anyhow!("fake observer panicked"))??;
        Ok::<_, anyhow::Error>(result)
    })?;
    assert!(error.is_err_and(|e| e.to_string().contains("denied access")));
    // A missing socket is a distinct, reported failure.
    let missing = PoolSource {
        socket: &temp.path().join("absent"),
        peer_uid: None,
        auto: true,
        pool_ids: &ids,
        excluded_ids: &BTreeSet::new(),
    };
    assert!(
        missing
            .collect_work(&Redactor::with_key(None)?, &SourceState::default())
            .is_err()
    );
    Ok(())
}
