//! Structured archive reads use a dedicated operation and never enter writer
//! recovery, staging cleanup, semantic indexing or legacy text dispatch.

use super::*;
use agent_memory_mcp::{Page, spaces_v1 as api};

#[cfg(test)]
mod tests;

const UNAVAILABLE: &str = "result_unavailable";
const INVALID: &str = "invalid_arguments";
const DENIED: &str = "forbidden";
const BUSY: &str = "busy";
const DISCOVER: &str = "memory_v1_capabilities";

type Reply = Result<Value, &'static str>;

/// Keep failures independent of request content, tokens and diagnostics.
fn failure(code: &str) -> Value {
    api::failure(code, code == BUSY)
}

/// Submit exactly one request to the explicitly configured, authenticated peer.
/// A legacy failure or text response cannot be interpreted as an empty page.
pub(crate) fn read_v1(config: &Path, method: &str, arguments: Value) -> Page {
    api::page(request(config, method, &arguments).unwrap_or_else(failure))
}

/// Validate both sides of the private socket exchange before exposing any data.
fn request(config: &Path, method: &str, args: &Value) -> Reply {
    if !api::valid_archive_arguments(method, args) {
        return Err(INVALID);
    }
    let client: Client = settings(config).map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            "archive_disabled"
        } else {
            UNAVAILABLE
        }
    })?;
    if args["workspace"] != client.workspace {
        return Err(DENIED);
    }
    let reply = client
        .send(json!({"op":"read_v1","tool":method,"args":args}))
        .map_err(|_| UNAVAILABLE)?;
    checked_reply(method, args, reply)
}

/// Pass through only a v1 success or a recognized public failure.
fn checked_reply(method: &str, args: &Value, reply: Value) -> Reply {
    api::valid_archive_response(method, args, &reply)
        .then_some(reply)
        .ok_or(UNAVAILABLE)
}

/// Handle one authenticated socket peer. Production always supplies the trusted
/// policy loader. Policy denials use the same outer success frame as page data.
pub(super) fn handle(
    cfg: &Settings,
    state: &ArchiveState,
    uid: u32,
    envelope: &Value,
    load_policy: impl FnOnce(&Path) -> Result<Vec<u8>>,
) -> Value {
    match dispatch_read(cfg, state, uid, envelope, load_policy) {
        Ok(data) => json!({"ok":true,"data":data}),
        Err(code) => failure(code),
    }
}

/// Hold the existing archive mutex and a shared cross-process lease throughout
/// authorization and the SQLite snapshot. Only the writer may clear a fence.
fn dispatch_read(
    cfg: &Settings,
    state: &ArchiveState,
    uid: u32,
    envelope: &Value,
    load_policy: impl FnOnce(&Path) -> Result<Vec<u8>>,
) -> Reply {
    let request = &envelope["request"];
    let method = request["tool"].as_str().ok_or(INVALID)?;
    let args = &request["args"];
    if envelope.as_object().is_none_or(|fields| fields.len() != 3)
        || request.as_object().is_none_or(|fields| fields.len() != 3)
        || request["op"] != "read_v1"
        || !api::valid_archive_arguments(method, args)
    {
        return Err(INVALID);
    }
    let digest = capability_digest(&cfg.scope, envelope).map_err(|_| DENIED)?;
    if !startup_granted(cfg, uid, &digest, "read_v1") || args["workspace"] != cfg.scope.workspace {
        return Err(DENIED);
    }
    let state = state.lock().map_err(|_| UNAVAILABLE)?;
    let (db, ledger) = &*state;
    let _lease = operation_lease(cfg, true).map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        {
            BUSY
        } else {
            UNAVAILABLE
        }
    })?;
    let bytes = load_policy(&cfg.policy).map_err(|_| DENIED)?;
    let scope = &cfg.scope;
    let access = policy::read_access(&bytes, scope, cfg.archive_uid, uid, &digest, request)
        .map_err(|_| DENIED)?;
    if ledger.as_ref().is_some_and(|state| state.reconcile_pending) {
        return Err(BUSY);
    }
    let tx = db.unchecked_transaction().map_err(|_| UNAVAILABLE)?;
    if ledger.is_none() && ledger_bound(&tx).map_err(|_| UNAVAILABLE)? {
        return Err(BUSY);
    }
    archive_v1::check(&tx)?;
    let data = revocation::with_visibility(&bytes, scope, |mut visibility| {
        if method == DISCOVER {
            return Ok(Ok(capabilities(scope, access.owner_wide)));
        }
        let mut proofs = tx.prepare_cached(
            "SELECT proof FROM consolidation_evidence WHERE workspace=?1 AND principal=?2 AND id=?3",
        )?;
        Ok(archive_v1::read(&tx, scope, uid, method, args, &access.binding, |event| {
            if args.get("session").is_some_and(|session| session != event.session.as_str()) {
                return Ok(false);
            }
            row_visible(scope, &mut visibility, &mut proofs, event)
        }))
    }).map_err(|_| UNAVAILABLE)??;
    tx.commit().map_err(|_| UNAVAILABLE)?;
    Ok(data)
}

/// Report supported sources without enumerating records or revealing a pinned session.
fn capabilities(scope: &Scope, owner_wide: bool) -> Value {
    let mut methods = Vec::new();
    if owner_wide {
        methods.push("memory_v1_sessions");
    }
    methods.extend([
        "memory_v1_transcript",
        "memory_v1_recall",
        "memory_v1_restore",
    ]);
    json!({
        "api_version":1,"scope":"archive","workspace":scope.workspace,"methods":methods,
        "sources":archive_v1::sources(),
        "limits":{"max_items":50,"max_query_bytes":512,"cursor_ttl_seconds":3600,"max_page_bytes":98304}
    })
}
