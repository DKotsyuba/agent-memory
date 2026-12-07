//! Human search output using the family template conventions.

use anyhow::Result;
use serde::Serialize;

use crate::QueryResult;

/// Render the compact CLI projection without clipping actionable references.
pub(crate) fn search(result: &QueryResult) -> Result<String> {
    let mut env = minijinja::Environment::empty();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_formatter(agent_mcp_presentation::json_bool_formatter);
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.set_keep_trailing_newline(true);
    env.set_fuel(Some(100_000));
    env.add_template("search", include_str!("templates/search.txt.j2"))?;
    let hits: Vec<_> = result
        .hits
        .iter()
        .map(|row| Hit {
            reference: &row.hit.reference,
            title: &row.hit.title,
            role: &row.role,
            also_in: row.also_in.join(", "),
            preview: agent_memory_core::chunk::prefix(row.hit.body.trim(), 220),
            parent: row.parent.as_deref(),
            parent_kind: if row.kind.as_deref() == Some("source span") {
                "part_of"
            } else {
                "documents"
            },
        })
        .collect();
    let chains: Vec<_> = result
        .chains
        .iter()
        .map(|chain| chain.render("chain:"))
        .collect();
    let context = minijinja::context! {hits=>hits,related=>&result.related,chains=>chains};
    Ok(env.get_template("search")?.render(context)?)
}

#[derive(Serialize)]
struct Hit<'a> {
    reference: &'a str,
    title: &'a str,
    role: &'a str,
    also_in: String,
    preview: &'a str,
    parent: Option<&'a str>,
    parent_kind: &'a str,
}
