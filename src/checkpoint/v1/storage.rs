//! Additive tables in the private AMCP rollback-journal file. Legacy
//! reassignment and hook capture never read or write these heads.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use super::{Actor, FINGERPRINT_VERSION, Failure, Save, Scope, Selector, checkpoint_id};

/// A generation belongs to exactly one registered workspace and root. Each
/// task retains the notes generation against which its references were saved.
const SCHEMA: &str = "
    CREATE TABLE checkpoint_v1_identity(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        workspace TEXT NOT NULL, root TEXT NOT NULL, checkpoint_store_id TEXT NOT NULL
    );
    CREATE TABLE checkpoint_v1_heads(
        task TEXT PRIMARY KEY, store_id TEXT NOT NULL,
        revision INTEGER NOT NULL CHECK(revision>0), assignee TEXT NOT NULL,
        draft TEXT NOT NULL CHECK(length(CAST(draft AS BLOB))<=16384)
    ) WITHOUT ROWID;
    CREATE TABLE checkpoint_v1_receipts(
        request_key TEXT PRIMARY KEY, uid INTEGER NOT NULL, execution TEXT,
        fingerprint_version INTEGER NOT NULL, fingerprint BLOB NOT NULL,
        task TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision>0)
    ) WITHOUT ROWID;";

/// Only owner discovery may initialize all three tables together. Never
/// replace an identity or reinitialize a partially lost receipt store.
pub(super) fn generation(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    provision: bool,
) -> Result<Option<String>, Failure> {
    let mode: String = tx.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if mode != "delete" {
        return Err(Failure::Unavailable);
    }
    let tables: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
        ('checkpoint_v1_identity','checkpoint_v1_heads','checkpoint_v1_receipts')",
        [],
        |r| r.get(0),
    )?;
    match tables {
        0 if provision => {
            tx.execute_batch(SCHEMA)?;
            tx.execute(
                "INSERT INTO checkpoint_v1_identity VALUES(1,?1,?2,'cp_'||lower(hex(randomblob(16))))",
                [scope.workspace,scope.root],
            )?;
        }
        0 => return Ok(None),
        3 => {}
        _ => return Err(Failure::Unavailable),
    }
    let identity: Option<(String, String, String)> = tx.query_row(
        "SELECT workspace,root,checkpoint_store_id FROM checkpoint_v1_identity WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((workspace, root, id)) = identity else {
        return Ok(None);
    };
    if workspace != scope.workspace || root != scope.root {
        return Err(Failure::Store);
    }
    if !checkpoint_id(&id) {
        return Err(Failure::Unavailable);
    }
    Ok(Some(id))
}

/// Read assignment independently of the untrusted incoming draft. Authored
/// content is decoded only after permission and generation checks.
pub(super) struct Head {
    pub(super) store_id: String,
    pub(super) revision: i64,
    pub(super) assignee: String,
    pub(super) draft: String,
}

/// Look up the current head inside the caller's checkpoint transaction.
pub(super) fn head(conn: &Connection, task: &str) -> Result<Option<Head>, Failure> {
    Ok(conn
        .query_row(
            "SELECT store_id,revision,assignee,draft FROM checkpoint_v1_heads WHERE task=?",
            [task],
            |r| {
                Ok(Head {
                    store_id: r.get(0)?,
                    revision: r.get(1)?,
                    assignee: r.get(2)?,
                    draft: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Store only the committed locator and authenticated identity. A null execution
/// records owner authority separately from verified worker authority at the same UID.
struct Receipt {
    uid: u32,
    execution: Option<String>,
    version: i64,
    fingerprint: Vec<u8>,
    task: String,
    revision: i64,
}

/// Preserve cross-task, cross-principal uniqueness and classify replays before
/// the caller checks the current revision. Never expose a different actor's result.
fn replay(
    tx: &Transaction<'_>,
    intent: &Save,
    uid: u32,
    execution: Option<&str>,
) -> Result<Option<Receipt>, Failure> {
    let prior = tx
        .query_row(
            "SELECT uid,execution,fingerprint_version,fingerprint,task,revision
         FROM checkpoint_v1_receipts WHERE request_key=?",
            [&intent.key],
            |r| {
                Ok(Receipt {
                    uid: r.get(0)?,
                    execution: r.get(1)?,
                    version: r.get(2)?,
                    fingerprint: r.get(3)?,
                    task: r.get(4)?,
                    revision: r.get(5)?,
                })
            },
        )
        .optional()?;
    if let Some(record) = &prior {
        if record.uid != uid
            || record.execution.as_deref() != execution
            || record.version != FINGERPRINT_VERSION
        {
            return Err(Failure::Unavailable);
        }
        if record.fingerprint != intent.fingerprint {
            return Err(Failure::Key);
        }
    }
    Ok(prior)
}

/// Apply a verified intent while holding BEGIN IMMEDIATE. The execution assignment
/// is immutable. Both the conditional head change and receipt must commit together.
pub(super) fn save(
    tx: &Transaction<'_>,
    selector: &Selector,
    intent: &Save,
    uid: u32,
    actor: &Actor,
    prior: Option<&Head>,
) -> Result<Value, Failure> {
    let execution = match actor {
        Actor::Owner => None,
        Actor::Worker(id) if prior.is_some() && id == &intent.assignee => Some(id.as_str()),
        Actor::Worker(_) => return Err(Failure::Forbidden),
    };
    if prior.is_some_and(|h| h.assignee != intent.assignee) {
        return Err(Failure::Forbidden);
    }
    let task = &selector.task;
    if let Some(receipt) = replay(tx, intent, uid, execution)? {
        if receipt.task != *task
            || receipt.revision != intent.expected + 1
            || prior.is_none_or(|h| h.revision < receipt.revision)
        {
            return Err(Failure::Unavailable);
        }
        return Ok(
            json!({"ok":true,"data":{"task":task,"revision":receipt.revision},"replayed":true}),
        );
    }
    let current = prior.map_or(0, |h| h.revision);
    if current != intent.expected {
        return Err(if current == 0 {
            Failure::Missing
        } else {
            Failure::Revision(current)
        });
    }
    let revision = current + 1;
    let changed = if current == 0 {
        tx.execute(
            "INSERT INTO checkpoint_v1_heads(task,store_id,revision,assignee,draft)
             VALUES(?1,?2,1,?3,?4) ON CONFLICT(task) DO NOTHING",
            params![task, selector.store_id, intent.assignee, intent.draft],
        )?
    } else {
        tx.execute(
            "UPDATE checkpoint_v1_heads SET revision=revision+1,draft=?4
             WHERE task=?1 AND store_id=?2 AND assignee=?3 AND revision=?5",
            params![
                task,
                selector.store_id,
                intent.assignee,
                intent.draft,
                current
            ],
        )?
    };
    if changed != 1 {
        return Err(Failure::Unavailable);
    }
    let inserted = tx.execute(
        "INSERT INTO checkpoint_v1_receipts(request_key,uid,execution,fingerprint_version,fingerprint,task,revision)
         VALUES(?,?,?,?,?,?,?)",
        params![intent.key,uid,execution,FINGERPRINT_VERSION,intent.fingerprint.as_slice(),task,revision],
    )?;
    if inserted != 1 {
        return Err(Failure::Unavailable);
    }
    Ok(json!({"ok":true,"data":{"task":task,"revision":revision},"replayed":false}))
}
