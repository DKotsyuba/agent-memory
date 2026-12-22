//! `agent-memory notes add|update|supersede`: build the request of the matching MCP tool and
//! send it to the running resident, which validates, redacts, meters, attributes and
//! answers it exactly as for MCP. Nothing here opens a notes store.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use agent_memory_mcp::{
    MAX_DOCUMENT_FRAME, Method, NoteAddArgs, NoteLink, NoteSupersedeArgs, NoteSupersedeBody,
    NoteUpdateArgs, environment_author,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};

use crate::NotesCommand;

/// Options every note write takes.
#[derive(clap::Args)]
pub(crate) struct Common {
    /// Model that wrote the note, when the environment does not already name it.
    #[arg(long)]
    model: Option<String>,
    /// Override the configured socket path.
    #[arg(long)]
    socket: Option<PathBuf>,
}

/// The content of a new note.
#[derive(clap::Args)]
pub(crate) struct Content {
    /// One-line claim.
    #[arg(long)]
    title: String,
    /// Read the body from this file, or from stdin with `-`.
    #[arg(long)]
    body_file: PathBuf,
    /// A label; repeat for more.
    #[arg(long = "label")]
    labels: Vec<String>,
    /// A link as `kind=target`, such as `about=repo@<sha>:path` or `see=note-3`; repeat for
    /// more.
    #[arg(long = "link", value_parser = link)]
    links: Vec<NoteLink>,
    /// A category field as `name=value`, such as `status=open` or `severity=high`; repeat for
    /// more. A value starting with `{` or `[` is read as JSON.
    #[arg(long = "field", value_parser = field)]
    fields: Vec<(String, Value)>,
    /// `active` (default) or `unverified`.
    #[arg(long)]
    state: Option<String>,
    /// Member repository the note is about.
    #[arg(long)]
    repo: Option<String>,
    /// Tracker id such as `AB-225`.
    #[arg(long)]
    external_id: Option<String>,
}

/// `notes add` arguments.
#[derive(clap::Args)]
pub(crate) struct AddArgs {
    /// fact, decision, convention, gotcha, howto, todo, task, experiment or document.
    #[arg(long)]
    category: String,
    #[command(flatten)]
    content: Content,
    #[command(flatten)]
    common: Common,
}

/// `notes supersede` arguments.
#[derive(clap::Args)]
pub(crate) struct SupersedeArgs {
    /// The note being replaced (note-N).
    id: String,
    /// Category of the replacement; the old note's by default.
    #[arg(long)]
    category: Option<String>,
    /// Why the claim changed.
    #[arg(long)]
    reason: Option<String>,
    #[command(flatten)]
    content: Content,
    #[command(flatten)]
    common: Common,
}

/// `notes update` arguments. Options left out keep what the note has.
#[derive(clap::Args)]
pub(crate) struct UpdateArgs {
    /// The note to revise (note-N).
    id: String,
    /// New title.
    #[arg(long)]
    title: Option<String>,
    /// Replace the body with this file, or with stdin with `-`.
    #[arg(long, conflicts_with = "append_file")]
    body_file: Option<PathBuf>,
    /// Append this file, or stdin with `-`, to the body as a new paragraph.
    #[arg(long)]
    append_file: Option<PathBuf>,
    /// Replace all labels; repeat for more.
    #[arg(long = "label")]
    labels: Vec<String>,
    /// Add a label; repeat for more.
    #[arg(long = "add-label")]
    add_labels: Vec<String>,
    /// Replace all links with `kind=target`; repeat for more.
    #[arg(long = "link", value_parser = link)]
    links: Vec<NoteLink>,
    /// Add a link as `kind=target`; repeat for more.
    #[arg(long = "add-link", value_parser = link)]
    add_links: Vec<NoteLink>,
    /// Remove the link to this target; repeat for more.
    #[arg(long = "remove-link")]
    remove_links: Vec<String>,
    /// Set a field as `name=value`; `name=null` clears it. Repeat for more.
    #[arg(long = "field", value_parser = field)]
    fields: Vec<(String, Value)>,
    /// Move to another category.
    #[arg(long)]
    category: Option<String>,
    /// `active` or `unverified`.
    #[arg(long)]
    state: Option<String>,
    /// Why it changed.
    #[arg(long)]
    reason: Option<String>,
    /// Revision last read; the write is refused when the note has moved on.
    #[arg(long)]
    expect_revision: Option<i64>,
    /// Set the tracker id; an empty string clears it.
    #[arg(long)]
    external_id: Option<String>,
    /// Document section slug that the body or appended text applies to.
    #[arg(long)]
    section: Option<String>,
    #[command(flatten)]
    common: Common,
}

/// Parse `kind=target`.
fn link(text: &str) -> Result<NoteLink, String> {
    text.split_once('=')
        .filter(|(kind, target)| !kind.is_empty() && !target.is_empty())
        .map(|(kind, target)| NoteLink {
            kind: kind.into(),
            target: target.into(),
        })
        .ok_or_else(|| "expected kind=target".into())
}

/// Parse `name=value`: JSON for objects, arrays and `null`, else the text itself.
fn field(text: &str) -> Result<(String, Value), String> {
    let (name, value) = text
        .split_once('=')
        .filter(|(name, _)| !name.is_empty())
        .ok_or("expected name=value")?;
    let value = if value == "null" || value.starts_with(['{', '[']) {
        serde_json::from_str(value).map_err(|error| format!("{name}: invalid JSON: {error}"))?
    } else {
        Value::String(value.into())
    };
    Ok((name.into(), value))
}

/// Read a body from a file, or from stdin for `-`, refusing what no request frame holds.
fn text(path: &Path) -> Result<String> {
    let limit = MAX_DOCUMENT_FRAME as u64;
    let mut text = String::new();
    if path == Path::new("-") {
        std::io::stdin()
            .lock()
            .take(limit + 1)
            .read_to_string(&mut text)
            .context("read the body from stdin")?;
    } else {
        std::fs::File::open(path)
            .and_then(|file| file.take(limit + 1).read_to_string(&mut text))
            .with_context(|| format!("read the body from {}", path.display()))?;
    }
    ensure!(
        text.len() as u64 <= limit,
        "the body is larger than {limit} bytes, more than any note holds"
    );
    Ok(text)
}

/// An absent option stays absent on the wire.
fn some<T>(values: &[T]) -> Option<Vec<T>>
where
    T: Clone,
{
    (!values.is_empty()).then(|| values.to_vec())
}

fn fields(values: &[(String, Value)]) -> Option<Map<String, Value>> {
    (!values.is_empty()).then(|| values.iter().cloned().collect())
}

impl Content {
    /// The note content with its body read, shared by add and supersede.
    fn note(&self, category: Option<String>, model: Option<String>) -> Result<NoteSupersedeBody> {
        Ok(NoteSupersedeBody {
            category,
            title: self.title.clone(),
            body: text(&self.body_file)?,
            labels: some(&self.labels),
            links: some(&self.links),
            fields: fields(&self.fields),
            state: self.state.clone(),
            repo: self.repo.clone(),
            external_id: self.external_id.clone(),
            model,
            author: None,
        })
    }
}

impl NotesCommand {
    /// The socket override of a note write.
    pub(crate) fn write_socket(&self) -> Option<PathBuf> {
        match self {
            Self::Add(args) => args.common.socket.clone(),
            Self::Update(args) => args.common.socket.clone(),
            Self::Supersede(args) => args.common.socket.clone(),
            _ => None,
        }
    }

    /// The attributed resident method of a note write; `None` for the other subcommands.
    pub(crate) fn write_method(&self) -> Result<Option<Method>> {
        let (mut method, model) = match self {
            Self::Add(args) => {
                let model = args.common.model.clone();
                let note = args
                    .content
                    .note(Some(args.category.clone()), model.clone())?;
                (
                    Method::NoteAdd(NoteAddArgs {
                        category: args.category.clone(),
                        title: note.title,
                        body: note.body,
                        labels: note.labels,
                        links: note.links,
                        fields: note.fields,
                        state: note.state,
                        repo: note.repo,
                        external_id: note.external_id,
                        model: note.model,
                        author: None,
                    }),
                    model,
                )
            }
            Self::Supersede(args) => {
                let model = args.common.model.clone();
                (
                    Method::NoteSupersede(NoteSupersedeArgs {
                        id: args.id.clone(),
                        note: args.content.note(args.category.clone(), model.clone())?,
                        reason: args.reason.clone(),
                    }),
                    model,
                )
            }
            Self::Update(args) => (
                Method::NoteUpdate(NoteUpdateArgs {
                    id: args.id.clone(),
                    title: args.title.clone(),
                    body: args.body_file.as_deref().map(text).transpose()?,
                    append: args.append_file.as_deref().map(text).transpose()?,
                    labels: some(&args.labels),
                    add_labels: some(&args.add_labels),
                    links: some(&args.links),
                    add_links: some(&args.add_links),
                    remove_links: some(&args.remove_links),
                    fields: fields(&args.fields),
                    category: args.category.clone(),
                    state: args.state.clone(),
                    reason: args.reason.clone(),
                    expect_revision: args.expect_revision,
                    external_id: args.external_id.clone(),
                    section: args.section.clone(),
                    model: args.common.model.clone(),
                    author: None,
                }),
                args.common.model.clone(),
            ),
            _ => return Ok(None),
        };
        method.set_author(environment_author(
            Some(concat!("agent-memory-cli/", env!("CARGO_PKG_VERSION")).into()),
            model,
        ));
        Ok(Some(method))
    }
}
