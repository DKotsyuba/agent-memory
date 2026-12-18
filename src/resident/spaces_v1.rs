//! Authenticated workspace routing for the dedicated v1 integration endpoint.

use std::{path::PathBuf, sync::Arc};

use agent_memory_core::{notes, store};
use agent_memory_mcp::{
    Backend, ExchangeError, Method, Page, Profile, Request, ResidentError, Selection, VERSION,
    has_space_selection, has_v1_checkpoint_fields, spaces_v1 as api,
};
use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Semaphore;

use super::{Ingress, Peer, Resident, Served, call, config, select};

/// Start the stdio integration profile with independent resident and archive routes.
pub(super) async fn serve(
    settings: config::ResidentSettings,
    socket: PathBuf,
    archive_config: Option<PathBuf>,
    archive_workspace: Option<String>,
) -> Result<()> {
    let backend = stdio_backend(settings, socket, archive_config, archive_workspace);
    agent_memory_mcp::serve_with_profile(backend, PathBuf::new(), Vec::new(), Profile::ApiV1, true)
        .await
}

/// Archive calls use the explicit client config and optional CLI workspace pin.
/// Notes and checkpoint calls use the resident independently.
fn stdio_backend(
    settings: config::ResidentSettings,
    socket: PathBuf,
    archive_config: Option<PathBuf>,
    archive_workspace: Option<String>,
) -> Backend {
    Arc::new(move |request| {
        let socket = socket.clone();
        let settings = settings.clone();
        let archive_config = archive_config.clone();
        let archive_workspace = archive_workspace.clone();
        Box::pin(async move {
            match request.method {
                Method::SpacesV1(call) if call.is_archive() => {
                    Ok(archive_read(archive_config, archive_workspace.as_deref(), call).await)
                }
                _ => match call(&settings, &socket, &request).await {
                    Ok(page) => Ok(page),
                    Err(ExchangeError::Absent) => Err(ResidentError::Unavailable.into()),
                    Err(ExchangeError::Failed(error)) => Err(error),
                },
            }
        })
    })
}

/// Check the CLI workspace pin before loading archive config or contacting the peer.
/// Authorized reads use a bounded blocking lane and receive no chat metadata.
async fn archive_read(config: Option<PathBuf>, workspace: Option<&str>, call: api::Call) -> Page {
    let Some(config) = config else {
        return api::page(api::failure("archive_disabled", false));
    };
    if workspace.is_some_and(|workspace| call.workspace() != Some(workspace)) {
        return api::page(api::failure("forbidden", false));
    }
    static LANES: Semaphore = Semaphore::const_new(4);
    let Ok(permit) = LANES.try_acquire() else {
        return api::page(api::failure("busy", true));
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::consolidation::service::read_v1(&config, call.operation.name(), call.arguments)
    })
    .await
    .unwrap_or_else(|_| api::page(api::failure("result_unavailable", false)))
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

/// Detect reserved v1 selectors in the legacy envelope or arguments before decoding.
pub(super) fn legacy_has_selection(frame: &[u8]) -> Result<bool> {
    let data: Value =
        serde_json::from_slice(frame).map_err(|_| anyhow!("invalid resident request"))?;
    let checkpoint = matches!(
        data.get("method").and_then(Value::as_str),
        Some("checkpoint_get" | "checkpoint_save" | "checkpoint_lifecycle")
    );
    let has_selection =
        |value: &Value| has_space_selection(value) || checkpoint && has_v1_checkpoint_fields(value);
    Ok(has_selection(&data) || data.get("arguments").is_some_and(has_selection))
}

/// Parse the new socket envelope strictly. The outer selection carries no client-supplied
/// identity and the service requires the same explicitly named workspace inside the call.
fn decode(frame: &[u8]) -> Option<(u32, Selection, api::Call)> {
    let data = api::unique_json(frame).ok()?;
    // Both the Call and its public arguments are named objects at the wire boundary.
    let arguments = data.get("arguments")?.as_object()?;
    arguments.get("arguments")?.as_object()?;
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

/// Resolve the exact served project and keep note-space and checkpoint authority separate.
pub(super) async fn dispatch(
    frame: &[u8],
    served: &Served,
    peer: Peer,
    access: &Ingress,
) -> Result<Page> {
    let Some((version, selection, mut call)) = decode(frame) else {
        return Ok(api::page(api::failure("invalid_arguments", false)));
    };
    if version != VERSION {
        return Ok(api::page(api::failure("unsupported_feature", false)));
    }
    if call.is_archive() {
        let code = if api::valid_archive_arguments(call.operation.name(), &call.arguments) {
            "unsupported_feature"
        } else {
            "invalid_arguments"
        };
        return Ok(api::page(api::failure(code, false)));
    }
    if call.is_checkpoint() {
        if !call.valid_checkpoint_arguments() {
            return Ok(api::page(api::failure("invalid_arguments", false)));
        }
        return checkpoint_answer(served, &selection, peer, access, call).await;
    }
    if call.operation == api::Operation::Capabilities
        && let Some(arguments) = call.arguments.as_object_mut()
        && let Some(scope) = arguments.remove("scope")
    {
        match scope.as_str() {
            Some("notes") => {}
            _ => return Ok(api::page(api::failure("invalid_arguments", false))),
        }
    }
    let Ok(entry) = served.select(&selection) else {
        return Ok(api::page(api::failure("invalid_selection", false)));
    };
    answer(entry, peer.uid, peer.uid == access.owner, call).await
}

/// Keep the selected workspace and membership candidates in one served snapshot.
/// Checkpoint requests use their own bounded lane and never open the notes writer.
async fn checkpoint_answer(
    served: &Served,
    selection: &Selection,
    peer: Peer,
    access: &Ingress,
    call: api::Call,
) -> Result<Page> {
    static LANES: Semaphore = Semaphore::const_new(4);
    let Ok(permit) = LANES.try_acquire() else {
        return Ok(api::page(api::failure("busy", true)));
    };
    let entries = served.snapshot();
    let Ok(selected) = select(&entries, selection, |entry| &entry.target) else {
        return Ok(api::page(api::failure("invalid_selection", false)));
    };
    let caller = crate::checkpoint::Caller::new(peer, access.owns_checkpoints(peer.uid));
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let target = &entries[selected].target;
        let workspace = &target.workspace;
        let unavailable = || api::page(api::failure("result_unavailable", false));
        let Ok(limits) = config::notes_limits(workspace, target.service_config.as_deref()) else {
            return unavailable();
        };
        if !limits.enabled {
            return api::page(api::failure("forbidden", false));
        }
        let Ok((_, redactor)) = target.context(false) else {
            return unavailable();
        };
        let workspaces: Vec<_> = entries
            .iter()
            .map(|entry| &entry.target.workspace)
            .collect();
        crate::checkpoint::v1::execute(
            workspace,
            &workspaces,
            &redactor,
            &caller,
            call.operation.name(),
            call.arguments,
        )
    })
    .await?)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt as _};

    /// Archive discovery distinguishes an absent flag from an unusable explicit client,
    /// independently of the notes socket.
    #[tokio::test]
    async fn spaces_v1_archive_without_notes_socket() -> Result<()> {
        let home = tempfile::tempdir()?;
        let socket = home.path().join("no-notes.sock");
        let request = || Request {
            version: VERSION,
            selection: Selection {
                workspace: Some("demo".into()),
                cwd: None,
            },
            cursor: None,
            client: None,
            method: Method::SpacesV1(api::Call {
                operation: api::Operation::Capabilities,
                arguments: json!({"workspace":"demo","scope":"archive"}),
            }),
        };
        let disabled = stdio_backend(
            config::ResidentSettings::default(),
            socket.clone(),
            None,
            None,
        );
        assert_eq!(
            disabled(request()).await?.data,
            Some(api::failure("archive_disabled", false))
        );
        let private_file = |path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        };
        let malformed = home.path().join("malformed-archive.toml");
        writeln!(private_file(&malformed)?, "[invalid")?;
        let offline = home.path().join("offline-archive.toml");
        let archive_socket = serde_json::to_string(&home.path().join("no-archive.sock"))?;
        let uid = rustix::process::geteuid().as_raw();
        writeln!(
            private_file(&offline)?,
            "workspace = \"demo\"\nsocket = {archive_socket}\nserver_uid = {uid}\ntoken = \"synthetic-archive-fixture-only-0000\""
        )?;
        let missing = home.path().join("missing-archive.toml");
        for path in [&missing, &malformed, &offline] {
            let broken = stdio_backend(
                config::ResidentSettings::default(),
                socket.clone(),
                Some(path.clone()),
                None,
            );
            assert_eq!(
                broken(request()).await?.data,
                Some(api::failure("result_unavailable", false)),
                "{}",
                path.display()
            );
        }
        for (workspace, error) in [("demo", "result_unavailable"), ("another", "forbidden")] {
            let pinned = stdio_backend(
                config::ResidentSettings::default(),
                socket.clone(),
                Some(offline.clone()),
                Some(workspace.into()),
            );
            assert_eq!(
                pinned(request()).await?.data,
                Some(api::failure(error, false))
            );
        }
        Ok(())
    }
}
