//! Authenticated workspace routing for the dedicated v1 integration endpoint.

use std::{path::PathBuf, sync::Arc};

use agent_memory_core::{notes, store};
use agent_memory_mcp::{
    Backend, ExchangeError, Method, Page, Profile, Request, ResidentError, Selection, VERSION,
    has_space_selection, spaces_v1 as api,
};
use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Semaphore;

use super::{Peer, Resident, Served, call, config};

/// Start the stdio integration profile with a resident-only backend.
pub(super) async fn serve(settings: config::ResidentSettings, socket: PathBuf) -> Result<()> {
    let backend: Backend = Arc::new(move |request| {
        let socket = socket.clone();
        let settings = settings.clone();
        Box::pin(async move {
            match call(&settings, &socket, &request).await {
                Ok(page) => Ok(page),
                Err(ExchangeError::Absent) => Err(ResidentError::Unavailable.into()),
                Err(ExchangeError::Failed(error)) => Err(error),
            }
        })
    });
    agent_memory_mcp::serve_with_profile(backend, PathBuf::new(), Vec::new(), Profile::ApiV1, true)
        .await
}

/// Identify the new dispatch name without decoding its arguments. The method itself must
/// occur exactly once for both legacy and integration requests.
pub(super) fn is_request(frame: &[u8]) -> Result<bool> {
    #[derive(Deserialize)]
    struct Header {
        method: String,
    }
    let header: Header =
        serde_json::from_slice(frame).map_err(|_| anyhow!("invalid resident request"))?;
    Ok(header.method == "spaces_v1")
}

/// Detect an explicit space selector in the legacy envelope or its arguments before
/// the legacy deserializer can ignore it. This covers discovery and batch note calls.
pub(super) fn legacy_has_selection(frame: &[u8]) -> Result<bool> {
    let data: Value =
        serde_json::from_slice(frame).map_err(|_| anyhow!("invalid resident request"))?;
    Ok(has_space_selection(&data) || data.get("arguments").is_some_and(has_space_selection))
}

/// Parse the new socket envelope strictly. The outer selection carries no client-supplied
/// identity and the service requires the same explicitly named workspace inside the call.
fn decode(frame: &[u8]) -> Option<(u32, Selection, api::Call)> {
    let data = api::unique_json(frame).ok()?;
    if !data.as_object()?.keys().all(|key| {
        matches!(
            key.as_str(),
            "version" | "method" | "selection" | "cursor" | "client" | "arguments"
        )
    }) || !data
        .get("selection")?
        .as_object()?
        .keys()
        .all(|key| matches!(key.as_str(), "workspace" | "cwd"))
    {
        return None;
    }
    let request: Request = serde_json::from_value(data).ok()?;
    let Method::SpacesV1(call) = request.method else {
        return None;
    };
    (request.cursor.is_none()
        && request.selection.cwd.is_none()
        && call.workspace().is_some()
        && call.workspace() == request.selection.workspace.as_deref())
    .then_some((request.version, request.selection, call))
}

/// Resolve the exact served project and use the resident's note policy for every call,
/// including a replay. Owner access comes from the authenticated resident ingress.
pub(super) async fn dispatch(
    frame: &[u8],
    served: &Served,
    peer: Peer,
    is_owner: bool,
) -> Result<Page> {
    let Some((version, selection, call)) = decode(frame) else {
        return Ok(api::page(api::failure("invalid_arguments", false)));
    };
    if version != VERSION {
        return Ok(api::page(api::failure("unsupported_feature", false)));
    }
    let Ok(entry) = served.select(&selection) else {
        return Ok(api::page(api::failure("invalid_selection", false)));
    };
    answer(entry, peer.uid, is_owner, call).await
}

/// Invoke the storage adapter on a bounded blocking lane and wake projection after changes.
async fn answer(entry: Arc<Resident>, uid: u32, is_owner: bool, call: api::Call) -> Result<Page> {
    static LANES: Semaphore = Semaphore::const_new(4);
    let Ok(permit) = LANES.try_acquire() else {
        return Ok(api::page(api::failure("busy", true)));
    };
    let (page, changed) = tokio::task::spawn_blocking({
        let entry = Arc::clone(&entry);
        move || {
            let _permit = permit;
            execute(&entry, uid, is_owner, call)
        }
    })
    .await??;
    if changed {
        let _ = entry.project.try_send(());
    }
    Ok(page)
}

/// Apply the configured note policy and request validation before the writer may open or
/// migrate the store. Socket credentials supply the metered actor and owner access,
/// including permission to request or replay an explicitly verified publication.
fn execute(entry: &Resident, uid: u32, is_owner: bool, call: api::Call) -> Result<(Page, bool)> {
    let target = &entry.target;
    let workspace = &target.workspace;
    let policy = || config::notes_limits(workspace, target.service_config.as_deref());
    let refused = || (api::page(api::failure("forbidden", false)), false);
    if !policy()?.enabled || call.operation.manages_spaces() && !is_owner {
        return Ok(refused());
    }
    let method = call.operation.name();
    if let Err(failure) = notes::spaces_v1::validate_arguments(method, &call.arguments) {
        return Ok((api::page(serde_json::to_value(failure)?), false));
    }
    if !is_owner
        && call.operation == api::Operation::NotePublish
        && call.arguments.get("verified").and_then(Value::as_bool) == Some(true)
    {
        return Ok(refused());
    }
    let author = notes::Author {
        kind: "session".into(),
        uid,
        ..notes::Author::default()
    };
    let response = entry.notes.with_connection(
        workspace,
        || {
            let limits = policy()?;
            anyhow::ensure!(limits.enabled, ResidentError::Unauthorized);
            let (_, redactor) = target.context(false)?;
            Ok((redactor, limits))
        },
        |conn, redactor, limits| {
            let index = store::readable(&workspace.db).ok();
            let context = notes::write::Context {
                redactor,
                index: index.as_ref(),
                limits,
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            };
            Ok(notes::spaces_v1::execute_with_access(
                conn,
                &context,
                &author,
                is_owner,
                method,
                call.arguments,
            ))
        },
    );
    let response = match response {
        Ok(response) => response,
        Err(error)
            if matches!(
                error.downcast_ref::<ResidentError>(),
                Some(ResidentError::Unauthorized)
            ) =>
        {
            return Ok(refused());
        }
        // Errors before entering the core adapter cannot have committed a v1 mutation.
        Err(_) => return Ok((api::page(api::failure("unavailable", true)), false)),
    };
    let changed = response.changed();
    Ok((api::page(serde_json::to_value(response)?), changed))
}
