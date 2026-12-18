//! Private WAL notes and rollback-journal checkpoints. The synthetic Run
//! database contains terminal rows only, without any launch or operator proof.

#[cfg(feature = "source-run")]
mod assignments;

use super::*;
use crate::{config, registration::Peer};
use anyhow::{Context as _, Result};
#[cfg(feature = "source-run")]
use rusqlite::params;
use std::path::PathBuf;

/// An ingress decision without a process. No caller in this fixture can
/// acquire worker authority by submitting a JSON execution claim.
fn caller(uid: u32, owner: bool) -> Caller {
    Caller::new(
        Peer {
            uid,
            gid: uid,
            pid: None,
        },
        owner,
    )
}

/// Discover notes through the same public generation contract as a client.
pub(crate) fn initialize_notes(workspace: &Workspace) -> Result<String> {
    let mut db = notes::open_writable(&notes::path_for(&workspace.db))?;
    let ctx = notes::write::Context {
        workspace: &workspace.name,
        now: notes::now_ms(),
        batch: None,
        index: None,
        redactor: &Redactor::with_key(None)?,
        limits: &notes::Limits::default(),
    };
    let reply = notes::spaces_v1::execute(
        &mut db,
        &ctx,
        &notes::Author::default(),
        CAPABILITIES,
        json!({"workspace":workspace.name}),
    );
    Ok(json!(reply)["data"]["store_id"]
        .as_str()
        .context("notes generation")?
        .into())
}

/// Isolated registration and local evidence, without resident or shell calls.
struct Fixture {
    _root: tempfile::TempDir,
    ws: Workspace,
    redactor: Redactor,
    notes_id: String,
    cp_id: String,
}

impl Fixture {
    /// Register a workspace and initialize only its notes generation.
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        config::init(
            Some(root.path()),
            None,
            config::InitOptions {
                name: Some("demo"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let ws = config::discover(Some(root.path()), None, None)?;
        #[cfg(feature = "source-run")]
        let ws = {
            let mut ws = ws;
            ws.run = config::RunConfig {
                enabled: true,
                home: root.path().join("evidence"),
                binary: root.path().join("unused"),
                ..Default::default()
            };
            std::fs::create_dir(&ws.run.home)?;
            let runs = Connection::open(ws.run.home.join("state.db"))?;
            runs.execute_batch(
            "CREATE TABLE agents(id TEXT PRIMARY KEY,status TEXT,finished_at REAL,workdir TEXT)",
        )?;
            for id in ["ag-assigned", "ag-sibling"] {
                runs.execute(
                    "INSERT INTO agents VALUES(?,'succeeded',1.0,?)",
                    params![id, ws.root.to_str()],
                )?;
            }
            ws
        };
        let notes_id = initialize_notes(&ws)?;
        Ok(Self {
            _root: root,
            ws,
            redactor: Redactor::with_key(Some("synthetic-value".into()))?,
            notes_id,
            cp_id: format!("cp_{}", "0".repeat(32)),
        })
    }

    /// The private file is distinct from disposable search state.
    fn path(&self) -> PathBuf {
        self.ws.db.with_file_name(crate::checkpoint::STORE_FILES[0])
    }

    /// Dispatch with the actual selected object in the served snapshot.
    fn call(&self, caller: &Caller, method: &str, args: Value) -> Value {
        execute(&self.ws, &[&self.ws], &self.redactor, caller, method, args)
            .data
            .unwrap_or_default()
    }

    /// An owner UID without any verified worker lineage.
    fn owner(&self, method: &str, args: Value) -> Value {
        self.call(&caller(1001, true), method, args)
    }

    /// Discovery requires a current notes generation.
    fn caps(&self) -> Value {
        json!({"workspace":self.ws.name,"store_id":self.notes_id,"scope":"checkpoints"})
    }

    /// Provision one checkpoint generation under explicit owner authority.
    fn provision(&mut self) -> Result<()> {
        let result = self.owner(CAPABILITIES, self.caps());
        assert_eq!(result["ok"], true, "{result}");
        self.cp_id = result["data"]["checkpoint_store_id"]
            .as_str()
            .context("checkpoint generation")?
            .to_owned();
        assert!(checkpoint_id(&self.cp_id));
        Ok(())
    }

    /// Read one task against both generation pins.
    fn get(&self, task: &str) -> Value {
        json!({"workspace":self.ws.name,"store_id":self.notes_id,"checkpoint_store_id":self.cp_id,"task":task})
    }

    /// Generate distinct UUIDs for independent authored revisions.
    fn save(&self, n: u32, task: &str, expected: i64) -> Value {
        let mut args = self.get(task);
        args["expect_revision"] = json!(expected);
        args["idempotency_key"] = json!(format!("aaaaaaaa-0000-4000-8000-{n:012}"));
        args["draft"] =
            json!({"goal":"Check synthetic-value","stage":"First","assignee":"ag-assigned"});
        args
    }
}

/// A missing or legacy-only file is never provisioned by GET, SAVE, or
/// unprivileged discovery. A stale notes generation cannot create a file.
#[test]
fn discovery_is_explicit_and_no_other_route_initializes_storage() -> Result<()> {
    let mut f = Fixture::new()?;
    let ordinary = caller(1001, false);
    for legacy in [false, true] {
        if legacy {
            store::open(&f.ws, true)?.context("legacy file")?;
        }
        assert_eq!(
            f.owner(GET, f.get("a"))["error"]["code"],
            "result_unavailable"
        );
        assert_eq!(
            f.owner(SAVE, f.save(1, "a", 0))["error"]["code"],
            "result_unavailable"
        );
        assert_eq!(
            f.call(&ordinary, CAPABILITIES, f.caps())["error"]["code"],
            "forbidden"
        );
        assert_eq!(
            f.call(&ordinary, GET, f.get("a"))["error"]["code"],
            "forbidden"
        );
        let mut worker = f.get("a");
        worker["execution"] = json!("self");
        assert_eq!(f.owner(GET, worker)["error"]["code"], "forbidden");
        let mut wrong = f.caps();
        wrong["store_id"] = json!(format!("db_{}", "1".repeat(32)));
        assert_eq!(
            f.owner(CAPABILITIES, wrong)["error"]["code"],
            "store_mismatch"
        );
        assert_eq!(f.path().exists(), legacy);
        if legacy {
            let conn = store::open(&f.ws, false)?.context("legacy reader")?;
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'checkpoint_v1%'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
        }
    }
    f.provision()?;
    for owner in [true, false] {
        assert_eq!(
            f.call(&caller(1001, owner), CAPABILITIES, f.caps()),
            json!({"ok":true,"data":{"api_version":1,"scope":"checkpoints","store_id":f.notes_id,
                "checkpoint_store_id":f.cp_id,"can_manage_checkpoints":owner,"methods":[GET,SAVE]}})
        );
    }
    assert_eq!(f.owner(GET, f.get("a"))["error"]["code"], "not_found");
    Ok(())
}

/// All three checkpoint routes reject malformed notes generations before
/// attempting to open either store, even with no accessible state directory.
#[test]
fn malformed_notes_generations_are_rejected_before_storage() -> Result<()> {
    let mut f = Fixture::new()?;
    f.ws.db = f.ws.root.join("missing").join("index.sqlite");
    for bad in [
        json!(""),
        json!(format!("cp_{}", "a".repeat(32))),
        json!(format!("db_{}", "a".repeat(31))),
        json!(format!("db_{}", "a".repeat(33))),
        json!(format!("db_{}", "A".repeat(32))),
        json!(format!("db_{}", "g".repeat(32))),
        json!(format!("db_{}\n", "a".repeat(32))),
        json!(123),
        Value::Null,
    ] {
        for (method, mut args) in [
            (CAPABILITIES, f.caps()),
            (GET, f.get("a")),
            (SAVE, f.save(1, "a", 0)),
        ] {
            args["store_id"] = bad.clone();
            assert_eq!(
                f.owner(method, args)["error"]["code"],
                "invalid_arguments",
                "{method}: {bad}"
            );
        }
    }
    assert!(!f.ws.root.join("missing").exists());
    Ok(())
}

/// Public arguments and nested drafts are objects. JSON null cannot select an owner.
#[test]
fn malformed_inputs_are_refused_before_any_open() -> Result<()> {
    let f = Fixture::new()?;
    for (field, bad) in [
        ("execution", Value::Null),
        ("execution", json!("owner")),
        ("execution", json!("")),
        ("expect_revision", json!(-1)),
        ("expect_revision", json!(0.0)),
        ("expect_revision", json!(i64::MAX)),
        (
            "idempotency_key",
            json!("00000000-0000-3000-8000-000000000001"),
        ),
        ("task", json!("synthetic-value")),
        ("task", json!("a/b")),
        ("task", json!("a".repeat(81))),
        ("checkpoint_store_id", Value::Null),
        ("owner", json!(true)),
        ("draft", json!(["goal", "ag-assigned", "stage"])),
    ] {
        let mut args = f.save(1, "a", 0);
        args[field] = bad;
        assert_eq!(
            f.owner(SAVE, args)["error"]["code"],
            "invalid_arguments",
            "{field}"
        );
    }
    for (field, bad) in [
        ("task", json!("a")),
        ("goal", json!("x\ny")),
        ("stage", json!(" ")),
        ("runs", json!([["ag-assigned", false]])),
        ("runs", json!([{"id":"ag-x","other":true}])),
        ("runs", json!([{"id":"ag-x"},{"id":"ag-x"}])),
        ("experiments", json!(["note-01"])),
        ("remaining_checks", json!(vec!["x"; 9])),
        ("links", json!([["note", "note-1"]])),
        (
            "links",
            json!([{"kind":{"note":null},"reference":"note-1"}]),
        ),
        (
            "links",
            json!([{"kind":"note","reference":"note-1","extra":false}]),
        ),
    ] {
        let mut args = f.save(1, "a", 0);
        args["draft"][field] = bad;
        assert_eq!(
            f.owner(SAVE, args)["error"]["code"],
            "invalid_arguments",
            "{field}"
        );
    }
    let mut get = f.get("a");
    get["execution"] = Value::Null;
    assert_eq!(f.owner(GET, get)["error"]["code"], "invalid_arguments");
    assert_eq!(
        f.owner(GET, f.save(1, "a", 0))["error"]["code"],
        "invalid_arguments"
    );
    let mut extra = f.caps();
    extra["task"] = json!("a");
    assert_eq!(
        f.owner(CAPABILITIES, extra)["error"]["code"],
        "invalid_arguments"
    );
    assert!(!f.path().exists());
    Ok(())
}

/// GET and checkpoint discovery must never implicitly upgrade an old notes
/// store or create a rollback copy, even with owner authority.
#[test]
fn checkpoint_routes_do_not_upgrade_notes() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let path = notes::path_for(&f.ws.db);
    let db = Connection::open(&path)?;
    db.pragma_update(None, "user_version", 5)?;
    for (method, args) in [
        (GET, f.get("a")),
        (SAVE, f.save(1, "a", 0)),
        (CAPABILITIES, f.caps()),
    ] {
        assert_eq!(f.owner(method, args)["error"]["code"], "result_unavailable");
    }
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        5
    );
    assert!(!path.with_file_name("notes.sqlite.v5.bak").exists());
    Ok(())
}

/// A retained checkpoint file cannot silently follow a registration or lose
/// its generation. Discovery must preserve mismatched and damaged metadata.
#[test]
fn identity_is_bound_to_registration_and_never_implicitly_repaired() -> Result<()> {
    let mut f = Fixture::new()?;
    f.provision()?;
    let db = store::open(&f.ws, true)?.context("fixture writer")?;
    for sql in [
        "UPDATE checkpoint_v1_identity SET root='different-root'",
        "UPDATE checkpoint_v1_identity SET workspace='different-name'",
    ] {
        db.execute(sql, [])?;
        for (method, args) in [
            (GET, f.get("a")),
            (SAVE, f.save(1, "a", 0)),
            (CAPABILITIES, f.caps()),
        ] {
            assert_eq!(f.owner(method, args)["error"]["code"], "store_mismatch");
        }
        db.execute(
            "UPDATE checkpoint_v1_identity SET workspace=?1, root=?2",
            [f.ws.name.as_str(), f.ws.root.to_str().context("root")?],
        )?;
    }
    db.execute(
        "UPDATE checkpoint_v1_identity SET checkpoint_store_id='broken'",
        [],
    )?;
    assert_eq!(
        f.owner(CAPABILITIES, f.caps())["error"]["code"],
        "result_unavailable"
    );
    let id: String = db.query_row(
        "SELECT checkpoint_store_id FROM checkpoint_v1_identity",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(id, "broken");
    Ok(())
}
