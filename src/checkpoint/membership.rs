//! Checkpoint Run provenance across the resident's complete workspace registration view.

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::config::Workspace;
use agent_memory_source_run::checkpoint_path;
use anyhow::Result;

pub(super) struct Membership<'a> {
    claims: Vec<Claim<'a>>,
}

struct Claim<'a> {
    workspace: &'a Workspace,
    roots: Vec<(PathBuf, PathBuf)>,
}

/// Family workspaces generate paths like project/../worktrees/repo. Resolve
/// through the final parent on disk before preserving a missing historical tail.
/// Run-supplied execution paths still go through strict checkpoint_path directly.
fn configured_root(path: &Path) -> io::Result<PathBuf> {
    let Some(prefix) = path.ancestors().find(|p| {
        matches!(
            p.components().next_back(),
            Some(std::path::Component::ParentDir)
        )
    }) else {
        return checkpoint_path(path);
    };
    if !path.is_absolute() {
        return Err(io::Error::other("expected an absolute configured path"));
    }
    let base = prefix.canonicalize()?;
    let tail = path.strip_prefix(prefix).map_err(io::Error::other)?;
    checkpoint_path(&base.join(tail))
}

impl<'a> Membership<'a> {
    pub(super) fn open(workspaces: &[&'a Workspace]) -> Result<Self> {
        let claims = workspaces
            .iter()
            .map(|&workspace| {
                let roots = crate::registry::run_checkout_dirs(workspace)?
                    .into_iter()
                    .chain(workspace.run.workdirs.iter().cloned())
                    .map(|root| {
                        let canonical = configured_root(&root)?;
                        Ok((root, canonical))
                    })
                    .collect::<io::Result<_>>()?;
                Ok(Claim { workspace, roots })
            })
            .collect::<Result<_>>()?;
        Ok(Self { claims })
    }

    /// The workdir must belong only to the selected workspace. A nested root or a
    /// configured Run workdir that points into another workspace makes it ambiguous.
    pub(super) fn owns(&self, selected: &Workspace, recorded: &Path, canonical: &Path) -> bool {
        let mut matching = self.claims.iter().filter(|claim| {
            claim.roots.iter().any(|(root, resolved)| {
                [recorded, canonical]
                    .iter()
                    .any(|path| path.starts_with(root) || path.starts_with(resolved))
            }) || claim.workspace.selection_depth(canonical).is_some()
        });
        matching
            .next()
            .is_some_and(|claim| std::ptr::eq(claim.workspace, selected))
            && matching.next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{InitOptions, discover, init};

    fn workspace(path: &Path, name: &str) -> Result<Workspace> {
        init(
            Some(path),
            None,
            InitOptions {
                name: Some(name),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        discover(Some(path), None, Some(name))
    }

    #[test]
    fn configured_family_parent_is_distinct_from_an_execution_claim() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let project_root = root.join("family");
        std::fs::create_dir(&project_root)?;
        let mut project = workspace(&project_root, "family")?;
        let configured = project_root.join("../worktrees/member");
        let actual = root.join("worktrees/member");
        project.run.workdirs.push(configured.clone());
        assert_eq!(configured_root(&configured)?, actual);
        assert!(checkpoint_path(&configured).is_err());
        assert!(configured_root(&project_root.join("missing/../foreign")).is_err());
        assert!(Membership::open(&[&project])?.owns(&project, &actual, &actual));
        Ok(())
    }

    #[test]
    fn only_a_single_workspace_may_claim_a_workdir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let parent_root = root.join("parent");
        let nested_root = parent_root.join("nested");
        let peer_root = root.join("peer");
        let external = root.join("shared-run-workdir");
        std::fs::create_dir_all(&nested_root)?;
        std::fs::create_dir_all(&peer_root)?;
        std::fs::create_dir_all(&external)?;

        let mut parent = workspace(&parent_root, "parent")?;
        let nested = workspace(&nested_root, "nested")?;
        let mut peer = workspace(&peer_root, "peer")?;
        parent.run.workdirs.push(external.clone());
        peer.run.workdirs.push(external.clone());
        // A disabled Run source still competes for workspace ownership.
        assert!(!peer.run.enabled);
        let all = Membership::open(&[&parent, &nested, &peer])?;

        assert!(all.owns(&parent, &parent_root, &parent_root));
        assert!(all.owns(&peer, &peer_root, &peer_root));
        assert!(!all.owns(&parent, &nested_root, &nested_root));
        assert!(!all.owns(&nested, &nested_root, &nested_root));
        assert!(!all.owns(&parent, &external, &external));
        assert!(!all.owns(&peer, &external, &external));
        assert!(!all.owns(&parent, &root, &root));
        assert!(!all.owns(&parent, &peer_root, &parent_root));
        assert!(!Membership::open(&[&peer])?.owns(&parent, &parent_root, &parent_root));
        Ok(())
    }

    #[test]
    fn unresolved_alias_invalidates_membership_and_missing_paths_keep_their_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut project = workspace(&root, "project")?;
        let missing = root.join("removed").join("checkout");
        assert_eq!(checkpoint_path(&missing)?, missing);

        let dangling = root.join("dangling");
        std::os::unix::fs::symlink(root.join("absent"), &dangling)?;
        project.run.workdirs.push(dangling);
        assert!(Membership::open(&[&project]).is_err());
        Ok(())
    }
}
