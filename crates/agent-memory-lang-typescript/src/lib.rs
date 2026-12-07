//! TypeScript, TSX, JavaScript, and their frontend references.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

use agent_memory_core::{
    language::{
        Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Symbol, SyntaxSpan, Target,
        literal, normalize, text, walk,
    },
    reference::Lines,
};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use tree_sitter::Node;

static TS: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "typescript",
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        include_str!("typescript.scm"),
    )
});
static TSX: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "tsx",
        tree_sitter_typescript::LANGUAGE_TSX.into(),
        include_str!("typescript.scm"),
    )
});
static JS: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "javascript",
        tree_sitter_javascript::LANGUAGE.into(),
        include_str!("javascript.scm"),
    )
});
static SELECTOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[.#][A-Za-z_][\w-]*").unwrap_or_else(|e| panic!("checked selector: {e}"))
});

/// Registry entry for the JavaScript family.
pub struct Typescript;

impl LanguagePlugin for Typescript {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        match path.extension()?.to_str()? {
            "ts" | "mts" | "cts" => Some(&TS),
            "tsx" => Some(&TSX),
            "js" | "jsx" | "mjs" | "cjs" => Some(&JS),
            _ => None,
        }
    }

    fn analyze(&self, path: &Path, source: &str) -> Result<Facts> {
        let Some(grammar) = self.grammar(path) else {
            return Ok(Facts::default());
        };
        let (tree, mut facts) = grammar.parse(source)?;
        let root = tree.root_node();
        for doc in &mut facts.docs {
            if let Some(node) = root.named_descendant_for_byte_range(doc.site.start, doc.site.end)
                && let Some(next) = node.next_named_sibling()
            {
                doc.owner = facts
                    .symbols
                    .iter()
                    .find(|symbol| Site::from_node(next).contains(symbol.site))
                    .map(|s| s.site);
            }
        }
        let mut css_aliases = Vec::new();
        walk(root, |node| {
            if matches!(node.kind(), "import_statement" | "export_statement")
                && let Some(raw) = node.child_by_field_name("source")
                && let Some(value) = literal(text(raw, source))
            {
                let mut link = Link::new(
                    "imports",
                    "js-module",
                    value.into(),
                    Site::from_node(node),
                    0.98,
                );
                if node.kind() == "import_statement" {
                    link.alias = import_binding(node, source);
                    if (value.ends_with(".css") || value.ends_with(".scss"))
                        && let Some(alias) = &link.alias
                    {
                        css_aliases.push((alias.clone(), value.to_owned()));
                    }
                }
                facts.links.push(link);
            }
        });
        walk(root, |node| match node.kind() {
            "jsx_attribute" => jsx(node, source, &css_aliases, &mut facts),
            "call_expression" | "new_expression" => call(node, source, &mut facts),
            "member_expression" => {
                let object = node.child_by_field_name("object").map(|n| text(n, source));
                if let Some((_, file)) = css_aliases
                    .iter()
                    .find(|(alias, _)| Some(alias.as_str()) == object)
                    && let Some(property) = node.child_by_field_name("property")
                {
                    let mut link = Link::new(
                        "styles",
                        "css-selector",
                        format!(".{}", text(property, source)),
                        Site::from_node(node),
                        0.99,
                    );
                    link.hint = Some(file.clone());
                    facts.links.push(link);
                }
            }
            "variable_declarator" => translations(node, source, &mut facts),
            "string" | "template_string" => {
                let raw = text(node, source)
                    .trim_start_matches(['\'', '"', '\x60'])
                    .trim_start()
                    .to_ascii_uppercase();
                if ["SELECT ", "INSERT ", "UPDATE ", "DELETE ", "WITH "]
                    .iter()
                    .any(|prefix| raw.starts_with(prefix))
                {
                    facts.spans.push(SyntaxSpan {
                        kind: "sql",
                        site: Site::from_node(node),
                    });
                }
            }
            _ => {}
        });
        Ok(facts)
    }

    fn manifest(&self, path: &Path, body: &str) -> Facts {
        if path.file_name().and_then(|f| f.to_str()) != Some("package.json") {
            return Facts::default();
        }
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            return Facts::default();
        };
        let Some(name) = value["name"].as_str() else {
            return Facts::default();
        };
        let site = Site {
            start: 0,
            end: 0,
            lines: Lines { first: 1, last: 1 },
        };
        let mut facts = Facts::default();
        facts.symbols.push(Symbol {
            name: name.into(),
            kind: "package".into(),
            site,
            owner: None,
            keys: vec![Key("js-package", name.into())],
            test: false,
        });
        for group in [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ] {
            if let Some(deps) = value[group].as_object() {
                for name in deps.keys() {
                    facts.links.push(Link::new(
                        "depends_on",
                        "js-package",
                        name.clone(),
                        site,
                        1.0,
                    ));
                }
            }
        }
        facts
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        match link.namespace {
            "js-module" => module(cx, &link.target).into_iter().collect(),
            "js-call" => {
                let mut found = cx.catalog.symbols(cx.file, &link.target, None);
                if found.is_empty() {
                    for binding in cx.facts.links.iter().filter(|l| {
                        l.namespace == "js-module" && l.alias.as_deref() == Some(&link.target)
                    }) {
                        if let Some(Target::File(file)) = module(cx, &binding.target) {
                            found.extend(cx.catalog.symbols(file, &link.target, None));
                        }
                    }
                }
                found
            }
            "css-selector" | "selector-prefix" => {
                let found = cx.resources(Key(link.namespace, link.target.clone()));
                if let Some(path) = &link.hint
                    && let Some(Target::File(file)) = module(cx, path)
                {
                    return found
                        .into_iter()
                        .filter(|target| cx.catalog.target_file(*target) == Some(file))
                        .collect();
                }
                let location = cx.catalog.location(cx.file);
                found
                    .into_iter()
                    .filter(|target| {
                        cx.catalog
                            .target_file(*target)
                            .is_some_and(|file| cx.catalog.location(file).repo == location.repo)
                    })
                    .collect()
            }
            "dom-id" | "dom-class" | "i18n-label" => {
                cx.resources(Key(link.namespace, link.target.clone()))
            }
            _ => cx.resources(Key(link.namespace, link.target.clone())),
        }
    }

    fn is_test(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.contains(".test.") || name.contains(".spec."))
    }
}

/// Read the only direct local binding of an import, if one is unambiguous.
fn import_binding(node: Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let clause = node
        .named_children(&mut cursor)
        .find(|n| n.kind() == "import_clause")?;
    let first = clause.named_child(0)?;
    if first.kind() == "identifier" {
        return Some(text(first, source).into());
    }
    if first.kind() == "named_imports" && first.named_child_count() == 1 {
        let spec = first.named_child(0)?;
        return spec
            .child_by_field_name("alias")
            .or_else(|| spec.child_by_field_name("name"))
            .map(|n| text(n, source).into());
    }
    None
}

/// Capture exact classes, partially known templates, and JSX ID definitions.
fn jsx(node: Node<'_>, source: &str, css: &[(String, String)], facts: &mut Facts) {
    let Some(name) = node.named_child(0).map(|name| text(name, source)) else {
        return;
    };
    let Some(value) = node.named_child(1) else {
        return;
    };
    let site = Site::from_node(node);
    if name == "id"
        && let Some(id) = literal(text(value, source))
    {
        facts.symbols.push(Symbol {
            name: id.into(),
            kind: "element id".into(),
            site,
            owner: None,
            keys: vec![Key("dom-id", id.into())],
            test: false,
        });
    } else if matches!(name, "className" | "class") {
        let before = facts.links.len();
        let scoped = css
            .iter()
            .any(|(binding, _)| text(value, source).contains(&format!("{binding}.")));
        walk(value, |part| match part.kind() {
            "string" => {
                if let Some(raw) = literal(text(part, source)) {
                    classes(raw, site, 0.96, &mut facts.links);
                }
            }
            "template_string" => {
                let raw = text(part, source).trim_matches('\x60');
                for word in raw.split_whitespace() {
                    if let Some((head, _)) = word.split_once(concat!("$", "{")) {
                        if !head.is_empty() {
                            facts.links.push(Link::new(
                                "styles",
                                "selector-prefix",
                                format!(".{head}"),
                                site,
                                0.55,
                            ));
                        } else {
                            facts.links.push(Link::new(
                                "styles",
                                "dynamic-class",
                                word.into(),
                                site,
                                0.4,
                            ));
                        }
                    } else {
                        classes(word, site, 0.85, &mut facts.links);
                    }
                }
            }
            _ => {}
        });
        if facts.links.len() == before && !scoped {
            facts.links.push(Link::new(
                "styles",
                "dynamic-class",
                text(value, source).into(),
                site,
                0.4,
            ));
        }
    }
}

/// Emit exact class selectors while ignoring expression tokens inside literal lists.
fn classes(raw: &str, site: Site, confidence: f64, out: &mut Vec<Link>) {
    for name in raw.split_whitespace().filter(|name| {
        name.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    }) {
        out.push(Link::new(
            "styles",
            "css-selector",
            format!(".{name}"),
            site,
            confidence,
        ));
    }
}

/// Capture calls, import(), DOM selectors, classList operations, and literal translation lookups.
fn call(node: Node<'_>, source: &str, facts: &mut Facts) {
    let Some(callee) = node
        .child_by_field_name("function")
        .or_else(|| node.child_by_field_name("constructor"))
    else {
        return;
    };
    let name = text(callee, source);
    let args = node.child_by_field_name("arguments");
    let first = args
        .and_then(|a| a.named_child(0))
        .and_then(|n| literal(text(n, source)));
    let site = Site::from_node(node);
    if matches!(name, "import" | "require") {
        if let Some(value) = first {
            facts
                .links
                .push(Link::new("imports", "js-module", value.into(), site, 0.96));
        }
    } else if name.ends_with(".getElementById") {
        if let Some(id) = first {
            facts
                .links
                .push(Link::new("references", "dom-id", id.into(), site, 0.98));
        }
    } else if name.ends_with(".querySelector") || name.ends_with(".querySelectorAll") {
        if let Some(selector) = first {
            for found in SELECTOR.find_iter(selector) {
                let found = found.as_str();
                facts.links.push(Link::new(
                    "references",
                    if found.starts_with('#') {
                        "dom-id"
                    } else {
                        "dom-class"
                    },
                    found[1..].into(),
                    site,
                    0.88,
                ));
            }
        }
    } else if name.contains(".classList.") {
        if let Some(args) = args {
            let mut cursor = args.walk();
            for a in args.named_children(&mut cursor) {
                if let Some(value) = literal(text(a, source)) {
                    classes(value, site, 0.96, &mut facts.links);
                }
            }
        }
    } else if matches!(name, "label" | "t" | "l") {
        if let Some(value) = first {
            facts.links.push(Link::new(
                "documents",
                "i18n-label",
                value.into(),
                site,
                0.92,
            ));
        }
    } else if callee.kind() == "identifier" {
        facts
            .links
            .push(Link::new("calls", "js-call", name.into(), site, 0.9));
    }
}

/// Capture only literal string values in statically recognizable translation tables.
fn translations(node: Node<'_>, source: &str, facts: &mut Facts) {
    let Some(name) = node.child_by_field_name("name").map(|n| text(n, source)) else {
        return;
    };
    let lower = name.to_ascii_lowercase();
    if !(lower.contains("translation")
        || lower.contains("messages")
        || lower.contains("labels")
        || lower.ends_with("ru")
        || lower.ends_with("en"))
    {
        return;
    }
    let Some(obj) = node
        .child_by_field_name("value")
        .filter(|n| n.kind() == "object")
    else {
        return;
    };
    let mut cursor = obj.walk();
    for pair in obj
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "pair")
    {
        let Some(key) = pair.child_by_field_name("key").map(|n| text(n, source)) else {
            continue;
        };
        if pair
            .child_by_field_name("value")
            .is_none_or(|n| literal(text(n, source)).is_none())
        {
            continue;
        }
        let key = literal(key).unwrap_or(key);
        facts.symbols.push(Symbol {
            name: key.into(),
            kind: "translation entry".into(),
            site: Site::from_node(pair),
            owner: None,
            keys: vec![Key("i18n-label", key.into())],
            test: false,
        });
    }
}

/// Resolve relative modules, nearest tsconfig aliases, or an indexed workspace npm package.
fn module(cx: &Resolve<'_>, value: &str) -> Option<Target> {
    let loc = cx.catalog.location(cx.file);
    if value.starts_with('.') {
        return js_file(cx, loc.repo, loc.rev, &loc.path.parent()?.join(value)).map(Target::File);
    }
    if value.starts_with('/') {
        return js_file(
            cx,
            loc.repo,
            loc.rev,
            Path::new(value.trim_start_matches('/')),
        )
        .map(Target::File);
    }
    if let Some(config) = cx.manifest("tsconfig.json") {
        let at = cx.catalog.location(config);
        if let Ok(json) = serde_json::from_str::<Value>(at.body) {
            let options = &json["compilerOptions"];
            let base = at
                .path
                .parent()?
                .join(options["baseUrl"].as_str().unwrap_or("."));
            if let Some(paths) = options["paths"].as_object() {
                for (pattern, targets) in paths {
                    let rest = if let Some((before, after)) = pattern.split_once('*') {
                        value
                            .strip_prefix(before)
                            .and_then(|v| v.strip_suffix(after))
                    } else {
                        (pattern == value).then_some("")
                    };
                    if let (Some(rest), Some(targets)) = (rest, targets.as_array()) {
                        for target in targets.iter().filter_map(Value::as_str) {
                            if let Some(id) = js_file(
                                cx,
                                loc.repo,
                                loc.rev,
                                &base.join(target.replace('*', rest)),
                            ) {
                                return Some(Target::File(id));
                            }
                        }
                    }
                }
            }
        }
    }
    let count = if value.starts_with('@') { 2 } else { 1 };
    let package = value.split('/').take(count).collect::<Vec<_>>().join("/");
    let targets = cx.resources(Key("js-package", package.clone()));
    let [target] = targets.as_slice() else {
        return None;
    };
    let at = cx.catalog.location(cx.catalog.target_file(*target)?);
    let root = at.path.parent()?;
    let tail = value[package.len()..].trim_start_matches('/');
    if tail.is_empty() {
        for stem in ["src/index", "index"] {
            if let Some(file) = js_file(cx, at.repo, at.rev, &root.join(stem)) {
                return Some(Target::File(file));
            }
        }
        return Some(*target);
    }
    js_file(cx, at.repo, at.rev, &root.join(tail)).map(Target::File)
}

/// Honor literal extensions, TypeScript substitutions, and index files.
fn js_file(cx: &Resolve<'_>, repo: &str, rev: &str, raw: &Path) -> Option<usize> {
    let stem = normalize(raw);
    if let Some(file) = cx.catalog.file(repo, rev, &stem) {
        return Some(file);
    }
    let prefix = if stem
        .extension()
        .is_some_and(|ext| matches!(ext.to_str(), Some("js" | "jsx" | "mjs" | "cjs")))
    {
        stem.with_extension("")
    } else {
        stem.clone()
    };
    let raw = prefix.to_str()?;
    for ext in ["ts", "tsx", "js", "jsx", "json", "css", "scss"] {
        for path in [
            PathBuf::from(format!("{raw}.{ext}")),
            stem.join(format!("index.{ext}")),
        ] {
            if let Some(file) = cx.catalog.file(repo, rev, &path) {
                return Some(file);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Link literal JSX, scoped CSS class usage, i18n and genuine dynamic names.
    #[test]
    fn frontend_observations() -> Result<()> {
        let source = r#"
import style from './page.module.css';
export const translations = {'Held title': 'Localized'};
export function Widget() { return <div className={clsx("panel", style.focused)}>{label('Held title')}</div>; }
export function Other() { return <div className={variant} />; }
document.querySelector('#root');
"#;
        let facts = Typescript.analyze(Path::new("page.tsx"), source)?;
        assert!(
            facts.links.iter().any(|link| link.kind == "styles"
                && link.target == ".focused"
                && link.hint.is_some())
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.kind == "styles" && link.target == ".panel")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.namespace == "dynamic-class")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.namespace == "dom-id" && link.target == "root")
        );
        assert!(
            facts
                .symbols
                .iter()
                .any(|s| s.keys.contains(&Key("i18n-label", "Held title".into())))
        );
        Ok(())
    }
}
