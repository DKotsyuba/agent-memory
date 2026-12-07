//! HTML and template element IDs, classes, and local script or stylesheet links.

use agent_memory_core::language::{
    Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Symbol, Target, text, walk,
};
use anyhow::Result;
use std::{path::Path, sync::LazyLock};

static HTML: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "html",
        tree_sitter_html::LANGUAGE.into(),
        include_str!("html.scm"),
    )
});

/// Registry entry for HTML and HTML-like template files.
pub struct Html;

impl LanguagePlugin for Html {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("html" | "htm" | "jinja" | "jinja2" | "hbs" | "svelte" | "vue")
        )
        .then_some(&HTML)
    }

    fn analyze(&self, _path: &Path, source: &str) -> Result<Facts> {
        let (tree, mut facts) = HTML.parse(source)?;
        facts.symbols.clear();
        walk(tree.root_node(), |node| {
            if !matches!(node.kind(), "start_tag" | "self_closing_tag") {
                return;
            }
            let Some(name) = node.named_child(0).map(|child| text(child, source)) else {
                return;
            };
            let site = Site::from_node(node);
            let mut keys = Vec::new();
            let mut cursor = node.walk();
            for attr in node
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "attribute")
            {
                let Some(key) = attr
                    .named_child(0)
                    .map(|part| text(part, source).to_ascii_lowercase())
                else {
                    continue;
                };
                let Some(value) = attr
                    .named_child(1)
                    .map(|part| text(part, source).trim_matches(['"', '\'']))
                else {
                    continue;
                };
                if value.is_empty()
                    || ["{{", "<%", "$"]
                        .iter()
                        .any(|marker| value.contains(marker))
                {
                    continue;
                }
                match key.as_str() {
                    "id" => {
                        keys.push(Key("dom-id", value.into()));
                        facts.links.push(Link::new(
                            "styles",
                            "css-selector",
                            format!("#{value}"),
                            site,
                            0.98,
                        ));
                    }
                    "class" => {
                        for class in value.split_whitespace() {
                            keys.push(Key("dom-class", class.into()));
                            facts.links.push(Link::new(
                                "styles",
                                "css-selector",
                                format!(".{class}"),
                                site,
                                0.97,
                            ));
                        }
                    }
                    "src" if name.eq_ignore_ascii_case("script") => {
                        facts
                            .links
                            .push(Link::new("imports", "html-path", value.into(), site, 1.0))
                    }
                    "href" if name.eq_ignore_ascii_case("link") => {
                        facts
                            .links
                            .push(Link::new("imports", "html-path", value.into(), site, 1.0))
                    }
                    _ => {}
                }
            }
            if !keys.is_empty() {
                let name = format!(
                    "{name} {}",
                    keys.iter()
                        .map(|key| key.1.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                facts.symbols.push(Symbol {
                    name,
                    kind: "element".into(),
                    site,
                    owner: None,
                    keys,
                    test: false,
                });
            }
        });
        Ok(facts)
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        if link.namespace == "html-path" {
            if link.target.contains("://")
                || ["//", "#", "data:"]
                    .iter()
                    .any(|prefix| link.target.starts_with(prefix))
            {
                return Vec::new();
            }
            let target = link.target.split(['?', '#']).next().unwrap_or_default();
            if target.starts_with('/') {
                return cx
                    .file(Path::new(target.trim_start_matches('/')))
                    .into_iter()
                    .map(Target::File)
                    .collect();
            }
            let at = cx.catalog.location(cx.file);
            return at
                .path
                .parent()
                .and_then(|parent| cx.file(&parent.join(target)))
                .into_iter()
                .map(Target::File)
                .collect();
        }
        cx.resources(Key(link.namespace, link.target.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Extract IDs and classes with local stylesheet and script links.
    #[test]
    fn template_observations() -> Result<()> {
        let facts=Html.analyze(Path::new("index.html"),
            "<link href='/style.css'><div id='root' class='card on'></div><script src='/app.ts'></script>")?;
        assert!(
            facts
                .symbols
                .iter()
                .any(|s| s.keys.contains(&Key("dom-id", "root".into())))
        );
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.kind == "styles" && l.target == ".card")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.kind == "imports" && l.target == "/app.ts")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.kind == "imports" && l.target == "/style.css")
        );
        Ok(())
    }
}
