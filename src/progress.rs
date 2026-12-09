//! Build progress: the weighted phase model, the structured status snapshot and the text
//! the CLI draws while following a background build. All output is English.
//!
//! The resident measures a running build ([`crate::build::Progress`]) and publishes a
//! [`Snapshot`] as one `Progress {json}` line in the status page. The CLI parses that line,
//! never the human text, so new fields can be added without breaking either side.
//!
//! # Weighted percent
//!
//! Each phase owns a band of the overall percent and fills it by the work it can count:
//!
//! | phase   | with embeddings | lexical only | fills by                     |
//! |---------|-----------------|--------------|------------------------------|
//! | check   | 0-2             | 0-3          | nothing counted              |
//! | scan    | 2-10            | 3-15         | nothing counted              |
//! | parse   | 10-25           | 15-45        | files parsed of total        |
//! | graph   | 25-35           | 45-65        | files declared of total      |
//! | embed   | 35-90           | (skipped)    | embedding inputs done of all |
//! | link    | 90-95           | 65-95        | nothing counted              |
//! | publish | 95-100          | 95-100       | nothing counted              |
//!
//! A running build never shows more than 99%; 100% is drawn only with the final summary.
//! The percent is also held monotonic by the resident, so a phase that turns out to be
//! empty, or a plan that changes mid-build, can only move the bar forward.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The phases of one build, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// Hashing source stamps and probing the embedding service.
    Check,
    /// Collecting commits, files, reports and archives, then staging source blobs.
    Scan,
    /// Parsing source files.
    Parse,
    /// Declaring files, symbols and chunks in the graph.
    Graph,
    /// Embedding chunk inputs while the graph links, history and contracts resolve.
    Embed,
    /// Importing vectors, linking work history and the remaining graph work.
    Link,
    /// Publishing the snapshot.
    Publish,
}

impl Phase {
    /// Stable machine name used in the status JSON.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Scan => "scan",
            Self::Parse => "parse",
            Self::Graph => "graph",
            Self::Embed => "embed",
            Self::Link => "link",
            Self::Publish => "publish",
        }
    }

    /// Readable name drawn in the bar. Unknown machine names are drawn as received.
    pub(crate) fn label(name: &str) -> &str {
        match name {
            "check" => "check sources",
            "scan" => "scan sources",
            "parse" => "parse files",
            "graph" => "build graph",
            "embed" => "embed",
            "link" => "link graph",
            "publish" => "publish",
            other => other,
        }
    }

    /// The phase name 0.7.0 status text used, kept so existing readers see the same line.
    pub(crate) fn legacy(self) -> &'static str {
        match self {
            Self::Check => "checking sources",
            Self::Scan => "collecting sources",
            Self::Parse | Self::Graph | Self::Embed | Self::Link => "indexing",
            Self::Publish => "publishing",
        }
    }

    /// The percent band `(start, end)` this phase fills.
    fn band(self, embedding: bool) -> (f64, f64) {
        match (embedding, self) {
            (true, Self::Check) => (0.0, 2.0),
            (true, Self::Scan) => (2.0, 10.0),
            (true, Self::Parse) => (10.0, 25.0),
            (true, Self::Graph) => (25.0, 35.0),
            (true, Self::Embed) => (35.0, 90.0),
            (true, Self::Link) => (90.0, 95.0),
            (false, Self::Check) => (0.0, 3.0),
            (false, Self::Scan) => (3.0, 15.0),
            (false, Self::Parse) => (15.0, 45.0),
            (false, Self::Graph) => (45.0, 65.0),
            (false, Self::Link | Self::Embed) => (65.0, 95.0),
            (_, Self::Publish) => (95.0, 100.0),
        }
    }
}

/// Overall percent (0-99) of a running build in `phase` with `done` of `total` counted
/// units finished. Without a total the phase contributes the start of its band.
pub(crate) fn percent(embedding: bool, phase: Phase, done: u64, total: u64) -> u8 {
    let (from, to) = phase.band(embedding);
    let fraction = if total == 0 {
        0.0
    } else {
        (done.min(total) as f64) / (total as f64)
    };
    ((from + (to - from) * fraction).floor() as u8).min(99)
}

/// Time left for `total - done` units at the rate seen so far, or `None` until a rate is
/// measurable: at least 5% of the units done and one second elapsed. Embedding finishes in
/// whole batches, so an earlier rate would be wildly pessimistic.
pub(crate) fn eta(done: u64, total: u64, elapsed: Duration) -> Option<Duration> {
    if done == 0 || done >= total || done * 20 < total || elapsed < Duration::from_secs(1) {
        return None;
    }
    let remaining = (total - done) as f64 * elapsed.as_secs_f64() / done as f64;
    Some(Duration::from_secs_f64(remaining.ceil()))
}

/// One reading of a build's progress, published in the status page as `Progress {json}`.
///
/// Every field is optional on the wire (`default`) and unknown fields are ignored, so
/// either side may be newer than the other.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Snapshot {
    /// Schema version of this line, `1` for now.
    pub v: u32,
    /// True while a build is running.
    pub running: bool,
    /// Machine name of the current [`Phase`], or `idle`.
    pub phase: String,
    /// Weighted overall percent of the running build, monotonic, at most 99.
    pub percent: u8,
    /// Milliseconds since the build started.
    pub elapsed_ms: u64,
    /// Files finished in the current per-file phase (all of them once embedding starts).
    pub files_done: u64,
    /// Files in the snapshot being built; 0 until sources are collected.
    pub files_total: u64,
    /// Chunks produced so far.
    pub chunks: u64,
    /// Embedding inputs finished.
    pub inputs_done: u64,
    /// Embedding inputs to embed; 0 when nothing is to be embedded or not yet known.
    pub inputs_total: u64,
    /// Milliseconds until the embedding phase finishes at its measured rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    /// Count of refresh outcomes (success or failure) recorded since the workspace was served.
    pub settled: u64,
    /// True when the latest outcome was a failure.
    pub failed: bool,
    /// The latest outcome text, for example `full refresh, 97324 chunks` or the failure cause.
    pub last: String,
}

/// Prefix of the status-page line that carries the JSON [`Snapshot`].
pub(crate) const LINE: &str = "Progress ";

impl Snapshot {
    /// The status-page line for this reading.
    pub(crate) fn line(&self) -> String {
        format!("{LINE}{}", serde_json::to_string(self).unwrap_or_default())
    }

    /// Find and parse the snapshot line in a status page.
    pub(crate) fn find(page: &str) -> Option<Self> {
        page.lines()
            .find_map(|line| line.strip_prefix(LINE))
            .and_then(|json| serde_json::from_str(json).ok())
    }
}

/// The status page without the machine-readable progress line, for people.
pub(crate) fn strip(page: &str) -> String {
    page.split_inclusive('\n')
        .filter(|line| !line.starts_with(LINE))
        .collect()
}

/// Group digits in threes with a space: `97324` becomes `97 324`.
pub(crate) fn count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(digit);
    }
    out
}

/// `45s`, `2m10s`, `1h02m`.
pub(crate) fn duration(value: Duration) -> String {
    let seconds = value.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// `[#########.....]` for `percent` over `width` inner cells.
pub(crate) fn bar(percent: u8, width: usize) -> String {
    let filled = width * usize::from(percent.min(100)) / 100;
    format!("[{}{}]", "#".repeat(filled), ".".repeat(width - filled))
}

/// The redrawn status line, for example
/// `[#########.....] 63%  embed  2 711/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s`.
///
/// It is shortened to fit `columns` by dropping the inputs counter, then the file counter,
/// then narrowing the bar. With `graphical` false the bar is omitted, giving the plain line used for
/// pipes and logs.
pub(crate) fn render(snapshot: &Snapshot, columns: usize, graphical: bool) -> String {
    let files = (snapshot.files_total > 0).then(|| {
        format!(
            "{}/{} files",
            count(snapshot.files_done),
            count(snapshot.files_total)
        )
    });
    let inputs = (snapshot.inputs_total > 0).then(|| {
        format!(
            "{}/{} inputs",
            count(snapshot.inputs_done),
            count(snapshot.inputs_total)
        )
    });
    let elapsed = duration(Duration::from_millis(snapshot.elapsed_ms));
    let eta = snapshot
        .eta_ms
        .map(|ms| format!("ETA {}", duration(Duration::from_millis(ms))));
    let widths: &[usize] = if graphical { &[15, 10, 6] } else { &[0] };
    let mut line = String::new();
    for &width in widths {
        for detail in 0..3 {
            let mut parts = vec![if graphical {
                format!("{} {}%", bar(snapshot.percent, width), snapshot.percent)
            } else {
                format!("{}%", snapshot.percent)
            }];
            parts.push(Phase::label(&snapshot.phase).to_owned());
            if detail < 2 {
                parts.extend(files.clone());
            }
            if detail < 1 {
                parts.extend(inputs.clone());
            }
            parts.push(elapsed.clone());
            parts.extend(eta.clone());
            line = parts.join("  ");
            if line.chars().count() < columns {
                return line;
            }
        }
    }
    line
}

/// What a finished build produced, read from the status page's last-build report.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Outcome {
    /// `full`, `incremental` or `unchanged`.
    pub mode: String,
    /// Chunks in the published snapshot.
    pub chunks: u64,
    /// Files in the published snapshot; 0 when the report predates file counts.
    pub files: u64,
    /// Build duration in seconds.
    pub seconds: f64,
    /// Chunks with vectors.
    pub embedded: u64,
    /// Embedding tokens the build used.
    pub tokens: u64,
    /// Estimated provider cost in USD when the provider prices its tokens.
    pub usd: Option<f64>,
}

impl Outcome {
    /// Read the pretty-printed `last_build` JSON that follows the status header.
    pub(crate) fn find(page: &str) -> Option<Self> {
        let json = &page[page.find("\n{\n")? + 1..];
        let report: serde_json::Value = serde_json::from_str(json).ok()?;
        let number = |key: &str| report[key].as_u64().unwrap_or(0);
        Some(Self {
            mode: report["mode"].as_str().unwrap_or_default().to_owned(),
            chunks: number("chunks"),
            files: number("files"),
            seconds: report["seconds"].as_f64().unwrap_or(0.0),
            embedded: number("embedded_chunks"),
            tokens: number("embedding_tokens"),
            usd: report["estimated_embedding_usd"].as_f64(),
        })
    }

    /// The final line, for example
    /// `Done: 97 324 chunks from 4 214 files in 4m12s (full build); 97 324 embedded, ~38 112 044 tokens, ~$0.76`.
    pub(crate) fn summary(&self) -> String {
        let mut text = if self.mode == "unchanged" {
            format!("Up to date: {} chunks", count(self.chunks))
        } else {
            format!("Done: {} chunks", count(self.chunks))
        };
        if self.files > 0 {
            text.push_str(&format!(" from {} files", count(self.files)));
        }
        text.push_str(&format!(
            " in {}",
            duration(Duration::from_secs_f64(self.seconds.max(0.0).round()))
        ));
        if !self.mode.is_empty() {
            text.push_str(&format!(" ({} build)", self.mode));
        }
        if self.tokens > 0 {
            text.push_str(&format!(
                "; {} embedded, ~{} tokens",
                count(self.embedded),
                count(self.tokens)
            ));
            match self.usd {
                Some(usd) if usd >= 0.01 => text.push_str(&format!(", ~${usd:.2}")),
                Some(usd) if usd > 0.0 => text.push_str(&format!(", ~${usd:.4}")),
                _ => {}
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(phase: Phase, embedding: bool, done: u64, total: u64) -> u8 {
        percent(embedding, phase, done, total)
    }

    /// Percent never decreases along a build's phase order and stays below 100 while running.
    #[test]
    fn percent_is_monotonic_across_phases() {
        for embedding in [true, false] {
            let mut last = 0;
            for phase in [
                Phase::Check,
                Phase::Scan,
                Phase::Parse,
                Phase::Graph,
                Phase::Embed,
                Phase::Link,
                Phase::Publish,
            ] {
                // A lexical build never embeds.
                if !embedding && phase == Phase::Embed {
                    continue;
                }
                for done in 0..=100 {
                    let now = at(phase, embedding, done, 100);
                    assert!(now >= last, "{phase:?} {done}: {now} < {last}");
                    assert!(now <= 99);
                    last = now;
                }
            }
        }
    }

    /// Bands follow the documented weights and clamp bad counts.
    #[test]
    fn percent_uses_documented_bands() {
        assert_eq!(at(Phase::Parse, true, 0, 4214), 10);
        assert_eq!(at(Phase::Parse, true, 4214, 4214), 25);
        assert_eq!(at(Phase::Embed, true, 0, 97_324), 35);
        // 35 + 55 * 61202/97324
        assert_eq!(at(Phase::Embed, true, 61_202, 97_324), 69);
        assert_eq!(at(Phase::Embed, true, 200, 100), 90);
        assert_eq!(at(Phase::Embed, true, 5, 0), 35);
        assert_eq!(at(Phase::Parse, false, 50, 100), 30);
        assert_eq!(at(Phase::Publish, true, 100, 100), 99);
    }

    /// ETA needs a measured rate and shrinks as work completes.
    #[test]
    fn eta_extrapolates_the_measured_rate() {
        let spent = Duration::from_secs(100);
        assert_eq!(eta(0, 100, spent), None);
        assert_eq!(eta(100, 100, spent), None);
        assert_eq!(eta(50, 100, Duration::from_millis(500)), None);
        assert_eq!(eta(4, 100, spent), None);
        assert_eq!(eta(5, 100, spent), Some(Duration::from_secs(1900)));
        assert_eq!(eta(50, 100, spent), Some(Duration::from_secs(100)));
        assert_eq!(eta(75, 100, spent), Some(Duration::from_secs(34)));
    }

    /// Counts group by thousands and durations use compact units.
    #[test]
    fn formats_counts_durations_and_bars() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1 000");
        assert_eq!(count(97_324), "97 324");
        assert_eq!(count(1_234_567), "1 234 567");
        assert_eq!(duration(Duration::from_secs(5)), "5s");
        assert_eq!(duration(Duration::from_secs(130)), "2m10s");
        assert_eq!(duration(Duration::from_secs(3720)), "1h02m");
        assert_eq!(bar(63, 15), "[#########......]");
        assert_eq!(bar(0, 4), "[....]");
        assert_eq!(bar(100, 4), "[####]");
    }

    fn sample() -> Snapshot {
        Snapshot {
            v: 1,
            running: true,
            phase: "embed".into(),
            percent: 63,
            elapsed_ms: 130_000,
            files_done: 2711,
            files_total: 4214,
            chunks: 98_000,
            inputs_done: 61_202,
            inputs_total: 97_324,
            eta_ms: Some(75_000),
            ..Snapshot::default()
        }
    }

    /// The line carries bar, percent, phase, both counters, elapsed time and ETA, and
    /// degrades to fit narrow terminals.
    #[test]
    fn line_renders_and_shrinks() {
        assert_eq!(
            render(&sample(), 200, true),
            "[#########......] 63%  embed  2 711/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s"
        );
        let narrow = render(&sample(), 60, true);
        assert!(narrow.chars().count() < 60, "{narrow}");
        assert!(
            narrow.contains("63%") && narrow.contains("embed"),
            "{narrow}"
        );
        assert!(narrow.ends_with("ETA 1m15s"), "{narrow}");
        let plain = render(&sample(), 200, false);
        assert!(!plain.contains('['), "{plain}");
        assert!(plain.starts_with("63%  embed"), "{plain}");
        let waiting = Snapshot {
            phase: "scan".into(),
            files_total: 0,
            inputs_total: 0,
            eta_ms: None,
            percent: 2,
            ..sample()
        };
        assert!(
            render(&waiting, 120, true).contains("scan sources  2m10s"),
            "{}",
            render(&waiting, 120, true)
        );
    }

    /// The status line round-trips, tolerates unknown and missing fields, and stays out of
    /// the human page.
    #[test]
    fn snapshot_line_is_backward_compatible() {
        let page = format!(
            "Workspace app\nService building: indexing, 5 s elapsed\n{}\nNo completed build yet.\n",
            sample().line()
        );
        assert_eq!(Snapshot::find(&page), Some(sample()));
        let human = strip(&page);
        assert!(!human.contains("Progress"), "{human}");
        assert!(human.contains("Service building: indexing, 5 s elapsed"));
        // A newer service adds fields; an older one omits them.
        let newer = Snapshot::find("Progress {\"running\":true,\"percent\":7,\"future\":[1]}");
        assert_eq!(
            newer.map(|s| (s.running, s.percent, s.files_total)),
            Some((true, 7, 0))
        );
        assert_eq!(Snapshot::find("Workspace app\nService idle\n"), None);
        // The unset ETA is not serialized.
        assert!(!Snapshot::default().line().contains("eta_ms"));
    }

    /// The summary reads the last-build report, with cost only when the build computed it.
    #[test]
    fn summary_reads_the_build_report() {
        let page = "Workspace app\nService x\n{\n  \"mode\": \"full\",\n  \"chunks\": 97324,\n  \"files\": 4214,\n  \"seconds\": 252.4,\n  \"embedded_chunks\": 97324,\n  \"embedding_tokens\": 38112044,\n  \"estimated_embedding_usd\": 0.762\n}\n";
        let outcome = Outcome::find(page);
        assert_eq!(
            outcome.map(|o| o.summary()).as_deref(),
            Some(
                "Done: 97 324 chunks from 4 214 files in 4m12s (full build); 97 324 embedded, ~38 112 044 tokens, ~$0.76"
            )
        );
        let lexical = Outcome {
            mode: "unchanged".into(),
            chunks: 12,
            seconds: 0.4,
            ..Outcome::default()
        };
        assert_eq!(
            lexical.summary(),
            "Up to date: 12 chunks in 0s (unchanged build)"
        );
        assert_eq!(
            Outcome::find("Workspace app\nNo completed build yet.\n"),
            None
        );
    }
}
