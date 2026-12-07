//! Rust declarations, crate bindings, and conservative Rust name resolution.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

use agent_memory_core::{
    language::{
        Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Symbol, SyntaxSpan, Target,
        normalize, text, walk,
    },
    reference::Lines,
};
use anyhow::Result;
use regex::Regex;
use tree_sitter::Node;

static GRAMMAR: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "rust",
        tree_sitter_rust::LANGUAGE.into(),
        include_str!("rust.scm"),
    )
});
static TYPE_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:let\s+(?:mut\s+)?)?([A-Za-z_]\w*)\s*(?::\s*(?:&\s*(?:mut\s+)?)?(?:(?:dyn|impl)\s+)?|=\s*)([A-Z]\w*(?:::\w+)*)")
    .unwrap_or_else(|e| panic!("checked Rust type hint: {e}"))
});
static TEST_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"#\s*\[\s*(?:(?:\w+::)*test\b|cfg\s*\(\s*test\b)")
        .unwrap_or_else(|e| panic!("checked Rust test attribute: {e}"))
});

/// Registry entry for Rust and Cargo observations.
pub struct Rust;

impl LanguagePlugin for Rust {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        (path.extension().and_then(|ext| ext.to_str()) == Some("rs")).then_some(&GRAMMAR)
    }

    fn analyze(&self, _path: &Path, source: &str) -> Result<Facts> {
        let (tree, mut facts) = GRAMMAR.parse(source)?;
        let root = tree.root_node();
        for symbol in &mut facts.symbols {
            let Some(node) =
                root.named_descendant_for_byte_range(symbol.site.start, symbol.site.end)
            else {
                continue;
            };
            let mut here = node.parent();
            while let Some(parent) = here {
                if symbol.kind == "field" && matches!(parent.kind(), "struct_item" | "union_item") {
                    symbol.owner = parent
                        .child_by_field_name("name")
                        .map(|name| text(name, source).into());
                    break;
                }
                if matches!(parent.kind(), "impl_item" | "trait_item") {
                    symbol.owner = parent
                        .child_by_field_name("type")
                        .or_else(|| parent.child_by_field_name("name"))
                        .map(|node| type_name(text(node, source)).to_owned());
                    if symbol.kind == "function" {
                        symbol.kind = "method".into();
                    }
                    break;
                }
                here = parent.parent();
            }
            if matches!(symbol.kind.as_str(), "struct" | "enum" | "type") {
                symbol.keys.push(Key("rust-wire-type", symbol.name.clone()));
            }
            if symbol.kind == "struct" {
                symbol
                    .keys
                    .push(Key("rust-field-owner", symbol.name.clone()));
            }
            if let Some(owner) = &symbol.owner {
                let namespace = if symbol.kind == "field" {
                    "rust-field"
                } else {
                    "rust-method"
                };
                symbol
                    .keys
                    .push(Key(namespace, format!("{owner}::{}", symbol.name)));
                if symbol.kind == "field" {
                    for attr in attributes(node, source) {
                        if attr.starts_with("#[serde")
                            && let Some(alias) = serde_rename(attr)
                        {
                            symbol
                                .keys
                                .push(Key(namespace, format!("{owner}::{alias}")));
                        }
                    }
                }
            }
            symbol.test = attributes(node, source)
                .iter()
                .any(|value| TEST_ATTR.is_match(value));
        }
        for comment in &mut facts.docs {
            let Some(node) =
                root.named_descendant_for_byte_range(comment.site.start, comment.site.end)
            else {
                continue;
            };
            if ["//!", "/*!"]
                .iter()
                .any(|prefix| comment.site.text(source).starts_with(prefix))
            {
                continue;
            }
            let mut next = node.next_named_sibling();
            while let Some(item) = next {
                if matches!(
                    item.kind(),
                    "line_comment" | "block_comment" | "attribute_item"
                ) {
                    next = item.next_named_sibling();
                } else {
                    comment.owner = Some(Site::from_node(item));
                    break;
                }
            }
        }
        walk(root, |node| match node.kind() {
            "use_declaration" => {
                if let Some(target) = node.child_by_field_name("argument") {
                    let from = facts.links.len();
                    uses(target, "", source, &mut facts.links);
                    if text(node, source).trim_start().starts_with("pub ") {
                        for link in &mut facts.links[from..] {
                            link.hint = Some("reexport".into());
                        }
                    }
                }
            }
            "extern_crate_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let mut link = Link::new(
                        "imports",
                        "rust-use",
                        text(name, source).into(),
                        Site::from_node(node),
                        0.97,
                    );
                    link.alias = Some(
                        node.child_by_field_name("alias")
                            .map_or(text(name, source), |alias| text(alias, source))
                            .into(),
                    );
                    facts.links.push(link);
                }
            }
            "mod_item" if node.child_by_field_name("body").is_none() => {
                if let Some(name) = node.child_by_field_name("name") {
                    let mut link = Link::new(
                        "imports",
                        "rust-mod",
                        text(name, source).into(),
                        Site::from_node(node),
                        1.0,
                    );
                    if let Some(path) = attributes(node, source)
                        .into_iter()
                        .find(|raw| raw.starts_with("#[path"))
                    {
                        link.hint = path.split('"').nth(1).map(str::to_owned);
                    }
                    facts.links.push(link);
                }
            }
            "call_expression" => {
                if let Some(function) = node.child_by_field_name("function") {
                    if let Some(link) = serialization_call(node, function, source) {
                        facts.links.push(link);
                    }
                    let function = function.child_by_field_name("function").unwrap_or(function);
                    let mut target = compact(text(function, source));
                    if function.kind() == "field_expression" {
                        let receiver = function
                            .child_by_field_name("value")
                            .map(|n| text(n, source));
                        let method = function
                            .child_by_field_name("field")
                            .map(|n| text(n, source));
                        let scope = facts
                            .symbols
                            .iter()
                            .rev()
                            .find(|symbol| symbol.site.contains(Site::from_node(node)));
                        if let (Some(receiver), Some(method), Some(scope)) =
                            (receiver, method, scope)
                        {
                            if receiver == "self" {
                                target = format!("Self::{method}");
                            } else if let Some(typ) =
                                receiver_type(scope.site.text(source), receiver)
                            {
                                target = format!("{}::{method}", type_name(typ));
                            }
                        }
                    }
                    if path_syntax(&target) {
                        facts.links.push(Link::new(
                            "calls",
                            "rust-symbol",
                            target,
                            Site::from_node(node),
                            0.93,
                        ));
                    }
                }
            }
            "function_item" => {
                if let Some(name) = node.child_by_field_name("name")
                    && let Some(implementation) = node
                        .parent()
                        .and_then(|block| block.parent())
                        .filter(|item| item.kind() == "impl_item")
                    && let Some(trait_name) = implementation.child_by_field_name("trait")
                {
                    let target = format!(
                        "{}::{}",
                        compact(text(trait_name, source)),
                        text(name, source)
                    );
                    if path_syntax(&target) {
                        facts.links.push(Link::new(
                            "implements",
                            "rust-symbol",
                            target,
                            Site::from_node(name),
                            0.96,
                        ));
                    }
                }
            }
            "macro_invocation" => {
                if let Some(name) = node.child_by_field_name("macro") {
                    if matches!(
                        text(name, source),
                        "tokio::select!" | "tokio::select" | "tokio::join" | "tokio::try_join"
                    ) && let Some(tokens) = node
                        .named_child(1)
                        .filter(|child| child.kind() == "token_tree")
                    {
                        scoped_macro_calls(tokens, source, &mut facts.links);
                    }
                    let path = compact(text(name, source));
                    if path_syntax(&path) {
                        facts.links.push(Link::new(
                            "expands",
                            "rust-macro",
                            path,
                            Site::from_node(name),
                            0.95,
                        ));
                    }
                }
            }
            "field_expression" | "field_initializer" => {
                if let Some(target) = field_target(node, source, &facts.symbols) {
                    facts.links.push(Link::new(
                        "references",
                        "rust-field",
                        target,
                        Site::from_node(node),
                        0.91,
                    ));
                }
            }
            "scoped_identifier" | "scoped_type_identifier" if !inside_path(node) => {
                let target = compact(text(node, source));
                if path_syntax(&target) {
                    facts.links.push(Link::new(
                        "references",
                        "rust-symbol",
                        target,
                        Site::from_node(node),
                        0.9,
                    ));
                }
            }
            "string_literal" | "raw_string_literal" if is_sql(text(node, source)) => {
                facts.spans.push(SyntaxSpan {
                    kind: "sql",
                    site: Site::from_node(node),
                })
            }
            _ => {}
        });
        Ok(facts)
    }

    fn manifest(&self, path: &Path, body: &str) -> Facts {
        if path.file_name().and_then(|s| s.to_str()) != Some("Cargo.toml") {
            return Facts::default();
        }
        let Ok(value) = body.parse::<toml::Value>() else {
            return Facts::default();
        };
        let mut facts = Facts::default();
        if let Some(name) = value
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            let library = value
                .get("lib")
                .and_then(|t| t.get("name"))
                .and_then(toml::Value::as_str)
                .unwrap_or(name);
            facts.symbols.push(Symbol {
                name: name.into(),
                kind: "package".into(),
                site: manifest_site(body, name),
                owner: None,
                keys: vec![
                    Key("cargo-package", name.replace('-', "_")),
                    Key("cargo-package", library.replace('-', "_")),
                ],
                test: false,
            });
        }
        if let Some(workspace) = value.get("workspace") {
            deps(workspace, body, &mut facts);
        }
        deps(&value, body, &mut facts);
        if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
            for table in targets.values() {
                deps(table, body, &mut facts);
            }
        }
        facts
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        match link.namespace {
            "rust-wire-type" => resolve_wire_type(cx, &link.target),
            "rust-field" => resolve_field(cx, &link.target),
            "rust-macro" => resolve_macro(cx, &link.target),
            "cargo-package" => package(cx, cx.file, &link.target, link.hint.as_deref())
                .into_iter()
                .collect(),
            "rust-mod" => {
                let loc = cx.catalog.location(cx.file);
                let dir = if let Some(hint) = &link.hint {
                    return cx
                        .file(&loc.path.parent().unwrap_or(Path::new("")).join(hint))
                        .into_iter()
                        .map(Target::File)
                        .collect();
                } else {
                    module_dir(loc.path)
                };
                rust_file(cx, loc.repo, loc.rev, &dir.join(&link.target))
                    .into_iter()
                    .map(Target::File)
                    .collect()
            }
            "rust-use" => locate(cx, &link.target, true).into_iter().collect(),
            "rust-symbol" => resolve_symbol(cx, &link.target),
            _ => Vec::new(),
        }
    }
}

/// Consecutive attributes preceding a declaration.
fn attributes<'a>(node: Node<'_>, source: &'a str) -> Vec<&'a str> {
    let mut attrs = Vec::new();
    let mut previous = node.prev_named_sibling();
    while let Some(prior) = previous {
        match prior.kind() {
            "attribute_item" => attrs.push(text(prior, source)),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        previous = prior.prev_named_sibling();
    }
    attrs
}

/// Expand grouped uses without losing their local bindings.
fn uses(node: Node<'_>, prefix: &str, source: &str, out: &mut Vec<Link>) {
    match node.kind() {
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                let nested = node.child_by_field_name("path").map_or_else(
                    || prefix.into(),
                    |p| format!("{prefix}{}::", compact(text(p, source))),
                );
                uses(list, &nested, source, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                uses(child, prefix, source, out);
            }
        }
        _ => {
            let value = node
                .child_by_field_name("path")
                .filter(|_| node.kind() == "use_as_clause")
                .unwrap_or(node);
            let name = compact(text(value, source));
            let full = if name == "self" && !prefix.is_empty() {
                prefix.trim_end_matches("::").into()
            } else {
                format!("{prefix}{name}")
            };
            if path_syntax(&full) || full.ends_with("::*") {
                let mut link = Link::new("imports", "rust-use", full, Site::from_node(node), 0.97);
                link.alias = Some(
                    node.child_by_field_name("alias")
                        .map_or_else(
                            || link.target.rsplit("::").next().unwrap_or_default(),
                            |n| text(n, source),
                        )
                        .into(),
                );
                out.push(link);
            }
        }
    }
}

/// Recover qualified calls from an executable control-flow macro's token body.
fn scoped_macro_calls(tokens: Node<'_>, source: &str, links: &mut Vec<Link>) {
    let raw = text(tokens, source);
    let Some(body) = raw.get(1..raw.len().saturating_sub(1)) else {
        return;
    };
    if !body.contains("::") {
        return;
    }
    let Ok((tree, _)) = GRAMMAR.parse(body) else {
        return;
    };
    walk(tree.root_node(), |node| {
        if node.kind() != "call_expression" {
            return;
        }
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        let target = compact(text(callee, body));
        if !target.contains("::") || !path_syntax(&target) {
            return;
        }
        let mut site = Site::from_node(node);
        site.start += tokens.start_byte() + 1;
        site.end += tokens.start_byte() + 1;
        site.lines.first += tokens.start_position().row;
        site.lines.last += tokens.start_position().row;
        links.push(Link::new("calls", "rust-symbol", target, site, 0.93));
    });
}

/// Attach Serde JSON producers and consumers to a concrete, statically named wire type.
fn serialization_call(call: Node<'_>, function: Node<'_>, source: &str) -> Option<Link> {
    let path = function.child_by_field_name("function").unwrap_or(function);
    let name = text(path, source).strip_prefix("serde_json::")?;
    let (kind, typ) = match name {
        "from_slice" | "from_str" | "from_value" | "from_reader" => {
            let annotated = || {
                let mut expression = call;
                while expression.parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "try_expression" | "await_expression" | "parenthesized_expression"
                    )
                }) {
                    expression = expression.parent()?;
                }
                let binding = expression.parent()?;
                if binding.kind() == "let_declaration"
                    && binding.child_by_field_name("value") == Some(expression)
                {
                    binding.child_by_field_name("type")
                } else {
                    None
                }
            };
            let typ = function
                .child_by_field_name("type_arguments")
                .filter(|args| args.named_child_count() == 1)
                .and_then(|args| args.named_child(0))
                .or_else(annotated)?;
            ("deserializes", text(typ, source))
        }
        "to_value" | "to_vec" | "to_string" | "to_string_pretty" => {
            let mut value = call.child_by_field_name("arguments")?.named_child(0)?;
            if value.kind() == "reference_expression" {
                value = value.child_by_field_name("value")?;
            }
            if value.kind() != "struct_expression" {
                return None;
            }
            (
                "serializes",
                text(value.child_by_field_name("name")?, source),
            )
        }
        _ => return None,
    };
    let target = compact(typ);
    path_syntax(&target)
        .then(|| Link::new(kind, "rust-wire-type", target, Site::from_node(call), 0.97))
}

/// Keep only actual type declarations after normal Rust import and alias resolution.
fn resolve_wire_type(cx: &Resolve<'_>, name: &str) -> Vec<Target> {
    resolve_symbol(cx, name)
        .into_iter()
        .filter(|target| {
            let Some(file) = cx.catalog.target_file(*target) else {
                return false;
            };
            cx.catalog
                .facts(file)
                .symbols
                .iter()
                .filter(|symbol| matches!(symbol.kind.as_str(), "struct" | "enum" | "type"))
                .any(|symbol| {
                    cx.catalog
                        .keyed(&Key("rust-wire-type", symbol.name.clone()))
                        .contains(target)
                })
        })
        .collect()
}

/// Keep literal, direction-independent Serde names attached to their declaration.
fn serde_rename(attribute: &str) -> Option<&str> {
    static RENAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\brename\s*=\s*"([A-Za-z_][A-Za-z0-9_-]*)""#)
            .unwrap_or_else(|error| panic!("checked serde field rename pattern: {error}"))
    });
    RENAME.captures(attribute)?.get(1).map(|name| name.as_str())
}

/// Resolve explicit field observations while leaving unknown receiver types unresolved.
fn field_target(node: Node<'_>, source: &str, symbols: &[Symbol]) -> Option<String> {
    let field = node.child_by_field_name("field")?;
    let field = text(field, source);
    if !path_syntax(field) || field.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let owner = if node.kind() == "field_initializer" {
        let structure = node.parent()?.parent()?;
        if structure.kind() != "struct_expression" {
            return None;
        }
        type_name(text(structure.child_by_field_name("name")?, source))
    } else {
        if node.parent().is_some_and(|parent| {
            matches!(parent.kind(), "call_expression" | "generic_function")
                && parent.child_by_field_name("function") == Some(node)
        }) {
            return None;
        }
        let receiver = text(node.child_by_field_name("value")?, source);
        if !path_syntax(receiver) || receiver.contains("::") {
            return None;
        }
        let scope = symbols.iter().rev().find(|symbol| {
            matches!(symbol.kind.as_str(), "function" | "method")
                && symbol.site.contains(Site::from_node(node))
        })?;
        if receiver == "self" {
            scope.owner.as_deref()?
        } else {
            type_name(receiver_type(scope.site.text(source), receiver)?)
        }
    };
    (path_syntax(owner) && !owner.contains("::")).then(|| format!("{owner}::{field}"))
}

/// Scope a field link to the uniquely resolved declaration of its receiver type.
fn resolve_field(cx: &Resolve<'_>, target: &str) -> Vec<Target> {
    let Some((owner, field)) = target.rsplit_once("::") else {
        return Vec::new();
    };
    let candidates = resolve_symbol(cx, owner);
    let declarations: Vec<_> = cx
        .catalog
        .keyed(&Key("rust-field-owner", type_name(owner).into()))
        .into_iter()
        .filter(|target| candidates.contains(target))
        .collect();
    let [declared] = declarations.as_slice() else {
        return Vec::new();
    };
    let Some(file) = cx.catalog.target_file(*declared) else {
        return Vec::new();
    };
    cx.catalog
        .keyed(&Key("rust-field", format!("{}::{field}", type_name(owner))))
        .into_iter()
        .filter(|target| cx.catalog.target_file(*target) == Some(file))
        .collect()
}

/// Resolve a macro through normal imports and keep only concrete macro declarations.
fn resolve_macro(cx: &Resolve<'_>, name: &str) -> Vec<Target> {
    resolve_symbol(cx, name)
        .into_iter()
        .filter(|target| {
            let Some(file) = cx.catalog.target_file(*target) else {
                return false;
            };
            cx.catalog
                .facts(file)
                .symbols
                .iter()
                .filter(|symbol| symbol.kind == "macro")
                .any(|symbol| {
                    cx.catalog
                        .symbols(file, &symbol.name, symbol.owner.as_deref())
                        .contains(target)
                })
        })
        .collect()
}

/// Avoid duplicate scopes and imports already handled by their outer syntax.
fn inside_path(node: Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if matches!(
            parent.kind(),
            "use_declaration" | "scoped_identifier" | "scoped_type_identifier"
        ) {
            return true;
        }
        if parent.kind() == "call_expression" {
            return parent
                .child_by_field_name("function")
                .is_some_and(|f| f.start_byte() == node.start_byte());
        }
        if matches!(parent.kind(), "block" | "function_item") {
            break;
        }
        current = parent.parent();
    }
    false
}

/// Remove whitespace between Rust path tokens.
fn compact(raw: &str) -> String {
    raw.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// Recognize a plain or scoped Rust name without guessing dynamic expressions.
fn path_syntax(raw: &str) -> bool {
    raw.trim_start_matches("::").split("::").all(|part| {
        !part.is_empty()
            && part
                .trim_start_matches("r#")
                .chars()
                .all(|ch| ch.is_alphanumeric() || ch == '_')
    })
}

/// Extract the enclosing explicit type name from a generic or qualified type.
fn type_name(raw: &str) -> &str {
    raw.split(['<', ' '])
        .next()
        .unwrap_or(raw)
        .rsplit("::")
        .next()
        .unwrap_or(raw)
}

/// Resolve a simple receiver from a unique typed binding or constructor hint.
fn receiver_type<'a>(source: &'a str, receiver: &str) -> Option<&'a str> {
    let mut observed = TYPE_HINT.captures_iter(source).filter_map(|m| {
        (m.get(1)?.as_str() == receiver)
            .then(|| m.get(2).map(|m| m.as_str()))
            .flatten()
    });
    let first = observed.next()?;
    observed
        .all(|item| type_name(item) == type_name(first))
        .then_some(first)
}

/// Detect SQL literals based on leading statement syntax.
fn is_sql(raw: &str) -> bool {
    let body = raw
        .trim_start_matches(['r', '#', '"'])
        .trim_start()
        .to_ascii_uppercase();
    [
        "SELECT ",
        "INSERT ",
        "UPDATE ",
        "DELETE ",
        "WITH ",
        "CREATE TABLE ",
    ]
    .iter()
    .any(|start| body.starts_with(start))
}

/// Source line used for Cargo manifest edges.
fn manifest_site(body: &str, key: &str) -> Site {
    let first = body
        .lines()
        .position(|line| line.trim_start().starts_with(key))
        .unwrap_or(0)
        + 1;
    Site {
        start: 0,
        end: 0,
        lines: Lines { first, last: first },
    }
}

/// Collect Cargo dependency aliases including workspace, target, build, and dev declarations.
fn deps(table: &toml::Value, body: &str, facts: &mut Facts) {
    for group in ["dependencies", "build-dependencies", "dev-dependencies"] {
        let Some(deps) = table.get(group).and_then(toml::Value::as_table) else {
            continue;
        };
        for (alias, options) in deps {
            let name = options
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(alias);
            let mut link = Link::new(
                "depends_on",
                "cargo-package",
                name.replace('-', "_"),
                manifest_site(body, alias),
                1.0,
            );
            link.alias = Some(alias.replace('-', "_"));
            link.hint = if options.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                Some("workspace".into())
            } else if let Some(path) = options.get("path").and_then(toml::Value::as_str) {
                Some(format!("path:{path}"))
            } else {
                options
                    .get("git")
                    .and_then(toml::Value::as_str)
                    .map(|url| format!("git:{url}"))
            };
            facts.links.push(link);
        }
    }
}

/// A module declared by this Rust source file.
fn module_dir(path: &Path) -> PathBuf {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "lib.rs" | "main.rs" | "mod.rs"))
    {
        path.parent().unwrap_or(Path::new("")).to_owned()
    } else {
        path.with_extension("")
    }
}

/// Find a module by the two conventional Rust file locations.
fn rust_file(cx: &Resolve<'_>, repo: &str, rev: &str, stem: &Path) -> Option<usize> {
    cx.catalog
        .file(repo, rev, &normalize(&stem.with_extension("rs")))
        .or_else(|| cx.catalog.file(repo, rev, &normalize(&stem.join("mod.rs"))))
}

/// Select a Cargo package using explicit path or Git provenance when available.
fn package(cx: &Resolve<'_>, manifest: usize, name: &str, hint: Option<&str>) -> Option<Target> {
    let loc = cx.catalog.location(manifest);
    if hint == Some("workspace") {
        let root = cx
            .catalog
            .file(loc.repo, loc.rev, Path::new("Cargo.toml"))?;
        let link = cx.catalog.binding(root, "cargo-package", name)?;
        return package(
            cx,
            root,
            &link.target,
            link.hint.as_deref().filter(|hint| *hint != "workspace"),
        );
    }
    let candidates = cx.catalog.keyed(&Key("cargo-package", name.into()));
    let mut found: Vec<_> = candidates
        .into_iter()
        .filter(|target| {
            let Some(file) = cx.catalog.target_file(*target) else {
                return false;
            };
            let candidate = cx.catalog.location(file);
            if !candidate.primary && (candidate.repo != loc.repo || candidate.rev != loc.rev) {
                return false;
            }
            if let Some(relative) = hint.and_then(|h| h.strip_prefix("path:")) {
                let path = normalize(&loc.path.parent().unwrap_or(Path::new("")).join(relative));
                if let Ok(other) = path.strip_prefix("..") {
                    let mut pieces = other.components();
                    let repo = pieces.next().and_then(|part| part.as_os_str().to_str());
                    return repo == Some(candidate.repo)
                        && pieces.as_path().join("Cargo.toml") == candidate.path;
                }
                return candidate.repo == loc.repo && path.join("Cargo.toml") == candidate.path;
            }
            if let Some(url) = hint.and_then(|h| h.strip_prefix("git:")) {
                return url
                    .split(['?', '#'])
                    .next()
                    .unwrap_or(url)
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .map(|name| name.trim_end_matches(".git"))
                    == Some(candidate.repo);
            }
            true
        })
        .collect();
    if found.len() > 1 {
        let local: Vec<_> = found
            .iter()
            .copied()
            .filter(|target| {
                cx.catalog.target_file(*target).is_some_and(|n| {
                    let at = cx.catalog.location(n);
                    at.repo == loc.repo && at.rev == loc.rev
                })
            })
            .collect();
        if !local.is_empty() {
            found = local;
        }
    }
    (found.len() == 1).then(|| found[0])
}

/// Resolve a module or package prefix from an expanded Rust path.
fn locate(cx: &Resolve<'_>, raw: &str, allow_shorter: bool) -> Option<Target> {
    let mut parts: Vec<_> = raw
        .trim_start_matches("::")
        .trim_end_matches("::*")
        .split("::")
        .collect();
    let lead = parts.remove(0);
    let at = cx.catalog.location(cx.file);
    let manifest = cx.manifest("Cargo.toml");
    let (repo, rev, base, pkg) = match lead {
        "crate" => (
            at.repo,
            at.rev,
            manifest
                .map(|id| cx.catalog.location(id).path)
                .and_then(Path::parent)
                .unwrap_or(Path::new(""))
                .join("src"),
            None,
        ),
        "self" => (at.repo, at.rev, module_dir(at.path), None),
        "super" => {
            let mut base = module_dir(at.path);
            base.pop();
            while parts.first() == Some(&"super") {
                base.pop();
                parts.remove(0);
            }
            (at.repo, at.rev, base, None)
        }
        _ => {
            let manifest = manifest?;
            let dep = cx.catalog.binding(manifest, "cargo-package", lead);
            let (name, hint) = dep.map_or((lead, None), |dep| {
                (dep.target.as_str(), dep.hint.as_deref())
            });
            let target = package(cx, manifest, name, hint)?;
            let found = cx.catalog.location(cx.catalog.target_file(target)?);
            (
                found.repo,
                found.rev,
                found.path.parent()?.join("src"),
                Some(target),
            )
        }
    };
    for count in (1..=parts.len()).rev() {
        if !allow_shorter && count != parts.len() {
            break;
        }
        let stem = parts[..count]
            .iter()
            .fold(base.clone(), |dir, part| dir.join(part));
        if let Some(file) = rust_file(cx, repo, rev, &stem) {
            return Some(Target::File(file));
        }
    }
    if parts.is_empty() || allow_shorter {
        if lead == "self" && parts.is_empty() {
            return Some(Target::File(cx.file));
        }
        for path in [
            base.join("lib.rs"),
            base.join("main.rs"),
            base.join("mod.rs"),
            base.with_extension("rs"),
        ] {
            if let Some(file) = cx.catalog.file(repo, rev, &normalize(&path)) {
                return Some(Target::File(file));
            }
        }
        return pkg;
    }
    None
}

/// Resolve name, qualified function, typed method, and Cargo/use aliases.
fn resolve_symbol(cx: &Resolve<'_>, name: &str) -> Vec<Target> {
    resolve_path(cx, name, 0)
}

/// Follow verified public re-exports while bounding module and alias recursion.
fn resolve_path(cx: &Resolve<'_>, name: &str, depth: usize) -> Vec<Target> {
    if depth > 4 {
        return Vec::new();
    }

    let mut raw = name.to_owned();
    for _ in 0..3 {
        let lead = raw.split("::").next().unwrap_or_default();
        let mut aliases = cx
            .facts
            .links
            .iter()
            .filter(|link| link.namespace == "rust-use" && link.alias.as_deref() == Some(lead));
        let Some(binding) = aliases.next() else { break };
        if aliases.any(|other| other.target != binding.target) || binding.target == lead {
            break;
        }
        raw = format!("{}{}", binding.target, &raw[lead.len()..]);
    }
    let mut parts: Vec<_> = raw.split("::").collect();
    let Some(last) = parts.pop() else {
        return Vec::new();
    };
    if parts.is_empty() {
        return cx.catalog.symbols(cx.file, last, None);
    }
    let mut result = Vec::new();
    if let Some(Target::File(file)) = locate(cx, &parts.join("::"), false) {
        result.extend(exported(cx, file, last, None, depth));
    }
    if result.is_empty()
        && parts.len() == 1
        && !matches!(parts[0], "crate" | "self" | "super" | "Self")
        && let Some(Target::File(file)) = locate(cx, &format!("self::{}", parts[0]), false)
    {
        result.extend(exported(cx, file, last, None, depth));
    }
    let owner = parts.last().copied().unwrap_or_default();
    if owner == "Self" {
        if let Some(typ) = cx.owner.and_then(|s| s.owner.as_deref()) {
            result.extend(cx.catalog.symbols(cx.file, last, Some(typ)));
        }
    } else if owner.starts_with(char::is_uppercase) {
        let base = parts[..parts.len() - 1].join("::");
        if let Some(Target::File(file)) = (!base.is_empty())
            .then(|| locate(cx, &base, false))
            .flatten()
        {
            result.extend(exported(cx, file, last, Some(owner), depth));
            if result.is_empty() {
                let location = cx.catalog.location(file);
                result.extend(
                    cx.catalog
                        .keyed(&Key("rust-method", format!("{owner}::{last}")))
                        .into_iter()
                        .filter(|target| {
                            cx.catalog.target_file(*target).is_some_and(|i| {
                                let found = cx.catalog.location(i);
                                found.repo == location.repo
                                    && (found.primary || found.rev == location.rev)
                            })
                        }),
                );
            }
        } else if parts.len() == 1 {
            result.extend(cx.catalog.symbols(cx.file, last, Some(owner)));
            if result.is_empty() {
                result.extend(cx.resources(Key("rust-method", format!("{owner}::{last}"))));
            }
        }
    }
    result
}

/// Resolve an item inside a module or through its explicitly named public re-export.
fn exported(
    cx: &Resolve<'_>,
    file: usize,
    name: &str,
    owner: Option<&str>,
    depth: usize,
) -> Vec<Target> {
    let mut found = cx.catalog.symbols(file, name, owner);
    if found.is_empty() {
        let facts = cx.catalog.facts(file);
        let local = Resolve {
            catalog: cx.catalog,
            file,
            facts,
            owner: None,
        };
        for binding in facts.links.iter().filter(|l| {
            l.hint.as_deref() == Some("reexport")
                && l.alias.as_deref() == Some(owner.unwrap_or(name))
        }) {
            let path = if owner.is_some() {
                format!("{}::{name}", binding.target)
            } else {
                binding.target.clone()
            };
            found.extend(resolve_path(&local, &path, depth + 1));
        }
    }
    if found.is_empty() && depth < 4 {
        let facts = cx.catalog.facts(file);
        let local = Resolve {
            catalog: cx.catalog,
            file,
            facts,
            owner: None,
        };
        for binding in facts
            .links
            .iter()
            .filter(|l| l.hint.as_deref() == Some("reexport") && l.target.ends_with("::*"))
        {
            let module = binding.target.trim_end_matches("::*");
            let destination = locate(&local, module, false).or_else(|| {
                (!module.starts_with("crate::")
                    && !module.starts_with("self::")
                    && !module.starts_with("super::"))
                .then(|| locate(&local, &format!("self::{module}"), false))
                .flatten()
            });
            if let Some(Target::File(other)) = destination
                && other != file
            {
                found.extend(exported(cx, other, name, owner, depth + 1));
            }
        }
        let mut unique = std::collections::HashSet::new();
        found.retain(|target| unique.insert(*target));
    }
    found
}

#[cfg(test)]
mod tests {
    /// Keep statically typed wire shapes and trait dispatch visible as graph evidence.
    #[test]
    fn wire_shapes_and_trait_receiver_are_explicit() -> anyhow::Result<()> {
        let source = r#"
struct Packet { status: u8 }
trait Sink { fn deliver(&self); }
fn run(bytes: &[u8], sink: &dyn Sink) {
    let _: Packet = serde_json::from_slice(bytes)?;
    let _ = serde_json::from_str::<Packet>("{}");
    let _ = serde_json::to_value(&Packet { status: 1 });
    sink.deliver();
}
"#;
        let facts = super::Rust.analyze(std::path::Path::new("example.rs"), source)?;
        let links = facts
            .links
            .iter()
            .map(|link| (link.kind, link.target.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            links
                .iter()
                .filter(|&&v| v == ("deserializes", "Packet"))
                .count(),
            2
        );
        assert!(links.contains(&("serializes", "Packet")));
        assert!(links.contains(&("calls", "Sink::deliver")));
        Ok(())
    }

    /// Scoped calls inside known executable control macros retain their source line.
    #[test]
    fn tokio_select_preserves_scoped_calls() -> anyhow::Result<()> {
        let source =
            "async fn run() {\n tokio::select! {\n   outcome = client::call() => outcome,\n }\n}";
        let facts = super::Rust.analyze(std::path::Path::new("example.rs"), source)?;
        assert!(facts.links.iter().any(|link| link.kind == "calls"
            && link.target == "client::call"
            && link.site.lines.first == 3));
        Ok(())
    }

    /// Capture concrete Rust edge evidence without assigning unknown receivers a type.
    #[test]
    fn typed_fields_traits_and_macro_sites() -> anyhow::Result<()> {
        let source = r#"
struct Packet {
    #[serde(rename = "wire_status")]
    status: u8,
}
trait Decode { fn decode(&self) -> u8; }
macro_rules! identity { ($x:expr) => { $x } }
impl Decode for Packet {
    fn decode(&self) -> u8 { identity!(self.status) }
}
fn number(packet: Packet) -> u8 { packet.status }
"#;
        let facts = super::Rust.analyze(std::path::Path::new("example.rs"), source)?;
        assert!(facts.symbols.iter().any(|symbol| {
            symbol.kind == "field"
                && symbol
                    .keys
                    .iter()
                    .any(|key| key.0 == "rust-field" && key.1 == "Packet::wire_status")
        }));
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.namespace == "rust-field" && link.target == "Packet::status")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.kind == "implements" && link.target == "Decode::decode")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.kind == "expands" && link.target == "identity")
        );
        Ok(())
    }

    use super::*;

    /// Resolve grouped imports and keep doc, guard, and test ownership.
    #[test]
    fn rust_observations() -> Result<()> {
        let source = r#"
use crate::{data::Store as Db, super::other};
/// Opens an object.
fn open(db: &Db) { if true { db.read(); } }
#[cfg(test)] mod tests { #[test] fn checks() {} }
"#;
        let facts = Rust.analyze(Path::new("src/lib.rs"), source)?;
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.alias.as_deref() == Some("Db")
                    && link.target == "crate::data::Store")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|link| link.kind == "calls" && link.target == "Db::read")
        );
        assert!(facts.docs.iter().any(|comment| comment.owner.is_some()));
        assert!(
            facts
                .spans
                .iter()
                .any(|span| span.kind == "guard" && span.site.text(source).contains("db.read()"))
        );
        assert!(
            facts
                .symbols
                .iter()
                .any(|symbol| symbol.name == "tests" && symbol.test)
        );
        Ok(())
    }
}
