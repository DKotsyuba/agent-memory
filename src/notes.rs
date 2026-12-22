//! Agent notes in the binary: MCP note methods, author attribution with optional Agent Run
//! verification, and the `notes` CLI. The store, validation, journal and projection live in
//! `agent_memory_core::notes`.

#[cfg(target_os = "linux")]
pub(crate) mod launch;
pub(crate) mod write_cli;

use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use agent_memory_core::{
    notes::{
        self, Author, Limits, NoteError, batch, brief,
        curate::{self, Review, Triage},
        dependencies, experiment,
        read::{self, ListQuery},
        vacuum::{self, Action},
        write::{self, Change, Context, Draft, LinkInput, UndoTarget},
    },
    redact::Redactor,
    store,
};
use agent_memory_mcp::{
    AuthorHint, BriefArgs, MAX_DOCUMENT_FRAME, Method, NoteAddArgs, NoteLink, NoteListArgs,
    NoteUpdateArgs, NoteVacuumArgs, Page, ReviewDigestArgs,
};
use anyhow::{Context as _, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::Mutex;

use crate::{
    config::Workspace,
    consolidation::{
        Scope,
        application::{self, ApplyRequest, NotesResult, OwnerRequest, RecoveryRequest},
        daily::Completion,
    },
};

/// Author session of assisted consolidation promotions.
const CONSOLIDATION_SESSION: &str = "conversation-consolidation";

/// Everything a note method needs besides the request.
pub(crate) struct Inputs<'a> {
    pub workspace: &'a Workspace,
    pub redactor: &'a Redactor,
    pub limits: &'a Limits,
    /// Kernel peer UID of the caller.
    pub uid: u32,
    /// The service owner's UID; the owner is exempt from quotas.
    pub owner: u32,
    /// Agent Run state directory when the workspace's Run source is enabled.
    pub run_home: Option<&'a Path>,
    /// Only the in-process scheduler can open and bind its own batches.
    pub scheduler: bool,
    /// Kernel process identity captured before queuing a vacuum mutation.
    #[cfg(target_os = "linux")]
    pub peer: Option<launch::Process>,
}

/// The resident's single writer of one workspace's notes store. The mutex serializes
/// operations and reuses the connection to avoid a WAL checkpoint on every close.
#[derive(Default)]
pub(crate) struct Writer(Mutex<Option<Connection>>);

impl Writer {
    /// Run one note write with the filter and current limits supplied by `setup`.
    /// A storage failure closes the connection so the next write reopens it.
    pub(crate) fn write(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        method: Method,
        caller: Caller<'_>,
    ) -> Result<Page> {
        self.with_connection(workspace, setup, |conn, redactor, limits| {
            let inputs = Inputs {
                workspace,
                redactor,
                limits,
                uid: caller.uid,
                owner: caller.owner,
                run_home: caller.run_home,
                scheduler: caller.scheduler,
                #[cfg(target_os = "linux")]
                peer: caller.peer,
            };
            execute(method, None, &inputs, Some(conn))
        })
    }

    /// Apply one archive-reserved assisted promotion under this writer. The request
    /// must equal a draft of `completion`, which the scheduler derived from the
    /// Run-sealed summary; it adds at most one unverified note using the current limits
    /// from `setup`. `scope` is bound from the scheduler capability.
    pub(crate) fn apply_promotion(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        caller: Caller<'_>,
        scope: &Scope,
        request: &ApplyRequest,
        completion: &Completion,
    ) -> Result<NotesResult> {
        self.with_connection(workspace, setup, |conn, redactor, limits| {
            let inputs = Inputs {
                workspace,
                redactor,
                limits,
                uid: caller.uid,
                owner: caller.owner,
                run_home: caller.run_home,
                scheduler: caller.scheduler,
                #[cfg(target_os = "linux")]
                peer: caller.peer,
            };
            let hint = AuthorHint {
                session_id: Some(CONSOLIDATION_SESSION.into()),
                ..AuthorHint::default()
            };
            let author = author(Some(&hint), &inputs);
            let index = store::readable(&workspace.db).ok();
            let ctx = Context {
                redactor: inputs.redactor,
                index: index.as_ref(),
                limits: inputs.limits,
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            };
            application::apply_promotion(
                conn,
                scope,
                &ctx,
                &author,
                request,
                &completion.cycle,
                &completion.candidates,
            )
        })
    }

    /// Read the committed notes receipt of an archive reservation under this writer,
    /// without writing. `None` means the notes store never committed it.
    pub(crate) fn recover_promotion(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        scope: &Scope,
        request: &RecoveryRequest,
    ) -> Result<Option<NotesResult>> {
        self.with_connection(workspace, setup, |conn, redactor, limits| {
            let ctx = Context {
                redactor,
                index: None,
                limits,
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            };
            application::recover_notes(conn, scope, &ctx, request)
        })
    }

    /// Execute a protected consolidation operation for the authenticated owner UID.
    pub(crate) fn owner_consolidation(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        scope: &Scope,
        owner_uid: u32,
        request: &OwnerRequest,
    ) -> Result<Option<NotesResult>> {
        self.with_connection(workspace, setup, |conn, redactor, limits| {
            let author = Author {
                kind: "owner".into(),
                uid: owner_uid,
                exempt: true,
                ..Author::default()
            };
            let index = store::readable(&workspace.db).ok();
            let ctx = Context {
                redactor,
                index: index.as_ref(),
                limits,
                now: notes::now_ms(),
                workspace: &workspace.name,
                batch: None,
            };
            request.execute(conn, scope, &ctx, &author)
        })
    }

    /// Reconcile research provenance at the daily maintenance boundary.
    pub(crate) fn reconcile_dependencies(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
    ) -> Result<()> {
        if !notes::path_for(&workspace.db).try_exists()? {
            return Ok(());
        }
        self.with_connection(workspace, setup, |conn, _, limits| {
            if limits.enabled {
                let tx = write::begin(conn)?;
                dependencies::reconcile(&tx, &workspace.name)?;
                tx.commit()?;
            }
            Ok(())
        })
    }

    /// Resolve settings under the writer lock for every operation, then run `body` on
    /// the reusable connection. A failure from `body` closes the connection.
    pub(crate) fn with_connection<T>(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        body: impl FnOnce(&mut Connection, &Redactor, &Limits) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("note writer poisoned"))?;
        let (redactor, limits) = setup()?;
        if guard.is_none() {
            *guard = Some(notes::open_writable(&notes::path_for(&workspace.db))?);
        }
        let conn = guard.as_mut().context("note writer unavailable")?;
        let result = body(conn, &redactor, &limits);
        if result.is_err() {
            *guard = None;
        }
        result
    }
}

/// The peer of one note write.
#[derive(Clone, Copy)]
pub(crate) struct Caller<'a> {
    /// Kernel peer UID.
    pub uid: u32,
    /// The service owner's UID.
    pub owner: u32,
    /// Agent Run state directory when the workspace's Run source is enabled.
    pub run_home: Option<&'a Path>,
    /// Only the in-process scheduler can open and bind its own batches.
    pub scheduler: bool,
    /// Kernel process identity captured before queuing a vacuum mutation.
    #[cfg(target_os = "linux")]
    pub peer: Option<launch::Process>,
}

/// Answer one note method. Validation, quota and conflict failures are returned as a page
/// whose `data.error` holds the structured error, so MCP clients see the field and reason.
/// Writes use `conn` when given, else open the store for this call.
pub(crate) fn execute(
    method: Method,
    cursor: Option<&str>,
    inputs: &Inputs<'_>,
    conn: Option<&mut Connection>,
) -> Result<Page> {
    let hint = repository_hint(inputs.workspace, &method).map(|hint| inputs.redactor.text(&hint));
    match run(method, cursor, inputs, conn) {
        // A path glob or `repo` naming no member is stored, so say that it matches nothing.
        Ok(mut page) => {
            let refused = page
                .data
                .as_ref()
                .is_some_and(|data| data.get("error").is_some());
            if let Some(hint) = hint.filter(|_| !refused) {
                page.text.push_str(&format!("Warning: {hint}\n"));
            }
            Ok(page)
        }
        Err(error) => match error.downcast::<NoteError>() {
            Ok(mut note) => {
                if let Some(hint) = hint.filter(|_| note.field.as_deref() == Some("links")) {
                    note.reason = format!("{}. {hint}", note.reason);
                }
                Ok(Page {
                    text: format!("{note}\n"),
                    cursor: None,
                    data: Some(json!({ "error": note })),
                })
            }
            Err(error) => Err(error),
        },
    }
}

/// The hint for a write naming a repository the workspace does not have, in a link target
/// (`repo@…` or `repo:<glob>`) or as `repo`.
fn repository_hint(workspace: &Workspace, method: &Method) -> Option<String> {
    let mut links: Vec<&NoteLink> = Vec::new();
    let mut repo = None;
    let added = |args: &'_ NoteUpdateArgs| {
        args.links
            .iter()
            .chain(&args.add_links)
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut owned = Vec::new();
    match method {
        Method::NoteAdd(args) => {
            links.extend(args.links.iter().flatten());
            repo = args.repo.as_deref();
        }
        Method::NoteSupersede(args) => {
            links.extend(args.note.links.iter().flatten());
            repo = args.note.repo.as_deref();
        }
        Method::NoteUpdate(args) => owned = added(args),
        Method::NoteAddBatch(args) => {
            for item in &args.items {
                links.extend(item.note.links.iter().flatten());
            }
        }
        Method::NoteUpdateBatch(args) => {
            owned = args
                .items
                .iter()
                .flat_map(|item| added(&item.note))
                .collect();
        }
        _ => return None,
    }
    links.extend(&owned);
    links
        .into_iter()
        .find_map(|link| {
            let target = link.target.trim();
            if target.contains('@') {
                return workspace.unknown_ref_repo([target]);
            }
            let (name, _) = target.split_once(':')?;
            (name != "symbol" && name != "mem" && agent_memory_core::reference::valid_repo(name))
                .then(|| workspace.unknown_repo(name))?
        })
        .or_else(|| repo.and_then(|name| workspace.unknown_repo(name)))
}

fn run(
    method: Method,
    cursor: Option<&str>,
    inputs: &Inputs<'_>,
    conn: Option<&mut Connection>,
) -> Result<Page> {
    if let Method::NoteList(args) = method {
        return list_method(args, cursor, inputs.workspace);
    }
    if matches!(
        method,
        Method::DocumentList(_) | Method::DocumentGet(_) | Method::DocumentRevision(_)
    ) {
        return document_method(method, cursor, inputs.workspace);
    }
    if !inputs.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    let path = notes::path_for(&inputs.workspace.db);
    let index = store::readable(&inputs.workspace.db).ok();
    let now = notes::now_ms();
    let mut opened = None;
    let conn = match conn {
        Some(conn) => conn,
        None => opened.insert(notes::open_writable(&path)?),
    };
    let tx = write::begin(conn)?;
    let dry_run = match &method {
        Method::NoteAddBatch(args) => args.dry_run,
        Method::NoteUpdateBatch(args) => args.dry_run,
        _ => false,
    };
    let page = match method {
        Method::NoteVacuum(args) => vacuum_method(&tx, &args, inputs, now)?,
        Method::ReviewDigest(args) => digest_method(&tx, &args, inputs, now)?,
        method => {
            let hint = hint_of(&method).cloned().unwrap_or_default();
            let mut author = author(Some(&hint), inputs);
            let batch = join_batch(&tx, &method, &hint, &mut author, now, inputs)?;
            let ctx = Context {
                redactor: inputs.redactor,
                index: index.as_ref(),
                limits: inputs.limits,
                now,
                workspace: &inputs.workspace.name,
                batch: batch.as_deref(),
            };
            mutate(&tx, &ctx, &author, method, inputs)?
        }
    };
    if dry_run {
        tx.rollback()?;
    } else {
        tx.commit()?;
    }
    Ok(page)
}

/// The front end's hint of a note mutation.
fn hint_of(method: &Method) -> Option<&AuthorHint> {
    match method {
        Method::NoteAdd(args) => args.author.as_ref(),
        Method::NoteUpdate(args) => args.author.as_ref(),
        Method::NoteAddBatch(args) => args.author.as_ref(),
        Method::NoteUpdateBatch(args) => args.author.as_ref(),
        Method::NoteSupersede(args) => args.note.author.as_ref(),
        Method::NoteForget(args) => args.author.as_ref(),
        Method::NoteMerge(args) => args.author.as_ref(),
        Method::NoteTriage(args) => args.author.as_ref(),
        Method::NoteReview(args) => args.author.as_ref(),
        Method::NoteUndo(args) => args.author.as_ref(),
        _ => None,
    }
}

/// Choose the batch a mutation joins and enforce the vacuum rules of design §10.4: a vacuum
/// call is admitted against the batch budget and deadline, needs a reason, and may not
/// touch confirmed notes beyond re-anchoring or forget outside the allowed cases. Reviews
/// share one batch per author session; other writes start their own batch.
fn join_batch(
    tx: &rusqlite::Transaction<'_>,
    method: &Method,
    hint: &AuthorHint,
    author: &mut Author,
    now: i64,
    inputs: &Inputs<'_>,
) -> Result<Option<String>> {
    #[cfg(not(target_os = "linux"))]
    let _ = inputs;
    let Some(batch) = hint.batch.as_deref() else {
        return match method {
            Method::NoteMerge(_) | Method::NoteTriage(_) => Err(NoteError::forbidden(
                "merge and triage belong to a vacuum run: agent-memory mcp --notes-profile vacuum --batch <id>",
            )
            .into()),
            Method::NoteReview(_) => Ok(Some(vacuum::review_batch(tx, author, now)?)),
            _ => Ok(None),
        };
    };
    let Some((id, execution)) = vacuum::current(tx)? else {
        return Err(NoteError::forbidden("no vacuum batch of this workspace is open").into());
    };
    if batch != vacuum::OPEN_BATCH && batch != id {
        return Err(NoteError::forbidden("not the current vacuum batch").into());
    }
    let scheduled = scheduled_batch(tx, &id)?;
    if (scheduled || batch == vacuum::OPEN_BATCH)
        && let Some(execution) = execution
    {
        let denied = || NoteError::forbidden("the caller does not own this vacuum execution");
        #[cfg(target_os = "linux")]
        if scheduled {
            #[cfg(feature = "source-run")]
            let current = crate::resident::reloaded(inputs.workspace).map_err(|_| denied())?;
            #[cfg(feature = "source-run")]
            let home = current.run.home.as_path();
            #[cfg(not(feature = "source-run"))]
            let home = inputs.run_home.ok_or_else(denied)?;
            let peer = inputs.peer.ok_or_else(denied)?;
            let (launch, model) =
                launch::verify(home, &execution, peer, inputs.uid).map_err(|_| denied())?;
            author.launch = Some(launch);
            author.id = Some(execution.clone());
            author.model = Some(model);
            author.verified = true;
        }
        if author.id.as_deref().or(hint.agent_id.as_deref()) != Some(execution.as_str()) {
            return Err(denied().into());
        }
    } else if scheduled {
        return Err(
            NoteError::forbidden("wait for the scheduler to bind this vacuum batch").into(),
        );
    }
    let batch = id.as_str();
    let ids;
    let (action, reason) = match method {
        Method::NoteUpdate(args) => (
            Action::Update(notes::note_id(&args.id)?),
            args.reason.as_deref(),
        ),
        Method::NoteSupersede(args) => (
            Action::Supersede(notes::note_id(&args.id)?),
            args.reason.as_deref(),
        ),
        Method::NoteMerge(args) => {
            ids = args
                .ids
                .iter()
                .map(|id| notes::note_id(id))
                .collect::<Result<Vec<_>, NoteError>>()?;
            (
                Action::Merge {
                    survivor: notes::note_id(&args.survivor)?,
                    ids: &ids,
                },
                Some(args.reason.as_str()),
            )
        }
        Method::NoteTriage(args) => (
            Action::Triage {
                id: notes::note_id(&args.id)?,
                action: &args.action,
            },
            Some(args.reason.as_str()),
        ),
        _ => {
            return Err(NoteError::forbidden(
                "the vacuum profile only updates, supersedes, merges and triages notes",
            )
            .into());
        }
    };
    if reason.is_none_or(|text| text.trim().is_empty()) {
        return Err(NoteError::invalid("reason", "every vacuum change needs a reason").into());
    }
    let admitted = vacuum::admit(tx, batch, now)?;
    vacuum::check(tx, &admitted, action, now)?;
    if !scheduled && let Some(execution) = hint.agent_id.as_deref().or(hint.launch_id.as_deref()) {
        vacuum::bind_execution(tx, batch, execution)?;
    }
    // The batch budget bounds the vacuum, so hourly quotas do not apply to it.
    author.kind = "vacuum".into();
    author.exempt = true;
    Ok(Some(admitted.batch))
}

/// Run one note mutation in the caller's transaction and render its outcome.
/// The caller rolls back errors, including a capacity refusal after staging undo.
fn mutate(
    tx: &rusqlite::Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    method: Method,
    inputs: &Inputs<'_>,
) -> Result<Page> {
    let outcome = match method {
        Method::NoteAdd(args) => write::add(tx, ctx, author, &draft(args))?,
        Method::NoteUpdate(args) => {
            let id = notes::note_id(&args.id)?;
            write::update(tx, ctx, author, id, &change(args))?
        }
        Method::NoteAddBatch(args) => {
            let items = args
                .items
                .into_iter()
                .map(|item| {
                    reject_item_author(item.note.author.as_ref())?;
                    if item.note.model.as_deref().is_some_and(|model| {
                        !agent_memory_core::redact::safe_identifier(ctx.redactor, model)
                    }) {
                        return Err(
                            NoteError::invalid("model", "use a safe model identifier").into()
                        );
                    }
                    Ok(batch::Item {
                        key: item.key,
                        mutation: batch::Mutation::Add(draft(item.note)),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            return batch_page(batch::apply(
                tx,
                ctx,
                author,
                &args.idempotency_key,
                args.dry_run,
                items,
            )?);
        }
        Method::NoteUpdateBatch(args) => {
            let items = args
                .items
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    reject_item_author(item.note.author.as_ref())?;
                    let id = notes::note_id(&item.note.id).map_err(|error| {
                        NoteError::invalid(&format!("items[{index}].note.id"), error.reason)
                    })?;
                    Ok(batch::Item {
                        key: item.key,
                        mutation: batch::Mutation::Update(id, change(item.note)),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            return batch_page(batch::apply(
                tx,
                ctx,
                author,
                &args.idempotency_key,
                args.dry_run,
                items,
            )?);
        }
        Method::NoteSupersede(args) => {
            let note = args.note;
            let id = notes::note_id(&args.id)?;
            let draft = Draft {
                category: note.category.unwrap_or_default(),
                title: note.title,
                body: note.body,
                labels: note.labels.unwrap_or_default(),
                links: links(note.links),
                fields: note.fields.unwrap_or_default(),
                state: note.state,
                repo: note.repo,
                model: note.model,
                external_id: note.external_id,
            };
            write::supersede(tx, ctx, author, id, &draft, args.reason.as_deref())?
        }
        Method::NoteForget(args) => {
            let id = notes::note_id(&args.id)?;
            write::forget(tx, ctx, author, id, &args.reason)?
        }
        Method::NoteMerge(args) => {
            let ids = args
                .ids
                .iter()
                .map(|id| notes::note_id(id))
                .collect::<Result<Vec<_>, NoteError>>()?;
            curate::merge(
                tx,
                ctx,
                author,
                notes::note_id(&args.survivor)?,
                &ids,
                (&args.title, &args.body),
                &args.reason,
            )?
        }
        Method::NoteTriage(args) => {
            let action = Triage::parse(&args.action).ok_or_else(|| {
                NoteError::invalid("action", "move_unverified, reanchor, unstale or forget")
            })?;
            curate::triage(
                tx,
                ctx,
                author,
                notes::note_id(&args.id)?,
                action,
                &args.reason,
                (args.link.as_deref(), args.reference.as_deref()),
            )?
        }
        Method::NoteReview(args) => {
            let action = Review::parse(&args.action)
                .ok_or_else(|| NoteError::invalid("action", "confirm, fix, reject or delete"))?;
            let change = Change {
                title: args.title,
                body: args.body,
                add_labels: args.add_labels.unwrap_or_default(),
                add_links: links(args.add_links),
                remove_links: args.remove_links.unwrap_or_default(),
                fields: args.fields,
                reason: args.reason.clone(),
                ..Change::default()
            };
            curate::review(
                tx,
                ctx,
                author,
                notes::note_id(&args.id)?,
                action,
                &change,
                args.reason.as_deref(),
            )?
        }
        Method::NoteUndo(args) => {
            let target = match (args.batch, args.journal_id) {
                (Some(batch), None) => undo_target(&batch)?,
                (None, Some(id)) if id > 0 => UndoTarget::Journal(id),
                _ => {
                    return Err(
                        NoteError::invalid("batch", "give one of batch or journal_id").into(),
                    );
                }
            };
            let launched = author.launch.is_some() || author.kind == "run";
            if undo_batch(tx, &target)?
                .is_some_and(|batch| curate::owner_only(tx, &batch).unwrap_or(true))
                && (inputs.uid != inputs.owner || launched)
            {
                return Err(NoteError::forbidden(
                    "an owner review batch can only be undone by the owner (agent-memory notes undo)",
                )
                .into());
            }
            // A replacement may temporarily restore both notes. Check net growth
            // across all spaces after the complete undo, including any conflicts.
            let before = (!author.exempt)
                .then(|| write::live_note_count(tx))
                .transpose()?;
            let report = write::undo(tx, author, &target, ctx.now)?;
            if let Some(before) = before
                && write::live_note_count(tx)? > before.max(ctx.limits.max_live)
            {
                return Err(NoteError::quota(format!(
                    "undo would exceed the workspace limit of {} live notes",
                    ctx.limits.max_live
                ))
                .into());
            }
            // An undo is not rate-limited, but its rows count toward the hourly window.
            if batch::unmetered(ctx.limits, author) {
                batch::mark_unmetered(tx, &report.batch)?;
            }
            return Ok(Page {
                text: crate::reply::undo(&report, false)?,
                cursor: None,
                data: Some(serde_json::to_value(&report)?),
            });
        }
        _ => bail!("not a note method"),
    };
    Ok(Page {
        text: crate::reply::outcome(&outcome)?,
        cursor: None,
        data: Some(serde_json::to_value(&outcome)?),
    })
}

/// Resolve journal IDs in general before checking batch ownership.
fn undo_batch(conn: &Connection, target: &UndoTarget) -> Result<Option<String>> {
    Ok(match target {
        UndoTarget::Batch(batch) => Some(batch.clone()),
        UndoTarget::Journal(id) => conn
            .query_row(
                "SELECT j.batch_id FROM note_journal j JOIN notes n ON n.id=j.note_id
                 WHERE j.id=? AND n.space_slot=1",
                [id],
                |r| r.get(0),
            )
            .optional()?,
    })
}

/// Manual batches can carry a launch identifier for attribution. Only the resident
/// writes this marker when forcing a consolidation batch, before contacting Run.
fn scheduled_batch(tx: &Connection, batch: &str) -> Result<bool> {
    Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM note_batches WHERE id=? AND kind='vacuum' AND actor_id='resident-consolidation')", [batch], |row| row.get(0))?)
}

/// `note_vacuum`: plan, open (`apply`) or close a vacuum batch for the launcher.
/// Scheduler close also summarizes dependency warnings and recent experiment conflicts.
fn vacuum_method(
    tx: &rusqlite::Transaction<'_>,
    args: &NoteVacuumArgs,
    inputs: &Inputs<'_>,
    now: i64,
) -> Result<Page> {
    let workspace = inputs.workspace;
    match args.action.as_str() {
        "plan" | "apply" => {
            let root = workspace.root.to_string_lossy();
            let plan = vacuum::plan(
                tx,
                &inputs.limits.vacuum,
                (&workspace.name, &root),
                now,
                args.action == "apply",
                args.force,
            )?;
            let mut text = format!(
                "vacuum {}: {} ({} work items)\n",
                if plan.due { "due" } else { "not due" },
                plan.reason,
                plan.work.len()
            );
            if let Some(batch) = &plan.batch_id {
                if inputs.scheduler && args.force {
                    tx.execute("UPDATE note_batches SET actor_id='resident-consolidation' WHERE id=? AND kind='vacuum'", [batch])?;
                }
                text.push_str(&format!(
                    "opened {batch}: model {} effort {}, {} actions, {} minutes\nmcp args: {}\n",
                    plan.model,
                    plan.effort,
                    plan.max_actions,
                    plan.max_minutes,
                    plan.mcp_args.join(" ")
                ));
            }
            Ok(Page {
                text,
                cursor: None,
                data: Some(serde_json::to_value(&plan)?),
            })
        }
        "close" => {
            let batch = args
                .batch
                .as_deref()
                .ok_or_else(|| NoteError::invalid("batch", "name the vacuum batch to close"))?;
            if !inputs.scheduler && scheduled_batch(tx, batch)? {
                return Err(NoteError::forbidden(
                    "only the scheduler closes its consolidation batch",
                )
                .into());
            }
            let mut closed = vacuum::close(
                tx,
                batch,
                now,
                args.reason.as_deref().unwrap_or("finished"),
                args.execution.as_deref(),
            )?;
            if inputs.scheduler {
                let count = dependencies::affected_count(tx, &workspace.name)?;
                if count > 0 {
                    closed.summary.push_str(&format!(
                        "\nResearch dependency warnings affect {count} notes."
                    ));
                    let query = ListQuery {
                        state: Some("needs_recheck".into()),
                        limit: Some(3),
                        ..Default::default()
                    };
                    for item in read::list(tx, &query, None, &workspace.name)?.items {
                        if let Some(warning) = item.dependency_warnings.first() {
                            closed
                                .summary
                                .push_str(&format!("\n{} · {}", item.id, warning.line()));
                        }
                    }
                }
                let conflicts = experiment::recent_conflict_lines(tx, &workspace.name)?;
                if !conflicts.is_empty() {
                    closed.summary.push_str("\nExperiment conflicts for review");
                    for conflict in conflicts {
                        closed.summary.push('\n');
                        closed.summary.push_str(&conflict);
                    }
                }
            }
            Ok(Page {
                text: format!("{}: {}\n", closed.batch, closed.summary),
                cursor: None,
                data: Some(serde_json::to_value(&closed)?),
            })
        }
        "bind" => {
            let (Some(batch), Some(execution)) = (args.batch.as_deref(), args.execution.as_deref())
            else {
                return Err(NoteError::invalid(
                    "execution",
                    "bind needs the batch and the Run execution",
                )
                .into());
            };
            if !inputs.scheduler && scheduled_batch(tx, batch)? {
                return Err(
                    NoteError::forbidden("only the scheduler binds its vacuum execution").into(),
                );
            }
            vacuum::bind_execution(tx, batch, execution)?;
            Ok(Page {
                text: format!("{batch}: bound to {execution}\n"),
                cursor: None,
                data: Some(json!({"batch": batch, "execution_id": execution})),
            })
        }
        _ => Err(NoteError::invalid("action", "plan, apply, bind or close").into()),
    }
}

/// `review_digest`: the unverified queue for the Run notice, or the acknowledgement of a
/// delivered notice.
fn digest_method(
    tx: &rusqlite::Transaction<'_>,
    args: &ReviewDigestArgs,
    inputs: &Inputs<'_>,
    now: i64,
) -> Result<Page> {
    vacuum::close_expired(tx, now)?;
    let name = &inputs.workspace.name;
    let digest = match &args.ack {
        Some(digest) => vacuum::acknowledge(tx, name, digest, now)?,
        None => vacuum::review_digest(tx, name, now)?,
    };
    let text = if digest.notice.is_empty() {
        format!(
            "{} unverified notes; notify: {} ({})\n",
            digest.unverified, digest.notify, digest.why
        )
    } else {
        format!(
            "{}\nnotify: {} ({})\n",
            digest.notice, digest.notify, digest.why
        )
    };
    Ok(Page {
        text,
        cursor: None,
        data: Some(serde_json::to_value(&digest)?),
    })
}

/// Read the non-document review queue without opening the writer or acknowledging a notice.
pub(crate) fn notes_review_digest(
    args: &ReviewDigestArgs,
    cursor: Option<&str>,
    workspace: &Workspace,
) -> Result<Page> {
    if args.ack.is_some() || cursor.is_some() {
        let error = NoteError::invalid(
            "review_digest",
            "notes_only does not accept an acknowledgement or continuation",
        );
        return Ok(Page {
            text: format!("{error}\n"),
            cursor: None,
            data: Some(json!({ "error": error })),
        });
    }
    let data = match notes::open_readable(&notes::path_for(&workspace.db))? {
        Some(conn) => vacuum::notes_review_digest(&conn, &workspace.name, notes::now_ms())?,
        None => json!({ "notes_only": true, "unverified": 0, "sample": [], "notify": false }),
    };
    Ok(Page {
        text: format!("{} unverified notes\n", data["unverified"]),
        cursor: None,
        data: Some(data),
    })
}

/// `memory_note_list`: one page of notes matching the filters. Needs no index, so the
/// in-process fallback answers it too.
pub(crate) fn list_method(
    args: NoteListArgs,
    cursor: Option<&str>,
    workspace: &Workspace,
) -> Result<Page> {
    let query = ListQuery {
        notes_only: args.notes_only == Some(true),
        include_detail: args.include_detail == Some(true),
        category: args.category,
        state: args.state,
        status: args.status,
        assignee: args.assignee,
        parent: args.parent,
        label: args.label,
        author: args.author,
        repo: args.repo,
        reference: args.reference,
        query: args.query,
        external_id: args.external_id,
        since: args.since,
        sort: args.sort,
        experiment: args.experiment,
        limit: args.limit,
    };
    list(
        &notes::path_for(&workspace.db),
        &query,
        cursor,
        &workspace.name,
    )
}

/// The Hub's document reads (`document_list`, `document_get`, `document_revision`): pure
/// reads of the notes store, so the in-process fallback answers them too. The text is a
/// short summary; `data` holds the result.
pub(crate) fn document_method(
    method: Method,
    cursor: Option<&str>,
    workspace: &Workspace,
) -> Result<Page> {
    match document_read(method, cursor, workspace) {
        Ok(page) => Ok(page),
        Err(error) => match error.downcast::<NoteError>() {
            Ok(note) => Ok(Page {
                text: format!("{note}\n"),
                cursor: None,
                data: Some(json!({ "error": note })),
            }),
            Err(error) => Err(error),
        },
    }
}

fn document_read(method: Method, cursor: Option<&str>, workspace: &Workspace) -> Result<Page> {
    let conn = notes::open_readable(&notes::path_for(&workspace.db))?;
    match method {
        Method::DocumentList(args) => {
            let Some(conn) = conn else {
                return Ok(Page {
                    text: "No documents yet.\n".into(),
                    cursor: None,
                    data: Some(json!({ "items": [], "total": 0 })),
                });
            };
            let query = notes::document::DocumentQuery {
                kind: args.kind,
                status: args.status,
                label: args.label,
                state: args.state,
                limit: args.limit,
            };
            let page = notes::document::list(&conn, &query, cursor)?;
            let mut text = format!("{} documents\n", page.total);
            for item in &page.items {
                text.push_str(&format!(
                    "{} {} · {} · {}\n",
                    item.id, item.kind, item.status, item.title
                ));
                append_warning_lines(&mut text, &item.dependency_warnings);
            }
            Ok(Page {
                text,
                cursor: page.cursor.clone(),
                data: Some(serde_json::to_value(&page)?),
            })
        }
        Method::DocumentGet(args) => {
            let id = notes::note_id(&args.id)?;
            let conn = conn.ok_or_else(|| NoteError::not_found(id))?;
            let document = notes::document::get(&conn, id)?;
            let mut text = format!(
                "{} · document · {} · {} · rev {} · {} bytes\n",
                document.id,
                document.kind,
                document.status,
                document.revision,
                document.markdown.len()
            );
            append_warning_lines(&mut text, &document.dependency_warnings);
            Ok(Page {
                text,
                cursor: None,
                data: Some(serde_json::to_value(&document)?),
            })
        }
        Method::DocumentRevision(args) => {
            let id = notes::note_id(&args.id)?;
            let conn = conn.ok_or_else(|| NoteError::not_found(id))?;
            let revision = notes::document::revision(&conn, id, args.revision)?;
            let mut text = format!(
                "{} · rev {} · {} bytes\n",
                revision.id,
                revision.revision,
                revision.markdown.len()
            );
            append_warning_lines(&mut text, &revision.dependency_warnings);
            Ok(Page {
                text,
                cursor: None,
                data: Some(serde_json::to_value(&revision)?),
            })
        }
        _ => bail!("not a document read"),
    }
}

fn append_warning_lines(text: &mut String, warnings: &[dependencies::Warning]) {
    for warning in warnings {
        text.push_str(&warning.line());
        text.push('\n');
    }
}

/// One list page from the notes store; an absent store lists nothing.
fn list(path: &Path, query: &ListQuery, cursor: Option<&str>, workspace: &str) -> Result<Page> {
    let Some(conn) = notes::open_readable(path)? else {
        let mut data = json!({ "items": [], "total": 0 });
        if query.notes_only {
            data["notes_only"] = true.into();
        }
        return Ok(Page {
            text: "No notes yet.\n".into(),
            cursor: None,
            data: Some(data),
        });
    };
    let mut page = read::list(&conn, query, cursor, workspace)?;
    loop {
        let mut data = serde_json::to_value(&page)?;
        if query.notes_only {
            data["notes_only"] = true.into();
        }
        let result = Page {
            text: crate::reply::list(&page)?,
            cursor: page.cursor.clone(),
            data: Some(data),
        };
        // Detailed pages may stop early at a row boundary. Leave space for the resident envelope.
        if !query.include_detail || serde_json::to_vec(&result)?.len() < MAX_DOCUMENT_FRAME - 512 {
            return Ok(result);
        }
        if page.items.len() <= 1 {
            bail!("one note detail exceeds the resident frame limit");
        }
        page.items.pop();
        page.cursor = Some(format!("o{}", page.offset + page.items.len()));
    }
}

/// `memory_brief`: the project memory brief, or its one-line counts. Pure reads of the
/// notes store, so the in-process fallback answers it too. The page is empty (and `data`
/// absent) when notes are disabled, were never written, or hold nothing live. A store of an
/// older schema is upgraded in place first.
pub(crate) fn brief_method(
    args: &BriefArgs,
    cwd: Option<&Path>,
    workspace: &Workspace,
    enabled: bool,
) -> Result<Page> {
    brief_page(args, cwd, workspace, enabled, notes::open_readable)
}

/// `brief_read`: [`brief_method`] that never upgrades or repairs a store. The schema check,
/// workspace binding check and page come from one read-only transaction. A store of an older
/// schema fails with [`notes::UpgradeRequired`], a store bound to another workspace with
/// [`ResidentError::NotesWorkspaceMismatch`](agent_memory_mcp::ResidentError::NotesWorkspaceMismatch),
/// and a busy store fails without waiting.
pub(crate) fn brief_read_method(
    args: &BriefArgs,
    cwd: Option<&Path>,
    workspace: &Workspace,
    enabled: bool,
) -> Result<Page> {
    brief_page(args, cwd, workspace, enabled, |path| {
        let conn = notes::open_current(path)?;
        if let Some(conn) = &conn {
            crate::registration::verify_notes_binding(conn, &workspace.name)?;
        }
        Ok(conn)
    })
}

/// Render from the reader that `open` returns; disabled notes skip the open entirely.
fn brief_page(
    args: &BriefArgs,
    cwd: Option<&Path>,
    workspace: &Workspace,
    enabled: bool,
    open: impl FnOnce(&Path) -> Result<Option<Connection>>,
) -> Result<Page> {
    let empty = || Page {
        text: String::new(),
        cursor: None,
        data: None,
    };
    if !enabled {
        return Ok(empty());
    }
    let Some(conn) = open(&notes::path_for(&workspace.db))? else {
        return Ok(empty());
    };
    let default_budget = if args.by_topic() || args.task_page {
        brief::TOPIC_BUDGET
    } else {
        brief::DEFAULT_BUDGET
    };
    let budget = args.budget.map_or(default_budget, brief_budget);
    if args.counts == Some(true) {
        return Ok(match brief::counts(&conn, &workspace.name)? {
            Some(mut counts) => {
                if args.budget.is_some() {
                    counts
                        .text
                        .truncate(counts.text.floor_char_boundary(budget));
                }
                Page {
                    text: counts.text.clone(),
                    cursor: None,
                    data: Some(serde_json::to_value(&counts)?),
                }
            }
            None => empty(),
        });
    }
    let caller_repo = cwd.and_then(|cwd| workspace.repo_of(cwd));
    let known = args
        .repo
        .as_deref()
        .is_none_or(|name| workspace.repos.iter().any(|repo| repo.name == name));
    let repo = args.repo.as_deref().filter(|_| known);
    let files: Vec<(Option<String>, String)> = args
        .files
        .iter()
        .map(|file| focus_file(workspace, cwd, repo.or(caller_repo), file))
        .collect();
    let files: Vec<brief::FileFocus<'_>> = files
        .iter()
        .map(|(repo, path)| brief::FileFocus {
            repo: repo.as_deref(),
            path,
        })
        .collect();
    // An unknown repository voids a focused view or path focus; a phrase, files and a task
    // page still apply.
    let focus = if known || args.by_topic() || args.task_page {
        brief::Focus {
            task: args.task.as_deref(),
            repo,
            path: args.path.as_deref(),
            query: args.query.as_deref(),
            files: &files,
            task_page: args.task_page,
        }
    } else {
        brief::Focus::default()
    };
    let branch = cwd.and_then(topic_branch);
    let options = brief::Options {
        workspace: &workspace.name,
        repo: caller_repo,
        budget,
        now: notes::now_ms(),
        focus,
        branch: branch.as_deref(),
    };
    Ok(match brief::build(&conn, &options)? {
        Some(brief) => Page {
            text: brief.text.clone(),
            cursor: None,
            data: Some(serde_json::to_value(&brief)?),
        },
        None => empty(),
    })
}

/// The branch checked out at `cwd`, unless it is a main branch or detached, read from the Git
/// files without running Git. Only small regular files are read, never waiting on one.
fn topic_branch(cwd: &Path) -> Option<String> {
    let small = |path: &Path| {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        file.take(4096).read_to_string(&mut text).ok()?;
        Some(text)
    };
    let dir = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
    let dot = dir.join(".git");
    let git = if dot.is_dir() {
        dot
    } else {
        dir.join(small(&dot)?.strip_prefix("gitdir:")?.trim())
    };
    let head = small(&git.join("HEAD"))?;
    let branch = head.trim().strip_prefix("ref: refs/heads/")?;
    (!matches!(branch, "main" | "master")).then(|| branch.to_owned())
}

/// Read one file argument of a brief as its member repository and relative path. It may be
/// absolute, `repo:path` or `repo@rev:path` with an optional line range, start with a member
/// name, or be relative to the caller's directory or repository. What cannot be placed is
/// returned as written, for the brief to match or refuse.
fn focus_file(
    workspace: &Workspace,
    cwd: Option<&Path>,
    repo: Option<&str>,
    file: &str,
) -> (Option<String>, String) {
    let member = |name: &str| workspace.repos.iter().any(|repo| repo.name == name);
    let mut file = file.trim();
    // A trailing `:12` or `:12-20` is a line range.
    while let Some((rest, lines)) = file.rsplit_once(':')
        && !lines.is_empty()
        && lines.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        file = rest;
    }
    if let Some((prefix, path)) = file.split_once(':') {
        let name = prefix.split('@').next().unwrap_or(prefix);
        if member(name) {
            return (Some(name.to_owned()), path.to_owned());
        }
    }
    let path = Path::new(file);
    if path.is_absolute() {
        return locate(workspace, path).unwrap_or_else(|| (None, file.to_owned()));
    }
    let file = file.trim_start_matches("./").trim_end_matches('/');
    if let Some(found) = cwd
        .map(|cwd| cwd.join(file))
        .filter(|path| path.exists())
        .and_then(|path| locate(workspace, &path))
    {
        return found;
    }
    match file.split_once('/') {
        Some((first, rest)) if member(first) => (Some(first.to_owned()), rest.to_owned()),
        _ => (repo.map(str::to_owned), file.to_owned()),
    }
}

/// The member repository holding an absolute path and the path inside it.
fn locate(workspace: &Workspace, path: &Path) -> Option<(Option<String>, String)> {
    let (held, repo) = path
        .ancestors()
        .find_map(|dir| Some((dir, workspace.repo_of(dir)?)))?;
    let root = held
        .ancestors()
        .take_while(|dir| workspace.repo_of(dir) == Some(repo))
        .last()?;
    let inside = path.strip_prefix(root).ok()?.to_str()?;
    (!inside.is_empty()).then(|| (Some(repo.to_owned()), inside.to_owned()))
}

/// Cap the requested text budget at the service limit without raising a caller's limit.
fn brief_budget(budget: u64) -> usize {
    usize::try_from(budget)
        .unwrap_or(usize::MAX)
        .min(brief::MAX_BUDGET)
}

/// The brief for a directory above the served workspaces: one counts line per workspace
/// with notes, then a pointer to the per-workspace brief. `data.digest` covers all lines, so a
/// hook can show the overview only when a count changed. The page is empty when no workspace
/// has live notes. Stores of an older schema are upgraded in place first.
pub(crate) fn overview_method(
    workspaces: &[(&Workspace, bool)],
    budget: Option<u64>,
) -> Result<Page> {
    overview_page(workspaces, budget, brief_method)
}

/// [`overview_method`] over [`brief_read_method`]: one pinned counts page per enabled
/// workspace. A refused page fails the whole overview, so its digest never covers a partially
/// read workspace list. Snapshots are per store, not across workspaces.
pub(crate) fn overview_read_method(
    workspaces: &[(&Workspace, bool)],
    budget: Option<u64>,
) -> Result<Page> {
    overview_page(workspaces, budget, brief_read_method)
}

/// The overview page from the counts pages that `read` returns.
fn overview_page(
    workspaces: &[(&Workspace, bool)],
    budget: Option<u64>,
    read: fn(&BriefArgs, Option<&Path>, &Workspace, bool) -> Result<Page>,
) -> Result<Page> {
    const POINTER: &str =
        "More: memory_brief(workspace=<name>) or `agent-memory brief --workspace <name>`\n";
    let budget = budget.map_or(usize::MAX, brief_budget);
    let mut has_notes = false;
    let counts = BriefArgs {
        budget: None,
        counts: Some(true),
        ..BriefArgs::default()
    };
    let mut text = String::new();
    let mut entries = Vec::new();
    let mut digests = String::new();
    for (workspace, enabled) in workspaces {
        let page = read(&counts, None, workspace, *enabled)?;
        let Some(data) = page.data else {
            continue;
        };
        has_notes = true;
        if text.len() + page.text.len() + POINTER.len() > budget {
            continue;
        }
        text.push_str(&page.text);
        digests.push_str(data["digest"].as_str().unwrap_or_default());
        entries.push(data);
    }
    if !has_notes {
        return Ok(Page {
            text: String::new(),
            cursor: None,
            data: None,
        });
    }
    text.push_str(&POINTER[..POINTER.floor_char_boundary(budget)]);
    let combined: String = sha2::Sha256::digest(digests.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Page {
        text,
        cursor: None,
        data: Some(json!({ "overview": true, "digest": combined, "workspaces": entries })),
    })
}

/// Convert add arguments using the same contract for single and batch writes.
fn draft(args: NoteAddArgs) -> Draft {
    Draft {
        category: args.category,
        title: args.title,
        body: args.body,
        labels: args.labels.unwrap_or_default(),
        links: links(args.links),
        fields: args.fields.unwrap_or_default(),
        state: args.state,
        repo: args.repo,
        model: args.model,
        external_id: args.external_id,
    }
}

/// Convert update arguments using the same contract for single and batch writes.
fn change(args: NoteUpdateArgs) -> Change {
    Change {
        title: args.title,
        body: args.body,
        append: args.append,
        labels: args.labels,
        add_labels: args.add_labels.unwrap_or_default(),
        links: args.links.map(|links| self::links(Some(links))),
        add_links: links(args.add_links),
        remove_links: args.remove_links.unwrap_or_default(),
        fields: args.fields,
        category: args.category,
        state: args.state,
        reason: args.reason,
        expect_revision: args.expect_revision,
        external_id: args.external_id,
        section: args.section,
    }
}

/// Batch attribution belongs to the outer request only.
fn reject_item_author(hint: Option<&AuthorHint>) -> Result<()> {
    if hint.is_some() {
        return Err(NoteError::invalid(
            "items",
            "attribution is supplied for the whole batch by the front end",
        )
        .into());
    }
    Ok(())
}

/// Render compact receipt lines for clients without structured content.
fn batch_page(receipt: batch::Receipt) -> Result<Page> {
    use std::fmt::Write as _;
    let mut text = match (&receipt.batch, receipt.replayed, receipt.dry_run) {
        (Some(batch), true, _) => {
            format!("Replayed batch {batch} (memory_note_undo batch={batch})\n")
        }
        (Some(batch), false, _) => {
            format!("Committed batch {batch} (memory_note_undo batch={batch})\n")
        }
        (None, true, _) => "Replayed batch with no note changes\n".into(),
        (None, false, true) => "Dry run passed. No notes changed.\n".into(),
        (None, false, false) => "Batch had no note changes\n".into(),
    };
    for item in &receipt.items {
        match (item.id, item.revision) {
            (Some(id), Some(revision)) => writeln!(
                text,
                "{} · {} · note-{id} rev {revision}",
                item.key, item.action
            )?,
            _ => writeln!(text, "{} · would be {}", item.key, item.action)?,
        }
    }
    Ok(Page {
        text,
        cursor: None,
        data: Some(serde_json::to_value(receipt)?),
    })
}

fn links(links: Option<Vec<NoteLink>>) -> Vec<LinkInput> {
    links
        .unwrap_or_default()
        .into_iter()
        .map(|link| LinkInput {
            kind: link.kind,
            target: link.target,
        })
        .collect()
}

/// Build the stored author from the front end's hint and the kernel peer UID. A Run launch id
/// is verified against Run's state when the workspace has Run enabled.
fn author(hint: Option<&AuthorHint>, inputs: &Inputs<'_>) -> Author {
    let hint = hint.cloned().unwrap_or_default();
    // Agents launched by Run are quota-limited even when they run under the owner's UID.
    let launched = hint.launch_id.is_some() || hint.agent_id.is_some();
    let bounded = |text: Option<String>| {
        text.map(|text| agent_memory_core::chunk::prefix(text.trim(), 128).to_owned())
            .filter(|text| {
                !text.is_empty()
                    && agent_memory_core::redact::safe_identifier(inputs.redactor, text)
            })
    };
    let launch = bounded(hint.launch_id);
    let agent = bounded(hint.agent_id);
    let session = bounded(hint.session_id);
    let mut author = Author {
        kind: if launch.is_some() || agent.is_some() {
            "run"
        } else if session.is_some() {
            "session"
        } else if inputs.uid == inputs.owner {
            "owner"
        } else {
            "session"
        }
        .into(),
        id: agent.or(session),
        launch,
        model: bounded(hint.model),
        uid: inputs.uid,
        verified: false,
        client: bounded(hint.client),
        exempt: inputs.uid == inputs.owner && !launched,
    };
    if let (Some(home), Some(launch)) = (inputs.run_home, author.launch.clone()) {
        match verify_run(home, &launch, inputs.uid) {
            Ok(Some(run)) => {
                author.kind = "run".into();
                author.id = Some(run.lineage);
                author.model = Some(run.model);
                author.verified = true;
            }
            Ok(None) => {}
            Err(error) => eprintln!("agent run identity lookup failed: {error:#}"),
        }
    }
    author
}

/// A launch confirmed by Agent Run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RunIdentity {
    /// Root agent of the lineage, or the agent itself.
    pub lineage: String,
    /// Model the agent runs.
    pub model: String,
}

/// Look up a launch id in Run's state read-only: the launch must exist, be bound to the
/// caller's UID when bound, and map to a known agent.
pub(crate) fn verify_run(home: &Path, launch: &str, uid: u32) -> Result<Option<RunIdentity>> {
    let path = home.join("state.db");
    if !path.exists() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("open agent run state")?;
    conn.busy_timeout(std::time::Duration::from_millis(500))?;
    Ok(conn
        .query_row(
            "SELECT a.id, a.root_agent_id, a.model FROM attempt_launches l
             JOIN agents a ON a.id = l.execution_id
             WHERE l.launch_id = ?1 AND (l.uid IS NULL OR l.uid = ?2)",
            rusqlite::params![launch, uid],
            |row| {
                let id: String = row.get(0)?;
                let root: String = row.get(1)?;
                Ok(RunIdentity {
                    lineage: if root.is_empty() { id } else { root },
                    model: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// `agent-memory notes …`: list, journal and undo on the local store as the exempt CLI author.
pub(crate) fn cli(
    out: &mut dyn std::io::Write,
    workspace: &Workspace,
    command: &crate::NotesCommand,
    json_output: bool,
    service_config: Option<&Path>,
) -> Result<()> {
    let path = notes::path_for(&workspace.db);
    let (text, data): (String, Value) = match command {
        crate::NotesCommand::List {
            category,
            state,
            status,
            label,
            query,
            sort,
            limit,
            cursor,
        } => {
            let query = ListQuery {
                category: category.clone(),
                state: state.clone(),
                status: status.clone(),
                label: label.clone(),
                query: query.clone(),
                sort: sort.clone(),
                limit: Some(*limit),
                ..ListQuery::default()
            };
            let page = match notes::open_readable(&path)? {
                Some(conn) => read::list(&conn, &query, cursor.as_deref(), &workspace.name)?,
                None => {
                    writeln!(out, "No notes yet.")?;
                    return Ok(());
                }
            };
            let mut text = crate::reply::list(&page)?;
            if let Some(next) = &page.cursor {
                text.push_str(&format!("\nNext cursor {next}\n"));
            }
            (text, serde_json::to_value(&page)?)
        }
        crate::NotesCommand::Journal { batch, note, limit } => {
            let note = note.as_deref().map(notes::note_id).transpose()?;
            let Some(conn) = notes::open_readable(&path)? else {
                writeln!(out, "No notes yet.")?;
                return Ok(());
            };
            let text = read::journal(&conn, batch.as_deref(), note, *limit)?;
            (text.clone(), json!({ "text": text }))
        }
        crate::NotesCommand::Undo { target } => {
            let target = undo_target(target)?;
            let mut conn = notes::open_writable(&path)?;
            let tx = write::begin(&mut conn)?;
            let author = Author::cli(rustix::process::geteuid().as_raw());
            let report = write::undo(&tx, &author, &target, notes::now_ms())?;
            tx.commit()?;
            let text = crate::reply::undo(&report, true)?;
            (text, serde_json::to_value(&report)?)
        }
        crate::NotesCommand::Dependencies { action } => {
            dependency_command(workspace, service_config, action)?
        }
        crate::NotesCommand::Add(_)
        | crate::NotesCommand::Update(_)
        | crate::NotesCommand::Supersede(_)
        | crate::NotesCommand::Vacuum { .. }
        | crate::NotesCommand::ReviewDigest { .. } => {
            unreachable!("resident client commands")
        }
    };
    if json_output {
        serde_json::to_writer_pretty(&mut *out, &data)?;
        writeln!(out)?;
    } else {
        out.write_all(text.as_bytes())?;
        if !text.ends_with('\n') {
            writeln!(out)?;
        }
    }
    Ok(())
}

fn dependency_command(
    workspace: &Workspace,
    service_config: Option<&Path>,
    action: &crate::DependencyAction,
) -> Result<(String, Value)> {
    use crate::DependencyAction;
    anyhow::ensure!(
        crate::config::notes_limits(workspace, service_config)?.enabled,
        NoteError::disabled()
    );
    let store = notes::path_for(&workspace.db);
    let embedding = crate::config::EmbeddingConfig::resolve(workspace, service_config)?;
    let redactor = Redactor::with_key(
        embedding.read_key(store.parent().context("missing notes state directory")?)?,
    )?;
    let mut conn = notes::open_writable(&store)?;
    let tx = write::begin(&mut conn)?;
    let name = &workspace.name;
    let validate = |target: &dependencies::Target| -> Result<()> {
        if let Some(repo) = target.repo() {
            anyhow::ensure!(
                workspace.repos.iter().any(|member| member.name == repo),
                "dependency code must name a workspace member repository"
            );
        }
        Ok(())
    };
    let now = notes::now_ms();
    let (text, data) = match action {
        DependencyAction::Link {
            note,
            kind,
            target,
            remove,
        } => {
            validate(target)?;
            dependencies::set_link(&tx, name, &redactor, *note, *kind, target, !*remove)?;
            let action = if *remove { "removed" } else { "recorded" };
            (
                format!("{note}: dependency {action}"),
                json!({ "action": action }),
            )
        }
        DependencyAction::Issue { target, reason } => {
            validate(target)?;
            let id = dependencies::register_issue(&tx, name, &redactor, target, reason, now)?;
            (format!("Recorded issue-{id}"), json!({ "issue": id }))
        }
        DependencyAction::Review {
            note,
            issue,
            evidence,
            exclude: _,
            reopen,
            reason,
        } => {
            let action = if let Some(evidence) = evidence {
                dependencies::Review::Rechecked(*evidence)
            } else if *reopen {
                dependencies::Review::Reopened
            } else {
                dependencies::Review::Excluded
            };
            dependencies::review(&tx, name, &redactor, (*note, *issue), action, reason, now)?;
            (
                format!("{note}: reviewed issue-{issue}"),
                json!({ "issue": issue }),
            )
        }
        DependencyAction::IssueStatus {
            issue,
            restore,
            reason,
        } => {
            dependencies::set_issue_status(&tx, name, &redactor, *issue, *restore, reason, now)?;
            let action = if *restore { "restored" } else { "withdrew" };
            (
                format!("{action} issue-{issue}"),
                json!({ "issue": issue, "active": restore }),
            )
        }
        DependencyAction::Reconcile => {
            dependencies::reconcile(&tx, name)?;
            ("Reconciled dependency warnings".into(), json!({}))
        }
    };
    let affected = dependencies::affected_count(&tx, name)?;
    tx.commit()?;
    let mut data = data;
    data["affected_notes"] = affected.into();
    Ok((format!("{text}\n{affected} affected notes"), data))
}

/// `b-…` names a batch; `j-N` or a bare number names one journal entry.
fn undo_target(text: &str) -> Result<UndoTarget> {
    let text = text.trim();
    if text.starts_with("b-") {
        return Ok(UndoTarget::Batch(text.to_owned()));
    }
    let number = text.strip_prefix("j-").unwrap_or(text);
    match number.parse::<i64>() {
        Ok(id) if id > 0 => Ok(UndoTarget::Journal(id)),
        _ => bail!("expected a batch id (b-…) or a journal entry (j-N)"),
    }
}

/// Create a real work space and commit its drafts in a fresh test store.
/// Return the new notes' IDs in item order for legacy and scheduler tests.
#[cfg(test)]
pub(crate) fn add_work_drafts(
    db: &mut Connection,
    ctx: &Context<'_>,
    author: &Author,
    items: Value,
) -> Result<Vec<i64>> {
    let mut call = |method, args| {
        let response = notes::spaces_v1::execute_with_access(db, ctx, author, true, method, args);
        assert!(response.ok(), "{method} failed: {response:?}");
        assert!(
            !response.changed(),
            "work writes must not request projection"
        );
        json!(response)["data"].take()
    };
    let caps = call(
        "memory_v1_capabilities",
        json!({"workspace": ctx.workspace}),
    );
    let space = call(
        "memory_v1_space_create",
        json!({"workspace":ctx.workspace, "store_id":caps["store_id"],
            "client_key":"scratch", "kind":"work", "name":"Scratch",
            "idempotency_key":"00000000-0000-4000-8000-000000000001"}),
    );
    let batch = call(
        "memory_v1_note_add_batch",
        json!({"workspace":ctx.workspace, "store_id":caps["store_id"],
            "space_id":space["space_id"], "items":items,
            "idempotency_key":"00000000-0000-4000-8000-000000000002"}),
    );
    batch["items"]
        .as_array()
        .context("missing receipt items")?
        .iter()
        .map(|item| {
            Ok(notes::note_id(
                item["note_id"].as_str().context("missing note ID")?,
            )?)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_mcp::ResidentError;

    /// Exercise legacy reads against the same committed work notes before and
    /// after projection, including repeated queries on each fresh reader.
    #[test]
    fn legacy_reads_and_projection_stay_in_general() -> Result<()> {
        use agent_memory_core::notes::{document, project};

        let root = tempfile::tempdir()?;
        let path = root.path().join("notes.sqlite");
        let mut db = notes::open_writable(&path)?;
        let mut index = store::writable(&root.path().join("index.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: notes::now_ms(),
            workspace: "demo",
            batch: None,
        };
        let author = Author::cli(123);
        let ids = add_work_drafts(
            &mut db,
            &ctx,
            &author,
            json!([
                {"key":"t","note":{"category":"task","title":"draftmarker task",
                    "body":"draftmarker evidence","external_id":"WORK-17",
                    "fields":{"status":"in_progress","priority":"p0"}}},
                {"key":"d","note":{"category":"document","title":"draftmarker plan",
                    "body":"# draftmarker\n[Draft task](mem:note-1)",
                    "fields":{"doc_kind":"plan","summary":"draftmarker summary"}}}
            ]),
        )?;
        let task = format!("note-{}", ids[0]);
        assert_eq!(task, "note-1");
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM note_links WHERE note_id=? AND target='note-1')",
            [ids[1]],
            |row| row.get::<_, bool>(0)
        )?);
        assert!(document::backlinks(&db, ids[0], 10)?.is_empty());
        let options = brief::Options {
            workspace: ctx.workspace,
            repo: None,
            budget: brief::DEFAULT_BUDGET,
            now: ctx.now,
            focus: brief::Focus::default(),
            branch: None,
        };
        assert_eq!(write::live_note_count(&db)?, 2);
        assert!(brief::counts(&db, ctx.workspace)?.is_none());
        assert!(brief::build(&db, &options)?.is_none());
        assert!(vacuum::work(&db, &limits.vacuum, ctx.now)?.is_empty());
        assert_eq!(
            project::fast_path(&mut index, &db, None)?,
            Default::default()
        );

        // A missing anchor must not suggest headings from another space.
        {
            let tx = write::begin(&mut db)?;
            let target = dependencies::Target::Note(dependencies::NoteVersion {
                id: ids[1],
                revision: 1,
            });
            assert!(
                dependencies::register_issue(
                    &tx,
                    ctx.workspace,
                    &redactor,
                    &target,
                    "Check the plan",
                    ctx.now
                )
                .is_err()
            );
            let invalid = write::add(
                &tx,
                &ctx,
                &author,
                &Draft {
                    category: "document".into(),
                    title: "General plan".into(),
                    body: format!("[link](mem:note-{}#missing)", ids[1]),
                    fields: serde_json::from_value(
                        json!({"doc_kind":"plan","summary":"General plan"}),
                    )?,
                    ..Default::default()
                },
            )
            .err()
            .context("foreign document link accepted")?;
            assert!(invalid.to_string().contains("does not exist"));
            assert!(!invalid.to_string().contains("draftmarker"));
        }
        let tx = write::begin(&mut db)?;
        let general = write::add(
            &tx,
            &ctx,
            &author,
            &Draft {
                category: "task".into(),
                title: "generalmarker task".into(),
                body: "generalmarker evidence".into(),
                fields: serde_json::from_value(json!({"priority":"p1"}))?,
                ..Default::default()
            },
        )?;
        tx.commit()?;
        let general_ref = format!("note-{}", general.id);
        for projected in [false, true] {
            if projected {
                assert_eq!(project::fast_path(&mut index, &db, None)?.projected, 1);
            }
            let conn = notes::open_readable(&path)?.context("missing notes store")?;
            for _ in 0..2 {
                let page = read::list(
                    &conn,
                    &ListQuery {
                        state: Some("all".into()),
                        include_detail: true,
                        limit: Some(1),
                        ..Default::default()
                    },
                    None,
                    ctx.workspace,
                )?;
                assert_eq!(page.total, 1);
                assert_eq!(page.items[0].id, general_ref);
                assert!(page.cursor.is_none());
                assert!(!json!(page).to_string().contains("draftmarker"));
                let search = ListQuery {
                    query: Some("draftmarker".into()),
                    ..Default::default()
                };
                assert_eq!(read::list(&conn, &search, None, ctx.workspace)?.total, 0);
                assert!(read::by_external_id(&conn, ctx.workspace, "work-17")?.is_empty());
                assert!(!read::exists(&conn, ids[0])?);
                assert!(read::show(&conn, ids[0], None).is_err());
                assert!(document::get(&conn, ids[1]).is_err());
                assert!(document::revision(&conn, ids[1], 1).is_err());
                assert!(document::show_section(&conn, ids[1], "draftmarker").is_err());
                assert_eq!(document::list(&conn, &Default::default(), None)?.total, 0);
                assert_eq!(
                    read::journal(&conn, None, Some(ids[0]), 1)?,
                    "No journal entries.\n"
                );
                assert!(read::journal(&conn, None, None, 1)?.contains(&general_ref));
                let (_, status) = read::status(&conn)?;
                assert_eq!(status["live"], 1);
                assert_eq!(status["openTasks"], 1);
                assert_eq!(status["pending"], i64::from(!projected));
                let counts = brief::counts(&conn, ctx.workspace)?.context("missing counts")?;
                assert_eq!((counts.open, counts.in_progress), (1, 0));
                for focus in [None, Some(task.as_str()), Some(general_ref.as_str())] {
                    let result = brief::build(
                        &conn,
                        &brief::Options {
                            focus: brief::Focus {
                                task: focus,
                                ..Default::default()
                            },
                            ..options
                        },
                    )?
                    .context("missing general brief")?;
                    assert!(result.text.contains("generalmarker"));
                    assert!(!json!(result).to_string().contains("draftmarker"));
                }
                let fresh = read::fresh(&conn, "draftmarker")?;
                assert!(fresh.hits.is_empty());
                assert!(!fresh.hidden.contains(&task));
                assert_eq!(
                    read::fresh(&conn, "generalmarker")?.hits.len(),
                    usize::from(!projected)
                );
                let full = project::plan(&conn, false)?;
                assert_eq!(full.live.len(), 1);
                assert_eq!(full.live[0].id, general.id);
                assert_eq!(full.marks.len(), usize::from(!projected));
                assert!(store::lexical(&index, "draftmarker", 10)?.is_empty());
                assert_eq!(
                    store::lexical(&index, "generalmarker", 10)?.len(),
                    usize::from(projected)
                );
                let nodes: i64 = index.query_row(
                    "SELECT count(*) FROM nodes WHERE kind LIKE 'note:%'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(nodes, i64::from(projected));
            }
        }
        Ok(())
    }

    /// The ordinary note list and scheduler close cite the reports from both experiments.
    #[test]
    fn vacuum_and_list_report_experiment_disagreements() -> Result<()> {
        let root = tempfile::tempdir()?;
        crate::config::init(
            Some(root.path()),
            None,
            crate::config::InitOptions {
                name: Some("experiment-review-test"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(root.path()), None, None)?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let now = notes::now_ms();
        let path = notes::path_for(&workspace.db);
        let mut conn = notes::open_writable(&path)?;
        let tx = write::begin(&mut conn)?;
        let ctx = Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now,
            workspace: &workspace.name,
            batch: None,
        };
        let author = Author::cli(0);
        let mut sources = Vec::new();
        for value in [4.0, -2.0] {
            let report = write::add(
                &tx,
                &ctx,
                &author,
                &Draft {
                    category: "fact".into(),
                    title: format!("Run report for {value}"),
                    body: format!("Measured return was {value} R."),
                    ..Draft::default()
                },
            )?;
            let evidence = format!("note-{}", report.id);
            write::add(
                &tx,
                &ctx,
                &author,
                &Draft {
                    category: "experiment".into(),
                    title: format!("Run yielding {value} R"),
                    body: "Synthetic experiment outcome.".into(),
                    fields: serde_json::from_value(json!({
                        "subject": "return",
                        "hypothesis": "The strategy yields positive return",
                        "code_version": "strategy-1",
                        "dataset_id": "ticks",
                        "dataset_version": "ticks-13",
                        "period_start": "2026-01-01",
                        "period_end": "2026-02-01",
                        "methodology": "Replay recorded prices",
                        "parameters": {},
                        "metrics": {"return":{"value":value,"unit":"R","source":evidence}},
                        "limitations": "One instrument",
                        "verdict": format!("Measured return {value} R"),
                    }))?,
                    links: vec![LinkInput {
                        kind: "report".into(),
                        target: evidence.clone(),
                    }],
                    ..Draft::default()
                },
            )?;
            sources.push(evidence);
        }
        tx.commit()?;

        let query = ListQuery {
            category: Some("experiment".into()),
            ..Default::default()
        };
        let listed = list(&path, &query, None, &workspace.name)?;
        assert_eq!(listed.text.matches("Experiment review").count(), 1);
        for source in &sources {
            assert!(listed.text.contains(&format!("({source})")));
        }

        let inputs = Inputs {
            workspace: &workspace,
            redactor: &redactor,
            limits: &limits,
            uid: 0,
            owner: 0,
            run_home: None,
            scheduler: true,
            #[cfg(target_os = "linux")]
            peer: None,
        };
        let tx = write::begin(&mut conn)?;
        let plan = vacuum_method(
            &tx,
            &NoteVacuumArgs {
                action: "apply".into(),
                force: true,
                ..Default::default()
            },
            &inputs,
            now,
        )?;
        let plan: vacuum::Plan = serde_json::from_value(plan.data.context("vacuum plan")?)?;
        let closed = vacuum_method(
            &tx,
            &NoteVacuumArgs {
                action: "close".into(),
                batch: Some(plan.batch_id.context("opened batch")?),
                ..Default::default()
            },
            &inputs,
            now + 1,
        )?;
        let data = closed.data.context("scheduler close result")?;
        let summary = data["summary"]
            .as_str()
            .context("scheduler close summary")?;
        assert!(summary.contains("Experiment conflicts for review"));
        assert!(summary.contains("different_results"));
        for source in &sources {
            assert!(summary.contains(&format!("({source})")));
        }
        tx.commit()?;
        Ok(())
    }

    /// The note projection stays within the wire budget by returning whole rows and a cursor.
    #[test]
    fn notes_only_details_fit_the_frame_without_truncating_notes() -> Result<()> {
        let root = tempfile::tempdir()?;
        crate::config::init(
            Some(root.path()),
            None,
            crate::config::InitOptions {
                name: Some("notes-wire-test"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(root.path()), None, None)?;
        let args = NoteListArgs {
            notes_only: Some(true),
            include_detail: Some(true),
            limit: Some(20),
            ..Default::default()
        };
        let path = notes::path_for(&workspace.db);
        assert_eq!(
            list_method(args.clone(), None, &workspace)?
                .data
                .context("empty page")?["notes_only"],
            true
        );
        let empty = notes_review_digest(
            &ReviewDigestArgs {
                notes_only: Some(true),
                ack: None,
            },
            None,
            &workspace,
        )?;
        assert_eq!(empty.data.context("empty review digest")?["unverified"], 0);
        assert!(!path.exists());

        let mut conn = notes::open_writable(&path)?;
        let tx = write::begin(&mut conn)?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits {
            body_max_bytes: 20_000,
            ..Limits::default()
        };
        let ctx = Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        let mut expected = std::collections::BTreeMap::new();
        for index in 0..20 {
            let body = format!("{} entry {index}", "\\".repeat(15_000));
            let result = write::add(
                &tx,
                &ctx,
                &Author::cli(0),
                &Draft {
                    category: "fact".into(),
                    title: format!("Wire test note {index}"),
                    body: body.clone(),
                    ..Default::default()
                },
            )?;
            expected.insert(format!("note-{}", result.id), body);
        }
        tx.commit()?;

        let mut cursor = None;
        for page_number in 0..20 {
            let page = list_method(args.clone(), cursor.as_deref(), &workspace)?;
            assert!(serde_json::to_vec(&page)?.len() < MAX_DOCUMENT_FRAME);
            let result = page.data.context("missing detail page")?;
            assert_eq!(result["total"], 20);
            assert_eq!(result["notes_only"], true);
            let items = result["items"].as_array().context("missing notes")?;
            if page_number == 0 {
                assert!(items.len() < 20);
            }
            assert!(!items.is_empty());
            for item in items {
                let id = item["id"].as_str().context("missing note ID")?;
                let body = expected
                    .remove(id)
                    .context("duplicate note or unknown ID")?;
                assert_eq!(item["detail"]["body"], body);
            }
            cursor = page.cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none() && expected.is_empty());
        Ok(())
    }

    /// The strict overview matches the ordinary one on a valid store, and refuses a store
    /// that a writer bound to another workspace since the previous read.
    #[test]
    fn strict_overview_matches_ordinary_and_rechecks_binding() -> Result<()> {
        let root = tempfile::tempdir()?;
        crate::config::init(
            Some(root.path()),
            None,
            crate::config::InitOptions {
                name: Some("strict-read-test"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(root.path()), None, None)?;
        let mut conn = notes::open_writable(&notes::path_for(&workspace.db))?;
        let tx = write::begin(&mut conn)?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = Context {
            redactor: &redactor,
            index: None,
            limits: &limits,
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        write::add(
            &tx,
            &ctx,
            &Author::cli(0),
            &Draft {
                category: "fact".into(),
                title: "Strict read".into(),
                body: "Counted by both overview paths".into(),
                ..Default::default()
            },
        )?;
        tx.commit()?;

        let workspaces = [(&workspace, true)];
        let strict = overview_read_method(&workspaces, None)?;
        assert!(strict.data.is_some());
        assert_eq!(
            serde_json::to_value(&strict)?,
            serde_json::to_value(overview_method(&workspaces, None)?)?
        );

        conn.execute(
            "INSERT OR REPLACE INTO note_meta(key,value) VALUES ('spaces_workspace','other')",
            [],
        )?;
        let refused = overview_read_method(&workspaces, None)
            .err()
            .context("foreign store read")?;
        assert!(matches!(
            refused.downcast_ref::<ResidentError>(),
            Some(ResidentError::NotesWorkspaceMismatch)
        ));
        Ok(())
    }

    /// Apply a lower quota and then raise it again while the same writer stays open.
    #[test]
    fn writer_reloads_quota_for_each_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        crate::config::init(
            Some(root.path()),
            None,
            crate::config::InitOptions {
                name: Some("quota-test"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = crate::config::discover(Some(root.path()), None, None)?;
        let writer = Writer::default();
        let add = |title: &str, body: &str, adds_per_hour| {
            writer.write(
                &workspace,
                || {
                    Ok((
                        Redactor::with_key(None)?,
                        Limits {
                            adds_per_hour,
                            ..Limits::default()
                        },
                    ))
                },
                Method::NoteAdd(agent_memory_mcp::NoteAddArgs {
                    category: "fact".into(),
                    title: title.into(),
                    body: body.into(),
                    ..Default::default()
                }),
                Caller {
                    uid: 1001,
                    owner: 1000,
                    run_home: None,
                    scheduler: false,
                    #[cfg(target_os = "linux")]
                    peer: None,
                },
            )
        };
        let first = add("Queue capacity", "The queue holds eight messages.", 2)?;
        assert!(first.data.context("first result")?["error"].is_null());
        let denied = add("Timeout policy", "Socket reads expire after 30 seconds.", 1)?;
        assert_eq!(
            denied.data.context("quota result")?["error"]["code"],
            "note_quota"
        );
        let retried = add("Timeout policy", "Socket reads expire after 30 seconds.", 2)?;
        assert!(retried.data.context("retry result")?["error"].is_null());
        Ok(())
    }

    #[test]
    fn undo_targets_parse() -> Result<()> {
        assert!(matches!(undo_target("b-abc")?, UndoTarget::Batch(b) if b == "b-abc"));
        assert!(matches!(undo_target("j-7")?, UndoTarget::Journal(7)));
        assert!(matches!(undo_target("12")?, UndoTarget::Journal(12)));
        assert!(undo_target("note-3").is_err());
        Ok(())
    }

    #[test]
    fn run_launch_verification_reads_state_read_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = rusqlite::Connection::open(dir.path().join("state.db"))?;
        conn.execute_batch(
            "CREATE TABLE agents(id TEXT PRIMARY KEY, model TEXT NOT NULL,
               root_agent_id TEXT NOT NULL DEFAULT '');
             CREATE TABLE attempt_launches(launch_id TEXT UNIQUE, execution_id TEXT, uid INTEGER);
             INSERT INTO agents VALUES('ag-root','claude-opus-5-5',''),('ag-child','claude-sonnet-5-5','ag-root');
             INSERT INTO attempt_launches VALUES('L1','ag-child',1000),('L2','ag-root',NULL),('L3','ag-gone',1000);",
        )?;
        drop(conn);
        assert_eq!(
            verify_run(dir.path(), "L1", 1000)?,
            Some(RunIdentity {
                lineage: "ag-root".into(),
                model: "claude-sonnet-5-5".into()
            })
        );
        assert_eq!(verify_run(dir.path(), "L1", 1001)?, None, "UID must match");
        assert_eq!(
            verify_run(dir.path(), "L2", 5)?.map(|run| run.lineage),
            Some("ag-root".into())
        );
        assert_eq!(verify_run(dir.path(), "L3", 1000)?, None, "unknown agent");
        assert_eq!(verify_run(dir.path(), "missing", 1000)?, None);
        assert_eq!(verify_run(&dir.path().join("none"), "L1", 1000)?, None);
        Ok(())
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use serde_json::json;

    /// A fixture with a durable notes database and a caller subject to ordinary quotas.
    struct Fixture {
        workspace: Workspace,
        _root: tempfile::TempDir,
        limits: Limits,
    }

    impl Fixture {
        fn new(adds_per_hour: u32) -> Result<Self> {
            let root = tempfile::tempdir()?;
            crate::config::init(
                Some(root.path()),
                None,
                crate::config::InitOptions {
                    name: Some("batch-test"),
                    embeddings: Some(false),
                    exclude: false,
                },
            )?;
            Ok(Self {
                workspace: crate::config::discover(Some(root.path()), None, None)?,
                _root: root,
                limits: Limits {
                    adds_per_hour,
                    ..Limits::default()
                },
            })
        }

        /// Reopen on each call, modelling a retry after the resident lost its connection.
        fn call(&self, request: Value) -> Result<Value> {
            self.call_as(1001, request)
        }

        /// Submit a batch as a specific authenticated peer.
        fn call_as(&self, uid: u32, request: Value) -> Result<Value> {
            Writer::default()
                .write(
                    &self.workspace,
                    || Ok((Redactor::with_key(None)?, self.limits.clone())),
                    serde_json::from_value(request)?,
                    Caller {
                        uid,
                        owner: 1000,
                        scheduler: false,
                        run_home: None,
                        #[cfg(target_os = "linux")]
                        peer: None,
                    },
                )?
                .data
                .context("batch result data")
        }

        /// The durable note, journal, and receipt counts must change together.
        fn counts(&self) -> Result<(i64, i64, i64)> {
            let conn = notes::open_readable(&notes::path_for(&self.workspace.db))?
                .context("notes store")?;
            Ok(conn.query_row(
                "SELECT (SELECT count(*) FROM notes),
                        (SELECT count(*) FROM note_journal),
                        (SELECT count(*) FROM note_write_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        }
    }

    /// Build a wire add item with a deterministic, distinct body.
    fn add_item(key: &str, body: &str) -> Value {
        json!({"key":key, "note":{"category":"fact","title":"Note","body":body}})
    }

    /// Build a request through the same tagged method contract the resident receives.
    fn add_request(key: &str, items: Vec<Value>, dry_run: bool) -> Value {
        json!({"method":"note_add_batch", "arguments":{"idempotency_key":key,"items":items,"dry_run":dry_run}})
    }

    /// Failed validation and quota checking undo even the first staged insert.
    #[test]
    fn batch_rolls_back_invalid_and_over_quota_items() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let first = add_item("one", "First");
        let invalid = fixture.call(add_request(
            "retry",
            vec![first.clone(), add_item("two", "")],
            false,
        ))?;
        assert_eq!(invalid["error"]["code"], "note_invalid");
        assert_eq!(fixture.counts()?, (0, 0, 0));

        let denied = fixture.call(add_request(
            "retry",
            vec![first.clone(), add_item("two", "Second")],
            false,
        ))?;
        assert_eq!(denied["error"]["code"], "note_quota");
        assert!(
            denied["error"]["reason"]
                .as_str()
                .is_some_and(|s| s.starts_with("item 2:"))
        );
        assert_eq!(fixture.counts()?, (0, 0, 0));
        let committed = fixture.call(add_request("retry", vec![first], false))?;
        assert_eq!(committed["items"][0]["id"], 1);
        assert_eq!(fixture.counts()?, (1, 1, 1));
        Ok(())
    }

    /// Preview reserves no key or IDs. Committed retries recover the original receipt
    /// after reconnect, quota exhaustion and undo.
    #[test]
    fn batch_replays_after_commit_and_undo_without_charging_quota() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let first = add_item("one", "First");
        let duplicate = json!({"key":"same","note":{"title":"Note","category":"fact","body":"First","labels":["extra"]}});
        let request =
            |dry_run| add_request("retry", vec![first.clone(), duplicate.clone()], dry_run);
        let preview = fixture.call(request(true))?;
        assert_eq!(preview["dry_run"], true);
        assert!(preview["items"][0]["id"].is_null());
        assert_eq!(fixture.counts()?, (0, 0, 0));
        let committed = fixture.call(request(false))?;
        assert_eq!(committed["items"][0]["action"], "added");
        assert_eq!(committed["items"][1]["action"], "duplicate");
        assert_eq!(committed["items"][0]["id"], committed["items"][1]["id"]);
        assert_eq!(fixture.counts()?, (1, 2, 1));
        let batch = committed["batch"].as_str().context("journal batch")?;
        let replay = fixture.call(request(false))?;
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["items"], committed["items"]);
        assert_eq!(replay["batch"], batch);
        let refused = fixture.call(add_request(
            "retry",
            vec![add_item("one", "Changed")],
            false,
        ))?;
        assert_eq!(refused["error"]["code"], "note_conflict");
        assert_eq!(fixture.counts()?, (1, 2, 1));
        fixture.call(json!({"method":"note_undo","arguments":{"batch":batch}}))?;
        assert_eq!(fixture.counts()?, (1, 4, 1));
        let conn = notes::open_readable(&notes::path_for(&fixture.workspace.db))?
            .context("notes store")?;
        assert!(write::snapshot(&conn, 1)?.is_some_and(|snapshot| snapshot.state == "forgotten"));
        let late = fixture.call(request(false))?;
        assert_eq!(late["items"], replay["items"]);
        assert_eq!(fixture.counts()?, (1, 4, 1));
        Ok(())
    }

    /// A forgotten General note cannot reclaim capacity consumed by a work draft.
    /// Both forms of undo roll back cleanly and can retry when capacity returns.
    #[test]
    fn undo_counts_work_drafts_against_live_capacity() -> Result<()> {
        let mut f = Fixture::new(10)?;
        f.limits.max_live = 1;
        f.call(add_request(
            "seed",
            vec![add_item("general", "Original")],
            false,
        ))?;
        let forgotten = f.call(json!({"method":"note_forget",
            "arguments":{"id":"note-1","reason":"obsolete"}}))?;
        let batch = forgotten["batch"].as_str().context("forget batch")?;
        let mut db = notes::open_writable(&notes::path_for(&f.workspace.db))?;
        let ctx = Context {
            workspace: &f.workspace.name,
            now: notes::now_ms(),
            redactor: &Redactor::with_key(None)?,
            index: None,
            limits: &f.limits,
            batch: None,
        };
        let author = Author {
            uid: 1001,
            kind: "session".into(),
            ..Default::default()
        };
        let ids = add_work_drafts(&mut db, &ctx, &author, json!([add_item("work", "Draft")]))?;
        assert_eq!(ids, [2]);
        let journal: i64 = db.query_row(
            "SELECT id FROM note_journal WHERE batch_id=?",
            [batch],
            |r| r.get(0),
        )?;
        let undo = json!({"method":"note_undo","arguments":{"batch":batch}});
        let before = f.counts()?;
        for migration_mode in [false, true] {
            f.limits.migration_mode = migration_mode;
            for request in [
                undo.clone(),
                json!({"method":"note_undo","arguments":{"journal_id":journal}}),
            ] {
                assert_eq!(f.call(request)?["error"]["code"], "note_quota");
                assert_eq!(f.counts()?, before);
                assert_eq!(write::live_note_count(&db)?, 1);
                assert_eq!(
                    write::snapshot(&db, 1)?.context("original")?.state,
                    "forgotten"
                );
                assert_eq!(db.query_row("SELECT count(*) FROM note_batches WHERE kind='undo' OR undone_by IS NOT NULL",[],|row|row.get::<_,i64>(0))?,0);
            }
        }
        f.limits.migration_mode = false;
        f.limits.mutations_per_hour = 0;
        f.limits.max_live = 2;
        assert_eq!(f.call(undo)?["restored"], json!([1]));
        assert_eq!(write::live_note_count(&db)?, 2);
        Ok(())
    }

    /// Owners remain exempt, and an ordinary caller can undo a replacement even
    /// if the intermediate restore or an earlier limit change puts usage over capacity.
    #[test]
    fn undo_checks_net_growth_and_preserves_owner_exemption() -> Result<()> {
        let mut f = Fixture::new(10)?;
        f.call(add_request(
            "seed",
            vec![add_item("one", "First"), add_item("two", "Second")],
            false,
        ))?;
        let forgotten = f.call(
            json!({"method":"note_forget","arguments":{"id":"note-1","reason":"obsolete"}}),
        )?;
        let replaced=f.call(json!({"method":"note_supersede","arguments":{"id":"note-2","title":"Replacement","body":"Third"}}))?;
        f.limits.max_live = 1;
        let restored = f.call_as(
            1000,
            json!({"method":"note_undo","arguments":{"batch":forgotten["batch"]}}),
        )?;
        assert_eq!(restored["restored"], json!([1]));
        let neutral =
            f.call(json!({"method":"note_undo","arguments":{"batch":replaced["batch"]}}))?;
        assert_eq!(neutral["restored"], json!([2, 3]));
        let db = notes::open_readable(&notes::path_for(&f.workspace.db))?.context("store")?;
        assert_eq!(write::live_note_count(&db)?, 2);
        Ok(())
    }

    /// Reconnecting with different attribution replays under the same peer principal.
    #[test]
    fn batch_receipts_are_scoped_to_peer_and_workspace() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let other_workspace = Fixture::new(1)?;
        let mut request = add_request("retry", vec![add_item("one", "First")], false);
        request["arguments"]["author"] = json!({"session_id":"session-1","client":"client/1"});
        let committed = fixture.call(request.clone())?;

        request["arguments"]["author"] = json!({"launch_id":"launch-2","client":"client/2"});
        let replay = fixture.call(request.clone())?;
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["batch"], committed["batch"]);
        assert_eq!(replay["items"], committed["items"]);
        assert_eq!(fixture.counts()?, (1, 1, 1));

        request["arguments"]["items"][0]["note"]["body"] = "Second".into();
        let same_peer = fixture.call(request.clone())?;
        assert_eq!(same_peer["error"]["code"], "note_conflict");
        let other_peer = fixture.call_as(1002, request.clone())?;
        assert_eq!(other_peer["items"][0]["action"], "added");
        assert_eq!(fixture.counts()?, (2, 2, 2));
        let other = other_workspace.call(request)?;
        assert_eq!(other["items"][0]["action"], "added");
        assert_eq!(other_workspace.counts()?, (1, 1, 1));
        Ok(())
    }

    /// A preview runs current write validation even when its retry key is already committed.
    #[test]
    fn batch_preview_bypasses_committed_receipts() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let first = fixture.call(add_request("seed", vec![add_item("one", "First")], false))?;
        let id = first["items"][0]["id"].as_i64().context("note ID")?;
        let mut update = json!({"method":"note_update_batch","arguments":{
            "idempotency_key":"update",
            "items":[{"key":"one","note":{"id":format!("note-{id}"),"expect_revision":1,"body":"Updated"}}]
        }});
        let committed = fixture.call(update.clone())?;
        assert_eq!(committed["items"][0]["revision"], 2);

        update["arguments"]["dry_run"] = true.into();
        let stale_preview = fixture.call(update.clone())?;
        assert_eq!(stale_preview["error"]["code"], "note_conflict");
        assert!(
            stale_preview["error"]["reason"]
                .as_str()
                .is_some_and(|s| s.contains("revision 2"))
        );

        update["arguments"]["items"][0]["note"]["expect_revision"] = 2.into();
        update["arguments"]["items"][0]["note"]["body"] = "Previewed".into();
        let preview = fixture.call(update)?;
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["replayed"], false);
        assert_eq!(preview["items"][0]["revision"], 3);
        assert!(preview["batch"].is_null());
        assert_eq!(fixture.counts()?, (1, 2, 2));

        let quota = fixture.call(add_request("seed", vec![add_item("two", "Second")], true))?;
        assert_eq!(quota["error"]["code"], "note_quota");
        assert_eq!(fixture.counts()?, (1, 2, 2));
        Ok(())
    }

    /// A conflicting revision on a later update leaves earlier items untouched.
    #[test]
    fn batch_update_preserves_intervening_edit_and_never_reuses_revision() -> Result<()> {
        let fixture = Fixture::new(10)?;
        fixture.call(add_request(
            "seed",
            vec![add_item("one", "First"), add_item("two", "Second")],
            false,
        ))?;
        let intervening = fixture.call(json!({"method":"note_update","arguments":{"id":"note-2","body":"Intervening edit","expect_revision":1}}))?;
        assert_eq!(intervening["revision"], 2);
        let update = |key, revision| {
            json!({"method":"note_update_batch","arguments":{
                "idempotency_key":key,
                "items":[
                    {"key":"one","note":{"id":"note-1","expect_revision":1,"body":"Updated first"}},
                    {"key":"two","note":{"id":"note-2","expect_revision":revision,"body":"Updated second"}}
                ]
            }})
        };
        let conflict = fixture.call(update("changes", 1))?;
        assert_eq!(conflict["error"]["code"], "note_conflict");
        assert!(
            conflict["error"]["reason"]
                .as_str()
                .is_some_and(|s| s.contains("note-2"))
        );
        assert_eq!(fixture.counts()?, (2, 3, 1));

        let committed = fixture.call(update("changes", 2))?;
        assert_eq!(committed["items"][0]["revision"], 2);
        assert_eq!(committed["items"][1]["revision"], 3);
        fixture.call(json!({"method":"note_undo","arguments":{"batch":committed["batch"]}}))?;
        let revised = fixture.call(update("after-undo", 2))?;
        assert_eq!(revised["items"][0]["revision"], 3);
        assert_eq!(revised["items"][1]["revision"], 4);
        Ok(())
    }

    /// The migration quota permits the example import in bounded calls, with a durable
    /// receipt for every chunk and no duplicate notes when each call is retried.
    #[test]
    fn batch_imports_583_synthetic_notes_in_bounded_calls() -> Result<()> {
        let mut fixture = Fixture::new(2500)?;
        fixture.limits.mutations_per_hour = 5000;
        fixture.limits.adds_per_day = 3000;
        let items: Vec<_> = (1..=583)
            .map(|number| {
                add_item(
                    &format!("row-{number}"),
                    &format!("Synthetic record {number}."),
                )
            })
            .collect();
        let mut ids = std::collections::BTreeSet::new();
        for (index, chunk) in items.chunks(batch::MAX_ITEMS).enumerate() {
            let request = add_request(&format!("import-{index}"), chunk.to_vec(), false);
            let result = fixture.call(request.clone())?;
            let items = result["items"].as_array().context("import receipt")?;
            assert_eq!(items.len(), chunk.len());
            for item in items {
                assert_eq!(item["action"], "added");
                assert!(ids.insert(item["id"].as_i64().context("import note id")?));
            }
            let replay = fixture.call(request)?;
            assert_eq!(replay["items"], result["items"]);
            assert_eq!(replay["replayed"], true);
        }
        assert_eq!(ids.len(), 583);
        assert_eq!(fixture.counts()?, (583, 583, 30));
        Ok(())
    }

    /// Vacuum attribution on a batch is refused even when it reaches the writer directly.
    #[test]
    fn batch_writes_refuse_vacuum_attribution() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let mut request = add_request("restricted", vec![add_item("one", "First")], false);
        request["arguments"]["author"] = json!({"batch":"open"});
        let denied = fixture.call(request)?;
        assert_eq!(denied["error"]["code"], "note_forbidden");
        assert_eq!(fixture.counts()?, (0, 0, 0));
        Ok(())
    }
}
