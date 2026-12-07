//! CSS and SCSS selectors, stylesheet imports, and custom property references.

use agent_memory_core::language::{
    Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Target, literal, text, walk,
};
use anyhow::Result;
use regex::Regex;
use std::{path::Path, sync::LazyLock};

static CSS: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "css",
        tree_sitter_css::LANGUAGE.into(),
        include_str!("stylesheet.scm"),
    )
});
static SCSS: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "scss",
        tree_sitter_scss::language(),
        include_str!("stylesheet.scm"),
    )
});
static VAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"var\(\s*(--[\w-]+)")
        .unwrap_or_else(|e| panic!("checked custom property regex: {e}"))
});
static SELECTOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[.#][A-Za-z_][\w-]*").unwrap_or_else(|e| panic!("checked CSS selector regex: {e}"))
});

/// Registry entry for CSS and SCSS.
pub struct Stylesheet;

impl LanguagePlugin for Stylesheet {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        match path.extension()?.to_str()? {
            "css" => Some(&CSS),
            "scss" => Some(&SCSS),
            _ => None,
        }
    }

    fn analyze(&self, path: &Path, source: &str) -> Result<Facts> {
        let Some(grammar) = self.grammar(path) else {
            return Ok(Facts::default());
        };
        let (tree, mut facts) = grammar.parse(source)?;
        facts
            .symbols
            .retain(|symbol| symbol.kind != "property" || symbol.name.starts_with("--"));
        for symbol in &mut facts.symbols {
            match symbol.kind.as_str() {
                "rule" => {
                    for found in SELECTOR.find_iter(&symbol.name) {
                        let name = found.as_str();
                        symbol.keys.push(Key("css-selector", name.into()));
                        for (n, ch) in name.char_indices().skip(2) {
                            if ch == '-' {
                                symbol.keys.push(Key("selector-prefix", name[..=n].into()));
                            }
                        }
                    }
                }
                "property" => symbol.keys.push(Key("css-property", symbol.name.clone())),
                "keyframes" => symbol.keys.push(Key("css-keyframes", symbol.name.clone())),
                _ => {}
            }
        }
        for link in &mut facts.links {
            if let Some(value) = literal(&link.target) {
                link.target = value.to_owned();
            }
        }
        walk(tree.root_node(), |node| {
            let site = Site::from_node(node);
            if node.kind() == "declaration" {
                for found in VAR.captures_iter(text(node, source)) {
                    if let Some(key) = found.get(1) {
                        let mut link = Link::new(
                            "references",
                            "css-property",
                            key.as_str().into(),
                            site,
                            0.96,
                        );
                        link.reverse = true;
                        facts.links.push(link);
                    }
                }
            } else if matches!(
                node.kind(),
                "import_statement" | "use_statement" | "forward_statement"
            ) {
                let raw = text(node, source);
                if let Some(value) = raw.split(['"', '\'']).nth(1) {
                    facts
                        .links
                        .push(Link::new("imports", "path", value.into(), site, 0.98));
                }
            }
        });
        Ok(facts)
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        if link.namespace == "path" {
            if link.target.contains("://") || link.target.starts_with("//") {
                return Vec::new();
            }
            let at = cx.catalog.location(cx.file);
            let dir = at.path.parent().unwrap_or(Path::new(""));
            let target = dir.join(&link.target);
            for path in [
                target.clone(),
                target.with_extension("css"),
                target.with_extension("scss"),
                target.parent().unwrap_or(dir).join(format!(
                    "_{}.scss",
                    target
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .unwrap_or_default()
                )),
            ] {
                if let Some(file) = cx.file(&path) {
                    return vec![Target::File(file)];
                }
            }
            return Vec::new();
        }
        let targets = cx.resources(Key(link.namespace, link.target.clone()));
        let same_file: Vec<_> = targets
            .iter()
            .copied()
            .filter(|target| cx.catalog.target_file(*target) == Some(cx.file))
            .collect();
        if same_file.is_empty() {
            targets
        } else {
            same_file
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Use the CSS and SCSS grammar for the same selector and property evidence.
    #[test]
    fn stylesheet_observations() -> Result<()> {
        let source = "@import \"base.css\";\n:root { --tone: red; }\n.card-active, #root { color: var(--tone); }\n@keyframes pulse { from { opacity:0; } to { opacity:1; } }";
        for file in ["page.css", "page.scss"] {
            let facts = Stylesheet.analyze(Path::new(file), source)?;
            assert!(
                facts
                    .symbols
                    .iter()
                    .any(|s| s.keys.contains(&Key("css-selector", ".card-active".into()))),
                "{file}"
            );
            assert!(facts.symbols.iter().any(|s| s.name == "pulse"), "{file}");
            assert!(
                facts
                    .links
                    .iter()
                    .any(|l| l.target == "--tone" && l.reverse),
                "{file}"
            );
            assert!(
                facts
                    .links
                    .iter()
                    .any(|l| l.kind == "imports" && l.target == "base.css"),
                "{file}"
            );
        }
        Ok(())
    }
}
