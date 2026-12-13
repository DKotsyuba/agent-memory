//! Read-only admission check for the scheduled Codex consolidation job.

use std::{
    io::{ErrorKind, Read},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::{Deserialize, de::IgnoredAny};

const ACCOUNT: &str = "codex-native";
const MODEL: &str = "gpt-6.2-sol";
const PAID_NIGHTLY_WORKSPACE: &str = "agent-mcp";
/// Collector source that reports only the weekly Codex plan window.
const WEEKLY_ONLY_SOURCE: &str = "codex-appserver";
const MIN_REMAINING: f64 = 30.0;
const TIMEOUT: Duration = Duration::from_secs(6);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_OUTPUT: usize = 256 * 1024;

/// Check the pinned native Codex budget for the provisioned nightly workspace.
///
/// Only agent-mcp may use existing paid credits after plan exhaustion. This
/// point-in-time read neither reserves capacity nor changes provider billing.
pub(crate) fn check(workspace: &str) -> Result<()> {
    let started_at = unix_now()?;
    let output = read_limits()?;
    let snapshot = parse_snapshot(&output)?;
    snapshot.validate(workspace, started_at, unix_now()?)
}

fn unix_now() -> Result<f64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("invalid clock for consolidation quota")?
        .as_secs_f64())
}

fn read_limits() -> Result<Vec<u8>> {
    let deadline = Instant::now() + TIMEOUT;
    let mut child = Command::new("/usr/local/bin/agent-quota")
        .args([
            "limits",
            "--socket",
            "/run/agent-quota/quota.sock",
            "--server-uid",
            "999",
            "--account",
            ACCOUNT,
            "--model",
            MODEL,
        ])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot launch consolidation quota check")?;
    let output = collect_output(&mut child, deadline);
    if output.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

fn collect_output(child: &mut Child, deadline: Instant) -> Result<Vec<u8>> {
    let mut stdout = child.stdout.take().context("missing quota output pipe")?;
    let flags = fcntl_getfl(&stdout).context("cannot inspect quota output pipe")?;
    fcntl_setfl(&stdout, flags | OFlags::NONBLOCK).context("cannot configure quota output pipe")?;
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut eof = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "consolidation quota check timed out");
        if eof {
            if let Some(status) = child.try_wait().context("cannot wait for quota check")? {
                ensure!(status.success(), "consolidation quota check failed");
                return Ok(output);
            }
        } else {
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    continue;
                }
                Ok(count) => {
                    ensure!(
                        output.len() + count <= MAX_OUTPUT,
                        "consolidation quota output is too large"
                    );
                    output.extend_from_slice(&buffer[..count]);
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("cannot read consolidation quota"),
            }
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

// Agent Quota's snapshot schema v2 has optional display and identity fields.
// Deserialize admission evidence directly so duplicate decision fields fail and
// surplus metadata is discarded. Serde errors may quote input and stay private.
fn parse_snapshot(output: &[u8]) -> Result<Snapshot> {
    serde_json::from_slice(output)
        .map_err(|_| anyhow::anyhow!("invalid consolidation quota snapshot"))
}

#[derive(Deserialize)]
struct Snapshot {
    schema_version: u32,
    evaluated_at: f64,
    coverage: Coverage,
    accounts: [Account; 1],
}

#[derive(Deserialize)]
struct Coverage {
    state: String,
    unobserved: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
struct Account {
    account: String,
    #[serde(default)]
    observe_only: bool,
    #[serde(default)]
    probe_failures: Vec<IgnoredAny>,
    models: [Model; 1],
    windows: Vec<Window>,
    latches: Vec<Latch>,
    credit_balance: PaidBalance,
}

#[derive(Deserialize)]
struct Model {
    provider: String,
    model: String,
    native_model: String,
    state: String,
    state_validity: StateValidity,
    newest_observed_at: f64,
    remaining_percent: f64,
    pools: [String; 1],
}

#[derive(Deserialize)]
struct StateValidity {
    kind: String,
    at: f64,
}

#[derive(Deserialize)]
struct Window {
    runtime: String,
    lane: String,
    pool: String,
    source: String,
    window: String,
    target: String,
    models: Vec<String>,
    observed_at: f64,
    valid_until: f64,
    last_remaining_percent: f64,
    last_reset_at: f64,
    forecast: Forecast,
}

#[derive(Deserialize)]
struct Forecast {
    known: bool,
    remaining_percent: f64,
    reset_at: f64,
    observed_at: f64,
}

#[derive(Deserialize)]
struct Latch {
    active: bool,
}

#[derive(Deserialize)]
struct PaidBalance {
    has_credits: bool,
    unlimited: bool,
    balance: String,
}

impl Snapshot {
    fn validate(&self, workspace: &str, started_at: f64, now: f64) -> Result<()> {
        ensure!(
            self.schema_version == 2,
            "unsupported quota snapshot schema"
        );
        ensure!(
            started_at <= self.evaluated_at && self.evaluated_at <= now,
            "consolidation quota snapshot is outside the request time"
        );
        ensure!(
            self.coverage.state == "complete" && self.coverage.unobserved.is_empty(),
            "consolidation quota coverage is incomplete"
        );
        let [account] = &self.accounts;
        account.validate(workspace, self.evaluated_at, now)
    }
}

impl Account {
    fn validate(&self, workspace: &str, evaluated_at: f64, now: f64) -> Result<()> {
        ensure!(
            self.account == ACCOUNT && !self.observe_only,
            "unexpected consolidation quota account scope"
        );
        ensure!(
            self.probe_failures.is_empty(),
            "consolidation quota has a probe failure"
        );
        // The account balance is separate from the banked reset inventory.
        // Schema v2 exports the latest stored paid balance without its own clock.
        let paid_available = self.credit_balance.available()?;
        let [model] = &self.models;
        ensure!(
            model.provider == "codex" && model.model == MODEL && model.native_model == MODEL,
            "unexpected consolidation quota model scope"
        );
        // Quota v2 derives the model state and its validity boundary together.
        // Check the physical windows separately for Memory's same-sample policy.
        ensure!(
            model.state_validity.kind == "until"
                && now < model.state_validity.at
                && valid_percent(model.remaining_percent),
            "consolidation quota model evidence is stale or unknown"
        );
        let windows = self.scoped_windows(workspace, model)?;
        for window in &windows {
            window.validate(evaluated_at, now)?;
        }
        let plan_exhausted = windows
            .iter()
            .any(|window| window.last_remaining_percent == 0.0);
        if plan_exhausted {
            ensure!(
                model.state == "exhausted" && model.remaining_percent == 0.0,
                "inconsistent consolidation plan exhaustion"
            );
        } else {
            ensure!(
                model.state == "known"
                    && model.remaining_percent > 0.0
                    && self.latches.iter().all(|latch| !latch.active),
                "inconsistent consolidation plan availability"
            );
        }

        if workspace == PAID_NIGHTLY_WORKSPACE {
            ensure!(
                !plan_exhausted || paid_available,
                "consolidation plan and paid credits are exhausted"
            );
        } else {
            ensure!(!paid_available, "paid quota credit is available");
            ensure!(
                model.remaining_percent > MIN_REMAINING
                    && windows.iter().all(|window| {
                        window.last_remaining_percent > MIN_REMAINING
                            && window.forecast.remaining_percent > MIN_REMAINING
                    }),
                "consolidation quota lacks plan headroom"
            );
        }
        Ok(())
    }

    /// Select the plan windows that belong to the scoped model observation.
    ///
    /// The collector normally reports the five-hour and seven-day windows from
    /// one response. Quota CLI v2 may report only a fresh seven-day window for
    /// `codex-appserver`; that shape is accepted for the paid nightly workspace
    /// alone, so other workspaces keep requiring both plan windows.
    fn scoped_windows(&self, workspace: &str, model: &Model) -> Result<Vec<&Window>> {
        match self.windows.as_slice() {
            [first, second] => {
                ensure!(
                    matches!(
                        (first.window.as_str(), second.window.as_str()),
                        ("five_hour", "seven_day") | ("seven_day", "five_hour")
                    ),
                    "expected the five-hour and seven-day Codex plan windows"
                );
                // Require one matching physical pool, source, and observation.
                ensure!(
                    model.pools[0] == first.pool
                        && first.pool == second.pool
                        && first.source == second.source
                        && first.observed_at == second.observed_at
                        && first.observed_at == model.newest_observed_at,
                    "consolidation quota windows do not share the scoped observation"
                );
                Ok(vec![first, second])
            }
            [weekly] if workspace == PAID_NIGHTLY_WORKSPACE => {
                ensure!(
                    weekly.window == "seven_day"
                        && weekly.source == WEEKLY_ONLY_SOURCE
                        && model.pools[0] == weekly.pool
                        && weekly.observed_at == model.newest_observed_at,
                    "consolidation quota weekly window does not match the scoped observation"
                );
                Ok(vec![weekly])
            }
            _ => anyhow::bail!("expected the five-hour and seven-day Codex plan windows"),
        }
    }
}

impl Window {
    fn validate(&self, evaluated_at: f64, now: f64) -> Result<()> {
        ensure!(
            self.runtime == "codex"
                && self.target == ACCOUNT
                && self.models.iter().any(|model| model == MODEL)
                && !self.lane.is_empty()
                && !self.source.is_empty()
                && self.pool == format!("{ACCOUNT}::{}", self.lane),
            "unexpected consolidation quota window scope"
        );
        ensure!(
            self.forecast.known
                && 0.0 <= self.observed_at
                && self.observed_at <= evaluated_at
                && self.forecast.observed_at == self.observed_at
                && now < self.valid_until
                && now < self.last_reset_at
                && self.forecast.reset_at == self.last_reset_at,
            "consolidation quota window evidence is stale or unknown"
        );
        ensure!(
            valid_percent(self.last_remaining_percent)
                && valid_percent(self.forecast.remaining_percent)
                && (self.last_remaining_percent == 0.0) == (self.forecast.remaining_percent == 0.0),
            "consolidation quota window has inconsistent remaining capacity"
        );
        Ok(())
    }
}

fn valid_percent(remaining: f64) -> bool {
    (0.0..=100.0).contains(&remaining)
}

impl PaidBalance {
    fn available(&self) -> Result<bool> {
        ensure!(
            self.balance.len() <= 128,
            "invalid paid quota credit amount"
        );
        // Check the exact decimal representation used by the provider.
        let negative = self.balance.starts_with('-');
        let amount = self.balance.strip_prefix('-').unwrap_or(&self.balance);
        let digits =
            |part: &str| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit());
        let valid = match amount.split_once('.') {
            Some((whole, fraction)) => digits(whole) && digits(fraction),
            None => digits(amount),
        };
        ensure!(valid, "invalid paid quota credit amount");
        let positive = !negative && amount.bytes().any(|digit| matches!(digit, b'1'..=b'9'));
        ensure!(
            !self.unlimited && self.has_credits == positive,
            "paid quota credit balance is unknown or inconsistent"
        );
        Ok(positive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const STARTED: f64 = 10_000.0;
    const NOW: f64 = 10_002.0;

    fn snapshot() -> Value {
        let window = |name, reset_at| {
            json!({
                "runtime": "codex", "lane": "codex", "pool": "codex-native::codex",
                "source": "synthetic-collector", "window": name, "target": ACCOUNT,
                "models": [MODEL, "synthetic-shared-model"],
                "observed_at": 9_900.0, "valid_until": 10_100.0,
                "last_remaining_percent": 73.0, "last_reset_at": reset_at,
                "forecast": {
                    "known": true, "remaining_percent": 73.0, "observed_at": 9_900.0,
                    "reset_at": reset_at
                }
            })
        };
        json!({
            "schema_version": 2, "evaluated_at": 10_001.0,
            "coverage": {"state": "complete", "unobserved": []},
            "accounts": [{
                "account": ACCOUNT,
                "models": [{
                    "provider": "codex", "model": MODEL, "native_model": MODEL,
                    "state": "known",
                    "state_validity": {"kind": "until", "at": 10_100.0},
                    "newest_observed_at": 9_900.0, "remaining_percent": 73.0,
                    "pools": ["codex-native::codex"]
                }],
                "windows": [window("five_hour", 18_000.0), window("seven_day", 130_000.0)],
                "latches": [{"active": false}],
                "credit_balance": {"has_credits": false, "unlimited": false, "balance": "0.00"},
                "identity": {"email": "synthetic@example.invalid"}
            }]
        })
    }

    fn validate(value: &Value) -> Result<()> {
        validate_for("synthetic-other-workspace", value)
    }

    fn validate_for(workspace: &str, value: &Value) -> Result<()> {
        parse_snapshot(value.to_string().as_bytes())?.validate(workspace, STARTED, NOW)
    }

    fn rejects(pointer: &str, value: Value) -> Result<()> {
        let mut candidate = snapshot();
        *candidate
            .pointer_mut(pointer)
            .context("missing test field")? = value;
        assert!(validate(&candidate).is_err(), "accepted invalid {pointer}");
        Ok(())
    }

    #[test]
    fn allows_current_scoped_plan_with_no_paid_credit() -> Result<()> {
        let mut candidate = snapshot();
        validate(&candidate)?;
        candidate["accounts"][0]["windows"][1]["last_remaining_percent"] = json!(30.01);
        candidate["accounts"][0]["windows"][1]["forecast"]["remaining_percent"] = json!(30.01);
        candidate["accounts"][0]["credit_balance"]["balance"] = json!("-0.01");
        validate(&candidate)
    }

    #[test]
    fn rejects_wrong_scope_and_unknown_coverage() -> Result<()> {
        for (pointer, value) in [
            ("/schema_version", json!(3)),
            ("/coverage/state", json!("partial")),
            ("/coverage/unobserved", json!([{}])),
            ("/accounts", json!([])),
            ("/accounts/0/account", json!("synthetic-other-account")),
            ("/accounts/0/models/0/pools", json!(["codex-native::other"])),
            ("/accounts/0/models", json!([])),
            ("/accounts/0/models/0/provider", json!("synthetic-provider")),
            ("/accounts/0/models/0/native_model", json!("synthetic-lane")),
            ("/accounts/0/models/0/model", json!("synthetic-alias")),
            ("/accounts/0/windows/0/runtime", json!("synthetic-provider")),
            ("/accounts/0/windows/0/target", json!(null)),
            ("/accounts/0/windows/0/models", json!(["synthetic-model"])),
            (
                "/accounts/0/windows/0/source",
                json!("synthetic-other-source"),
            ),
            ("/accounts/0/windows/0/pool", json!("codex-native::other")),
            ("/accounts/0/windows/1/window", json!("five_hour")),
            ("/accounts/0/windows/1/window", json!("min60")),
            ("/accounts/0/windows", json!([])),
        ] {
            rejects(pointer, value)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_stale_and_insufficient_plan_evidence() -> Result<()> {
        for (pointer, value) in [
            ("/evaluated_at", json!(STARTED - 1.0)),
            ("/evaluated_at", json!(NOW + 1.0)),
            ("/accounts/0/latches/0/active", json!(true)),
            ("/accounts/0/models/0/state", json!("exhausted")),
            ("/accounts/0/models/0/state", json!("unknown")),
            ("/accounts/0/models/0/state_validity/kind", json!("unknown")),
            ("/accounts/0/models/0/state_validity/at", json!(NOW)),
            ("/accounts/0/models/0/remaining_percent", json!(30.0)),
            ("/accounts/0/windows/1/observed_at", json!(9_899.0)),
            ("/accounts/0/windows/1/valid_until", json!(NOW)),
            ("/accounts/0/windows/1/last_reset_at", json!(NOW)),
            ("/accounts/0/windows/1/last_remaining_percent", json!(30.0)),
            ("/accounts/0/windows/1/last_remaining_percent", json!(101.0)),
            ("/accounts/0/windows/1/forecast/known", json!(false)),
            ("/accounts/0/windows/1/forecast/observed_at", json!(9_899.0)),
            (
                "/accounts/0/windows/1/forecast/remaining_percent",
                json!(30.0),
            ),
            (
                "/accounts/0/windows/1/forecast/remaining_percent",
                json!(null),
            ),
        ] {
            rejects(pointer, value)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_paid_credits_and_unknown_balance() -> Result<()> {
        for (pointer, value) in [
            ("/accounts/0/credit_balance", json!(null)),
            ("/accounts/0/credit_balance/has_credits", json!(true)),
            ("/accounts/0/credit_balance/unlimited", json!(true)),
            ("/accounts/0/credit_balance/balance", json!(null)),
            ("/accounts/0/credit_balance/balance", json!(0)),
            ("/accounts/0/credit_balance/balance", json!("0.00001")),
            ("/accounts/0/credit_balance/balance", json!("0e0")),
            ("/accounts/0/credit_balance/balance", json!("-0.")),
        ] {
            rejects(pointer, value)?;
        }
        let mut candidate = snapshot();
        let account = candidate["accounts"][0]
            .as_object_mut()
            .context("test account")?;
        let _ = account.remove("credit_balance");
        assert!(validate(&candidate).is_err());
        Ok(())
    }

    #[test]
    fn existing_paid_credit_is_scoped_to_agent_mcp_nightly() -> Result<()> {
        let mut candidate = snapshot();
        let account = &mut candidate["accounts"][0];
        account["credit_balance"] =
            json!({"has_credits": true, "unlimited": false, "balance": "4.25"});
        validate_for("agent-mcp", &candidate)?;
        assert!(validate(&candidate).is_err());

        let account = &mut candidate["accounts"][0];
        account["models"][0]["state"] = json!("exhausted");
        account["models"][0]["remaining_percent"] = json!(0.0);
        account["windows"][0]["last_remaining_percent"] = json!(0.0);
        account["windows"][0]["forecast"]["remaining_percent"] = json!(0.0);
        account["latches"][0]["active"] = json!(true);
        validate_for("agent-mcp", &candidate)?;
        for workspace in ["synthetic-other-workspace", "agent-mcp-copy", "Agent-MCP"] {
            assert!(validate_for(workspace, &candidate).is_err());
        }

        let account = &mut candidate["accounts"][0];
        account["credit_balance"] =
            json!({"has_credits": false, "unlimited": false, "balance": "0"});
        assert!(validate_for("agent-mcp", &candidate).is_err());
        Ok(())
    }

    #[test]
    fn credit_opt_in_requires_fresh_and_consistent_evidence() -> Result<()> {
        let mut paid = snapshot();
        paid["accounts"][0]["credit_balance"] =
            json!({"has_credits": true, "unlimited": false, "balance": "4.25"});
        for (pointer, value) in [
            ("/accounts/0/account", json!("synthetic-other-account")),
            (
                "/accounts/0/models/0/native_model",
                json!("synthetic-model"),
            ),
            ("/accounts/0/models/0/state_validity/at", json!(NOW)),
            ("/accounts/0/models/0/state", json!("exhausted")),
            ("/accounts/0/windows/1/last_remaining_percent", json!(0)),
            ("/accounts/0/windows/1/valid_until", json!(NOW)),
            ("/accounts/0/credit_balance/has_credits", json!(false)),
            ("/accounts/0/credit_balance/unlimited", json!(true)),
            ("/accounts/0/credit_balance/balance", json!(null)),
        ] {
            let mut candidate = paid.clone();
            *candidate
                .pointer_mut(pointer)
                .context("missing test field")? = value;
            assert!(
                validate_for("agent-mcp", &candidate).is_err(),
                "accepted invalid {pointer}"
            );
        }
        Ok(())
    }

    #[test]
    fn agent_mcp_can_use_remaining_plan_with_an_empty_balance() -> Result<()> {
        let mut candidate = snapshot();
        candidate["accounts"][0]["windows"][1]["last_remaining_percent"] = json!(1.0);
        candidate["accounts"][0]["windows"][1]["forecast"]["remaining_percent"] = json!(1.0);
        assert!(validate(&candidate).is_err());
        validate_for("agent-mcp", &candidate)
    }

    fn weekly_only() -> Value {
        let mut candidate = snapshot();
        let account = &mut candidate["accounts"][0];
        let weekly = account["windows"][1].clone();
        account["windows"] = json!([weekly]);
        account["windows"][0]["source"] = json!(WEEKLY_ONLY_SOURCE);
        candidate
    }

    #[test]
    fn single_weekly_window_is_scoped_to_agent_mcp() -> Result<()> {
        let mut candidate = weekly_only();
        validate_for("agent-mcp", &candidate)?;
        for workspace in ["synthetic-other-workspace", "agent-mcp-copy", "Agent-MCP"] {
            assert!(validate_for(workspace, &candidate).is_err());
        }

        // Plan exhaustion still needs consistent model state and paid credit.
        let account = &mut candidate["accounts"][0];
        account["models"][0]["state"] = json!("exhausted");
        account["models"][0]["remaining_percent"] = json!(0.0);
        account["windows"][0]["last_remaining_percent"] = json!(0.0);
        account["windows"][0]["forecast"]["remaining_percent"] = json!(0.0);
        assert!(validate_for("agent-mcp", &candidate).is_err());
        candidate["accounts"][0]["credit_balance"] =
            json!({"has_credits": true, "unlimited": false, "balance": "4.25"});
        validate_for("agent-mcp", &candidate)
    }

    #[test]
    fn single_weekly_window_requires_exact_fresh_metadata() -> Result<()> {
        for (pointer, value) in [
            ("/accounts/0/windows/0/window", json!("five_hour")),
            ("/accounts/0/windows/0/window", json!("min60")),
            ("/accounts/0/windows/0/source", json!("synthetic-collector")),
            ("/accounts/0/windows/0/runtime", json!("synthetic-provider")),
            ("/accounts/0/windows/0/target", json!("synthetic-target")),
            ("/accounts/0/windows/0/lane", json!("synthetic-lane")),
            ("/accounts/0/windows/0/pool", json!("codex-native::other")),
            ("/accounts/0/windows/0/models", json!(["synthetic-model"])),
            ("/accounts/0/windows/0/observed_at", json!(9_899.0)),
            ("/accounts/0/windows/0/valid_until", json!(NOW)),
            ("/accounts/0/windows/0/last_reset_at", json!(NOW)),
            ("/accounts/0/windows/0/forecast/known", json!(false)),
            ("/accounts/0/windows/0/forecast/observed_at", json!(9_899.0)),
            ("/accounts/0/models/0/pools", json!(["codex-native::other"])),
            ("/accounts/0/models/0/newest_observed_at", json!(9_899.0)),
            ("/accounts/0/models/0/state_validity/at", json!(NOW)),
            ("/accounts/0/windows", json!([])),
        ] {
            let mut candidate = weekly_only();
            *candidate
                .pointer_mut(pointer)
                .context("missing test field")? = value;
            assert!(
                validate_for("agent-mcp", &candidate).is_err(),
                "accepted invalid {pointer}"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_extra_scopes_and_dashboard_only_accounts() -> Result<()> {
        let mut candidate = snapshot();
        let accounts = candidate["accounts"]
            .as_array_mut()
            .context("test accounts")?;
        accounts.push(accounts[0].clone());
        assert!(validate(&candidate).is_err());

        let mut candidate = snapshot();
        candidate["accounts"][0]["observe_only"] = json!(true);
        assert!(validate(&candidate).is_err());

        let mut candidate = snapshot();
        candidate["accounts"][0]["probe_failures"] = json!([{"code": "synthetic-failure"}]);
        assert!(validate(&candidate).is_err());
        Ok(())
    }

    #[test]
    fn rejects_duplicate_fields_and_redacts_parse_errors() -> Result<()> {
        for bad in [
            r#"{"schema_version":2,"schema_version":2}"#,
            r#"{"schema_version":"synthetic@example.invalid"}"#,
        ] {
            let error = parse_snapshot(bad.as_bytes())
                .err()
                .context("expected parse error")?;
            assert_eq!(error.to_string(), "invalid consolidation quota snapshot");
        }
        Ok(())
    }

    /// Local-only smoke test against the installed Agent Quota service.
    ///
    /// Run explicitly with `--ignored`; it reads live quota state, so failures
    /// report only a fixed message and no snapshot contents.
    #[test]
    #[ignore = "reads the live local Agent Quota service; run only when selected"]
    fn live_agent_mcp_check() {
        assert!(
            check(PAID_NIGHTLY_WORKSPACE).is_ok(),
            "live agent-mcp consolidation quota check failed"
        );
    }
}
