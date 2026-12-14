//! Client for a workspace's manual note write mode, through the administrative settings RPC.

use std::{io::Write, path::Path};

use agent_memory_core::reference::valid_repo;
use agent_memory_mcp::{ExchangeError, Method, Page, Request, ResidentError, Selection};
use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Cli, PACKAGE_VERSION, VERSION, call, config::ResidentSettings};

/// `agent-memory mode` actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Action {
    /// Suspend the hourly and daily rate quotas for ordinary note writes until `default`.
    Migration,
    /// Enforce every quota again. Writes made in migration mode stay uncharged.
    Default,
    /// Show the mode, rate quotas and metered usage without changing anything.
    Status,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Migration => "migration",
            Self::Default => "default",
            Self::Status => "status",
        }
    }

    /// The `workspace_settings` arguments. A switch is absolute and needs no revision.
    fn arguments(self) -> Value {
        match self {
            Self::Status => json!({"action": "get"}),
            Self::Migration | Self::Default => json!({"action": "mode", "mode": self.name()}),
        }
    }
}

/// Contact the authenticated resident with the same administrative method Hub uses.
pub(super) async fn run(
    cli: &Cli,
    settings: &ResidentSettings,
    socket: &Path,
    action: Action,
) -> Result<()> {
    let page = fetch(cli, action, async |request| {
        call(settings, socket, request)
            .await
            .map_err(|error| match error {
                ExchangeError::Absent => anyhow::anyhow!(
                    "agent-memory resident is not running at {}",
                    socket.display()
                ),
                ExchangeError::Failed(error) => error,
            })
    })
    .await
    .map_err(explain)?;
    render(&mut std::io::stdout().lock(), &page, cli.json)
}

/// Resolve the cwd through the resident's status RPC, which works before the first build,
/// then send the settings request with the RPC's exact, name-only selection.
async fn fetch(
    cli: &Cli,
    action: Action,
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
            .context("resolve the registered workspace of the working directory")?;
            status
                .data
                .as_ref()
                .and_then(|data| data.get("workspace"))
                .and_then(Value::as_str)
                .filter(|name| valid_repo(name))
                .context("the resident status did not identify a workspace")?
                .to_owned()
        }
    };
    exchange(&request(
        Selection {
            workspace: Some(workspace.clone()),
            cwd: None,
        },
        Method::WorkspaceSettings(action.arguments()),
    ))
    .await
    .with_context(|| format!("workspace mode {} for {workspace:?}", action.name()))
}

/// Add the operator's next step to the refusals this command can meet.
fn explain(error: anyhow::Error) -> anyhow::Error {
    let hint = match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ResidentError>())
    {
        Some(ResidentError::Unauthorized) => {
            "only the service owner or its Hub delegate may read or switch the mode"
        }
        Some(ResidentError::SettingsUnavailable) => {
            "the resident must run with an explicit --service-config or AGENT_MEMORY_CONFIG"
        }
        _ => return error,
    };
    error.context(hint)
}

/// Print the settings page: the JSON with `--json`, else a summary. Only the explicit
/// `migration_mode` flag selects the mode; a configured 0 rate stays a real limit.
fn render(out: &mut impl Write, page: &Page, json_output: bool) -> Result<()> {
    let data = page
        .data
        .as_ref()
        .context("missing workspace settings result")?;
    if json_output {
        serde_json::to_writer_pretty(&mut *out, data)?;
        writeln!(out)?;
        return Ok(());
    }
    let workspace = data["workspace"]
        .as_str()
        .filter(|name| valid_repo(name))
        .context("invalid workspace name")?;
    let migration = data.get("migration_mode").and_then(Value::as_bool) == Some(true);
    let number = |value: &Value| value.as_u64().map_or_else(|| "?".into(), |n| n.to_string());
    let (base, usage) = (&data["base"], &data["usage"]);
    let rate = |key: &str| format!("{}/{}", number(&usage[key]), number(&base[key]));
    if migration {
        writeln!(
            out,
            "Workspace {workspace} is in migration mode until switched back. Ordinary note \
             writes skip the hourly and daily rate quotas and are not charged to them. Storage, \
             size and validation limits still apply."
        )?;
    } else {
        writeln!(
            out,
            "Workspace {workspace} is in the default mode. Every note quota applies."
        )?;
    }
    writeln!(
        out,
        "Metered usage{}: {} adds and {} changes in the busiest author's hour, {} adds in 24 hours.",
        if migration {
            " after switching back"
        } else {
            ""
        },
        rate("adds_per_hour"),
        rate("mutations_per_hour"),
        rate("adds_per_day"),
    )?;
    writeln!(
        out,
        "Live notes {}, unverified {}.",
        rate("max_live"),
        rate("max_unverified")
    )?;
    let (next, purpose) = if migration {
        ("default", "Restore every quota with")
    } else {
        ("migration", "Before a bulk write, run")
    };
    writeln!(
        out,
        "{purpose} `agent-memory mode {next} --workspace={workspace}`."
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, path::PathBuf};

    use agent_memory_core::redact::Redactor;
    use anyhow::bail;
    use clap::Parser;

    use super::*;
    use crate::{
        Operation, config,
        notes::{Caller, Writer},
    };

    fn action(cli: &Cli) -> Result<Action> {
        match &cli.command {
            Operation::Mode { action, .. } => Ok(*action),
            _ => bail!("expected a mode command"),
        }
    }

    fn settings_page(data: Value) -> Page {
        Page {
            text: "Workspace note limits".into(),
            cursor: None,
            data: Some(data),
        }
    }

    #[test]
    fn parse_accepts_only_the_three_actions() -> Result<()> {
        for (word, expected) in [
            ("migration", Action::Migration),
            ("default", Action::Default),
            ("status", Action::Status),
        ] {
            let cli = Cli::try_parse_from(["agent-memory", "mode", word])?;
            assert_eq!(action(&cli)?, expected);
        }
        for args in [
            &["mode"][..],
            &["mode", "bulk"],
            &["mode", "scan"],
            &["mode", "migration", "--hours", "4"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("agent-memory").chain(args.iter().copied()))
                    .is_err()
            );
        }
        Ok(())
    }

    /// Without `--workspace`, the cwd resolves through status; the settings RPC then uses
    /// the exact name only and carries an absolute switch without a revision.
    #[tokio::test]
    async fn cwd_selection_resolves_then_switches_by_name() -> Result<()> {
        let cli = Cli::try_parse_from(["agent-memory", "mode", "migration"])?;
        let cwd = cli.cwd()?;
        let exchanges = Cell::new(0);
        fetch(&cli, action(&cli)?, async |request| {
            assert_eq!(request.cursor, None);
            match exchanges.replace(exchanges.get() + 1) {
                0 => {
                    assert!(matches!(request.method, Method::Status));
                    assert_eq!(request.selection.workspace, None);
                    assert_eq!(request.selection.cwd.as_deref(), Some(cwd.as_path()));
                    Ok(settings_page(
                        json!({"workspace": "docs", "service": "building"}),
                    ))
                }
                1 => {
                    assert_eq!(request.selection.workspace.as_deref(), Some("docs"));
                    assert_eq!(request.selection.cwd, None);
                    let Method::WorkspaceSettings(args) = &request.method else {
                        bail!("expected the workspace settings RPC");
                    };
                    assert_eq!(args, &json!({"action": "mode", "mode": "migration"}));
                    Ok(settings_page(json!({"workspace": "docs"})))
                }
                _ => bail!("unexpected RPC"),
            }
        })
        .await?;
        assert_eq!(exchanges.get(), 2);
        Ok(())
    }

    /// An explicit workspace skips discovery for every action.
    #[tokio::test]
    async fn explicit_selection_skips_discovery() -> Result<()> {
        for (word, arguments) in [
            ("status", json!({"action": "get"})),
            ("default", json!({"action": "mode", "mode": "default"})),
        ] {
            let cli = Cli::try_parse_from(["agent-memory", "mode", word, "--workspace", "docs"])?;
            let exchanges = Cell::new(0);
            fetch(&cli, action(&cli)?, async |request| {
                exchanges.set(exchanges.get() + 1);
                assert_eq!(request.selection.workspace.as_deref(), Some("docs"));
                assert_eq!(request.selection.cwd, None);
                let Method::WorkspaceSettings(args) = &request.method else {
                    bail!("expected the workspace settings RPC");
                };
                assert_eq!(args, &arguments);
                Ok(settings_page(json!({"workspace": "docs"})))
            })
            .await?;
            assert_eq!(exchanges.get(), 1);
        }
        Ok(())
    }

    /// The text follows the explicit flag only. A configured 0 in the default mode is a
    /// real limit, and `--json` prints the page unchanged.
    #[test]
    fn render_reads_only_the_explicit_flag() -> Result<()> {
        let limits = json!({
            "adds_per_hour": 20, "mutations_per_hour": 60, "adds_per_day": 0,
            "max_live": 5000, "max_unverified": 300
        });
        let usage = json!({
            "adds_per_hour": 2, "mutations_per_hour": 3, "adds_per_day": 4,
            "max_live": 5, "max_unverified": 1, "hour_release_ms": null, "day_release_ms": null
        });
        let default = json!({
            "workspace": "docs", "revision": "r", "defaults": limits, "base": limits,
            "effective": limits, "expires_at_ms": null, "usage": usage
        });
        let mut text = Vec::new();
        render(&mut text, &settings_page(default.clone()), false)?;
        let text = String::from_utf8(text)?;
        assert!(text.contains("default mode"));
        assert!(text.contains("2/20 adds and 3/60 changes"));
        assert!(text.contains("4/0 adds in 24 hours"));
        assert!(text.contains("`agent-memory mode migration --workspace=docs`"));

        let mut migration = default;
        migration["migration_mode"] = json!(true);
        migration["effective"]["adds_per_hour"] = json!(0);
        let mut text = Vec::new();
        render(&mut text, &settings_page(migration.clone()), false)?;
        let text = String::from_utf8(text)?;
        assert!(text.contains("migration mode until switched back"));
        assert!(text.contains("Metered usage after switching back: 2/20 adds"));
        assert!(text.contains("`agent-memory mode default --workspace=docs`"));

        let mut json_text = Vec::new();
        render(&mut json_text, &settings_page(migration.clone()), true)?;
        assert_eq!(serde_json::from_slice::<Value>(&json_text)?, migration);
        Ok(())
    }

    /// The administrative refusals name the operator's next step.
    #[test]
    fn refusals_explain_the_settings_path() {
        let unauthorized =
            explain(anyhow::Error::from(ResidentError::Unauthorized).context("mode"));
        assert!(format!("{unauthorized:#}").contains("service owner or its Hub delegate"));
        let unavailable = explain(ResidentError::SettingsUnavailable.into());
        assert!(format!("{unavailable:#}").contains("--service-config"));
    }

    /// A workspace with an explicit service config and resident state, as served.
    struct Served {
        _temp: tempfile::TempDir,
        service: PathBuf,
        workspaces: Vec<config::Workspace>,
    }

    impl Served {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let service = temp.path().join("service.toml");
            let state = serde_json::to_string(&temp.path().join("state"))?;
            std::fs::write(
                &service,
                format!(
                    "[service]\nstate_dir = {state}\n[notes]\nadds_per_hour = 2\nmutations_per_hour = 3\nadds_per_day = 4\n"
                ),
            )?;
            let mut workspaces = Vec::new();
            for name in ["bulk", "other"] {
                let root = temp.path().join(name);
                std::fs::create_dir(&root)?;
                config::init(
                    Some(&root),
                    None,
                    config::InitOptions {
                        name: Some(name),
                        embeddings: Some(false),
                        exclude: false,
                    },
                )?;
                workspaces.push(config::discover(Some(&root), None, None)?);
            }
            Ok(Self {
                _temp: temp,
                service,
                workspaces,
            })
        }

        fn settings(&self, index: usize, arguments: Value) -> Result<Value> {
            crate::limit_settings::handle(&self.workspaces[index], Some(&self.service), &arguments)
        }

        /// Send one wire note method as an ordinary, non-owner peer through a fresh
        /// writer that reloads the limits like the resident, as after a restart.
        fn write(&self, index: usize, request: Value) -> Result<Value> {
            let workspace = &self.workspaces[index];
            Writer::default()
                .write(
                    workspace,
                    || {
                        Ok((
                            Redactor::with_key(None)?,
                            config::notes_limits(workspace, Some(&self.service))?,
                        ))
                    },
                    serde_json::from_value(request)?,
                    Caller {
                        uid: 1001,
                        owner: 1000,
                        run_home: None,
                        scheduler: false,
                        #[cfg(target_os = "linux")]
                        peer: None,
                    },
                )?
                .data
                .context("note result data")
        }
    }

    fn add(title: &str) -> Value {
        json!({"method": "note_add", "arguments": {
            "category": "fact", "title": title, "body": format!("{title} holds.")
        }})
    }

    fn add_batch(key: &str, count: usize) -> Value {
        let items: Vec<Value> = (0..count)
            .map(|index| {
                json!({"key": format!("k{index}"), "note": {
                    "category": "fact", "title": format!("{key} item {index}"),
                    "body": format!("{key} item {index} holds.")
                }})
            })
            .collect();
        json!({"method": "note_add_batch", "arguments": {
            "idempotency_key": key, "items": items, "dry_run": false
        }})
    }

    /// Ordinary single and batch writes in one workspace bypass only the rate quotas while
    /// its persistent mode is on. Restoring charges just the earlier writes, and another
    /// workspace keeps every quota.
    #[test]
    fn mode_suspends_ordinary_rates_and_restores_prior_accounting() -> Result<()> {
        let served = Served::new()?;
        let prior = served.write(0, add("Prior write"))?;
        assert!(prior["error"].is_null(), "{prior}");

        let page = served.settings(0, Action::Migration.arguments())?;
        assert_eq!(page["migration_mode"], true);
        let bulk = served.write(0, add_batch("import-1", 6))?;
        assert!(bulk["error"].is_null(), "{bulk}");
        for index in 0..3 {
            let single = served.write(0, add(&format!("Bulk single {index}")))?;
            assert!(single["error"].is_null(), "{single}");
            assert!(single["quota"].is_null());
        }
        let invalid = served.write(0, add(""))?;
        assert_eq!(invalid["error"]["code"], "note_invalid");
        let other = served.write(1, add_batch("other-1", 3))?;
        assert_eq!(other["error"]["code"], "note_quota");
        let batch = bulk["batch"].as_str().context("bulk batch id")?;
        let undone = served.write(
            0,
            json!({"method": "note_undo", "arguments": {"batch": batch}}),
        )?;
        assert!(undone["error"].is_null(), "{undone}");

        // The mode survives a fresh settings read, like a resident restart.
        let status = served.settings(0, Action::Status.arguments())?;
        assert_eq!(status["migration_mode"], true);
        assert_eq!(status["usage"]["adds_per_day"], 1);
        assert_eq!(status["usage"]["mutations_per_hour"], 1);
        assert_eq!(status["usage"]["max_live"], 4);

        let restored = served.settings(0, Action::Default.arguments())?;
        assert!(restored.get("migration_mode").is_none());
        assert_eq!(restored["effective"], restored["base"]);
        assert_eq!(restored["usage"]["adds_per_hour"], 1);
        assert_eq!(restored["usage"]["mutations_per_hour"], 1);
        let second = served.write(0, add("Second ordinary write"))?;
        assert!(second["error"].is_null(), "{second}");
        let refused = served.write(0, add("Third ordinary write"))?;
        assert_eq!(refused["error"]["code"], "note_quota");

        // Re-entry lifts the cap again without charging the new writes.
        served.settings(0, Action::Migration.arguments())?;
        let again = served.write(0, add("Re-entered write"))?;
        assert!(again["error"].is_null(), "{again}");
        let restored = served.settings(0, Action::Default.arguments())?;
        assert_eq!(restored["usage"]["adds_per_hour"], 2);
        Ok(())
    }
}
