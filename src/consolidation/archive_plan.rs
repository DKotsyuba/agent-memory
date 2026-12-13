use anyhow::{Context, Result};
use serde_json::{Value, json};

const DAY_MS: i128 = 86_400_000;

#[derive(Clone, Copy, Default)]
struct Volume {
    events: u64,
    body_bytes: u64,
}

impl Volume {
    fn with_event(self, body_bytes: u64) -> Result<Self> {
        Ok(Self {
            events: self
                .events
                .checked_add(1)
                .context("archive plan event count overflow")?,
            body_bytes: self
                .body_bytes
                .checked_add(body_bytes)
                .context("archive plan body byte count overflow")?,
        })
    }

    fn report(self) -> Value {
        json!({ "events": self.events, "body_bytes": self.body_bytes })
    }

    fn annualized_estimate(self, days: u32) -> Value {
        let scale = 365.0 / f64::from(days);
        json!({
            "events": self.events as f64 * scale,
            "body_bytes": self.body_bytes as f64 * scale,
        })
    }
}

#[derive(Default)]
pub(super) struct Plan {
    total: Volume,
    layers: [Volume; 4],
    future: Volume,
}

impl Plan {
    pub(super) fn observe(&mut self, now_ms: i64, at_ms: i64, body_bytes: u64) -> Result<()> {
        let age_ms = i128::from(now_ms) - i128::from(at_ms);
        let bucket = if age_ms < 0 {
            &mut self.future
        } else {
            let layer = match age_ms / DAY_MS {
                0..=6 => 0,
                7..=29 => 1,
                30..=89 => 2,
                _ => 3,
            };
            &mut self.layers[layer]
        };
        let total = self.total.with_event(body_bytes)?;
        *bucket = bucket.with_event(body_bytes)?;
        self.total = total;
        Ok(())
    }

    pub(super) fn report(&self) -> Value {
        let [l0, l1, l2, l3] = self.layers;
        // The checked total bounds every sum of disjoint buckets.
        let last_30_days = Volume {
            events: l0.events + l1.events,
            body_bytes: l0.body_bytes + l1.body_bytes,
        };
        json!({
            "total": self.total.report(),
            "layers": {
                "L0": l0.report(),
                "L1": l1.report(),
                "L2": l2.report(),
                "L3": l3.report(),
            },
            "future": self.future.report(),
            "event_time_volumes": {
                "last_7_days": l0.report(),
                "last_30_days": last_30_days.report(),
            },
            "annualized_estimates": {
                "measured": false,
                "days_per_year": 365,
                "from_7_days": l0.annualized_estimate(7),
                "from_30_days": last_30_days.annualized_estimate(30),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_event_times_at_layer_and_window_boundaries() -> Result<()> {
        let mut plan = Plan::default();
        let day = i64::try_from(DAY_MS)?;
        for (age, bytes) in [
            (-1, 128),
            (0, 1),
            (7 * day - 1, 2),
            (7 * day, 4),
            (7 * day + 1, 4),
            (30 * day - 1, 8),
            (30 * day, 16),
            (30 * day + 1, 16),
            (90 * day - 1, 32),
            (90 * day, 64),
            (90 * day + 1, 64),
        ] {
            plan.observe(0, -age, bytes)?;
        }

        let report = plan.report();
        assert_eq!(report["total"], json!({ "events": 11, "body_bytes": 339 }));
        assert_eq!(
            report["layers"],
            json!({
                "L0": { "events": 2, "body_bytes": 3 },
                "L1": { "events": 3, "body_bytes": 16 },
                "L2": { "events": 3, "body_bytes": 64 },
                "L3": { "events": 2, "body_bytes": 128 },
            })
        );
        assert_eq!(report["future"], json!({ "events": 1, "body_bytes": 128 }));
        assert_eq!(
            report["event_time_volumes"],
            json!({
                "last_7_days": { "events": 2, "body_bytes": 3 },
                "last_30_days": { "events": 5, "body_bytes": 19 },
            })
        );
        assert_eq!(
            report["annualized_estimates"],
            json!({
                "measured": false,
                "days_per_year": 365,
                "from_7_days": { "events": 2.0 * (365.0 / 7.0), "body_bytes": 3.0 * (365.0 / 7.0) },
                "from_30_days": { "events": 5.0 * (365.0 / 30.0), "body_bytes": 19.0 * (365.0 / 30.0) },
            })
        );
        Ok(())
    }

    #[test]
    fn handles_extreme_timestamps() -> Result<()> {
        let mut plan = Plan::default();
        plan.observe(i64::MAX, i64::MIN, 1)?;
        plan.observe(i64::MIN, i64::MAX, 2)?;
        let report = plan.report();
        assert_eq!(
            report["layers"]["L3"],
            json!({ "events": 1, "body_bytes": 1 })
        );
        assert_eq!(report["future"], json!({ "events": 1, "body_bytes": 2 }));
        Ok(())
    }

    #[test]
    fn byte_overflow_leaves_plan_unchanged() -> Result<()> {
        let mut plan = Plan::default();
        plan.observe(0, 0, u64::MAX)?;
        let before = plan.report();
        assert_eq!(
            before["event_time_volumes"]["last_30_days"]["body_bytes"],
            json!(u64::MAX)
        );
        assert!(
            before["annualized_estimates"]["from_7_days"]["body_bytes"]
                .as_f64()
                .ok_or_else(|| anyhow::anyhow!("missing numeric field"))?
                > u64::MAX as f64
        );
        assert!(plan.observe(0, 1, 1).is_err());
        assert_eq!(plan.report(), before);
        Ok(())
    }

    #[test]
    fn event_count_overflow_leaves_plan_unchanged() {
        let volume = Volume {
            events: u64::MAX,
            body_bytes: 0,
        };
        let mut plan = Plan {
            total: volume,
            layers: [
                volume,
                Volume::default(),
                Volume::default(),
                Volume::default(),
            ],
            future: Volume::default(),
        };
        let before = plan.report();
        assert!(plan.observe(0, 0, 0).is_err());
        assert_eq!(plan.report(), before);
    }
}
