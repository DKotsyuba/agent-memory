//! Agent notes in the binary: MCP note methods, author attribution with optional Agent Run
//! verification, and the `notes` CLI. The store, validation, journal and projection live in
//! `agent_memory_core::notes`.

use std::path::Path;

use agent_memory_core::{
    notes::{
        self, Author, Limits, NoteError,
        read::{self, ListQuery},
        write::{self, Change, Context, Draft, LinkInput, UndoTarget},
    },
    redact::Redactor,
    store,
};
use agent_memory_mcp::{AuthorHint, Method, NoteLink, NoteListArgs, Page};
use anyhow::{Context as _, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::sync::Mutex;

use crate::config::Workspace;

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
}

/// The resident's single writer of one workspace's notes store: one open connection plus
/// the credential filter and limits, serialized by a mutex. Reusing the connection avoids a
/// WAL checkpoint on every close and the filter's setup cost on every write.
#[derive(Default)]
pub(crate) struct Writer(Mutex<Option<Session>>);

struct Session {
    conn: Connection,
    redactor: Redactor,
    limits: Limits,
}

impl Writer {
    /// Run one note write. `setup` supplies the filter and limits when the session opens;
    /// a storage failure closes the session so the next write reopens it.
    pub(crate) fn write(
        &self,
        workspace: &Workspace,
        setup: impl FnOnce() -> Result<(Redactor, Limits)>,
        method: Method,
        caller: Caller<'_>,
    ) -> Result<Page> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("note writer poisoned"))?;
        if guard.is_none() {
            let (redactor, limits) = setup()?;
            *guard = Some(Session {
                conn: notes::open_writable(&notes::path_for(&workspace.db))?,
                redactor,
                limits,
            });
        }
        let session = guard.as_mut().context("note writer unavailable")?;
        let inputs = Inputs {
            workspace,
            redactor: &session.redactor,
            limits: &session.limits,
            uid: caller.uid,
            owner: caller.owner,
            run_home: caller.run_home,
        };
        let result = execute(method, None, &inputs, Some(&mut session.conn));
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
    if !inputs.limits.enabled {
        return Err(NoteError::disabled().into());
    }
    let path = notes::path_for(&inputs.workspace.db);
    let index = store::readable(&inputs.workspace.db).ok();
    let ctx = Context {
        redactor: inputs.redactor,
        index: index.as_ref(),
        limits: inputs.limits,
        now: notes::now_ms(),
        workspace: &inputs.workspace.name,
    };
    let mut opened = None;
    let conn = match conn {
        Some(conn) => conn,
        None => opened.insert(notes::open_writable(&path)?),
    };
    let tx = write::begin(conn)?;
    let outcome = match method {
        Method::NoteAdd(args) => {
            let author = author(args.author.as_ref(), inputs);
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
            };
            write::add(&tx, &ctx, &author, &draft)?
        }
        Method::NoteUpdate(args) => {
            let author = author(args.author.as_ref(), inputs);
            let id = notes::note_id(&args.id)?;
            let change = Change {
                title: args.title,
                body: args.body,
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
            };
            write::update(&tx, &ctx, &author, id, &change)?
        }
        Method::NoteSupersede(args) => {
            let note = args.note;
            let author = author(note.author.as_ref(), inputs);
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
            };
            write::supersede(&tx, &ctx, &author, id, &draft, args.reason.as_deref())?
        }
        Method::NoteForget(args) => {
            let author = author(args.author.as_ref(), inputs);
            let id = notes::note_id(&args.id)?;
            write::forget(&tx, &ctx, &author, id, &args.reason)?
        }
        _ => bail!("not a note method"),
    };
    tx.commit()?;
    Ok(Page {
        text: outcome.text(),
        cursor: None,
        data: Some(serde_json::to_value(&outcome)?),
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
        text: page.text.clone(),
        cursor: page.cursor.clone(),
        data: Some(serde_json::to_value(&page)?),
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
            (page.text.clone(), serde_json::to_value(&page)?)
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
            let mut text = format!(
                "Undo batch {}: restored {}",
                report.batch,
                if report.restored.is_empty() {
                    "nothing".to_owned()
                } else {
                    report
                        .restored
                        .iter()
                        .map(|id| format!("note-{id}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
            text.push('\n');
            for conflict in &report.conflicts {
                text.push_str(&format!("Skipped: {conflict}\n"));
            }
            text.push_str(
                "The resident projects the change at its next source check; `agent-memory notes undo` on the new batch reverts it.\n",
            );
            (text, serde_json::to_value(&report)?)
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
