//! Shared request admission for batched embeddings.

use reqwest::header::HeaderMap;
use std::{
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

/// Provider token limits and feedback shared by the workers of one build.
pub(super) struct RateGate(Mutex<State>);

struct State {
    per_minute: f64,
    available: f64,
    density: f64,
    updated: Instant,
    blocked: Instant,
}

impl RateGate {
    /// Start with a conservative bounded burst before the provider reports its limit.
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self(Mutex::new(State {
            per_minute: 6_000_000.0,
            available: 900_000.0,
            density: 0.25,
            updated: now,
            blocked: now,
        }))
    }

    /// Wait outside the lock and admit only when both the refill and cooldown permit it.
    pub(super) fn admit(&self, bytes: usize) {
        loop {
            let delay = {
                let mut state = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = Instant::now();
                let rate = state.per_minute * 0.96 / 60.0;
                let wanted = (bytes as f64 * state.density)
                    .max(1.0)
                    .min(state.per_minute * 0.20);
                state.available = (state.available
                    + now.duration_since(state.updated).as_secs_f64() * rate)
                    .min(state.per_minute * 0.20);
                state.updated = now;
                if state.blocked <= now && state.available >= wanted {
                    state.available -= wanted;
                    return;
                }
                state
                    .blocked
                    .saturating_duration_since(now)
                    .max(Duration::from_secs_f64(
                        ((wanted - state.available) / rate).max(0.005),
                    ))
            };
            thread::sleep(delay);
        }
    }

    /// Learn the server rate and measured cost of this input batch.
    pub(super) fn observe(&self, headers: &HeaderMap, bytes: usize, tokens: u64) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rate) = header(headers, "x-ratelimit-limit-tokens")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v >= 1_000)
        {
            state.per_minute = rate as f64;
            state.available = state.available.min(state.per_minute * 0.20);
        }
        if bytes > 0 && tokens > 0 {
            let actual = (tokens as f64 / bytes as f64).clamp(0.05, 1.0);
            state.density = state.density * 0.80 + actual * 0.20;
        }
    }

    /// A rate limit from any worker pauses new indexing requests for all workers.
    pub(super) fn cooldown(&self, delay: Duration) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.blocked = state.blocked.max(Instant::now() + delay);
        state.available = 0.0;
    }
}

/// Read a numeric or duration-valued retry header without exposing other headers.
pub(super) fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// Parse compound duration fields such as 1m2.5s, including millisecond resets.
pub(super) fn reset(mut text: &str) -> Option<f64> {
    let mut total = 0.0;
    while !text.is_empty() {
        let end = text.find(|ch: char| !ch.is_ascii_digit() && ch != '.')?;
        let amount = text[..end].parse::<f64>().ok()?;
        let tail = &text[end..];
        let (factor, len) = if tail.starts_with("ms") {
            (0.001, 2)
        } else if tail.starts_with('m') {
            (60.0, 1)
        } else if tail.starts_with('s') {
            (1.0, 1)
        } else {
            return None;
        };
        total += amount * factor;
        text = &tail[len..];
    }
    total.is_finite().then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Preserve minute and fractional reset guidance in a single duration.
    #[test]
    fn provider_reset_durations() {
        assert_eq!(reset("1m2.5s"), Some(62.5));
        assert_eq!(reset("25ms"), Some(0.025));
        assert_eq!(reset("invalid"), None);
    }
}
