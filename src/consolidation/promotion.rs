//! Derive unverified note drafts from a validated, scoped proposal batch.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write,
};

use agent_memory_core::{
    notes::Limits,
    redact::{Redactor, safe_identifier},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Event, proposals};

const MAX_SOURCE_REFS: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) category: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) external_id: String,
}

/// Build drafts for the caller to persist as unverified. Owner intent, task
/// status changes, conflicts and supersessions require review of the preview.
pub(crate) fn candidates(events: &[Event], proposals: &Value) -> Result<Vec<Candidate>> {
    proposals::validate(events, proposals)?;
    let rows = proposals
        .as_array()
        .context("missing validated proposals")?;
    let sources: HashMap<_, _> = events
        .iter()
        .map(|event| (event.id.as_str(), event.at))
        .collect();
    let redactor = Redactor::with_key(None)?;
    let title_limit = Limits::default().title_max_chars;
    let mut groups = BTreeMap::new();
    for row in rows {
        let category = match row["kind"].as_str() {
            Some(kind @ ("fact" | "todo" | "gotcha" | "howto")) => kind,
            _ => continue,
        };
        let title = row["target"]
            .as_str()
            .context("missing validated target")?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        ensure!(safe_identifier(&redactor, &title), "unsafe proposal target");
        // A truncated claim can lose a condition or its scope. Leave it in preview.
        if title.chars().count() > title_limit {
            continue;
        }

        let (display_title, refs) = groups
            .entry((category, title.to_lowercase()))
            .or_insert_with(|| (title.clone(), BTreeSet::new()));
        if title < *display_title {
            *display_title = title;
        }
        for reference in row["evidence"]
            .as_array()
            .context("missing validated evidence")?
        {
            let id = reference["id"]
                .as_str()
                .context("missing validated event ID")?;
            ensure!(safe_identifier(&redactor, id), "unsafe proposal event ID");
            let at = sources.get(id).context("missing validated source")?;
            refs.insert((id, *at));
        }
    }

    groups
        .into_iter()
        .map(|((category, claim), (title, refs))| {
            // Evidence and cycle coordinates can change while the claim stays the same.
            let digest = Sha256::digest(format!("{category}\n{claim}").as_bytes());
            // Keep the namespaced key within the notes API's external ID budget.
            let digest = format!("{digest:x}");
            let external_id = format!("consolidation:{}", &digest[..32]);
            let mut body = String::from(
                "Unverified claim from conversation consolidation. Review the source events.\n",
            );
            // Indent references so source IDs are rendered as text rather than Markdown.
            for (id, at) in refs.into_iter().take(MAX_SOURCE_REFS) {
                write!(body, "\n    {id} ({at} ms UTC)")?;
            }
            Ok(Candidate {
                category: category.to_owned(),
                title,
                body,
                external_id,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event(id: &str, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: "session".into(),
            origin: "run".into(),
            actor: "agent".into(),
            kind: "message".into(),
            at,
            text: text.into(),
        }
    }

    fn proposal(kind: &str, target: &str, event: &Event) -> Value {
        json!({
            "kind": kind,
            "target": target,
            "evidence": [{"id": event.id, "quote": event.text}],
        })
    }

    #[test]
    fn promotes_only_reviewable_note_categories_and_keeps_quotes_out_of_bodies() -> Result<()> {
        let source = event("event-1", 123, "The retry requires a fresh cursor.");
        let mut owner = event("event-2", 200, "Accepted: Add telemetry");
        owner.origin = "primary".into();
        owner.actor = "owner".into();
        owner.kind = "decision".into();
        let mut wish = owner.clone();
        wish.id = "event-3".into();
        wish.kind = "message".into();
        wish.text = "I wish we could add telemetry.".into();
        let batch = json!([
            proposal("backlog", "add telemetry", &wish),
            proposal("open", "Add telemetry", &owner),
            proposal("decision", "Add telemetry", &owner),
            proposal("convention", "Add telemetry", &owner),
            proposal("completion", "Telemetry is done", &source),
            proposal("fact", &source.text, &source),
            proposal("todo", "Document cursor recovery", &source),
            proposal("gotcha", "Reusing a cursor stalls retries", &source),
            proposal("howto", "Start a retry with a fresh cursor", &source),
        ]);
        let drafts = candidates(&[source.clone(), owner, wish], &batch)?;
        assert_eq!(
            drafts
                .iter()
                .map(|draft| draft.category.as_str())
                .collect::<Vec<_>>(),
            ["fact", "gotcha", "howto", "todo"]
        );
        assert_eq!(drafts[0].title, source.text);
        for draft in drafts {
            assert!(draft.body.starts_with("Unverified claim"));
            assert!(draft.body.contains("event-1 (123 ms UTC)"));
            assert!(!draft.body.contains(&source.text));
        }
        Ok(())
    }

    #[test]
    fn deduplicates_normalized_claims_without_using_source_coordinates() -> Result<()> {
        let first = event("event-1", 123, "Observed the initial retry.");
        let later = event("event-9", 987, "Observed a different retry.");
        let initial = proposal("gotcha", "Retries  require a Fresh Cursor", &first);
        let repeated = proposal("gotcha", "retries require a fresh cursor", &later);
        let other_category = proposal("fact", "Retries require a fresh cursor", &later);
        let first_cycle = candidates(std::slice::from_ref(&first), &json!([initial]))?;
        let later_cycle = candidates(std::slice::from_ref(&later), &json!([repeated]))?;
        assert_eq!(first_cycle[0].external_id, later_cycle[0].external_id);
        assert_ne!(first_cycle[0].body, later_cycle[0].body);

        let events = [first, later];
        let forward = candidates(&events, &json!([initial, repeated, other_category]))?;
        let reverse = candidates(&events, &json!([other_category, repeated, initial]))?;
        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 2);
        assert_ne!(forward[0].external_id, forward[1].external_id);
        assert!(forward[1].body.contains("event-1 (123 ms UTC)"));
        assert!(forward[1].body.contains("event-9 (987 ms UTC)"));
        Ok(())
    }

    #[test]
    fn rejects_an_invalid_batch_even_when_the_invalid_row_would_stay_in_preview() {
        let source = event("event-1", 123, "Observed the retry.");
        let valid = proposal("fact", "The retry worked", &source);
        let invalid = proposal("decision", "Approve the retry", &source);
        assert!(candidates(&[source], &json!([valid, invalid])).is_err());
    }

    #[test]
    fn keeps_merged_source_references_within_the_note_budget() -> Result<()> {
        let events: Vec<_> = (0..5)
            .map(|at| {
                event(
                    &format!("event-{at}-{}", "x".repeat(504)),
                    at,
                    "A retry passed.",
                )
            })
            .collect();
        let batch = Value::Array(
            events
                .iter()
                .rev()
                .map(|source| proposal("fact", "The retry passed", source))
                .collect(),
        );
        let drafts = candidates(&events, &batch)?;
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].body.len() <= Limits::default().body_max_bytes);
        for source in &events[..MAX_SOURCE_REFS] {
            assert!(drafts[0].body.contains(&source.id));
        }
        assert!(!drafts[0].body.contains(&events[MAX_SOURCE_REFS].id));
        Ok(())
    }

    #[test]
    fn leaves_oversize_claims_in_preview() -> Result<()> {
        let source = event("event-1", 123, "Observed the retry.");
        let title = "a".repeat(Limits::default().title_max_chars + 1);
        let batch = json!([proposal("fact", &title, &source)]);
        assert!(candidates(&[source], &batch)?.is_empty());
        Ok(())
    }
}
