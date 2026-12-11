//! `agent-memory duplicates`: duplicate code blocks of the indexed snapshot, reported with
//! refs and never changed. Computed from the chunk index on request, locally or through the
//! resident when the index is private.

use std::io::Write;

use agent_memory_core::{
    duplicates::{self, DEFAULT_MIN_LINES, Options},
    store,
};
use agent_memory_mcp::{DuplicatesArgs, Page};
use anyhow::{Result, ensure};

use crate::{Cli, config::Workspace, resident};

/// One bounded page of the report; the structured result is on the first page only.
pub(crate) fn page(
    conn: &rusqlite::Connection,
    args: &DuplicatesArgs,
    cursor: Option<&str>,
    workspace: &str,
) -> Result<Page> {
    let options = Options {
        min_lines: args.min_lines.map_or(DEFAULT_MIN_LINES, |lines| {
            usize::try_from(lines).unwrap_or(usize::MAX)
        }),
        cross_repo: args.cross_repo.unwrap_or(false),
    };
    let report = duplicates::find(conn, &options)?;
    let mut page = resident::paginate(report.text(workspace), cursor)?;
    if cursor.is_none() {
        page.data = Some(report.data());
    }
    Ok(page)
}

/// The arguments of the CLI command as the resident's method arguments.
pub(crate) fn args(min_lines: u32, cross_repo: bool) -> DuplicatesArgs {
    DuplicatesArgs {
        min_lines: Some(u64::from(min_lines)),
        cross_repo: Some(cross_repo),
    }
}

/// `agent-memory duplicates` on the local index: text, or the JSON of every group with
/// `--json`. A report too long for one page ends in the cursor of the next one.
pub(crate) fn cli(
    cli: &Cli,
    out: &mut impl Write,
    workspace: &Workspace,
    args: &DuplicatesArgs,
    cursor: Option<&str>,
) -> Result<()> {
    let conn = store::readable(&workspace.db)?;
    ensure!(
        cursor.is_none() || !cli.json,
        "--json prints the whole report on one page"
    );
    let page = page(&conn, args, cursor, &workspace.name)?;
    match page.data.filter(|_| cli.json) {
        Some(data) => {
            serde_json::to_writer_pretty(&mut *out, &data)?;
            writeln!(out)?;
        }
        None => {
            out.write_all(page.text.as_bytes())?;
            if let Some(next) = page.cursor {
                writeln!(out, "\nNext cursor {next}")?;
            }
        }
    }
    Ok(())
}

/// Read the report through the resident for a workspace whose index is private.
pub(super) fn method(
    args: &DuplicatesArgs,
    cursor: Option<&str>,
    conn: &rusqlite::Connection,
    workspace: &str,
) -> Result<Page> {
    page(conn, args, cursor, workspace)
}
