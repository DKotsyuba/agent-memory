//! Validate a daily proposal batch against one pre-scoped, redacted archive snapshot.
//!
//! The input is an array of up to 64 objects with `kind`, `target`, and
//! `evidence` fields. Evidence contains 1–4 distinct `{id, quote}` objects.
//! IDs must identify unambiguous events. Quotes must be exact source substrings.
//! Targets and IDs have a 512-byte limit. Quotes have a 2,048-byte limit.
//! Unknown fields and kinds reject the batch.
//!
//! `backlog` requires a primary owner message. `open`, `decision`, and
//! `convention` require a primary owner decision. An open task also requires
//! an exact `Accepted: <target>` line. These kinds use one full event quote
//! containing the target verbatim.
//! `conflict` and `supersession` require two full primary owner decision
//! quotes, each with an exact `Subject: <target>` line. At or after the
//! original event, the other must explicitly link it with an exact
//! `Conflicts with: <id>` or `Supersedes: <id>` line, respectively.
//! Supersession requires a strictly later source timestamp.
//! `completion`, `fact`, `todo`, `gotcha`, and `howto` are review candidates.
//! All output is preview text. Completion claims always require manual review.
//! [`groups`] lists a validated batch's preview bullets for labels kept off that text.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Event;

const MAX_PROPOSALS: usize = 64;
const MAX_EVIDENCE: usize = 4;
const MAX_KEY: usize = 512;
const MAX_QUOTE: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Backlog,
    Open,
    Decision,
    Convention,
    Completion,
    Conflict,
    Supersession,
    Fact,
    Todo,
    Gotcha,
    Howto,
}

impl Kind {
    /// The proposal kind as the validated JSON spells it.
    fn name(self) -> Result<String> {
        Ok(serde_json::to_value(self)?
            .as_str()
            .context("invalid proposal kind")?
            .to_owned())
    }

    fn label(self) -> &'static str {
        match self {
            Self::Backlog => "task/backlog",
            Self::Open => "task/open",
            Self::Decision => "decision",
            Self::Convention => "convention",
            Self::Completion => "completion claim (manual review required)",
            Self::Conflict => "conflict (review required)",
            Self::Supersession => "supersession (review required)",
            Self::Fact => "fact",
            Self::Todo => "todo",
            Self::Gotcha => "gotcha",
            Self::Howto => "howto",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    kind: Kind,
    target: String,
    evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    id: String,
    quote: String,
}

fn valid_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_KEY
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn owner_source(event: &Event, kind: &str, quote: &str) -> bool {
    event.actor == "owner" && event.origin == "primary" && event.kind == kind && event.text == quote
}

fn has_line(event: &Event, label: &str, value: &str) -> bool {
    event
        .text
        .lines()
        .any(|line| line.strip_prefix(label) == Some(value))
}

fn linked(kind: Kind, original: &Event, later: &Event) -> bool {
    match kind {
        Kind::Conflict => {
            original.at <= later.at && has_line(later, "Conflicts with: ", &original.id)
        }
        Kind::Supersession => {
            original.at < later.at && has_line(later, "Supersedes: ", &original.id)
        }
        _ => false,
    }
}

fn check_kind(kind: Kind, target: &str, evidence: &[(&Event, &str)]) -> bool {
    match (kind, evidence) {
        (Kind::Backlog, [(event, quote)]) => {
            owner_source(event, "message", quote) && event.text.contains(target)
        }
        (Kind::Open, [(event, quote)]) => {
            owner_source(event, "decision", quote) && has_line(event, "Accepted: ", target)
        }
        (Kind::Decision | Kind::Convention, [(event, quote)]) => {
            owner_source(event, "decision", quote) && event.text.contains(target)
        }
        (Kind::Conflict | Kind::Supersession, [(a, a_quote), (b, b_quote)]) => {
            owner_source(a, "decision", a_quote)
                && owner_source(b, "decision", b_quote)
                && has_line(a, "Subject: ", target)
                && has_line(b, "Subject: ", target)
                && (linked(kind, a, b) || linked(kind, b, a))
        }
        (Kind::Completion | Kind::Fact | Kind::Todo | Kind::Gotcha | Kind::Howto, _) => true,
        _ => false,
    }
}

/// Render source-controlled fields without letting them introduce Markdown.
fn inline(value: &str, output: &mut String) -> Result<()> {
    for ch in value.chars() {
        if ch.is_control() {
            output.push(' ');
        } else if ch.is_ascii_punctuation() {
            write!(output, "&#{};", u32::from(ch))?;
        } else {
            output.push(ch);
        }
    }
    Ok(())
}

/// Reject invalid batches atomically and render distinct candidates in stable order.
pub(crate) fn validate(events: &[Event], proposals: &Value) -> Result<String> {
    let (sources, checked) = checked(events, proposals)?;
    let mut output = String::from("### Daily preview\n");
    if checked.is_empty() {
        output.push_str("\nNo proposals.\n");
    }
    for ((kind, target, ids), quotes) in checked {
        write!(output, "\n- **{}** · ", kind.label())?;
        inline(&target, &mut output)?;
        for (id, quote) in ids.into_iter().zip(quotes) {
            let event = sources[id].ok_or_else(|| anyhow::anyhow!("missing validated source"))?;
            output.push_str("\n  - ");
            inline(id, &mut output)?;
            write!(output, " [{} ms UTC] “", event.at)?;
            inline(&quote, &mut output)?;
            output.push('”');
        }
        output.push('\n');
    }
    Ok(output)
}

/// Validate a batch and return its unambiguous sources and the ordered groups
/// the preview renders: one per kind, target and cited event set.
type Checked<'a> = (
    HashMap<&'a str, Option<&'a Event>>,
    BTreeMap<(Kind, String, Vec<&'a str>), Vec<String>>,
);

fn checked<'a>(events: &'a [Event], proposals: &Value) -> Result<Checked<'a>> {
    let rows = proposals
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected a daily proposal array"))?;
    ensure!(rows.len() <= MAX_PROPOSALS, "too many daily proposals");

    let mut sources = HashMap::new();
    for event in events {
        sources
            .entry(event.id.as_str())
            .and_modify(|previous| {
                if *previous != Some(event) {
                    *previous = None;
                }
            })
            .or_insert(Some(event));
    }

    let mut checked = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let number = index + 1;
        let proposal = Proposal::deserialize(row)
            .map_err(|_| anyhow::anyhow!("invalid daily proposal {number}"))?;
        ensure!(
            valid_key(&proposal.target),
            "invalid target in proposal {number}"
        );
        ensure!(
            (1..=MAX_EVIDENCE).contains(&proposal.evidence.len()),
            "invalid evidence count in proposal {number}"
        );

        let mut evidence = BTreeMap::new();
        for reference in &proposal.evidence {
            let quote = reference.quote.as_str();
            ensure!(
                valid_key(&reference.id) && !quote.trim().is_empty() && quote.len() <= MAX_QUOTE,
                "invalid evidence in proposal {number}"
            );
            let event = sources
                .get(reference.id.as_str())
                .copied()
                .flatten()
                .ok_or_else(|| {
                    anyhow::anyhow!("unknown or ambiguous source in proposal {number}")
                })?;
            ensure!(
                event.text.contains(quote),
                "source quote mismatch in proposal {number}"
            );
            ensure!(
                evidence.insert(event.id.as_str(), (event, quote)).is_none(),
                "repeated source in proposal {number}"
            );
        }

        let references: Vec<_> = evidence.values().copied().collect();
        ensure!(
            check_kind(proposal.kind, &proposal.target, &references),
            "insufficient authority or scoped evidence in proposal {number}"
        );

        // Compare quotes lexically when the same candidate cites the same events.
        let key = (
            proposal.kind,
            proposal.target,
            evidence.keys().copied().collect::<Vec<_>>(),
        );
        let quotes: Vec<_> = references
            .iter()
            .map(|(_, quote)| (*quote).to_owned())
            .collect();
        let candidate = checked.entry(key).or_insert_with(|| quotes.clone());
        if quotes < *candidate {
            *candidate = quotes;
        }
    }
    Ok((sources, checked))
}

/// List one `(kind, target)` per preview bullet, taken from the very groups
/// the preview renders. Labels are read from this record, never from its text.
pub(crate) fn groups(events: &[Event], proposals: &Value) -> Result<Vec<(String, String)>> {
    checked(events, proposals)?
        .1
        .into_keys()
        .map(|(kind, target, _)| Ok((kind.name()?, target)))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event(id: &str, kind: &str, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: format!("session-{id}"),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: kind.into(),
            at,
            text: text.into(),
        }
    }

    fn citation(event: &Event) -> Value {
        json!({"id": event.id, "quote": event.text})
    }

    fn candidate(kind: &str, evidence: Vec<Value>) -> Value {
        json!({"kind": kind, "target": "indexes", "evidence": evidence})
    }

    #[test]
    fn distinguishes_wishes_requests_and_completion_claims() -> Result<()> {
        let wish = event("wish", "message", 1, "I wish we could add indexes.");
        let request = event("request", "decision", 2, "Accepted: indexes");
        let mut report = event("report", "finish", 3, "The indexes are done.");
        report.origin = "run".into();
        report.actor = "agent".into();
        let proposals = json!([
            candidate("backlog", vec![citation(&wish)]),
            candidate("open", vec![citation(&request)]),
            candidate("completion", vec![citation(&report)]),
        ]);
        let unsupported_open = json!([candidate("open", vec![citation(&wish)])]);
        let unsupported_decision = json!([candidate("decision", vec![citation(&report)])]);
        let events = [wish, request, report];
        let output = validate(&events, &proposals)?;
        assert!(output.contains("task/backlog"));
        assert!(output.contains("task/open"));
        assert!(output.contains("completion claim (manual review required)"));
        assert!(output.contains("3 ms UTC"));
        assert!(validate(&events, &unsupported_open).is_err());
        assert!(validate(&events, &unsupported_decision).is_err());
        Ok(())
    }

    #[test]
    fn rejects_invented_ambiguous_and_partial_authoritative_evidence() -> Result<()> {
        let decision = event("d", "decision", 11, "Accepted: indexes");
        let cases = [
            json!({"id":"missing", "quote": decision.text}),
            json!({"id":"d", "quote":"Rejected: indexes"}),
            json!({"id":"d", "quote":"indexes"}),
        ];
        for evidence in cases {
            let input = json!([candidate("decision", vec![evidence])]);
            assert!(validate(std::slice::from_ref(&decision), &input).is_err());
        }

        let input = json!([candidate("decision", vec![citation(&decision)])]);
        let mut duplicate = decision.clone();
        duplicate.session = "elsewhere".into();
        assert!(validate(&[decision.clone(), duplicate], &input).is_err());
        let mut forwarded = decision;
        forwarded.origin = "native_child".into();
        assert!(validate(&[forwarded], &input).is_err());
        Ok(())
    }

    #[test]
    fn validates_explicit_scoped_links_and_chronology() -> Result<()> {
        let old = event("old", "decision", 5, "Subject: indexes\nUse one index.");
        let new = event(
            "new",
            "decision",
            8,
            "Subject: indexes\nUse two indexes.\nSupersedes: old",
        );
        let conflict = event(
            "conflict",
            "decision",
            5,
            "Subject: indexes\nConflicts with: old",
        );
        let update = candidate("supersession", vec![citation(&new), citation(&old)]);
        let dispute = candidate("conflict", vec![citation(&old), citation(&conflict)]);
        let mut events = [old, new, conflict];
        let preview = validate(&events, &json!([update, dispute]))?;
        assert!(preview.contains("supersession (review required)"));
        assert!(preview.contains("conflict (review required)"));

        let wrong_subject = json!([{
            "kind": "supersession",
            "target": "other",
            "evidence": [citation(&events[0]), citation(&events[1])],
        }]);
        assert!(validate(&events, &wrong_subject).is_err());
        events[1].at = 5;
        let tied = candidate(
            "supersession",
            vec![citation(&events[0]), citation(&events[1])],
        );
        assert!(validate(&events, &json!([tied])).is_err());
        let no_link = candidate("conflict", vec![citation(&events[0]), citation(&events[1])]);
        assert!(validate(&events, &json!([no_link])).is_err());
        Ok(())
    }

    #[test]
    fn deduplicates_independently_of_batch_order() -> Result<()> {
        let a = event("a", "message", 1, "indexes <img> https://example.net");
        let b = event("b", "message", 1, "indexes");
        let fact = candidate("fact", vec![citation(&a), citation(&b)]);
        let reversed = candidate("fact", vec![citation(&b), citation(&a)]);
        let backlog = candidate("backlog", vec![citation(&a)]);
        let first = json!([fact, backlog, reversed]);
        let second = json!([backlog, fact]);
        let output = validate(&[a.clone(), b.clone()], &first)?;
        assert_eq!(output, validate(&[b, a], &second)?);
        assert_eq!(output.matches("**fact**").count(), 1);
        assert!(!output.contains("<img>"));
        assert!(!output.contains("https://"));
        Ok(())
    }

    #[test]
    fn rejects_unknown_fields_and_excess_proposals() -> Result<()> {
        let source = event("a", "message", 1, "indexes");
        let valid = candidate("fact", vec![citation(&source)]);
        let mut unknown = valid.clone();
        unknown["actor"] = json!("owner");
        let events = [source];
        assert!(validate(&events, &json!([unknown])).is_err());
        assert!(validate(&events, &json!(vec![valid; MAX_PROPOSALS + 1])).is_err());
        assert!(validate(&events, &json!([]))?.contains("No proposals."));
        Ok(())
    }
}
