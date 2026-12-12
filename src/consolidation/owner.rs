//! Owner approval and the private RPC from the archive to the notes writer.

use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use agent_memory_core::{notes::NoteError, redact::Redactor};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Event, Scope,
    application::{self, ApprovedOperation, NotesResult, OwnerRequest, Preparation},
    cycle, transport, valid,
};

/// Outbound route to the resident's owner-only notes writer.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    socket: PathBuf,
    uid: u32,
    token: String,
}

impl Endpoint {
    /// Authenticate the local resident and retain the archive lease during dispatch.
    pub(super) fn call(
        &self,
        scope: &Scope,
        owner_uid: u32,
        lease: &File,
        request: &OwnerRequest,
    ) -> Result<Value> {
        ensure!(
            valid_path(&self.socket)
                && self.uid != 0
                && self.uid != rustix::process::geteuid().as_raw()
                && self.token.len() >= 32,
            "invalid protected notes writer endpoint"
        );
        let envelope = Envelope {
            scope: scope.clone(),
            owner_uid,
            token: self.token.as_str(),
            request,
        };
        transport::request_with_lease(
            &self.socket,
            self.uid,
            &serde_json::to_value(envelope)?,
            lease,
        )
    }
}

/// Root-managed resident configuration. The resident rereads grants on each RPC.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriterConfig {
    pub socket: PathBuf,
    pub socket_gid: u32,
    archives: Vec<Grant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    workspace: String,
    principal: String,
    uid: u32,
    root: PathBuf,
    token_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<Token, Request> {
    scope: Scope,
    owner_uid: u32,
    token: Token,
    request: Request,
}

impl WriterConfig {
    /// Load the socket and its exact per-archive grants from protected configuration.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let bytes = super::policy::read_trusted(path)?;
            let config: Self = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid protected notes writer configuration"))?;
            config.validate(rustix::process::geteuid().as_raw())?;
            Ok(config)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            anyhow::bail!("the consolidation notes writer requires Linux");
        }
    }

    fn validate(&self, resident_uid: u32) -> Result<()> {
        let redactor = Redactor::with_key(None)?;
        let mut scopes = std::collections::HashSet::new();
        let mut tokens = std::collections::HashSet::new();
        ensure!(
            valid_path(&self.socket)
                && self.socket_gid != u32::MAX
                && self.archives.iter().all(|grant| {
                    grant.uid != 0
                        && grant.uid != u32::MAX
                        && grant.uid != resident_uid
                        && valid_path(&grant.root)
                        && agent_memory_core::reference::valid_repo(&grant.workspace)
                        && valid(&redactor, &grant.principal)
                        && scopes.insert((&grant.workspace, &grant.principal))
                        && grant.token_sha256.len() == 64
                        && grant.token_sha256.bytes().all(is_lower_hex)
                        && tokens.insert(&grant.token_sha256)
                }),
            "invalid protected notes writer grants"
        );
        Ok(())
    }

    /// Check the kernel UID, scoped secret, and lease before reaching the notes store.
    pub(crate) fn dispatch(
        &self,
        uid: u32,
        value: Value,
        lease: File,
        run: impl FnOnce(&Scope, &Path, u32, &OwnerRequest) -> Result<Option<NotesResult>>,
    ) -> Result<Value> {
        let Envelope {
            scope,
            owner_uid,
            token,
            request,
        } = Envelope::<String, OwnerRequest>::deserialize(value)
            .map_err(|_| anyhow::anyhow!("invalid protected notes writer request"))?;
        let digest = format!("{:x}", Sha256::digest(token.as_bytes()));
        ensure!(
            token.len() >= 32 && owner_uid != uid && owner_uid != u32::MAX,
            "protected notes writer permission denied"
        );
        let grant = self
            .archives
            .iter()
            .find(|grant| {
                grant.uid == uid
                    && grant.workspace == scope.workspace
                    && grant.principal == scope.principal
                    && grant.token_sha256 == digest
            })
            .context("protected notes writer permission denied")?;
        let metadata = lease.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == uid
                && metadata.mode() & 0o7777 == 0o600
                && metadata.nlink() == 1,
            "invalid archive operation lease"
        );
        fs2::FileExt::try_lock_exclusive(&lease).context("invalid archive operation lease")?;
        let result = run(&scope, &grant.root, owner_uid, &request);
        drop(lease);
        match result {
            Ok(receipt) => Ok(json!({ "result": receipt })),
            Err(error) if error.downcast_ref::<NoteError>().is_some() => {
                Ok(json!({"error": error.downcast::<NoteError>()?}))
            }
            Err(error) => Err(error),
        }
    }
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

/// Execute a scoped owner operation while the archive holds its operation lease.
pub(super) fn execute(
    db: &mut Connection,
    scope: &Scope,
    visible: &[Event],
    op: &str,
    input: &Value,
    send: impl FnOnce(&OwnerRequest) -> Result<Value>,
) -> Result<Value> {
    let identity = |field: &str| {
        input[field]
            .as_str()
            .with_context(|| format!("missing consolidation {field}"))
    };
    let (proposal, request) = match op {
        "owner_apply" => {
            let cycle = identity("cycle")?;
            let operation = ApprovedOperation::deserialize(&input["operation"])
                .map_err(|_| anyhow::anyhow!("invalid approved operation"))?;
            let proposal = application::approved_proposal(cycle, &operation)?;
            cycle::exact(db, scope, visible, cycle)?;
            match application::prepare_approved(db, scope, cycle, &proposal, operation)? {
                Preparation::Dispatch(req) => (proposal, OwnerRequest::Apply(Box::new(req))),
                Preparation::Recorded(receipt) => {
                    return Ok(json!({ "proposal": proposal, "receipt": receipt }));
                }
            }
        }
        "owner_undo" => {
            let proposal = identity("proposal")?;
            match application::prepare_undo(db, scope, proposal)? {
                Preparation::Dispatch(req) => (proposal.to_owned(), OwnerRequest::Undo(req)),
                Preparation::Recorded(receipt) => {
                    return Ok(json!({ "proposal": proposal, "receipt": receipt }));
                }
            }
        }
        "owner_recover" => {
            let proposal = identity("proposal")?;
            let req = application::prepare_recovery(db, scope, proposal)?;
            (proposal.to_owned(), OwnerRequest::Recover(req))
        }
        _ => anyhow::bail!("unknown owner consolidation operation"),
    };
    let response = send(&request)?;
    if let Some(error) = response.get("error") {
        return Ok(json!({"proposal": proposal, "error": error}));
    }
    let result: Option<NotesResult> = serde_json::from_value(
        response
            .get("result")
            .cloned()
            .context("missing notes writer result")?,
    )?;
    if let Some(result) = result {
        ensure!(
            request.matches(&result),
            "notes writer returned the wrong receipt"
        );
        let receipt = application::record_result(db, scope, &result)?;
        return Ok(json!({"proposal": proposal, "receipt": receipt, "notes_committed": true}));
    }
    ensure!(
        op == "owner_recover",
        "notes writer returned no application receipt"
    );
    let receipt = application::receipt(db, scope, &proposal)?;
    Ok(json!({"proposal": proposal, "receipt": receipt, "notes_committed": false}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};

    #[test]
    fn writer_binds_each_shared_archive_uid_to_its_own_scope_and_token() -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let token = "a".repeat(32);
        let other_token = "b".repeat(32);
        let grant = |workspace: &str, secret: &str| {
            json!({
                "workspace":workspace, "principal":"reader", "uid":uid,
                "root":format!("/workspace/{workspace}"),
                "token_sha256":format!("{:x}", Sha256::digest(secret.as_bytes()))
            })
        };
        let settings: WriterConfig = serde_json::from_value(json!({
            "socket":"/sockets/writer.sock", "socket_gid":123,
            "archives":[grant("first",&token),grant("second",&other_token)]
        }))?;
        let path = tempfile::tempdir()?;
        let lease = || {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .mode(0o600)
                .read(true)
                .write(true)
                .open(path.path().join("archive.lock"))
        };
        let envelope = |workspace: &str, secret: &str| {
            let scope = json!({"workspace":workspace, "principal":"reader"});
            json!({
                "scope":scope, "owner_uid":uid ^ 1, "token":secret,
                "request":{"recover":{"key":{"scope":scope,"proposal":"proposal","fingerprint":"fixture"}}}
            })
        };
        let unexpected =
            |_: &Scope, _: &Path, _: u32, _: &OwnerRequest| panic!("unauthorized notes dispatch");
        assert!(
            settings
                .dispatch(uid, envelope("second", &token), lease()?, unexpected)
                .is_err()
        );
        assert!(
            settings
                .dispatch(uid ^ 1, envelope("first", &token), lease()?, unexpected)
                .is_err()
        );
        let reply = settings.dispatch(
            uid,
            envelope("first", &token),
            lease()?,
            |scope, root, owner, _| {
                assert_eq!(scope.workspace, "first");
                assert_eq!(root, Path::new("/workspace/first"));
                assert_eq!(owner, uid ^ 1);
                Ok(None)
            },
        )?;
        assert_eq!(reply, json!({"result":null}));
        Ok(())
    }
}
