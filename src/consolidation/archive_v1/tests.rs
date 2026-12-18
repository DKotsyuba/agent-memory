//! Exercise the reader against production archive schemas and stored bodies.

use super::*;
use crate::consolidation::archive;
use anyhow::{Context, Result};

const LIST: &str = "memory_v1_sessions";
const GET: &str = "memory_v1_transcript";
const RESTORE: &str = "memory_v1_restore";
const RECALL: &str = "memory_v1_recall";

/// The selected principal for this fixture.
fn scope() -> Scope {
    Scope {
        workspace: "demo".into(),
        principal: "reader".into(),
    }
}

/// V1 fixture with no v2 metadata until explicit migration.
fn legacy() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.pragma_update(None, "trusted_schema", "OFF")?;
    archive::init(&db)?;
    db.pragma_update(None, "user_version", 1)?;
    Ok(db)
}

/// A tiered archive populated in the given ingestion order.
fn fixture(events: &[Event]) -> Result<Connection> {
    let mut db = legacy()?;
    archive_tiers::migrate(&mut db, 0)?;
    archive::ingest(&mut db, &scope(), "stream", 0, 1, events)?;
    Ok(db)
}

/// Events share a timestamp so only the ingestion key distinguishes order.
fn row(id: &str, session: &str, text: &str) -> Event {
    Event {
        id: id.into(),
        session: session.into(),
        text: text.into(),
        at: 1,
        origin: "primary".into(),
        kind: "message".into(),
        actor: "unknown".into(),
    }
}

/// Request one page as a reader permitted to see all rows in the selected scope.
fn page(db: &Connection, method: &str, args: &Value) -> Result<Value> {
    let data =
        read(db, &scope(), 7, method, args, b"grant", |_| Ok(true)).map_err(anyhow::Error::msg)?;
    assert!(serde_json::to_vec(&data)?.len() <= PAGE_BYTES);
    Ok(data)
}

/// The second page can be retried after new arrivals. Older event times
/// and new policy pins do not move the cursor or widen the original range.
#[test]
fn retry_and_late_arrival_preserve_ingest_order() -> Result<()> {
    let mut unknown = row("z", "s", "first");
    unknown.kind = "new-kind".into();
    let mut db = fixture(&[unknown, row("a", "s", "second"), row("b", "s", "last")])?;
    let mut args = json!({"workspace":"demo","session":"s","limit":1});
    let first = page(&db, GET, &args)?;
    assert_eq!(first["items"][0]["event_id"], "z");
    assert_eq!(first["items"][0]["kind"], "unknown");
    assert_eq!(first["items"][0]["author"], Value::Null);
    args["cursor"] = first["next_cursor"].clone();
    let second = page(&db, GET, &args)?;
    assert_eq!(second["items"][0]["event_id"], "a");
    let late = Event {
        at: 0,
        ..row("late", "s", "arrival")
    };
    archive::ingest(&mut db, &scope(), "stream", 1, 2, &[late])?;
    let retry = page(&db, GET, &args)?;
    assert_eq!(retry["items"], second["items"]);
    args["cursor"] = retry["next_cursor"].clone();
    let end = page(&db, GET, &args)?;
    assert_eq!(end["items"][0]["event_id"], "b");
    assert!(end["next_cursor"].is_null());
    let fresh = page(&db, RESTORE, &json!({"workspace":"demo","session":"s"}))?;
    assert_eq!(fresh["items"][3]["event_id"], "late");
    assert_eq!(fresh["items"][3]["event_time_ms"], 0);
    Ok(())
}

/// Shape errors are distinct from an unusable position. Rechecking
/// the signed context prevents reusing narrower or wider grants.
#[test]
fn cursor_is_bound_to_the_walk() -> Result<()> {
    let db = fixture(&[row("a", "s", "x"), row("b", "s", "x")])?;
    let mut args = json!({"workspace":"demo","session":"s","limit":1});
    args["cursor"] = page(&db, GET, &args)?["next_cursor"].clone();
    let request = |scope: &Scope, uid, method, args: &Value, grant: &[u8]| {
        read(&db, scope, uid, method, args, grant, |_| Ok(true))
    };
    let other = Scope {
        principal: "other".into(),
        ..scope()
    };
    assert_eq!(request(&other, 7, GET, &args, b"grant"), Err(STALE));
    assert_eq!(request(&scope(), 8, GET, &args, b"grant"), Err(STALE));
    assert_eq!(request(&scope(), 7, RESTORE, &args, b"grant"), Err(STALE));
    assert_eq!(request(&scope(), 7, GET, &args, b"changed"), Err(STALE));
    for (field, value, code) in [
        ("limit", json!(2), STALE),
        ("session", json!(" s "), STALE),
        ("cursor", json!("broken"), STALE),
        ("cursor", json!(""), INVALID),
        ("cursor", json!(1), INVALID),
        ("cursor", json!("X".repeat(257)), INVALID),
        ("cursor", json!("é"), INVALID),
        ("session", json!("   "), INVALID),
        ("session", json!("s\t"), INVALID),
        ("limit", json!(0), INVALID),
        ("limit", json!(51), INVALID),
        ("limit", Value::Null, INVALID),
        ("query", json!("unused"), INVALID),
        ("offset", json!(1), INVALID),
    ] {
        let mut changed = args.clone();
        changed[field] = value;
        assert_eq!(
            request(&scope(), 7, GET, &changed, b"grant"),
            Err(code),
            "{field}"
        );
    }
    let mut recall = json!({"workspace":"demo","session":"s","query":"x","limit":1});
    recall["cursor"] = page(&db, RECALL, &recall)?["next_cursor"].clone();
    recall["query"] = json!("y");
    assert_eq!(request(&scope(), 7, RECALL, &recall, b"grant"), Err(STALE));
    Ok(())
}

/// Scanning nonmatches and revoked rows advances a bounded keyset even
/// when no item was emitted. Literal search uses the exact session and text.
#[test]
fn empty_scan_page_is_not_end_of_history() -> Result<()> {
    let mut rows: Vec<_> = (0..256)
        .map(|id| row(&id.to_string(), " s ", "needle"))
        .collect();
    rows.push(row("foreign", "s", "Needle"));
    rows.push(row("wanted", " s ", "Needle"));
    let db = fixture(&rows)?;
    let mut args = json!({"workspace":"demo","session":" s ","query":"Needle"});
    let first = page(&db, RECALL, &args)?;
    assert_eq!(first["items"], json!([]));
    let mut cursor = first["next_cursor"].clone();
    for _ in 0..8 {
        assert!(cursor.is_string());
        args["cursor"] = cursor;
        let next = page(&db, RECALL, &args)?;
        if next["next_cursor"].is_null() {
            assert_eq!(next["items"].as_array().context("missing items")?.len(), 1);
            assert_eq!(next["items"][0]["event_id"], "wanted");
            return Ok(());
        }
        cursor = next["next_cursor"].clone();
    }
    anyhow::bail!("scan did not terminate")
}

/// One hidden session and a long hidden prefix of another must disclose
/// nothing until a visible row proves membership. Repeated rows list once.
#[test]
fn listing_resumes_proof_probes_and_deduplicates_sessions() -> Result<()> {
    let mut rows = vec![row("secret", "hidden", "denied")];
    rows.extend((0..256).map(|id| row(&id.to_string(), "later", "denied")));
    rows.push(row("visible", "later", "allowed"));
    rows.push(row("second", "other", "allowed"));
    rows.push(row("repeat", "later", "allowed"));
    let mut db = fixture(&rows)?;
    let other = Scope {
        principal: "foreign".into(),
        ..scope()
    };
    archive::ingest(
        &mut db,
        &other,
        "stream",
        0,
        1,
        &[row("foreign", "another", "allowed")],
    )?;
    let mut args = json!({"workspace":"demo","limit":1});
    let mut sessions = Vec::new();
    for index in 0..10 {
        let mut probes = 0;
        let data = read(&db, &scope(), 7, LIST, &args, b"wide", |event| {
            probes += 1;
            assert_ne!(event.id, "foreign");
            Ok(event.text == "allowed")
        })
        .map_err(anyhow::Error::msg)?;
        assert!(probes <= 128);
        if index == 0 {
            assert_eq!(data["items"], json!([]));
            archive::ingest(
                &mut db,
                &scope(),
                "stream",
                1,
                2,
                &[row("late", "new", "allowed")],
            )?;
        }
        sessions.extend(
            data["items"]
                .as_array()
                .context("missing list")?
                .iter()
                .cloned(),
        );
        if data["next_cursor"].is_null() {
            assert_eq!(
                Value::Array(sessions),
                json!([{"session":"later"},{"session":"other"}])
            );
            return Ok(());
        }
        args["cursor"] = data["next_cursor"].clone();
    }
    anyhow::bail!("listing did not terminate")
}

/// A compressed legacy row remains byte-exact through escapes and UTF-8
/// boundaries. Revocation between parts cannot leak the rest of the text.
#[test]
fn escaped_tiered_parts_recheck_visibility() -> Result<()> {
    let mut db = legacy()?;
    let text = "片🦊\n\"\\\u{1}".repeat(24_000);
    archive::ingest_bound(
        &mut db,
        &scope(),
        "stream",
        (0, 1),
        &[row("stream:e", "s", &text)],
        ("", 7),
    )?;
    assert_eq!(check(&db), Err("unsupported_feature"));
    archive_tiers::migrate(&mut db, 180 * 86_400_000)?;
    assert_eq!(check(&db), Ok(()));
    assert!(db.query_row(
        "SELECT tier=3 AND length(body)<original_len FROM consolidation_events",
        [],
        |r| r.get::<_, bool>(0)
    )?);
    let mut args = json!({"workspace":"demo","session":"s"});
    let mut restored = String::new();
    for index in 0..20 {
        let data = page(&db, RESTORE, &args)?;
        assert_eq!(data["coverage"]["known_gaps"], Value::Null);
        let native = &data["coverage"]["sources"][0];
        assert_eq!(
            *native,
            json!({"source":"native","messages":"unknown","tool_calls":"not_captured","tool_results":"not_captured"})
        );
        let item = &data["items"][0];
        assert_eq!(item["event_id"], "stream:e");
        assert_eq!(item["offset_bytes"], restored.len());
        let piece = item["text"].as_str().context("missing part")?;
        assert!(!piece.is_empty());
        restored.push_str(piece);
        assert_eq!(item["more"], !data["next_cursor"].is_null());
        if data["next_cursor"].is_null() {
            assert!(index > 0);
            assert_eq!(restored, text);
            return Ok(());
        }
        args["cursor"] = data["next_cursor"].clone();
        assert_eq!(
            read(&db, &scope(), 7, RESTORE, &args, b"grant", |_| Ok(false)),
            Err(STALE)
        );
    }
    anyhow::bail!("split event did not terminate")
}

/// An unreadable row fails the page, including a continuation. A corrupt
/// row in a different session does not block the exact-session path.
#[test]
fn corruption_is_not_an_empty_end_or_partial_success() -> Result<()> {
    let db = fixture(&[
        row("a", "s", "first"),
        row("b", "s", "second"),
        row("c", "other", "ok"),
    ])?;
    let mut args = json!({"workspace":"demo","session":"s","limit":1});
    args["cursor"] = page(&db, GET, &args)?["next_cursor"].clone();
    db.execute(
        "UPDATE consolidation_events SET original_hash=zeroblob(32) WHERE id='b'",
        [],
    )?;
    for selection in [args, json!({"workspace":"demo","session":"s"})] {
        assert_eq!(
            read(&db, &scope(), 7, GET, &selection, b"grant", |_| Ok(true)),
            Err(UNAVAILABLE)
        );
    }
    assert_eq!(
        page(&db, GET, &json!({"workspace":"demo","session":"other"}))?["items"][0]["text"],
        "ok"
    );
    let empty = page(&db, GET, &json!({"workspace":"demo","session":"missing"}))?;
    assert_eq!(empty["items"], json!([]));
    assert!(empty["next_cursor"].is_null());
    Ok(())
}

/// Use the actual projection decoder and current pins. A new pin cannot
/// invalidate a prior page, and removing the proof disables listing too.
#[test]
fn listing_and_continuation_use_current_row_proofs() -> Result<()> {
    use crate::consolidation::{policy, revocation, sources};
    use rusqlite::{OptionalExtension, params};
    use std::collections::HashMap;

    let scope = scope();
    let mut db = legacy()?;
    archive_tiers::migrate(&mut db, 0)?;
    let stream = "a".repeat(64);
    let mut pins = Vec::new();
    let mut events = Vec::new();
    let mut proofs = HashMap::new();
    for seq in 1..=3 {
        let binding = json!({
            "workspace":"demo","principal":"reader","store":"store","container":"execution",
            "session":"s","event_id":seq.to_string(),
            "sender":{"workspace":"demo","binding":"sender","grants":["reader"],"actor":"agent"},
            "recipients":[{"workspace":"demo","binding":"receiver","grants":["reader"],
                "address":"host/codex/store/session"}],
            "wire":{"kind":"bridge_send","tool":"agent_bridge/bridge_send"}
        });
        let input = json!({
            "role":"tool_call","name":"agent_bridge/bridge_send","seq":seq,
            "at":1765000000,"content_complete":true,
            "content":json!({"address":"host/codex/store/session","message":format!("Message {seq}")}).to_string()
        });
        let event = sources::project(&scope, &binding, &input).context("fixture projection")?;
        let proof = policy::row_digest(&input)?;
        pins.push(json!({"row_sha256":proof,"binding":binding}));
        proofs.insert(event.id.clone(), proof);
        events.push(event);
    }
    archive::ingest_proven(
        &mut db,
        &scope,
        &stream,
        (0, 2),
        &events[..2],
        ("", 0),
        &proofs,
    )?;
    let run = |db: &Connection, pins: &[Value], method, args: &Value| -> Result<Value> {
        let policy = serde_json::to_vec(&json!({
            "version":1,"workspace":"demo","principal":"reader","archive_uid":4100,
            "worker_uids":[],"grants":[],
            "streams":[{"kind":"projection","source":"run","id":stream,"store":"store",
                "container":"execution","events":pins}]
        }))?;
        let tx = db.unchecked_transaction()?;
        revocation::with_visibility(&policy, &scope, |mut visibility| {
            read(&tx,&scope,7,method,args,b"wide",|event| {
                let proof:Option<String> = tx.query_row(
                    "SELECT proof FROM consolidation_evidence WHERE workspace=? AND principal=? AND id=?",
                    params![scope.workspace,scope.principal,event.id],|r|r.get(0)
                ).optional()?;
                Ok(visibility.allows(&scope,event,proof.as_deref()))
            }).map_err(anyhow::Error::msg)
        })
    };
    let list = json!({"workspace":"demo"});
    assert_eq!(
        run(&db, &pins[..2], LIST, &list)?["items"],
        json!([{"session":"s"}])
    );
    let mut args = json!({"workspace":"demo","session":"s","limit":1});
    let first = run(&db, &pins[..2], GET, &args)?;
    assert_eq!(first["items"][0]["source"], "bridge");
    args["cursor"] = first["next_cursor"].clone();
    archive::ingest_proven(
        &mut db,
        &scope,
        &stream,
        (2, 3),
        &events[2..],
        ("", 0),
        &proofs,
    )?;
    let next = run(&db, &pins, GET, &args)?;
    assert_eq!(next["items"][0]["event_id"], events[1].id);
    assert!(next["next_cursor"].is_null());
    pins[1]["binding"]["recipients"][0]["revoked"] = json!(true);
    assert_eq!(run(&db, &pins, GET, &args)?["items"], json!([]));
    db.execute("UPDATE consolidation_evidence SET proof='wrong'", [])?;
    assert_eq!(run(&db, &pins, LIST, &list)?["items"], json!([]));
    Ok(())
}

/// Older v2 writers did not install the new range indexes. Only the
/// authorized writable open may add them. Thereafter read-only scans
/// must both use ordered seeks and leave every stored row untouched.
#[test]
fn existing_tiered_archive_gets_indexed_on_open() -> Result<()> {
    use crate::consolidation::storage;
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let path = dir.path().canonicalize()?;
    let mut db = storage::open(&path)?;
    assert_eq!(check(&db), Err("unsupported_feature"));
    let events = [row("pre", "session", "stored before migration")];
    archive::ingest(&mut db, &scope(), "stream", 0, 1, &events)?;
    archive_tiers::migrate(&mut db, 0)?;
    db.execute_batch("DROP INDEX consolidation_session_seq; DROP INDEX consolidation_scope_seq;")?;
    assert_eq!(check(&db), Err(UNAVAILABLE));
    drop(db);
    let db = storage::open(&path)?;
    db.pragma_update(None, "query_only", "ON")?;
    assert_eq!(check(&db), Ok(()));
    assert_eq!(archive::read(&db, &scope())?, events);
    assert_eq!(
        page(&db, LIST, &json!({"workspace":"demo"}))?["items"],
        json!([{"session":"session"}])
    );
    let args = json!({"workspace":"demo","session":"session"});
    assert_eq!(page(&db, RESTORE, &args)?["items"][0]["event_id"], "pre");
    Ok(())
}
