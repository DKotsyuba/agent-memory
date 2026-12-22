//! Render an ordered batch from pinned index and notes snapshots.

use std::fmt::Write as _;

use agent_memory_core::{
    chunk::prefix,
    notes::{self, NoteError, document},
    redact::safe_identifier,
    reference::{FileRef, Labels, normalize_copy},
};
use agent_memory_mcp::{
    DEFAULT_PACK_BYTES, MAX_SHOW_BATCH_REFS, Page, ResidentError, SHOW_BATCH_INLINE_BYTES,
    SHOW_BATCH_MAX_BYTES, ShowBatchArgs,
};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{ReadInputs, Redactor, Workspace, validate_reference};
use crate::{LinkMode, ShowOptions};

/// Leave room in the resident's 256 KiB frame for metadata and the envelope.
const MAX_ENCODED_CONTENT: usize = 192 * 1024;

/// Range of an item in the logical response, including its heading.
#[derive(Serialize)]
struct Item {
    /// Position in the original refs array, zero-based.
    index: usize,
    /// Revision of the note, if this ref resolved to one.
    revision: Option<i64>,
    /// First byte of this item in the logical response.
    start: usize,
    /// First byte following this item.
    end: usize,
    /// Whether this reference could be read.
    found: bool,
}

/// Answer one ordered read and bind any cursor to the complete result and request.
pub(super) fn render(
    workspace: &Workspace,
    index: &Connection,
    redactor: &Redactor,
    backend: ReadInputs<'_, '_>,
    args: ShowBatchArgs,
    cursor: Option<&str>,
) -> Result<Page> {
    ensure!(
        (1..=MAX_SHOW_BATCH_REFS).contains(&args.refs.len()),
        ResidentError::References
    );
    let budget = args
        .budget
        .unwrap_or(DEFAULT_PACK_BYTES as u64)
        .min(SHOW_BATCH_MAX_BYTES as u64);
    ensure!(budget >= 128, ResidentError::Budget);
    let notes = backend
        .notes
        .map(Connection::unchecked_transaction)
        .transpose()?;
    let labels = Labels::from_snapshot(index)?;
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(
        &workspace.name,
        &workspace.db,
        &args,
    ))?);
    let mut text = String::new();
    let mut items = Vec::with_capacity(args.refs.len());
    let mut outlines = std::collections::BTreeSet::new();
    for (position, raw) in args.refs.iter().enumerate() {
        validate_reference(raw)?;
        ensure!(
            safe_identifier(redactor, raw) && !raw.chars().any(char::is_control),
            ResidentError::Reference
        );
        let reference = normalize_copy(raw);
        let reference = reference.as_ref();
        let start = text.len();
        let display = prefix(reference, 160);
        writeln!(
            text,
            "[{}] {display}{}",
            position + 1,
            if display.len() < reference.len() {
                " …"
            } else {
                ""
            }
        )?;
        let section = document::parse_section_ref(reference);
        let id = notes::parse_ref(reference).or_else(|| section.as_ref().map(|(id, _)| *id));
        let (revision, found) = if let Some(id) = id {
            let Some((conn, snapshot)) = notes
                .as_ref()
                .map(|conn| {
                    notes::write::snapshot(conn, id)
                        .map(|snapshot| snapshot.map(|snapshot| (conn, snapshot)))
                })
                .transpose()?
                .flatten()
            else {
                writeln!(text, "note-{id} was not found\n")?;
                items.push(Item {
                    index: position,
                    revision: None,
                    start,
                    end: text.len(),
                    found: false,
                });
                continue;
            };
            let revision = snapshot.revision;
            let evidence = if let Some((_, slug)) = section {
                if snapshot.category == document::CATEGORY && outlines.insert(id) {
                    let headings = document::headings(&snapshot.body);
                    if !headings.is_empty() {
                        writeln!(text, "Outline for note-{id} (rev {revision})")?;
                        for heading in headings {
                            writeln!(text, "  #{} {}", heading.slug, heading.title)?;
                        }
                        text.push('\n');
                    }
                }
                document::show_section(conn, id, &slug)
            } else {
                notes::read::show(conn, id, Some(&labels))
            };
            match evidence {
                Ok(mut evidence) => {
                    crate::outdated::Warnings::find(Some(conn), Some(index), [reference])
                        .insert(&mut evidence);
                    text.push_str(&evidence);
                    (Some(revision), true)
                }
                Err(error) => {
                    let Some(error) = error.downcast_ref::<NoteError>() else {
                        return Err(error);
                    };
                    writeln!(text, "{error}")?;
                    (Some(revision), false)
                }
            }
        } else {
            let mut out = Vec::new();
            let range = FileRef::parse(reference).ok().and_then(|file| file.lines);
            let result = crate::render_show(
                &mut out,
                Some(index),
                |r| backend.blobs.load(workspace, Some(index), redactor, r),
                reference,
                ShowOptions {
                    query: None,
                    full: true,
                    range,
                    compact: false,
                    links: LinkMode::Compact,
                },
            );
            if result.is_ok() {
                text.push_str(std::str::from_utf8(&out)?);
                (None, true)
            } else {
                writeln!(text, "Reference unavailable in this workspace")?;
                if let Some(hint) = workspace.unknown_ref_repo([reference]) {
                    writeln!(text, "{}", redactor.text(&hint))?;
                }
                (None, false)
            }
        };
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
        items.push(Item {
            index: position,
            revision,
            start,
            end: text.len(),
            found,
        });
    }
    digest.update(serde_json::to_vec(&items)?);
    digest.update(text.as_bytes());
    let digest = format!("{:x}", digest.finalize());
    let start = match cursor {
        Some(cursor) => {
            let (start, expected) = cursor.split_once(':').context(ResidentError::Cursor)?;
            ensure!(digest == expected, ResidentError::Cursor);
            let start: usize = start.parse().context(ResidentError::Cursor)?;
            ensure!(
                start < text.len() && text.is_char_boundary(start),
                ResidentError::Cursor
            );
            start
        }
        None => 0,
    };
    Ok(make_page(&text, start, budget as usize, &digest, &items))
}

/// Cut by UTF-8 bytes and JSON wire bytes. A continuation resumes at the exact next
/// byte, even when a document contains a single line longer than a page.
fn make_page(text: &str, start: usize, budget: usize, digest: &str, items: &[Item]) -> Page {
    let candidate = prefix(&text[start..], budget);
    let mut encoded = 0;
    let mut size = 0;
    for ch in candidate.chars() {
        encoded += match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\u{0}'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if encoded > MAX_ENCODED_CONTENT {
            break;
        }
        size += ch.len_utf8();
    }
    let end = start + size;
    let content = &text[start..end];
    let mut data = json!({
        "items": items, "start": start, "end": end, "total_bytes": text.len(),
        "complete": end == text.len(),
    });
    let mut summary = format!("Batch bytes {start}–{end} of {}\n", text.len());
    if content.len() > SHOW_BATCH_INLINE_BYTES {
        data["content"] = content.into();
        summary.push_str("Read the batch text in structured content.\n");
    } else {
        summary.push_str(content);
    }
    Page {
        text: summary,
        cursor: (end < text.len()).then(|| format!("{end}:{digest}")),
        data: Some(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SourceCache, config};
    use agent_memory_core::{
        notes::{Author, Limits, write},
        store,
    };
    use serde_json::Value;

    /// A long Markdown note is read out of order, continued losslessly and invalidated
    /// after a section edit. With a larger budget its whole body fits in one response.
    #[test]
    fn show_batch_long_document_keeps_order_and_cursor_revision() -> Result<()> {
        let root = tempfile::tempdir()?;
        config::init(
            Some(root.path()),
            None,
            config::InitOptions {
                name: Some("document-batch"),
                embeddings: Some(false),
                exclude: false,
            },
        )?;
        let workspace = config::discover(Some(root.path()), None, None)?;
        let index = store::writable(&workspace.db)?;
        let notes_path = notes::path_for(&workspace.db);
        let mut writer = notes::open_writable(&notes_path)?;
        let reader = notes::open_readable(&notes_path)?.context("notes reader")?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = write::Context {
            redactor: &redactor,
            index: Some(&index),
            limits: &limits,
            now: notes::now_ms(),
            workspace: &workspace.name,
            batch: None,
        };
        let author = Author::cli(1000);
        let methods = "Méthode échantillon. ".repeat(2_000);
        let body = format!("# Method\n\n{methods}\n\n# Findings\n\nResult accepted.");
        let tx = write::begin(&mut writer)?;
        let created = write::add(
            &tx,
            &ctx,
            &author,
            &write::Draft {
                category: "document".into(),
                title: "Long report".into(),
                body: body.clone(),
                fields: json!({"doc_kind":"research","summary":"A long report."})
                    .as_object()
                    .context("document fields")?
                    .clone(),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        let read = |args: ShowBatchArgs, cursor: Option<&str>| {
            render(
                &workspace,
                &index,
                &redactor,
                ReadInputs {
                    client: None,
                    cache: None,
                    vectors: None,
                    blobs: &mut SourceCache::default(),
                    notes: Some(&reader),
                },
                args,
                cursor,
            )
        };
        let refs = vec![
            format!("note-{}#findings", created.id),
            format!("note-{}#method", created.id),
            "note-2048".into(),
        ];
        let args = ShowBatchArgs {
            refs: refs.clone(),
            budget: Some(4096),
        };
        let first = read(args.clone(), None)?;
        let first_cursor = first.cursor.clone().context("first cursor")?;
        let mut content = payload(&first)?;
        assert!(content.starts_with(&format!("[1] {}\n", refs[0])));
        assert!(content.contains("Outline for note-1 (rev 1)"));
        assert!(content.find("Result accepted.") < content.find("Méthode échantillon."));
        let mut cursor = first.cursor;
        while let Some(previous) = cursor {
            let page = read(args.clone(), Some(&previous))?;
            content.push_str(&payload(&page)?);
            cursor = page.cursor;
        }
        let large = read(
            ShowBatchArgs {
                budget: Some(SHOW_BATCH_MAX_BYTES as u64),
                ..args.clone()
            },
            None,
        )?;
        assert!(large.cursor.is_none());
        assert_eq!(content, payload(&large)?);
        assert!(content.ends_with("note-2048 was not found\n\n"));

        let whole = read(
            ShowBatchArgs {
                refs: vec![format!("note-{}", created.id)],
                budget: Some(SHOW_BATCH_MAX_BYTES as u64),
            },
            None,
        )?;
        assert!(whole.cursor.is_none());
        assert!(payload(&whole)?.contains(&body));

        let tx = write::begin(&mut writer)?;
        write::update(
            &tx,
            &ctx,
            &author,
            created.id,
            &write::Change {
                section: Some("findings".into()),
                body: Some("Result revised.".into()),
                expect_revision: Some(1),
                ..Default::default()
            },
        )?;
        tx.commit()?;
        let error = read(args, Some(&first_cursor))
            .err()
            .context("stale cursor was accepted")?;
        assert!(matches!(
            error.downcast_ref::<ResidentError>(),
            Some(ResidentError::Cursor)
        ));
        Ok(())
    }

    /// The UTF-8 content is inline for ordinary pages and structured for large pages.
    fn payload(page: &Page) -> Result<String> {
        if let Some(content) = page
            .data
            .as_ref()
            .and_then(|data| data.get("content"))
            .and_then(Value::as_str)
        {
            return Ok(content.to_owned());
        }
        Ok(page
            .text
            .split_once('\n')
            .context("batch page header")?
            .1
            .to_owned())
    }
}
