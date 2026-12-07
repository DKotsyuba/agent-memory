//! Explicit registrations for this binary's workspace plug-ins.

#[cfg(feature = "source-git")]
use agent_memory_core::language::LanguagePlugin;
use agent_memory_core::{
    embedding::{Embedder, Provider},
    redact::Redactor,
    source::SourcePlugin,
};
use anyhow::Result;

use crate::config::Workspace;

#[cfg(feature = "source-git")]
static LANGUAGES: &[&dyn LanguagePlugin] = &[];

/// Register the source implementations compiled into this binary.
pub(crate) fn sources(_workspace: &Workspace) -> Result<Vec<Box<dyn SourcePlugin + '_>>> {
    let entries: [Option<Box<dyn SourcePlugin + '_>>; _] = [
        #[cfg(feature = "source-git")]
        Some(Box::new(git(_workspace))),
        #[cfg(feature = "source-run")]
        run(_workspace)?,
    ];
    Ok(entries.into_iter().flatten().collect())
}

/// Construct Git's workspace view for collection and full-file lookup.
#[cfg(feature = "source-git")]
fn git(workspace: &Workspace) -> agent_memory_source_git::GitSource<'_> {
    agent_memory_source_git::GitSource {
        repos: &workspace.repos,
        docs_roots: &workspace.docs_roots,
        classifier: &workspace.classifier,
        commit_days: workspace.commit_days,
        languages: LANGUAGES,
    }
}

/// Register Agent Run only when the project enables it.
#[cfg(feature = "source-run")]
fn run(workspace: &Workspace) -> Result<Option<Box<dyn SourcePlugin + '_>>> {
    Ok(if workspace.run.enabled {
        Some(Box::new(agent_memory_source_run::RunSource {
            home: &workspace.run.home,
            binary: &workspace.run.binary,
            workdirs: &workspace.run.workdirs,
            checkout_dirs: workspace
                .repos
                .iter()
                .flat_map(|repo| {
                    std::iter::once(repo.path.clone()).chain(repo.worktrees.iter().cloned())
                })
                .collect(),
            excluded: workspace.excluded_runs()?,
        }))
    } else {
        None
    })
}

/// Resolve a full source file through its registered Git reader.
pub(crate) fn show(
    _workspace: &Workspace,
    _reference: &str,
    _redactor: &Redactor,
) -> Result<String> {
    #[cfg(feature = "source-git")]
    {
        git(_workspace).show(
            &agent_memory_core::reference::FileRef::parse(_reference)?,
            _redactor,
        )
    }
    #[cfg(not(feature = "source-git"))]
    anyhow::bail!("this binary was built without the Git source plug-in");
}

/// Select the enabled embedding provider, with lexical fallback when it is unavailable.
pub(crate) fn embedder<'a>(
    _provider: &Provider,
    _redactor: &'a Redactor,
    bm25: bool,
) -> Option<Box<dyn Embedder + 'a>> {
    if bm25 {
        return None;
    }
    #[cfg(feature = "embed-openai")]
    match agent_memory_embed_openai::OpenAi::new(_provider.clone(), _redactor) {
        Ok(client) => client.map(|client| Box::new(client) as Box<dyn Embedder>),
        Err(error) => {
            eprintln!("using lexical search: {error:#}");
            None
        }
    }
    #[cfg(not(feature = "embed-openai"))]
    None
}
