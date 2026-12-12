//! Agent notes in the binary: MCP note methods, author attribution with optional Agent Run
//! verification, and the `notes` CLI. The store, validation, journal and projection live in
//! `agent_memory_core::notes`.

#[cfg(target_os = "linux")]
pub(crate) mod launch;

use std::path::Path;

use agent_memory_core::{
    notes::{
        self, Author, Limits, NoteError, brief,
        curate::{self, Review, Triage},
        read::{self, ListQuery},
        vacuum::{self, Action},
        write::{self, Change, Context, Draft, LinkInput, UndoTarget},
    },
    redact::Redactor,
    store,
};
use agent_memory_mcp::{
    AuthorHint, BriefArgs, Method, NoteLink, NoteListArgs, NoteVacuumArgs, Page, ReviewDigestArgs,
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

    /// Resolve settings under the writer lock for every operation, then run `body` on
    /// the reusable connection. A failure from `body` closes the connection.
    fn with_connection<T>(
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
    match run(method, cursor, inputs, conn) {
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
    tx.commit()?;
    Ok(page)
}

/// The front end's hint of a note mutation.
fn hint_of(method: &Method) -> Option<&AuthorHint> {
    match method {
        Method::NoteAdd(args) => args.author.as_ref(),
        Method::NoteUpdate(args) => args.author.as_ref(),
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
fn mutate(
    tx: &rusqlite::Transaction<'_>,
    ctx: &Context<'_>,
    author: &Author,
    method: Method,
    inputs: &Inputs<'_>,
) -> Result<Page> {
    let outcome = match method {
        Method::NoteAdd(args) => {
            let draft = Draft {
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
            };
            write::add(tx, ctx, author, &draft)?
        }
        Method::NoteUpdate(args) => {
            let id = notes::note_id(&args.id)?;
            let change = Change {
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
            };
            write::update(tx, ctx, author, id, &change)?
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
            let report = write::undo(tx, author, &target, ctx.now)?;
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

/// The batch an undo target belongs to.
fn undo_batch(conn: &Connection, target: &UndoTarget) -> Result<Option<String>> {
    Ok(match target {
        UndoTarget::Batch(batch) => Some(batch.clone()),
        UndoTarget::Journal(id) => conn
            .query_row("SELECT batch_id FROM note_journal WHERE id=?", [id], |r| {
                r.get(0)
            })
            .optional()?,
    })
}

/// Manual batches can carry a launch identifier for attribution. Only the resident
/// writes this marker when forcing a consolidation batch, before contacting Run.
fn scheduled_batch(tx: &Connection, batch: &str) -> Result<bool> {
    Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM note_batches WHERE id=? AND kind='vacuum' AND actor_id='resident-consolidation')", [batch], |row| row.get(0))?)
}

/// `note_vacuum`: plan, open (`apply`) or close a vacuum batch for the launcher.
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
            let closed = vacuum::close(
                tx,
                batch,
                now,
                args.reason.as_deref().unwrap_or("finished"),
                args.execution.as_deref(),
            )?;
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

/// `memory_note_list`: one page of notes matching the filters. Needs no index, so the
/// in-process fallback answers it too.
pub(crate) fn list_method(
    args: NoteListArgs,
    cursor: Option<&str>,
    workspace: &Workspace,
) -> Result<Page> {
    let query = ListQuery {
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
            Ok(Page {
                text: format!(
                    "{} · document · {} · {} · rev {} · {} bytes\n",
                    document.id,
                    document.kind,
                    document.status,
                    document.revision,
                    document.markdown.len()
                ),
                cursor: None,
                data: Some(serde_json::to_value(&document)?),
            })
        }
        Method::DocumentRevision(args) => {
            let id = notes::note_id(&args.id)?;
            let conn = conn.ok_or_else(|| NoteError::not_found(id))?;
            let revision = notes::document::revision(&conn, id, args.revision)?;
            Ok(Page {
                text: format!(
                    "{} · rev {} · {} bytes\n",
                    revision.id,
                    revision.revision,
                    revision.markdown.len()
                ),
                cursor: None,
                data: Some(serde_json::to_value(&revision)?),
            })
        }
        _ => bail!("not a document read"),
    }
}

/// One list page from the notes store; an absent store lists nothing.
fn list(path: &Path, query: &ListQuery, cursor: Option<&str>, workspace: &str) -> Result<Page> {
    let Some(conn) = notes::open_readable(path)? else {
        return Ok(Page {
            text: "No notes yet.\n".into(),
            cursor: None,
            data: Some(json!({ "items": [], "total": 0 })),
        });
    };
    let page = read::list(&conn, query, cursor, workspace)?;
    Ok(Page {
        text: crate::reply::list(&page)?,
        cursor: page.cursor.clone(),
        data: Some(serde_json::to_value(&page)?),
    })
}

/// `memory_brief`: the project memory brief, or its one-line counts. Pure reads of the
/// notes store, so the in-process fallback answers it too. The page is empty (and `data`
/// absent) when notes are disabled, were never written, or hold nothing live.
pub(crate) fn brief_method(
    args: &BriefArgs,
    cwd: Option<&Path>,
    workspace: &Workspace,
    enabled: bool,
) -> Result<Page> {
    let empty = || Page {
        text: String::new(),
        cursor: None,
        data: None,
    };
    if !enabled {
        return Ok(empty());
    }
    let Some(conn) = notes::open_readable(&notes::path_for(&workspace.db))? else {
        return Ok(empty());
    };
    if args.counts == Some(true) {
        return Ok(match brief::counts(&conn, &workspace.name)? {
            Some(counts) => Page {
                text: counts.text.clone(),
                cursor: None,
                data: Some(serde_json::to_value(&counts)?),
            },
            None => empty(),
        });
    }
    let budget = args
        .budget
        .map_or(brief::DEFAULT_BUDGET, |budget| {
            usize::try_from(budget).unwrap_or(brief::MAX_BUDGET)
        })
        .clamp(brief::MIN_BUDGET, brief::MAX_BUDGET);
    let options = brief::Options {
        workspace: &workspace.name,
        repo: cwd.and_then(|cwd| workspace.repo_of(cwd)),
        budget,
        now: notes::now_ms(),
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

/// The brief for a directory above the served workspaces: one counts line per workspace
/// with notes, then a pointer to the per-workspace brief. `data.digest` covers all lines, so a
/// hook can show the overview only when a count changed. The page is empty when no workspace
/// has live notes.
pub(crate) fn overview_method(workspaces: &[(&Workspace, bool)]) -> Result<Page> {
    let counts = BriefArgs {
        budget: None,
        counts: Some(true),
    };
    let mut text = String::new();
    let mut entries = Vec::new();
    let mut digests = String::new();
    for (workspace, enabled) in workspaces {
        let page = brief_method(&counts, None, workspace, *enabled)?;
        let Some(data) = page.data else {
            continue;
        };
        text.push_str(&page.text);
        digests.push_str(data["digest"].as_str().unwrap_or_default());
        entries.push(data);
    }
    if entries.is_empty() {
        return Ok(Page {
            text: String::new(),
            cursor: None,
            data: None,
        });
    }
    text.push_str("More: memory_brief(workspace=<name>)\n");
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
) -> Result<()> {
    let path = notes::path_for(&workspace.db);
    let (text, data): (String, Value) = match command {
        crate::NotesCommand::List {
            category,
            state,
            status,
            label,
            query,
            limit,
            cursor,
        } => {
            let query = ListQuery {
                category: category.clone(),
                state: state.clone(),
                status: status.clone(),
                label: label.clone(),
                query: query.clone(),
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
        crate::NotesCommand::Vacuum { .. } | crate::NotesCommand::ReviewDigest { .. } => {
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

#[cfg(test)]
mod tests {
    use super::*;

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
