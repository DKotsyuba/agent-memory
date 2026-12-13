//! Client for the resident's reviewed Markdown migration.

use std::{io::Write, path::Path};

use agent_memory_core::reference::valid_repo;
use agent_memory_mcp::{ExchangeError, MarkdownMigrationArgs, Method, Page, Request, Selection};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args as ClapArgs, builder::NonEmptyStringValueParser};
use serde::Deserialize;

use super::{Cli, PACKAGE_VERSION, VERSION, call, config::ResidentSettings};

/// A scan by default, status, explicit application, or owner reconciliation.
#[derive(ClapArgs)]
pub(crate) struct Args {
    /// Inspect local Markdown and estimate model jobs without starting a scan or changing the plan.
    #[arg(long, conflicts_with_all = ["status", "offset", "apply", "reconcile_interrupted"])]
    check: bool,
    /// Show progress and a page of the latest plan.
    #[arg(long, conflicts_with = "apply")]
    status: bool,
    /// Continue review at the next offset reported by `--status`.
    #[arg(long, requires = "status", conflicts_with = "apply", value_name = "N")]
    offset: Option<usize>,
    /// Submit the exact plan token after reviewing the proposed notes.
    #[arg(long, value_name = "TOKEN", value_parser = NonEmptyStringValueParser::new())]
    apply: Option<String>,
    /// Reconcile an interrupted pre-checkpoint scan after checking Run. Does not launch a scan.
    #[arg(long, conflicts_with_all = ["status", "offset", "apply"])]
    reconcile_interrupted: bool,
}

impl Args {
    fn rpc(&self) -> MarkdownMigrationArgs {
        MarkdownMigrationArgs {
            action: if self.status {
                "status"
            } else if self.apply.is_some() {
                "apply"
            } else if self.reconcile_interrupted {
                "reconcile_interrupted"
            } else {
                "scan"
            }
            .into(),
            plan: self.apply.clone(),
            offset: self.offset,
        }
    }
}

/// Contact the same authenticated resident and administrative method used by Hub.
pub(super) async fn run(
    cli: &Cli,
    settings: &ResidentSettings,
    socket: &Path,
    args: &Args,
) -> Result<()> {
    if args.check {
        let ws = crate::config::discover(
            cli.root.as_deref(),
            cli.index_dir.as_deref(),
            cli.workspace.as_deref(),
        )?;
        let report = crate::migration::inspect(&ws)?;
        let mut out = std::io::stdout().lock();
        if cli.json {
            writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
        } else {
            writeln!(
                out,
                "Local inventory for {}: {} files ({} skipped), {} sections, {} model jobs. Models: {}. No jobs started.",
                ws.name,
                report["files"],
                report["skipped_files"],
                report["sections"],
                report["classification_total"],
                report["models"]
            )?;
        }
        return Ok(());
    }
    let page = fetch(cli, args, async |request| {
        call(settings, socket, request)
            .await
            .map_err(|error| match error {
                ExchangeError::Absent => {
                    anyhow::anyhow!(
                        "agent-memory resident is not running at {}",
                        socket.display()
                    )
                }
                ExchangeError::Failed(error) => error,
            })
    })
    .await?;
    render(&mut std::io::stdout().lock(), &page, cli, args)
}

/// Resolve the cwd through the resident's status RPC, which works before the first build.
/// Migration itself keeps the administrative RPC's exact, name-only selection.
async fn fetch(
    cli: &Cli,
    args: &Args,
    exchange: impl AsyncFn(&Request) -> Result<Page>,
) -> Result<Page> {
    let request = |selection, method| Request {
        version: VERSION,
        selection,
        client: Some(PACKAGE_VERSION.into()),
        cursor: None,
        method,
    };
    let workspace = match &cli.workspace {
        Some(name) => name.clone(),
        None => {
            let status = exchange(&request(
                Selection {
                    workspace: None,
                    cwd: Some(cli.cwd()?),
                },
                Method::Status,
            ))
            .await
            .context("resolve the registered workspace for Markdown migration")?;
            status
                .data
                .as_ref()
                .and_then(|data| data.get("workspace"))
                .and_then(serde_json::Value::as_str)
                .filter(|name| valid_repo(name))
                .context("the resident status did not identify a workspace")?
                .to_owned()
        }
    };
    let rpc = args.rpc();
    let action = rpc.action.clone();
    let request = request(
        Selection {
            workspace: Some(workspace.clone()),
            cwd: None,
        },
        Method::MarkdownMigration(rpc),
    );
    exchange(&request)
        .await
        .with_context(|| format!("Markdown migration {action} for workspace {workspace:?}"))
}

/// Fields of the Hub review page needed by the terminal renderer.
#[derive(Deserialize)]
struct ReviewPage<'a> {
    workspace: &'a str,
    state: &'a str,
    failure: Option<&'a str>,
    section_limit: Option<usize>,
    plan: Option<&'a str>,
    can_scan: bool,
    can_apply: bool,
    files: usize,
    sections: usize,
    adds: usize,
    planned_writes: Option<usize>,
    classification_total: Option<usize>,
    classification_finished: Option<usize>,
    classification_sections_done: Option<usize>,
    classification_eta_seconds: Option<u64>,
    ordinary_live_capacity: Option<OrdinaryLiveCapacity>,
    duplicates: usize,
    review: usize,
    protected: usize,
    #[serde(borrow)]
    rows: Vec<ReviewRow<'a>>,
    next: Option<usize>,
}

#[derive(Deserialize)]
struct OrdinaryLiveCapacity {
    limit: u32,
    projected: u64,
    reached: bool,
}

#[derive(Deserialize)]
struct ReviewRow<'a> {
    repo: &'a str,
    path: &'a str,
    line: usize,
    heading: &'a str,
    category: &'a str,
    status: Option<&'a str>,
    title: &'a str,
    action: &'a str,
    reason: &'a str,
    note: Option<&'a str>,
    protected: bool,
}

fn render(out: &mut impl Write, page: &Page, cli: &Cli, args: &Args) -> Result<()> {
    let data = page
        .data
        .as_ref()
        .context("missing Markdown migration result")?;
    if let Some(error) = data.get("error").filter(|error| !error.is_null()) {
        bail!("Markdown migration refused: {error}");
    }
    if cli.json {
        serde_json::to_writer_pretty(&mut *out, data)?;
        writeln!(out)?;
        return Ok(());
    }

    // Deserialize from the Value to borrow its strings, including decoded control characters.
    let page = ReviewPage::deserialize(data).context("invalid Markdown migration result")?;
    let workspace = page.workspace;
    ensure!(valid_repo(workspace), "invalid migration workspace name");
    writeln!(out, "Markdown migration for {workspace} is {}.", page.state)?;
    writeln!(
        out,
        "{} files, {} sections | {} new note writes, {} duplicates, {} for review | {} protected files",
        page.files,
        page.sections,
        page.planned_writes.unwrap_or(page.adds),
        page.duplicates,
        page.review,
        page.protected,
    )?;
    if page.state == "running" {
        if let Some(done) = page
            .classification_sections_done
            .filter(|_| page.sections > 0)
        {
            writeln!(out, "Sections classified: {done}/{}", page.sections)?;
        }
        if let Some((done, total)) = page.classification_finished.zip(page.classification_total) {
            writeln!(out, "Model jobs finished: {done}/{total}")?;
        }
        if let Some(seconds) = page
            .classification_eta_seconds
            .filter(|&seconds| seconds > 0)
        {
            writeln!(out, "Estimated classification time remaining: {seconds} s")?;
        }
    }
    if let Some(capacity) = page
        .ordinary_live_capacity
        .filter(|capacity| capacity.reached)
    {
        writeln!(
            out,
            "Ordinary note capacity after this migration: {} / {} live notes.",
            capacity.projected, capacity.limit
        )?;
    }
    if let Some(stage) = page.failure {
        if stage == "quota" {
            writeln!(
                out,
                "Note write quota reached. Review the limits before applying this plan again. No rescan is needed."
            )?;
        } else {
            writeln!(out, "Failure stage: {stage:?}")?;
        }
        if let ("section_limit", Some(limit)) = (stage, page.section_limit) {
            writeln!(out, "Reduce the scan to at most {limit} sections.")?;
        }
    }
    if let Some(plan) = page.plan {
        // The server's plan token is a SHA-256 digest and appears in copyable commands.
        ensure!(
            plan.len() == 64 && plan.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid migration plan token"
        );
        writeln!(out, "Plan {plan}")?;
    }
    if args.status {
        for row in &page.rows {
            write!(out, "\n{:?}:{:?}:{}", row.repo, row.path, row.line)?;
            if !row.heading.is_empty() {
                write!(out, " {:?}", row.heading)?;
            }
            if row.protected {
                write!(out, " [protected]")?;
            }
            write!(out, "\n  {} {}", row.action, row.category)?;
            if let Some(status) = row.status {
                write!(out, " / {status}")?;
            }
            write!(out, " {:?}", row.title)?;
            if let Some(note) = row.note {
                write!(out, " -> {note}")?;
            }
            writeln!(out, "\n  {:?}", row.reason)?;
        }
    }

    let command = format!("agent-memory migrate --workspace={workspace}");
    let status = format!("{command} --status");
    if args.reconcile_interrupted {
        writeln!(
            out,
            "\nLegacy interruption reconciled. A new scan requires a separate command."
        )?;
    } else if !args.status || page.state == "running" {
        writeln!(out, "\nCheck progress with `{status}`.")?;
    } else if let Some(next) = page.next {
        writeln!(out, "\nContinue review with `{status} --offset {next}`.")?;
    } else if page.can_apply {
        let plan = page.plan.context("missing migration plan token")?;
        writeln!(
            out,
            "\nAfter reviewing all pages, apply with `{command} --apply {plan}`."
        )?;
    } else if page.failure == Some("legacy_interrupted") {
        writeln!(
            out,
            "\nThe service owner can review the prior Run jobs and use `{command} --reconcile-interrupted`."
        )?;
    } else if !page.can_scan {
        writeln!(
            out,
            "\nCheck the workspace's migration policy, notes settings, and Agent Run access."
        )?;
    } else if matches!(page.state, "idle" | "failed") {
        writeln!(out, "\nStart a scan with `{command}`.")?;
    } else if page.state == "ready" {
        writeln!(
            out,
            "\nReview the flagged sections directly in their source files."
        )?;
    }
    if cli.service_config.is_some() {
        writeln!(
            out,
            "Reuse your --service-config option for follow-up commands."
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use clap::Parser;
    use serde_json::{Value, json};

    use super::*;
    use crate::Operation;

    fn args(cli: &Cli) -> Result<&Args> {
        match &cli.command {
            Operation::Migrate(args) => Ok(args),
            _ => bail!("expected a migrate command"),
        }
    }

    #[test]
    fn local_check_cannot_launch_or_apply() {
        for other in ["--apply=abc", "--status", "--reconcile-interrupted"] {
            assert!(Cli::try_parse_from(["agent-memory", "migrate", "--check", other]).is_err());
        }
    }

    #[test]
    fn legacy_reconciliation_has_its_own_action() -> Result<()> {
        let cli = Cli::try_parse_from(["agent-memory", "migrate", "--reconcile-interrupted"])?;
        let rpc = args(&cli)?.rpc();
        assert_eq!(rpc.action, "reconcile_interrupted");
        assert!(rpc.plan.is_none() && rpc.offset.is_none());
        assert!(
            Cli::try_parse_from([
                "agent-memory",
                "migrate",
                "--reconcile-interrupted",
                "--status"
            ])
            .is_err()
        );
        Ok(())
    }

    /// Registration serves cwd status while its first build is still pending.
    #[tokio::test]
    async fn default_scan_resolves_registered_cwd_before_first_build() -> Result<()> {
        let cli = Cli::try_parse_from(["agent-memory", "migrate"])?;
        let exchanges = Cell::new(0);
        let cwd = cli.cwd()?;
        fetch(&cli, args(&cli)?, async |request| {
            assert_eq!(request.cursor, None);
            match exchanges.replace(exchanges.get() + 1) {
                0 => {
                    assert!(matches!(request.method, Method::Status));
                    assert_eq!(request.selection.workspace, None);
                    assert_eq!(request.selection.cwd.as_deref(), Some(cwd.as_path()));
                    Ok(Page {
                        text: "Workspace docs\nService building\nNo completed build yet.\n".into(),
                        cursor: None,
                        data: Some(json!({"workspace": "docs", "service": "building"})),
                    })
                }
                1 => {
                    assert_eq!(request.selection.workspace.as_deref(), Some("docs"));
                    assert_eq!(request.selection.cwd, None);
                    let Method::MarkdownMigration(rpc) = &request.method else {
                        bail!("expected MarkdownMigration RPC");
                    };
                    assert_eq!(rpc.action, "scan");
                    assert_eq!(rpc.plan, None);
                    assert_eq!(rpc.offset, None);
                    Ok(review_page())
                }
                _ => bail!("unexpected RPC"),
            }
        })
        .await?;
        assert_eq!(exchanges.get(), 2);
        Ok(())
    }

    /// An exact workspace skips discovery. Paging reaches the RPC only for a status request.
    #[tokio::test]
    async fn named_status_and_apply_use_exact_migration_rpc() -> Result<()> {
        for (flags, action, plan, offset) in [
            (["--status", "--offset", "12"], "status", None, Some(12)),
            (
                ["--apply", "exact-token", "--json"],
                "apply",
                Some("exact-token"),
                None,
            ),
        ] {
            let cli = Cli::try_parse_from(
                ["agent-memory", "migrate", "--workspace", "docs"]
                    .into_iter()
                    .chain(flags),
            )?;
            fetch(&cli, args(&cli)?, async |request| {
                assert_eq!(request.selection.workspace.as_deref(), Some("docs"));
                assert_eq!(request.selection.cwd, None);
                assert_eq!(request.cursor, None);
                let Method::MarkdownMigration(rpc) = &request.method else {
                    bail!("expected MarkdownMigration RPC");
                };
                assert_eq!(rpc.action, action);
                assert_eq!(rpc.plan.as_deref(), plan);
                assert_eq!(rpc.offset, offset);
                Ok(review_page())
            })
            .await?;
        }
        Ok(())
    }

    #[test]
    fn parse_rejects_ambiguous_migration_flags() {
        for flags in [
            &["--status", "--apply", "token"][..],
            &["--offset", "2"],
            &["--apply", "token", "--offset", "2"],
            &["--apply"],
            &["--apply", ""],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["agent-memory", "migrate"]
                        .into_iter()
                        .chain(flags.iter().copied())
                )
                .is_err()
            );
        }
    }

    #[test]
    fn status_renders_rows_and_continuation_then_explicit_apply() -> Result<()> {
        let cli = Cli::try_parse_from(["agent-memory", "migrate", "--status"])?;
        let page = review_page();
        let mut output = Vec::new();
        render(&mut output, &page, &cli, args(&cli)?)?;
        let text = String::from_utf8(output)?;
        assert!(text.contains("\"repo\":\"design.md\":5 \"Retry policy\" [protected]"));
        assert!(text.contains("duplicate document / spec \"Retry policy\" -> note-7"));
        assert!(text.contains("--status --offset 1"));
        assert!(!text.contains("--apply"));

        let mut last = page;
        last.data.as_mut().context("missing test page")?["next"] = Value::Null;
        let mut output = Vec::new();
        render(&mut output, &last, &cli, args(&cli)?)?;
        assert!(String::from_utf8(output)?.contains(&format!("--apply {}", "a".repeat(64))));

        let cli = Cli::try_parse_from(["agent-memory", "migrate", "--status", "--json"])?;
        let mut output = Vec::new();
        render(&mut output, &last, &cli, args(&cli)?)?;
        assert_eq!(Some(serde_json::from_slice::<Value>(&output)?), last.data);
        Ok(())
    }

    fn review_page() -> Page {
        Page {
            text: "Markdown migration".into(),
            cursor: None,
            data: Some(json!({
                "workspace": "docs", "state": "ready", "plan": "a".repeat(64),
                "can_scan": true, "can_apply": true, "files": 1, "sections": 2,
                "adds": 1, "duplicates": 1, "review": 0, "protected": 1,
                "rows": [{"repo": "repo", "path": "design.md", "line": 5,
                    "heading": "Retry policy", "category": "document", "status": "spec",
                    "title": "Retry policy", "action": "duplicate", "reason": "Exact match",
                    "note": "note-7", "protected": true}],
                "next": 1, "error": null
            })),
        }
    }
}
