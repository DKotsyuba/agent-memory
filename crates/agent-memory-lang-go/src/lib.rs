//! Go package, import, and receiver evidence grounded in the Go grammar.

use std::{path::Path, sync::LazyLock};

use agent_memory_core::{
    language::{
        Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Symbol, SyntaxSpan, Target,
        literal, text, walk,
    },
    reference::Lines,
};
use anyhow::Result;
use tree_sitter::Node;

static GO: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "go",
        tree_sitter_go::LANGUAGE.into(),
        include_str!("go.scm"),
    )
});

/// Registry entry for Go and go.mod manifests.
pub struct Go;

impl LanguagePlugin for Go {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        (path.extension().and_then(|ext| ext.to_str()) == Some("go")).then_some(&GO)
    }

    fn analyze(&self, path: &Path, source: &str) -> Result<Facts> {
        let (tree, mut facts) = GO.parse(source)?;
        let root = tree.root_node();
        facts.links.clear();
        facts.docs.retain_mut(|comment| {
            let Some(node) =
                root.named_descendant_for_byte_range(comment.site.start, comment.site.end)
            else {
                return false;
            };
            let mut next = node.next_named_sibling();
            while next.is_some_and(|node| node.kind() == "comment") {
                next = next.and_then(|n| n.next_named_sibling());
            }
            let Some(declaration) = next else {
                return false;
            };
            if declaration.start_position().row > node.end_position().row + 1
                && node
                    .next_named_sibling()
                    .is_none_or(|n| n.kind() != "comment")
            {
                return false;
            }
            comment.owner = facts
                .symbols
                .iter()
                .find(|symbol| Site::from_node(declaration).contains(symbol.site))
                .map(|s| s.site);
            comment.owner.is_some()
        });
        for symbol in &mut facts.symbols {
            symbol.test = self.is_test(path)
                || symbol.name.starts_with("Test")
                || symbol.name.starts_with("Benchmark");
            if let Some(node) =
                root.named_descendant_for_byte_range(symbol.site.start, symbol.site.end)
            {
                if node.kind() == "type_spec"
                    && node
                        .child_by_field_name("type")
                        .is_some_and(|t| t.kind() == "interface_type")
                {
                    symbol.kind = "interface".into();
                }
                symbol.owner = node
                    .child_by_field_name("receiver")
                    .and_then(|n| n.named_child(0))
                    .and_then(|n| n.child_by_field_name("type"))
                    .map(|n| clean_type(text(n, source)).into());
            }
        }
        let mut calls = Vec::new();
        walk(root, |node| match node.kind() {
            "import_spec" => {
                if let Some(path) = node
                    .child_by_field_name("path")
                    .and_then(|n| literal(text(n, source)))
                {
                    let alias = node.child_by_field_name("name").map_or_else(
                        || path.rsplit('/').next().unwrap_or(path),
                        |n| text(n, source),
                    );
                    let mut link = Link::new(
                        "imports",
                        "go-import",
                        path.into(),
                        Site::from_node(node),
                        0.99,
                    );
                    link.alias = Some(alias.into());
                    facts.links.push(link);
                }
            }
            "call_expression" => {
                if let Some(function) = node.child_by_field_name("function") {
                    calls.push((
                        Site::from_node(node),
                        Site::from_node(function),
                        function.kind() == "selector_expression",
                    ));
                }
            }
            "interpreted_string_literal" | "raw_string_literal" => {
                let sql = text(node, source)
                    .trim_start_matches(['"', '\x60'])
                    .trim_start()
                    .to_ascii_uppercase();
                if ["SELECT ", "INSERT ", "UPDATE ", "DELETE ", "WITH "]
                    .iter()
                    .any(|prefix| sql.starts_with(prefix))
                {
                    facts.spans.push(SyntaxSpan {
                        kind: "sql",
                        site: Site::from_node(node),
                    });
                }
            }
            _ => {}
        });
        for (site, callee, selector) in calls {
            let value = callee.text(source);
            if selector {
                if let Some((receiver, method)) = value.split_once('.')
                    && !method.contains('.')
                {
                    if facts
                        .links
                        .iter()
                        .any(|l| l.alias.as_deref() == Some(receiver))
                    {
                        facts.links.push(Link::new(
                            "calls",
                            "go-qualified",
                            value.into(),
                            site,
                            0.96,
                        ));
                    } else if let Some(symbol) =
                        facts.symbols.iter().rev().find(|s| s.site.contains(site))
                        && let Some(scope) =
                            root.named_descendant_for_byte_range(symbol.site.start, symbol.site.end)
                        && let Some(typ) = receiver_type(scope, receiver, source)
                    {
                        let mut link = Link::new("calls", "go-receiver", method.into(), site, 0.9);
                        link.hint = Some(typ);
                        facts.links.push(link);
                    }
                }
            } else if value.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
                facts
                    .links
                    .push(Link::new("calls", "go-local", value.into(), site, 0.94));
            }
        }
        Ok(facts)
    }

    fn manifest(&self, path: &Path, body: &str) -> Facts {
        if path.file_name().and_then(|v| v.to_str()) != Some("go.mod") {
            return Facts::default();
        }
        let mut facts = Facts::default();
        let mut requirements = false;
        for (i, line) in body.lines().enumerate() {
            let line = line.split("//").next().unwrap_or_default().trim();
            let site = Site {
                start: 0,
                end: 0,
                lines: Lines {
                    first: i + 1,
                    last: i + 1,
                },
            };
            if let Some(module) = line.strip_prefix("module ") {
                let module = literal(module.trim()).unwrap_or(module.trim());
                facts.symbols.push(Symbol {
                    name: module.into(),
                    kind: "package".into(),
                    site,
                    owner: None,
                    keys: vec![Key("go-module", module.into())],
                    test: false,
                });
            } else if line == "require (" {
                requirements = true;
            } else if line == ")" {
                requirements = false;
            } else if let Some(require) = line
                .strip_prefix("require ")
                .or_else(|| requirements.then_some(line))
                && let Some(name) = require.split_whitespace().next()
            {
                facts
                    .links
                    .push(Link::new("depends_on", "go-module", name.into(), site, 1.0));
            }
        }
        facts
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        let loc = cx.catalog.location(cx.file);
        match link.namespace {
            "go-module" => cx.resources(Key("go-module", link.target.clone())),
            "go-import" => package_files(cx, &link.target)
                .first()
                .copied()
                .map(Target::File)
                .into_iter()
                .collect(),
            "go-qualified" => {
                let Some((alias, name)) = link.target.split_once('.') else {
                    return Vec::new();
                };
                cx.facts
                    .links
                    .iter()
                    .filter(|l| l.namespace == "go-import" && l.alias.as_deref() == Some(alias))
                    .flat_map(|l| package_files(cx, &l.target))
                    .flat_map(|f| cx.catalog.symbols(f, name, None))
                    .collect()
            }
            _ => {
                let owner = link.hint.as_deref();
                if let Some((alias, typ)) = owner.and_then(|owner| owner.split_once('.')) {
                    return cx
                        .facts
                        .links
                        .iter()
                        .filter(|l| l.namespace == "go-import" && l.alias.as_deref() == Some(alias))
                        .flat_map(|l| package_files(cx, &l.target))
                        .flat_map(|f| cx.catalog.symbols(f, &link.target, Some(typ)))
                        .collect();
                }
                cx.catalog
                    .files_in(
                        loc.repo,
                        loc.rev,
                        loc.path.parent().unwrap_or(Path::new("")),
                    )
                    .into_iter()
                    .flat_map(|f| cx.catalog.symbols(f, &link.target, owner))
                    .collect()
            }
        }
    }

    fn is_test(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|part| part.to_str())
            .is_some_and(|name| name.ends_with("_test.go"))
    }
}

/// Read an unambiguous method or function receiver from an explicit type or composite literal.
fn receiver_type(scope: Node<'_>, name: &str, source: &str) -> Option<String> {
    let mut hints = Vec::new();
    walk(scope, |node| {
        if matches!(node.kind(), "parameter_declaration" | "var_spec")
            && node
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == name)
            && let Some(typ) = node.child_by_field_name("type")
        {
            hints.push(clean_type(text(typ, source)).to_owned());
        }
        if node.kind() == "short_var_declaration"
            && let Some(left) = node.child_by_field_name("left")
            && left.named_child_count() == 1
            && text(left, source) == name
            && let Some(value) = node
                .child_by_field_name("right")
                .and_then(|n| n.named_child(0))
        {
            let value = if value.kind() == "unary_expression" {
                value.child_by_field_name("operand").unwrap_or(value)
            } else {
                value
            };
            if let Some(typ) = value.child_by_field_name("type") {
                hints.push(clean_type(text(typ, source)).into());
            }
        }
    });
    hints.sort();
    hints.dedup();
    (hints.len() == 1).then(|| hints.remove(0))
}

/// Strip pointer and type argument syntax while retaining an explicit package prefix.
fn clean_type(value: &str) -> &str {
    value
        .trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or(value)
        .trim()
}

/// Resolve the longest indexed go.mod module prefix and enumerate the effective package files.
fn package_files(cx: &Resolve<'_>, import: &str) -> Vec<usize> {
    for end in
        std::iter::once(import.len()).chain(import.match_indices('/').rev().map(|(index, _)| index))
    {
        let module = &import[..end];
        let candidates = cx.resources(Key("go-module", module.into()));
        let [target] = candidates.as_slice() else {
            continue;
        };
        let Some(file) = cx.catalog.target_file(*target) else {
            continue;
        };
        let at = cx.catalog.location(file);
        let dir = at
            .path
            .parent()
            .unwrap_or(Path::new(""))
            .join(import[end..].trim_start_matches('/'));
        let result: Vec<_> = cx
            .catalog
            .files_in(at.repo, at.rev, &dir)
            .into_iter()
            .filter(|&file| {
                let at = cx.catalog.location(file);
                at.path.extension().and_then(|e| e.to_str()) == Some("go") && !Go.is_test(at.path)
            })
            .collect();
        if !result.is_empty() {
            return result;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Observe Go declarations, receiver and imported calls, docs, and test symbols.
    #[test]
    fn go_observations() -> Result<()> {
        let source = r#"
package example
import dep "example.net/lib"
type Client struct {}
type Worker interface { Run() }
func (c *Client) Run() { dep.Handle() }
func execute(c *Client) { c.Run() }
// TestRead tests reads.
func TestRead() {}
"#;
        let facts = Go.analyze(Path::new("sample_test.go"), source)?;
        assert!(
            facts
                .symbols
                .iter()
                .any(|s| s.kind == "interface" && s.name == "Worker")
        );
        assert!(facts.symbols.iter().any(|s| s.name == "TestRead" && s.test));
        assert!(facts.docs.iter().any(|c| c.owner.is_some()));
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.namespace == "go-qualified" && l.target == "dep.Handle")
        );
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.namespace == "go-receiver" && l.hint.as_deref() == Some("Client"))
        );
        Ok(())
    }
}
