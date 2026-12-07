//! JSON-RPC method and tagged socket request observations.

use agent_memory_core::{
    language::{literal, text, walk},
    protocol::{Direction, Endpoint, Input, ProtocolPlugin},
};
use regex::Regex;
use std::{collections::BTreeMap, sync::LazyLock};
use tree_sitter::{Node, Parser};

macro_rules! re {
    ($name:ident,$value:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new($value).unwrap_or_else(|e| panic!("checked RPC regex: {e}"))
        });
    };
}
re!(TAG, r#"\btag\s*=\s*"(op|method|type)""#);
re!(RENAME_ALL, r#"\brename_all\s*=\s*"([^"]+)""#);
re!(RENAME, r#"\brename\s*=\s*"([\w./-]+)""#);
re!(
    ENVELOPE,
    r#""(op|method|type)"\s*:\s*("[\w./-]+"|[^,}\n]+)"#
);
re!(LITERAL, r#""([\w./-]+)""#);
re!(
    VARIANT,
    r"\b([A-Z]\w*(?:Request|Command|Operation)\w*)::([A-Z]\w*)"
);

/// Registry entry for socket and RPC protocols.
pub struct Rpc;

impl ProtocolPlugin for Rpc {
    fn extract(&self, input: Input<'_>, out: &mut Vec<Endpoint>) {
        if !input.file.path.ends_with(".rs") {
            return;
        }
        let src = &input.file.body;
        if !["match", "json!", "::call", "rpc(", "exchange(", "serde("]
            .iter()
            .any(|key| src.contains(key))
        {
            return;
        }
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return;
        }
        let Some(tree) = parser.parse(src, None) else {
            return;
        };
        walk(tree.root_node(), |node| match node.kind() {
            "match_arm" => dispatch(input, node, out),
            "enum_item" => tagged(input, node, out),
            "call_expression" => client(input, node, out),
            "macro_invocation" => envelope(input, node, out),
            _ => {}
        });
    }

    fn workspace(&self, files: &[Input<'_>], out: &mut Vec<Endpoint>) {
        let bindings: Vec<_> = out
            .iter()
            .filter(|e| e.protocol == "socket-op" && e.direction == Direction::Provider)
            .filter_map(|e| {
                Some((
                    e.rule.strip_prefix("tagged request ")?.to_owned(),
                    e.key.clone()?,
                    files[e.file].file.repo.clone(),
                ))
            })
            .collect();
        let mut types = BTreeMap::<String, Vec<(String, String)>>::new();
        for (binding, key, repo) in bindings {
            let entry = types.entry(binding).or_default();
            if !entry.contains(&(key.clone(), repo.clone())) {
                entry.push((key, repo));
            }
        }
        for input in files
            .iter()
            .copied()
            .filter(|i| i.file.path.ends_with(".rs"))
        {
            for m in VARIANT.find_iter(&input.file.body) {
                let Some(candidates) = types.get(m.as_str()) else {
                    continue;
                };
                let local: Vec<_> = candidates
                    .iter()
                    .filter(|(_, r)| *r == input.file.repo)
                    .collect();
                let candidate = match local.as_slice() {
                    [one] => Some(*one),
                    [] if candidates.len() == 1 => candidates.first(),
                    _ => None,
                };
                let preceding = input.file.body[..m.start()]
                    .lines()
                    .next_back()
                    .unwrap_or_default();
                if preceding.contains("=>") || preceding.trim().is_empty() {
                    continue;
                }
                let mut e = Endpoint::new(
                    input.index,
                    "socket-op",
                    Direction::Consumer,
                    input.line(m.start()),
                    candidate.map(|(key, _)| key.clone()),
                    format!("typed {}", m.as_str()),
                );
                e.namespace = candidate.map(|(_, repo)| repo.clone());
                e.unresolved = "ambiguous tagged request declaration";
                e.confidence = 0.9;
                out.push(e);
            }
        }
    }
}

/// Keep literal dispatcher arms with method-specific wire evidence.
fn dispatch(input: Input<'_>, arm: Node<'_>, out: &mut Vec<Endpoint>) {
    let src = &input.file.body;
    let Some(outer) = arm
        .parent()
        .and_then(|n| n.parent())
        .filter(|n| n.kind() == "match_expression")
    else {
        return;
    };
    let selector = outer
        .child_by_field_name("value")
        .map_or("", |n| text(n, src));
    let function = ancestor(arm, "function_item")
        .and_then(|n| n.child_by_field_name("name"))
        .map_or("", |n| text(n, src));
    let path = input.file.path.as_str();
    let repo = input.file.repo.as_str();
    let explicit = (repo == "agent-run" && path.ends_with("/dispatch.rs") && function == "call")
        || (repo == "agent-quota"
            && path == "src/service.rs"
            && selector.contains("request.method"))
        || (repo == "agent-pool"
            && path == "src/ipc.rs"
            && selector.contains("request.method")
            && !matches!(
                function,
                "admit" | "validate_request" | "required_capability"
            ))
        || (selector.contains("method")
            && matches!(
                function,
                "dispatch" | "handle_request" | "route_request" | "call"
            ));
    let tag = if explicit {
        Some("method")
    } else if ["socket", "wire", "ipc", "protocol"]
        .iter()
        .any(|p| path.contains(p))
    {
        ["op", "type"].into_iter().find(|field| {
            selector.contains(&format!(".{field}")) || selector.contains(&format!("\"{field}\""))
        })
    } else {
        None
    };
    let Some(tag) = tag else { return };
    let Some(pattern) = arm.child_by_field_name("pattern") else {
        return;
    };
    for capture in LITERAL.captures_iter(text(pattern, src)) {
        let Some(key) = capture.get(1) else { continue };
        let line = input.line(pattern.start_byte() + key.start());
        if explicit {
            let mut e = Endpoint::new(
                input.index,
                "rpc",
                Direction::Provider,
                line,
                Some(key.as_str().into()),
                "literal method dispatch",
            )
            .scoped(repo);
            e.confidence = 1.0;
            e.anchor = true;
            out.push(e);
        }
        out.push(
            Endpoint::new(
                input.index,
                "socket-op",
                Direction::Provider,
                line,
                Some(format!("{tag}:{}", key.as_str())),
                "socket dispatcher",
            )
            .scoped(repo),
        );
    }
}

/// Extract Deserialize request variant discriminators from their exact serde tags.
fn tagged(input: Input<'_>, node: Node<'_>, out: &mut Vec<Endpoint>) {
    let src = &input.file.body;
    let Some(name) = node.child_by_field_name("name").map(|n| text(n, src)) else {
        return;
    };
    if !["Request", "Command", "Operation"]
        .iter()
        .any(|x| name.contains(x))
        || ["Response", "Result", "Reply", "Event", "Output"]
            .iter()
            .any(|x| name.contains(x))
    {
        return;
    }
    let attrs = attributes(node, src);
    if !attrs.contains("Deserialize") {
        return;
    }
    let Some(tag) = TAG
        .captures(&attrs)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str())
    else {
        return;
    };
    let naming = RENAME_ALL
        .captures(&attrs)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str());
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut cursor = body.walk();
    for variant in body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "enum_variant")
    {
        let Some(raw) = variant.child_by_field_name("name").map(|n| text(n, src)) else {
            continue;
        };
        let attr = attributes(variant, src);
        let explicit = RENAME
            .captures(&attr)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str().to_owned());
        let name_key = explicit.or_else(|| match naming {
            None => Some(raw.into()),
            Some("snake_case") => Some(snake(raw, '_')),
            Some("kebab-case") => Some(snake(raw, '-')),
            Some("lowercase") => Some(raw.to_ascii_lowercase()),
            Some("camelCase") => Some(lower_first(raw)),
            _ => None,
        });
        let mut e = Endpoint::new(
            input.index,
            "socket-op",
            Direction::Provider,
            variant.start_position().row + 1,
            name_key.map(|key| format!("{tag}:{key}")),
            format!("tagged request {name}::{raw}"),
        )
        .scoped(&input.file.repo);
        e.confidence = 0.86;
        e.unresolved = "unsupported enum rename convention";
        out.push(e);
    }
}

/// Recognize known literal socket adapters without inferring the target authority from a method alone.
fn client(input: Input<'_>, node: Node<'_>, out: &mut Vec<Endpoint>) {
    let src = &input.file.body;
    let Some(callee) = node.child_by_field_name("function").map(|n| text(n, src)) else {
        return;
    };
    let name = callee.rsplit([':', '.']).next().unwrap_or(callee);
    let path = input.file.path.as_str();
    let repo = input.file.repo.as_str();
    let (target, index) = match name {
        "run_rpc" => ("agent-run", 1),
        "exchange" if path.ends_with("/quota_client.rs") => ("agent-quota", 2),
        "call" if callee.ends_with("quota::call") => ("agent-quota", 2),
        "call" if callee.ends_with("run::call") => ("agent-run", 2),
        "call" if callee.ends_with("pool_socket::call") => ("agent-pool", 2),
        "rpc" if path.ends_with("/pool_chat.rs") => ("agent-pool", 1),
        "rpc"
            if repo == "agent-hub"
                && (path.ends_with("/run.rs") || path.ends_with("/run_processes.rs")) =>
        {
            ("agent-run", 2)
        }
        "call" if callee.starts_with("broker.") => ("agent-run", 0),
        "rpc" | "rpc_call" | "json_rpc" | "send_rpc" | "socket_request" => (repo, 0),
        _ => return,
    };
    let Some(arg) = node
        .child_by_field_name("arguments")
        .and_then(|args| args.named_child(index))
    else {
        return;
    };
    let raw = text(arg, src);
    // The observer plug-in proves the typed selector at these delegated sinks.
    if raw.contains("request.resource.method()") {
        return;
    }
    let key = literal(raw).map(str::to_owned);
    out.push(
        Endpoint::new(
            input.index,
            "rpc",
            Direction::Consumer,
            node.start_position().row + 1,
            key,
            callee,
        )
        .scoped(target),
    );
}

/// Observe actual request envelope fields, leaving variable keys unresolved.
fn envelope(input: Input<'_>, node: Node<'_>, out: &mut Vec<Endpoint>) {
    let src = &input.file.body;
    let root = text(node, src);
    if !root
        .split('!')
        .next()
        .is_some_and(|x| x.trim().ends_with("json"))
    {
        return;
    }
    if !root.contains("\"params\"")
        && !["socket", "wire", "ipc", "transport", "protocol"]
            .iter()
            .any(|p| input.file.path.contains(p))
    {
        return;
    }
    for cap in ENVELOPE.captures_iter(root) {
        let (Some(tag), Some(value)) = (cap.get(1), cap.get(2)) else {
            continue;
        };
        let raw = value.as_str().trim();
        if raw == "\"tools/call\"" {
            continue;
        }
        let key = literal(raw);
        let line = input.line(node.start_byte() + tag.start());
        if tag.as_str() == "method" && root.contains("\"params\"") {
            out.push(
                Endpoint::new(
                    input.index,
                    "rpc",
                    Direction::Consumer,
                    line,
                    key.map(str::to_owned),
                    "JSON request envelope",
                )
                .scoped(&input.file.repo),
            );
        }
        if !root.contains("\"result\"") && !root.contains("\"error\"") {
            out.push(Endpoint::new(
                input.index,
                "socket-op",
                Direction::Consumer,
                line,
                key.map(|value| format!("{}:{value}", tag.as_str())),
                "socket discriminator",
            ));
        }
    }
}

fn ancestor<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut candidate = node.parent();
    while let Some(node) = candidate {
        if node.kind() == kind {
            return Some(node);
        }
        candidate = node.parent();
    }
    None
}
fn attributes(node: Node<'_>, source: &str) -> String {
    let mut prior = node.prev_named_sibling();
    let mut result = String::new();
    while let Some(p) = prior {
        if p.kind() == "attribute_item" {
            result.push_str(text(p, source));
        } else if !matches!(p.kind(), "line_comment" | "block_comment") {
            break;
        }
        prior = p.prev_named_sibling();
    }
    result
}
fn snake(raw: &str, separator: char) -> String {
    let mut value = String::new();
    for (i, c) in raw.chars().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            value.push(separator);
        }
        value.push(c.to_ascii_lowercase());
    }
    value
}
fn lower_first(raw: &str) -> String {
    let mut chars = raw.chars();
    chars
        .next()
        .into_iter()
        .flat_map(char::to_lowercase)
        .chain(chars)
        .collect()
}
