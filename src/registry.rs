//! Explicit registrations for this binary's workspace plug-ins.

use agent_memory_core::language::LanguagePlugin;
use agent_memory_core::{
    embedding::{Embedder, Provider},
    redact::Redactor,
    source::SourcePlugin,
};
use anyhow::Result;

use crate::config::Workspace;

/// Explicit language plug-ins enabled in this build.
pub(crate) static LANGUAGES: &[&dyn LanguagePlugin] = &[
    #[cfg(feature = "lang-rust")]
    &agent_memory_lang_rust::Rust,
    #[cfg(feature = "lang-typescript")]
    &agent_memory_lang_typescript::Typescript,
    #[cfg(feature = "lang-python")]
    &agent_memory_lang_python::Python,
    #[cfg(feature = "lang-css")]
    &agent_memory_lang_css::Stylesheet,
    #[cfg(feature = "lang-html")]
    &agent_memory_lang_html::Html,
    #[cfg(feature = "lang-go")]
    &agent_memory_lang_go::Go,
];

/// Independent default-on contract detectors.
pub(crate) static PROTOCOLS: &[&dyn agent_memory_core::protocol::ProtocolPlugin] = &[
    #[cfg(feature = "proto-http")]
    &agent_memory_proto_http::Http,
    #[cfg(feature = "proto-rpc")]
    &agent_memory_proto_rpc::Rpc,
    #[cfg(feature = "proto-mcp")]
    &agent_memory_proto_mcp::Mcp,
    #[cfg(feature = "proto-sql")]
    &agent_memory_proto_sql::Sql,
    #[cfg(feature = "proto-config")]
    &agent_memory_proto_config::Config,
];

/// Register the source implementations compiled into this binary.
pub(crate) fn sources(_workspace: &Workspace) -> Result<Vec<Box<dyn SourcePlugin + '_>>> {
    let entries: [Option<Box<dyn SourcePlugin + '_>>; _] = [
        #[cfg(feature = "source-git")]
        Some(Box::new(git(_workspace))),
        #[cfg(feature = "source-run")]
        run(_workspace)?,
        #[cfg(feature = "source-pool")]
        (_workspace
            .pool
            .auto
            .unwrap_or(_workspace.run.enabled && _workspace.run.broker_socket.is_some())
            || !_workspace.pool.ids.is_empty())
        .then(|| {
            Box::new(agent_memory_source_pool::PoolSource {
                socket: _workspace.pool.endpoint(),
                peer_uid: _workspace.pool.peer_uid,
                pool_ids: &_workspace.pool.ids,
                auto: _workspace
                    .pool
                    .auto
                    .unwrap_or(_workspace.run.enabled && _workspace.run.broker_socket.is_some()),
                excluded_ids: &_workspace.pool.excluded_ids,
            }) as Box<dyn SourcePlugin>
        }),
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
        index: Some(&workspace.db),
        languages: LANGUAGES,
        branches: &workspace.branches,
    }
}

/// Register Agent Run only when the project enables it.
#[cfg(feature = "source-run")]
fn run(workspace: &Workspace) -> Result<Option<Box<dyn SourcePlugin + '_>>> {
    if !workspace.run.enabled {
        return Ok(None);
    }
    Ok(run_source(workspace, workspace.excluded_runs()?)?
        .map(|source| Box::new(source) as Box<dyn SourcePlugin>))
}

#[cfg(feature = "source-run")]
pub(crate) fn run_source(
    workspace: &Workspace,
    excluded: std::collections::BTreeSet<String>,
) -> Result<Option<agent_memory_source_run::RunSource<'_>>> {
    Ok(if workspace.run.enabled {
        Some(agent_memory_source_run::RunSource {
            home: &workspace.run.home,
            binary: &workspace.run.binary,
            broker_socket: workspace.run.broker_socket.as_deref(),
            workdirs: &workspace.run.workdirs,
            checkout_dirs: run_checkout_dirs(workspace)?,
            member_repos: &workspace.repos,
            excluded,
        })
    } else {
        None
    })
}

/// Checkout roots participating in Agent Run provenance, even for a competing workspace
/// whose own Run source is disabled.
#[cfg(feature = "source-run")]
pub(crate) fn run_checkout_dirs(workspace: &Workspace) -> Result<Vec<std::path::PathBuf>> {
    #[allow(unused_mut)]
    let mut checkout_dirs: Vec<_> = std::iter::once(workspace.root.clone())
        .chain(workspace.repos.iter().flat_map(|repo| {
            std::iter::once(repo.path.clone()).chain(repo.worktrees.iter().cloned())
        }))
        .collect();
    #[cfg(feature = "source-git")]
    if workspace.run.broker_socket.is_some() {
        for repo in &workspace.repos {
            checkout_dirs.extend(agent_memory_source_git::checkout_roots(&repo.path)?);
        }
    }
    Ok(checkout_dirs)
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

/// Import verified historical payloads without changing existing snapshot files or embeddings.
pub(crate) fn import_prototype(
    _workspace: &Workspace,
    _path: &std::path::Path,
    _redactor: &Redactor,
) -> Result<usize> {
    #[cfg(feature = "source-run")]
    {
        use agent_memory_core::{
            archive::{self, RecordSource, RecordState},
            graph,
            source::SourceBatch,
            store,
        };
        use rusqlite::OptionalExtension;
        let excluded = _workspace.excluded_runs()?;
        let records = agent_memory_source_run::prototype_records(_path, _redactor, &excluded)?;
        let mut conn = store::writable(&_workspace.db)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        archive::preserve_legacy(&tx)?;
        archive::exclude(&tx, RecordSource::Report, &excluded)?;
        let count = archive::import(&tx, &records, &excluded)?;
        store::remove_meta(&tx, "refresh_stamp")?;
        let mut available = Vec::new();
        let mut existing = tx.prepare_cached("SELECT id FROM chunks WHERE ref=?")?;
        for row in archive::all(&tx)?
            .into_iter()
            .filter(|row| row.record.state == RecordState::ImportedPrototype)
        {
            let found = existing
                .query_row([format!("{}#1", row.record.id)], |row| row.get::<_, i64>(0))
                .optional()?;
            if found.is_none() {
                available.push(row);
            }
        }
        drop(existing);
        let mut snapshot = SourceBatch {
            chunks: archive::report_chunks(&tx, &available)?,
            ..SourceBatch::default()
        };
        let bindings = graph::index(&tx, &mut snapshot, LANGUAGES, _redactor)?;
        store::insert(&tx, &snapshot.chunks, None)?;
        bindings.attach(&tx)?;
        store::mark_generation(&tx)?;
        tx.commit()?;
        Ok(count)
    }
    #[cfg(not(feature = "source-run"))]
    anyhow::bail!("this binary was built without the Agent Run source plug-in");
}
