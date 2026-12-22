//! Compact, templated agent text for note replies. Templates are embedded, rendered with the
//! family conventions (strict undefined values, JSON-style booleans, fuel limit), and carry
//! no data that the structured result does not also carry.

use agent_memory_core::notes::{
    read::ListPage,
    write::{Outcome, UndoReport},
};
use anyhow::Result;
use minijinja::{Environment, UndefinedBehavior, context};
use serde::Serialize;

/// The shared rendering environment: every template of this crate is registered here.
pub(crate) fn environment() -> Result<Environment<'static>> {
    let mut env = Environment::empty();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_formatter(agent_mcp_presentation::json_bool_formatter);
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.set_keep_trailing_newline(true);
    env.set_fuel(Some(100_000));
    for (name, source) in [
        ("search", include_str!("templates/search.txt.j2")),
        (
            "note_outcome",
            include_str!("templates/note_outcome.txt.j2"),
        ),
        ("note_list", include_str!("templates/note_list.txt.j2")),
        ("note_undo", include_str!("templates/note_undo.txt.j2")),
    ] {
        env.add_template(name, source)?;
    }
    Ok(env)
}

fn render(name: &str, ctx: minijinja::Value) -> Result<String> {
    let env = environment()?;
    Ok(env.get_template(name)?.render(ctx)?)
}

#[derive(Serialize)]
struct Similar {
    id: i64,
    title: String,
    score: String,
}

/// At most `limit` characters of one line, ending in `…` when cut.
fn shorten(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let kept: String = flat.chars().take(limit - 1).collect();
    format!("{}…", kept.trim_end())
}

/// The reply to a note mutation: one headline, then only what the author must act on.
pub(crate) fn outcome(outcome: &Outcome) -> Result<String> {
    let id = outcome.id;
    let facts = format!(
        "note-{id} · {} · {} · rev {}",
        outcome.category, outcome.state, outcome.revision
    );
    let list = |ids: &[i64]| {
        ids.iter()
            .map(|id| format!("note-{id}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let head = match outcome.action {
        "duplicate" => format!("Duplicate: note-{id} already records this · nothing added"),
        "unchanged" => format!("Unchanged note-{id} · rev {}", outcome.revision),
        "added" => format!("Added {facts}"),
        "updated" => format!("Updated {facts}"),
        "superseded" => match outcome.replaced {
            Some(old) => format!("Superseded note-{old} with {facts}"),
            None => format!("Superseded {facts}"),
        },
        "forgotten" => format!(
            "Forgot note-{id} · {} · rev {}",
            outcome.category, outcome.revision
        ),
        "merged" => format!("Merged {} into {facts}", list(&outcome.merged)),
        "confirmed" => format!("Confirmed {facts}"),
        "fixed and confirmed" => format!("Fixed and confirmed {facts}"),
        "rejected" => format!("Rejected {facts}"),
        "moved to unverified" => format!("Moved to unverified: {facts}"),
        other => format!("{other} {facts}"),
    };
    let detail = matches!(
        outcome.action,
        "added" | "updated" | "superseded" | "merged"
    );
    // A document's body links are counted; only those whose anchor is not fresh are named.
    let document = outcome.category == agent_memory_core::notes::document::CATEGORY;
    let derived = |kind: &str| document && agent_memory_core::notes::document::derived(kind);
    let mut links: Vec<String> = outcome
        .links
        .iter()
        .filter(|link| !derived(&link.kind) || link.status != "fresh")
        .map(|link| match (&link.label, derived(&link.kind)) {
            (Some(label), true) => format!("{} mem:{label} ({})", link.kind, link.status),
            _ => format!("{} {} ({})", link.kind, link.target, link.status),
        })
        .collect();
    if document {
        let count = |kind: &str| outcome.links.iter().filter(|l| l.kind == kind).count();
        let (mentions, sources) = (
            count(agent_memory_core::notes::document::MENTIONS),
            count(agent_memory_core::notes::document::SOURCE),
        );
        if mentions + sources > 0 {
            links.push(format!(
                "body links: {mentions} mem: (checked), {sources} web"
            ));
        }
    }
    let similar: Vec<Similar> = outcome
        .similar
        .iter()
        .map(|note| Similar {
            id: note.id,
            title: shorten(&note.title, 80),
            score: format!("{:.2}", note.score),
        })
        .collect();
    let quota = outcome
        .quota
        .map(|quota| format!("{}/{} adds this hour", quota.used, quota.limit));
    // Batch ids matter where an owner or a vacuum run may want to revert a whole change.
    let batch = matches!(
        outcome.action,
        "merged" | "confirmed" | "fixed and confirmed" | "rejected" | "moved to unverified"
    )
    .then_some(outcome.batch.as_str())
    .filter(|batch| !batch.is_empty());
    render(
        "note_outcome",
        context! {
            head => head,
            id => id,
            merged_labels => outcome.action == "duplicate" && !outcome.batch.is_empty(),
            detail => detail,
            links => links,
            labels => outcome.labels.join(", "),
            redacted => outcome.redacted,
            quota => quota,
            warnings => &outcome.warnings,
            similar => similar,
            batch => batch,
        },
    )
}

/// One page of `memory_note_list`.
pub(crate) fn list(page: &ListPage) -> Result<String> {
    let scope = format!(
        "{} · {}",
        page.category.as_deref().unwrap_or("all categories"),
        page.state
    );
    let selection = page
        .experiment
        .as_ref()
        .map(|filter| filter.text(&page.state));
    let range = if page.items.is_empty() {
        "none".to_owned()
    } else {
        format!(
            "{}-{} of {}",
            page.offset + 1,
            page.offset + page.items.len(),
            page.total
        )
    };
    let items: Vec<_> = page
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            context! {
                n => page.offset + i + 1,
                id => &item.id,
                category => &item.category,
                status => &item.status,
                priority => &item.priority,
                external_id => &item.external_id,
                title => &item.title,
                updated => &item.updated,
                state => (page.state == "all" && item.state != "active").then(|| item.state.to_ascii_uppercase()),
                stale => &item.stale,
                possibly_done => &item.possibly_done,
                dependency_warnings => item.dependency_warnings.iter().map(|warning| warning.line()).collect::<Vec<_>>(),
                metric => item.metric.as_ref().map(|metric| metric.text()),
                experiment_conflicts => item.experiment_conflicts.iter().map(|comparison| comparison.text()).collect::<Vec<_>>(),
                comparison => item.comparison.as_ref().map(|comparison| comparison.text()),
            }
        })
        .collect();
    render(
        "note_list",
        context! { scope => scope, range => range, workspace => &page.workspace, selection => selection, items => items },
    )
}

/// The outcome of an undo; `resident_note` adds the CLI's projection hint.
pub(crate) fn undo(report: &UndoReport, resident_note: bool) -> Result<String> {
    let restored = report
        .restored
        .iter()
        .map(|id| format!("note-{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    render(
        "note_undo",
        context! {
            batch => &report.batch,
            restored => restored,
            conflicts => &report.conflicts,
            resident_note => resident_note,
        },
    )
}
