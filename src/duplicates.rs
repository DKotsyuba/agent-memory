//! `agent-memory duplicates`: duplicate code blocks of the indexed snapshot, reported with
//! refs and never changed. Computed from the chunk index on request, locally or through the
//! resident when the index is private.

use std::io::Write;

use agent_memory_core::{
    duplicates::{self, DEFAULT_MIN_LINES, DEFAULT_SIMILARITY, Mode as CoreMode, Options},
    store,
};
use agent_memory_mcp::{DuplicatesArgs, Page};
use anyhow::Result;
use serde_json::{Value, json};

use crate::{Cli, config::Workspace, resident};

/// `--mode` of the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Mode {
    Exact,
    Renamed,
    Near,
}

impl From<Mode> for CoreMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Exact => Self::Exact,
            Mode::Renamed => Self::Renamed,
            Mode::Near => Self::Near,
        }
    }
}

/// One bounded page of the report: whole groups, as many as fit in a page. The structured
/// result of a page lists the groups it prints.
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
        mode: args.mode.unwrap_or_default(),
        similarity: args.similarity.unwrap_or(DEFAULT_SIMILARITY),
    };
    let report = duplicates::find(conn, &options)?;
    let (mut text, groups, footer) = report.parts(workspace);
    let mut ends = Vec::with_capacity(groups.len());
    for part in &groups {
        text.push_str(part);
        ends.push(text.len());
    }
    text.push_str(&footer);
    let (mut page, end) = resident::paginate_between(&text, cursor, &ends)?;
    let start = end - page.text.len();
    let mut shown = Vec::new();
    for (group_end, group) in ends.iter().zip(&report.groups) {
        if *group_end > start && *group_end <= end {
            shown.push(serde_json::to_value(group)?);
        }
    }
    page.data = Some(json!({
        "groups": shown,
        "cross_repo": report.cross_repo,
        "min_lines": report.min_lines,
        "mode": report.mode,
        "cross_only": report.cross_only,
        "files": report.files,
        "boilerplate": report.boilerplate,
        "more": page.cursor.is_some(),
    }));
    Ok(page)
}

/// The arguments of the CLI command as the resident's method arguments.
pub(crate) fn args(
    min_lines: u32,
    cross_repo: bool,
    mode: Mode,
    similarity: u32,
) -> DuplicatesArgs {
    DuplicatesArgs {
        min_lines: Some(u64::from(min_lines)),
        cross_repo: Some(cross_repo),
        mode: Some(mode.into()),
        similarity: Some(u64::from(similarity)),
    }
}

/// `agent-memory duplicates` on the local index: the text, or with `--json` the groups of
/// every page from `cursor` on, read page by page. A text report too long for one page
/// ends in the cursor of the next one.
pub(crate) fn cli(
    cli: &Cli,
    out: &mut impl Write,
    workspace: &Workspace,
    args: &DuplicatesArgs,
    cursor: Option<&str>,
) -> Result<()> {
    let conn = store::readable(&workspace.db)?;
    if cli.json {
        let mut cursor = cursor.map(str::to_owned);
        let (mut groups, mut fields, mut more) = (Vec::new(), Value::Null, false);
        loop {
            let page = page(&conn, args, cursor.as_deref(), &workspace.name)?;
            let Value::Object(found) = page.data.unwrap_or(Value::Null) else {
                break;
            };
            let mut found = found;
            if let Some(Value::Array(found)) = found.remove("groups") {
                groups.extend(found);
            }
            more = found.remove("more").is_some_and(|more| more == true);
            if fields.is_null() {
                fields = Value::Object(found);
            }
            match page.cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let Value::Object(mut fields) = fields else {
            return Ok(());
        };
        fields.insert("groups".into(), Value::Array(groups));
        fields.insert("more".into(), Value::Bool(more));
        serde_json::to_writer_pretty(&mut *out, &fields)?;
        writeln!(out)?;
        return Ok(());
    }
    let page = page(&conn, args, cursor, &workspace.name)?;
    out.write_all(page.text.as_bytes())?;
    if let Some(next) = page.cursor {
        writeln!(out, "\nNext cursor {next}")?;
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

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SIMILARITY, Mode, args, page};
    use agent_memory_core::{
        chunk::{Origin, chunks},
        classify::FileKind,
        store,
    };
    use agent_memory_mcp::{MAX_FRAME, ResultPage};
    use anyhow::Result;
    use rusqlite::Connection;

    const PAIRS: usize = 40;
    /// Long paths make every group a few hundred bytes, so the groups need several pages.
    const DEEP: &str = "services/accounting/reconciliation/rules/engine/generated/handlers";

    /// Two files per pair share a block of 30 unique lines with long paths.
    fn index(path: &std::path::Path) -> Result<Connection> {
        let mut conn = store::writable(path)?;
        let tx = store::rebuild(&mut conn)?;
        let mut all = Vec::new();
        for pair in 0..PAIRS {
            let block: String = (0..30)
                .map(|line| {
                    format!(
                        "    let value_{pair}_{line} = table_{line}.entries[pair_{pair}].compute(step_{line});\n"
                    )
                })
                .collect();
            for copy in 0..2 {
                all.extend(chunks(
                    Origin::GitFile {
                        repo: "alpha",
                        rev: "HEAD",
                        path: &format!("{DEEP}/{DEEP}/module_{pair}/copy_{copy}.rs"),
                        kind: FileKind::Code,
                    },
                    None,
                    "",
                    &format!("fn block_{pair}() {{\n{block}}}\n"),
                ));
            }
        }
        store::insert(&tx, &all, None)?;
        tx.commit()?;
        Ok(conn)
    }

    /// Every response of a long report stays under the socket frame limit and the cursor
    /// walks all groups, each on exactly one page.
    #[test]
    fn every_page_of_a_long_report_fits_a_frame() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = index(&temp.path().join("duplicates.sqlite"))?;
        let args = args(6, false, Mode::Exact, DEFAULT_SIMILARITY as u32);
        let mut cursor = None;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let page = page(&conn, &args, cursor.as_deref(), "family")?;
            pages += 1;
            let frame = serde_json::to_vec(&ResultPage {
                page: page.clone(),
                service: Some("test".into()),
            })?;
            assert!(
                frame.len() < MAX_FRAME,
                "{} bytes on page {pages}",
                frame.len()
            );
            agent_memory_mcp::Page::render(page.clone())?;
            let headings = page
                .text
                .lines()
                .filter(|line| line.contains(" lines duplicated in total, "))
                .map(|line| line.split('.').next().unwrap_or("").to_owned())
                .collect::<Vec<_>>();
            let listed = page
                .data
                .as_ref()
                .and_then(|data| data["groups"].as_array())
                .map_or(0, Vec::len);
            assert_eq!(listed, headings.len(), "the data lists the printed groups");
            seen.extend(headings);
            match page.cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert!(pages > 1, "{pages} pages");
        let numbers: Vec<usize> = seen
            .iter()
            .map(|number| number.parse::<usize>())
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(numbers, (1..=PAIRS).collect::<Vec<_>>());
        assert_eq!(
            seen.len(),
            PAIRS,
            "every group on exactly one of {pages} pages"
        );
        Ok(())
    }
}
