//! Section-read regressions using migrated private stores and bundled SQLite.

use rusqlite::{Connection, params};

use super::*;
use crate::{notes::Limits, redact::Redactor};

const NOW: i64 = 1_796_000_000_000;
const UID: u32 = 1001;

/// A separate notes store with the general space and two synthetic work spaces.
struct Fixture {
    db: Connection,
    _dir: tempfile::TempDir,
    limits: Limits,
    redactor: Redactor,
    store: String,
    general: String,
}

impl Fixture {
    /// Open the production schema and seed only the catalog rows needed for section tests.
    fn new() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let db = notes::open_writable(&dir.path().join("notes.sqlite"))?;
        db.execute_batch(
            "INSERT INTO note_spaces(slot,space_id,client_key,kind,name,state,revision) VALUES
                (2,'sp_a','a','work','A','open',1),
                (3,'sp_b','b','work','B','open',1);",
        )?;
        let store = db.query_row(
            "SELECT value FROM note_meta WHERE key='store_id'",
            [],
            |r| r.get(0),
        )?;
        let general = db.query_row("SELECT space_id FROM note_spaces WHERE slot=1", [], |r| {
            r.get(0)
        })?;
        Ok(Self {
            db,
            _dir: dir,
            limits: Limits::default(),
            redactor: Redactor::with_key(None)?,
            store,
            general,
        })
    }

    /// Make a request with the synthetic workspace and current store generation.
    fn args(&self, spaces: &[&str], extra: Value) -> Value {
        let Value::Object(mut args) =
            json!({"workspace":"demo","store_id":self.store,"spaces":spaces})
        else {
            unreachable!("base arguments are an object");
        };
        let Value::Object(extra) = extra else {
            panic!("expected an object for additional fixture arguments");
        };
        args.extend(extra);
        Value::Object(args)
    }

    /// Exercise the module within the snapshot the storage adapter supplies.
    fn read_at(&self, method: &str, args: &Value, uid: u32, now: i64) -> Result<Value, Failure> {
        let tx = self.db.unchecked_transaction()?;
        let ctx = Context {
            redactor: &self.redactor,
            index: None,
            limits: &self.limits,
            now,
            workspace: "demo",
            batch: None,
        };
        super::super::bind_workspace(&tx, ctx.workspace)?;
        let result = read(&tx, &ctx, uid, method, args)?;
        tx.commit()?;
        Ok(result)
    }

    /// Call as the default authenticated principal.
    fn read(&self, method: &str, args: &Value) -> Result<Value, Failure> {
        self.read_at(method, args, UID, NOW)
    }

    /// Propagate a surprising refusal with the method and public error code.
    fn success(&self, method: &str, args: &Value) -> anyhow::Result<Value> {
        self.read(method, args)
            .map_err(|failure| anyhow::anyhow!("{method} failed: {failure:?}"))
    }

    /// Seed provenance through the same authenticated writes used by the resident.
    fn mutate(&mut self, method: &str, key: usize, mut args: Value) -> Value {
        args["workspace"] = json!("demo");
        args["store_id"] = json!(self.store);
        args["idempotency_key"] = json!(format!("aaaaaaaa-0000-4000-8000-{key:012}"));
        let ctx = Context {
            redactor: &self.redactor,
            index: None,
            limits: &self.limits,
            now: NOW,
            workspace: "demo",
            batch: None,
        };
        let mut result = json!(super::super::execute_with_access(
            &mut self.db,
            &ctx,
            &notes::Author::cli(UID),
            true,
            method,
            args,
        ));
        assert_eq!(result["ok"], true, "{method}: {result}");
        result["data"].take()
    }

    /// Add a deterministic task and its corresponding matching FTS row.
    fn task(&self, id: i64, slot: i64, body: &str, status: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO notes(id,space_slot,category,title,body,text_digest,created_at,
             updated_at,author_kind,author_uid,workspace,seq,independent)
             VALUES(?1,?2,'task','Sample',?3,randomblob(32),?1,?1,'cli',1001,'demo',?1,1)",
            params![id, slot, body],
        )?;
        self.db.execute(
            "INSERT INTO note_task(note_id,status,priority) VALUES(?,?,'p1')",
            params![id, status],
        )?;
        self.db.execute(
            "INSERT INTO notes_fts(rowid,title,body) VALUES(?,'Sample',?)",
            params![id, body],
        )?;
        self.db
            .execute("UPDATE note_counter SET value=max(value,?)", [id])?;
        Ok(())
    }
}

/// Read the IDs in response order.
fn note_ids(section: &Value) -> Vec<&str> {
    let Some(items) = section["items"].as_array() else {
        panic!("missing items in {section}");
    };
    items
        .iter()
        .map(|item| {
            item["note_id"]
                .as_str()
                .unwrap_or_else(|| panic!("missing note ID in {item}"))
        })
        .collect()
}

/// Check the exact public refusal and fail if the operation unexpectedly succeeds.
fn assert_refusal<T: std::fmt::Debug>(result: Result<T, Failure>, code: &str) {
    match result {
        Err(failure) => assert_eq!(failure.code, code),
        Ok(data) => panic!("expected {code}, got {data:?}"),
    }
}

/// Keep all original options when requesting the continuation of one section.
fn continue_section(args: &Value, section: &Value) -> Value {
    let mut next = args.clone();
    assert!(section["next_cursor"].is_string());
    next["cursor"] = section["next_cursor"].clone();
    next["space_id"] = section["space_id"].clone();
    next
}

/// An invalid or implicit selection fails before an earlier valid section can return.
#[test]
fn rejects_invalid_selections_and_requires_closed_opt_in() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.task(1, 2, "visible", "open")?;
    for spaces in [&[][..], &["sp_a", "sp_a"], &["sp_a", "missing"]] {
        let args = f.args(spaces, json!({}));
        assert_refusal(f.read(LIST, &args), "invalid_selection");
    }
    let list = f.args(&["sp_a", "sp_b"], json!({}));
    f.db.execute("UPDATE note_spaces SET state='closed' WHERE slot=3", [])?;
    assert_refusal(f.read(LIST, &list), "space_closed");
    let mut opt_in = list.clone();
    opt_in["include_closed"] = true.into();
    let answer = f.success(LIST, &opt_in)?;
    assert_eq!(note_ids(&answer["sections"][0]), ["note-1"]);
    assert_eq!(
        answer["sections"][1],
        json!({
            "space_id":"sp_b","items":[],"next_cursor":null,"truncated":false
        })
    );

    for (method, extra) in [
        (LIST, json!({"query":"common"})),
        (LIST, json!({"category":"wrong"})),
        (LIST, json!({"status":null})),
        (SEARCH, json!({"query":"  "})),
        (SEARCH, json!({"query":"λ".repeat(1025)})),
        (SEARCH, json!({"query":"common","mode":"semantic"})),
        (SEARCH, json!({"query":"common","cursor":"token"})),
        (BRIEF, json!({"budget_bytes":2047})),
    ] {
        let args = f.args(&["sp_a", "sp_b"], extra);
        assert_refusal(validate(method, &args), "invalid_arguments");
    }
    Ok(())
}

/// Prove pre-limit scope, exact score order, and cursor invalidation on the bundled engine.
#[test]
fn bundled_search_ranks_each_section_before_limiting() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.db.execute_batch(
        "WITH RECURSIVE seq(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM seq WHERE id<4000)
         INSERT INTO notes(id,space_slot,category,title,body,text_digest,created_at,
            updated_at,author_kind,author_uid,workspace,seq,independent)
         SELECT id,CASE WHEN id<=3940 THEN 1 WHEN id<=3970 THEN 2 ELSE 3 END,'fact',
            CASE WHEN id<=3940 THEN 'common common common' ELSE 'narrow' END,
            CASE WHEN id=3941 THEN 'common rare'
                 WHEN id%11=0 THEN 'common common filler' ELSE 'common filler' END,
            randomblob(32),id,id,'cli',1001,'demo',id,1 FROM seq;
         INSERT INTO notes_fts(rowid,title,body) SELECT id,title,body FROM notes;
         UPDATE note_counter SET value=4000;",
    )?;
    let plan = format!("EXPLAIN QUERY PLAN {}", query::first_search_sql());
    let version = rusqlite::version();
    for analyzed in [false, true] {
        if analyzed {
            f.db.execute_batch("ANALYZE")?;
        }
        let details: Vec<String> =
            f.db.prepare(&plan)?
                .query_map(params!["common", 2, 20], |r| r.get(3))?
                .collect::<rusqlite::Result<_>>()?;
        let fts = details
            .iter()
            .position(|step| step.contains("VIRTUAL TABLE INDEX"));
        let lookup = details.iter().position(|step| {
            step.starts_with("SEARCH n ") && (step.contains("rowid=?") || step.contains("id=?"))
        });
        assert!(
            fts.zip(lookup).is_some_and(|(fts, lookup)| fts < lookup),
            "SQLite {version} should scan MATCH postings before rowid lookup (analyzed={analyzed}): {details:?}"
        );
    }

    // Independent unlimited oracle uses the same global BM25 statistics and ID tie-break.
    let baseline: Vec<(i64, i64)> =
        f.db.prepare(
            "SELECT n.id,n.space_slot FROM notes_fts JOIN notes n ON n.id=notes_fts.rowid
         WHERE notes_fts MATCH 'common' ORDER BY bm25(notes_fts),n.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    assert!(baseline.iter().take(20).all(|(_, slot)| *slot == 1));
    let args = f.args(
        &["sp_b", "sp_a"],
        json!({"query":"common","limit_per_space":20}),
    );
    let result = f.success(SEARCH, &args)?;
    for (section, slot, space_id) in [
        (&result["sections"][0], 3, "sp_b"),
        (&result["sections"][1], 2, "sp_a"),
    ] {
        assert_eq!(section["space_id"], space_id);
        assert_eq!(section["mode"], "lexical");
        assert_eq!(section["lag"], "current");
        let expected: Vec<_> = baseline
            .iter()
            .filter(|(_, s)| *s == slot)
            .map(|(id, _)| format!("note-{id}"))
            .collect();
        assert_eq!(note_ids(section), expected[..20]);
        let next = f.success(SEARCH, &continue_section(&args, section))?;
        assert_eq!(next["sections"].as_array().map(Vec::len), Some(1));
        assert_eq!(note_ids(&next["sections"][0]), expected[20..]);
        assert!(next["sections"][0]["next_cursor"].is_null());
    }
    let rare = f.args(&["sp_b", "sp_a"], json!({"query":"rare"}));
    let rare = f.success(SEARCH, &rare)?;
    assert!(note_ids(&rare["sections"][0]).is_empty());
    assert_eq!(note_ids(&rare["sections"][1]), ["note-3941"]);

    let next = continue_section(&args, &result["sections"][0]);
    f.task(4001, 1, "common changes corpus statistics", "open")?;
    assert_refusal(f.read(SEARCH, &next), "stale_cursor");
    Ok(())
}

/// A redactor change invalidates a cursor only when it changes the effective search.
#[test]
fn search_cursor_rejects_changed_redacted_expression() -> anyhow::Result<()> {
    let mut f = Fixture::new()?;
    f.db.execute_batch(
        "INSERT INTO notes(id,space_slot,category,title,body,text_digest,created_at,
             updated_at,author_kind,author_uid,workspace,seq,independent)
         VALUES (1,2,'fact','Sample','alpha',randomblob(32),1,1,'cli',1001,'demo',1,1),
                (2,2,'fact','Sample','beta',randomblob(32),2,2,'cli',1001,'demo',2,1);
         INSERT INTO notes_fts(rowid,title,body) SELECT id,title,body FROM notes;
         UPDATE note_counter SET value=2;",
    )?;
    let args = f.args(&["sp_a"], json!({"query":"alpha beta","limit_per_space":1}));
    let first = f.success(SEARCH, &args)?;
    assert_eq!(note_ids(&first["sections"][0]), ["note-1"]);
    let next = continue_section(&args, &first["sections"][0]);

    f.redactor = Redactor::with_key(Some("unrelated-fixture-key".into()))?;
    let second = f.success(SEARCH, &next)?;
    assert_eq!(note_ids(&second["sections"][0]), ["note-2"]);

    f.redactor = Redactor::with_key(Some("beta".into()))?;
    let restarted = f.success(SEARCH, &args)?;
    assert_eq!(note_ids(&restarted["sections"][0]), ["note-1"]);
    assert!(restarted["sections"][0]["next_cursor"].is_null());
    assert_refusal(f.read(SEARCH, &next), "stale_cursor");
    Ok(())
}

/// Cap an ascending walk at the first page's high-water ID and bind its continuation.
#[test]
fn list_keyset_survives_mutations_and_binds_the_original_request() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    for (id, slot, status) in [
        (1, 2, "done"),
        (2, 2, "open"),
        (3, 3, "open"),
        (4, 2, "open"),
        (5, 2, "open"),
    ] {
        f.task(id, slot, "common", status)?;
        f.db.execute("INSERT INTO note_labels VALUES(?,'tracked')", [id])?;
    }
    let args = f.args(
        &["sp_a", "sp_b"],
        json!({
            "category":"task","label":"tracked","status":"open","limit_per_space":1
        }),
    );
    let initial = f.success(LIST, &args)?;
    assert_eq!(note_ids(&initial["sections"][0]), ["note-2"]);
    let next = continue_section(&args, &initial["sections"][0]);

    let mut changed = next.clone();
    changed["spaces"] = json!(["sp_b", "sp_a"]);
    assert_refusal(f.read(LIST, &changed), "invalid_arguments");
    changed["spaces"] = next["spaces"].clone();
    changed["label"] = json!("elsewhere");
    assert_refusal(f.read(LIST, &changed), "invalid_arguments");
    changed["label"] = next["label"].clone();
    changed["cursor"] = json!("malformed");
    assert_refusal(f.read(LIST, &changed), "invalid_arguments");
    assert_refusal(f.read_at(LIST, &next, UID + 1, NOW), "invalid_arguments");
    assert_refusal(f.read_at(LIST, &next, UID, NOW + 3_600_001), "stale_cursor");

    f.task(6, 2, "inserted after the fence", "open")?;
    f.db.execute("INSERT INTO note_labels VALUES(6,'tracked')", [])?;
    f.db.execute_batch(
        "UPDATE note_task SET status='open' WHERE note_id=1;
         UPDATE notes SET title='edited',updated_at=100 WHERE id=2;
         UPDATE notes SET state='forgotten' WHERE id=4;",
    )?;
    let continued = f.success(LIST, &next)?;
    assert_eq!(continued["sections"].as_array().map(Vec::len), Some(1));
    assert_eq!(note_ids(&continued["sections"][0]), ["note-5"]);
    assert!(continued["sections"][0]["next_cursor"].is_null());

    let mut fresh = args;
    fresh["limit_per_space"] = json!(50);
    assert_eq!(
        note_ids(&f.success(LIST, &fresh)?["sections"][0]),
        ["note-1", "note-2", "note-5", "note-6"]
    );
    Ok(())
}

/// The smallest brief budget still returns one item per nonempty selected section.
#[test]
fn brief_preserves_budget_progress_and_scoped_refs() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let body = "🦀\"\n".repeat(300);
    for (id, slot) in [(1, 1), (2, 2), (3, 2), (4, 3), (5, 3)] {
        f.task(id, slot, &body, "open")?;
    }
    f.db.execute(
        "UPDATE note_task SET parent=1,assignee=? WHERE note_id IN (2,3,4,5)",
        [&body],
    )?;
    let args = f.args(&["sp_a", "sp_b"], json!({"budget_bytes":2048}));
    let result = f.success(BRIEF, &args)?;
    for (section, head, tail) in [
        (&result["sections"][0], "note-3", "note-2"),
        (&result["sections"][1], "note-5", "note-4"),
    ] {
        assert_eq!(note_ids(section), [head]);
        let items = &section["items"];
        assert!(serde_json::to_vec(items)?.len() <= 1024);
        assert_eq!(items[0]["truncated"], true);
        assert_eq!(items[0]["fields"]["priority"], "p1");
        assert_eq!(
            items[0]["fields"]["parent"],
            json!({"outside_selection":true})
        );
        assert!(!serde_json::to_string(items)?.contains("note-1"));
        let next = f.success(BRIEF, &continue_section(&args, section))?;
        assert_eq!(note_ids(&next["sections"][0]), [tail]);
        assert!(next["sections"][0]["next_cursor"].is_null());
    }

    let with_parent = f.args(&["sp_a", &f.general], json!({"budget_bytes":2048}));
    let result_with_parent = f.success(BRIEF, &with_parent)?;
    assert_eq!(
        result_with_parent["sections"][0]["items"][0]["fields"]["parent"],
        "note-1"
    );
    assert_eq!(
        result_with_parent["sections"][1]["items"][0]["note_id"],
        "note-1"
    );

    let next = continue_section(&args, &result["sections"][0]);
    f.task(6, 3, "outside the continued section", "open")?;
    assert_eq!(
        note_ids(&f.success(BRIEF, &next)?["sections"][0]),
        ["note-2"]
    );
    f.task(7, 2, "changes the continued section ordering", "open")?;
    assert_refusal(f.read(BRIEF, &next), "stale_cursor");

    Ok(())
}

/// Bound the direct evidence in all section methods and preserve selection on a byte split.
#[test]
fn sections_bound_provenance_by_selection_and_budget() -> anyhow::Result<()> {
    let mut f = Fixture::new()?;
    let general = f.general.clone();
    let a = f.mutate(
        "memory_v1_space_create",
        1,
        json!({"client_key":"published-a","name":"Source A","kind":"work"}),
    )["space_id"]
        .clone();
    let b = f.mutate(
        "memory_v1_space_create",
        2,
        json!({"client_key":"published-b","name":"Source B","kind":"work"}),
    )["space_id"]
        .clone();
    let content = json!({
        "category":"fact", "title":"🦀".repeat(100),
        "body":"publishedmarker \"🦀\n".repeat(70),
    });
    let mut target = Value::Null;
    let mut expected = Vec::new();
    for (index, space) in [&a, &b, &a, &b].into_iter().enumerate() {
        let mut source = f.mutate(
            "memory_v1_note_add_batch",
            3 + index * 2,
            json!({"space_id":space,"items":[{"key":"source","note":{
                "category":"fact","title":format!("Evidence {index}"),"body":"Synthetic source."
            }}]}),
        );
        let source = source["items"][0].take();
        let mut publish = json!({
            "source":{"space_id":space,"note_id":source["note_id"],"expect_revision":source["revision"]},
            "target_space_id":general, "content":content,
        });
        if index != 0 {
            publish["on_duplicate"] = json!("return_existing");
            publish["target_note_id"] = target["note_id"].clone();
            publish["expect_target_revision"] = target["revision"].clone();
        }
        target = f.mutate("memory_v1_note_publish", 4 + index * 2, publish);
        expected.push(json!({
            "space_id":space,"note_id":source["note_id"],"revision":source["revision"],
            "target_revision":target["revision"],"needs_recheck":false,
        }));
    }
    let closed = f.mutate(
        "memory_v1_space_close",
        11,
        json!({"space_id":b,"expect_revision":1}),
    );
    assert_eq!(closed["state"], "closed");
    let a = a
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing source space A"))?;
    let b = b
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing source space B"))?;
    let selected = [general.as_str(), a, b];

    let mut first_sources = Value::Null;
    for (method, options) in [
        (LIST, json!({})),
        (SEARCH, json!({"query":"publishedmarker"})),
        (BRIEF, json!({"budget_bytes":3072})),
    ] {
        let args = f.args(&[&general], options.clone());
        let hidden = f.success(method, &args)?;
        let hidden = &hidden["sections"][0]["items"][0];
        assert_eq!(hidden["note_id"], target["note_id"]);
        assert_eq!(
            hidden["published_from"],
            json!([{"outside_selection":true}])
        );
        assert_eq!(hidden["published_from_truncated"], false);

        let mut args = f.args(&selected, options);
        assert_refusal(f.read(method, &args), "space_closed");
        args["include_closed"] = json!(true);
        let visible = f.success(method, &args)?;
        let item = &visible["sections"][0]["items"][0];
        assert_eq!(item["note_id"], target["note_id"]);
        assert_eq!(item["published_from_truncated"], true);
        let entries = item["published_from"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing provenance array"))?;
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0], entries[1]);
        assert!(entries.iter().all(|entry| expected.contains(entry)));
        first_sources = item["published_from"].clone();
    }

    let closed_only = f.args(&[&general, b], json!({"include_closed":true}));
    let result = f.success(LIST, &closed_only)?;
    let entries = result["sections"][0]["items"][0]["published_from"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing provenance for closed selection"))?;
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|entry| entry["space_id"] == b));
    assert!(entries.iter().all(|entry| {
        entry == &json!({"outside_selection":true})
            || (entry["space_id"] == b && expected.contains(entry))
    }));

    let newer = f.mutate(
        "memory_v1_note_add_batch",
        12,
        json!({"space_id":general,"items":[{"key":"newer","note":{
            "category":"fact","title":"Later note","body":"Other details. ".repeat(80)
        }}]}),
    );
    let original = f.args(
        &selected,
        json!({"include_closed":true,"budget_bytes":3072}),
    );
    let page = f.success(BRIEF, &original)?;
    let section = &page["sections"][0];
    assert_eq!(section["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(section["items"][0]["note_id"], newer["items"][0]["note_id"]);
    assert_eq!(section["items"][0]["published_from"], json!([]));
    assert_eq!(section["items"][0]["published_from_truncated"], false);
    let next = continue_section(&original, section);
    let page = f.success(BRIEF, &next)?;
    assert_eq!(page["sections"].as_array().map(Vec::len), Some(1));
    let section = &page["sections"][0];
    let item = &section["items"][0];
    assert_eq!(item["note_id"], target["note_id"]);
    assert_eq!(item["published_from"], first_sources);
    assert_eq!(item["published_from_truncated"], true);
    assert_eq!(item["truncated"], true);
    assert!(serde_json::to_vec(&section["items"])?.len() <= 1024);
    assert_eq!(section["next_cursor"], Value::Null);

    let mut changed = next;
    changed["spaces"] = json!([general, a]);
    assert_refusal(f.read(BRIEF, &changed), "invalid_arguments");
    Ok(())
}
