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

/// A half-open time window filters observations without reordering them.
/// Epoch zero and repeated timestamps are valid, and recall also filters text.
#[test]
fn event_time_filters_keep_ingestion_order() -> Result<()> {
    let at = |id, time, text| Event {
        at: time,
        ..row(id, "s", text)
    };
    let db = fixture(&[
        at("upper", 10, "target"),
        at("later", 8, "target"),
        at("z", 0, "target"),
        at("early", -1, "target"),
        at("a", 0, "target"),
        at("other", 5, "Target"),
    ])?;
    let ids = |method, args: &Value| -> Result<Vec<String>> {
        let data = page(&db, method, args)?;
        assert!(data["next_cursor"].is_null());
        assert_eq!(data["coverage"]["range"], "authorized_scan");
        data["items"]
            .as_array()
            .context("missing items")?
            .iter()
            .map(|item| Ok(item["event_id"].as_str().context("missing ID")?.to_owned()))
            .collect()
    };
    let mut args = json!({"workspace":"demo","session":"s","from_ms":0,"until_ms":10});
    for method in [GET, RESTORE] {
        assert_eq!(ids(method, &args)?, ["later", "z", "a", "other"]);
    }
    args["query"] = json!("target");
    assert_eq!(ids(RECALL, &args)?, ["later", "z", "a"]);
    assert_eq!(
        ids(GET, &json!({"workspace":"demo","session":"s","until_ms":0}))?,
        ["early"]
    );
    assert_eq!(
        ids(GET, &json!({"workspace":"demo","session":"s","from_ms":8}))?,
        ["upper", "later"]
    );
    Ok(())
}

/// Only exact-session reads accept time selectors, both of which must be
/// JSON integers in the safe range. An omitted bound stays unbounded.
#[test]
fn event_time_bounds_are_strict() -> Result<()> {
    let db = fixture(&[row("a", "s", "target")])?;
    let invalid = |method, args: &Value| {
        assert_eq!(
            read(&db, &scope(), 7, method, args, b"grant", |_| Ok(true)),
            Err(INVALID),
            "{args}"
        );
    };
    let max = 9_007_199_254_740_991_i64;
    // V2 requires a timestamp in storage. Exercise missing time at the
    // selector boundary rather than treating an epoch value as unknown.
    let untimed = |args: &Value| {
        Request::parse(&scope(), GET, args).map(|request| request.includes_time(None))
    };
    assert_eq!(
        untimed(&json!({"workspace":"demo","session":"s"})),
        Ok(true)
    );
    for key in ["from_ms", "until_ms"] {
        let mut list = json!({"workspace":"demo"});
        list[key] = json!(0);
        invalid(LIST, &list);
        let mut args = json!({"workspace":"demo","session":"s"});
        args[key] = json!(0);
        assert_eq!(untimed(&args), Ok(false));
        for value in [
            Value::Null,
            json!("1"),
            json!(1.0),
            json!(false),
            json!(-max - 1),
            json!(max + 1),
        ] {
            args[key] = value;
            invalid(GET, &args);
        }
    }
    for end in [-1, 0] {
        invalid(
            RESTORE,
            &json!({"workspace":"demo","session":"s","from_ms":0,"until_ms":end}),
        );
    }
    let args =
        json!({"workspace":"demo","session":"s","query":"target","from_ms":-max,"until_ms":max});
    assert_eq!(page(&db, RECALL, &args)?["items"][0]["event_id"], "a");
    Ok(())
}

/// The second page can be retried after an in-range, backdated arrival.
/// The new event only appears on a new walk through the same window.
#[test]
fn retry_and_late_arrival_preserve_ingest_order() -> Result<()> {
    let mut unknown = row("z", "s", "first");
    unknown.kind = "new-kind".into();
    let mut db = fixture(&[unknown, row("a", "s", "second"), row("b", "s", "last")])?;
    let mut args = json!({"workspace":"demo","session":"s","limit":1,"from_ms":0,"until_ms":2});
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
    let fresh = page(
        &db,
        GET,
        &json!({"workspace":"demo","session":"s","from_ms":0,"until_ms":2}),
    )?;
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
        ("from_ms", json!(0), STALE),
        ("until_ms", json!(2), STALE),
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

/// Either text or time alone can filter an entire physical page. Both
/// scans must continue through the same exact session to the late match.
#[test]
fn empty_scan_page_is_not_end_of_history() -> Result<()> {
    let mut rows: Vec<_> = (0..256)
        .map(|id| row(&id.to_string(), " s ", "needle"))
        .collect();
    rows.push(Event {
        at: 2,
        ..row("foreign", "s", "Needle")
    });
    rows.push(Event {
        at: 2,
        ..row("wanted", " s ", "Needle")
    });
    let db = fixture(&rows)?;
    for (method, mut args) in [
        (
            RECALL,
            json!({"workspace":"demo","session":" s ","query":"Needle"}),
        ),
        (GET, json!({"workspace":"demo","session":" s ","from_ms":2})),
    ] {
        let mut data = page(&db, method, &args)?;
        assert_eq!(data["items"], json!([]));
        assert!(data["next_cursor"].is_string());
        for _ in 0..8 {
            args["cursor"] = data["next_cursor"].clone();
            data = page(&db, method, &args)?;
            if data["next_cursor"].is_null() {
                break;
            }
            assert_eq!(data["items"], json!([]));
        }
        assert!(data["next_cursor"].is_null());
        assert_eq!(data["items"].as_array().context("missing items")?.len(), 1);
        assert_eq!(data["items"][0]["event_id"], "wanted");
    }
    Ok(())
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
    let mut args = json!({"workspace":"demo","session":"s","from_ms":1,"until_ms":2});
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
        let mut changed = args.clone();
        changed["until_ms"] = json!(3);
        assert_eq!(
            read(&db, &scope(), 7, RESTORE, &changed, b"grant", |_| Ok(true)),
            Err(STALE)
        );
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
