//! JSON-RPC method and tagged socket request observations.

mod receiver;

use agent_memory_core::{
    language::{literal, text, walk},
    protocol::{Definitions, Direction, Endpoint, Input, ProtocolPlugin, per_file},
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
    PRIVATE_METHOD,
    r#"(?s)^matches!\s*\(\s*\w+\.get\("method"\)\.and_then\(Value::as_str\)\s*,\s*Some\(([^)]+)\)"#
);

/// Registry entry for socket and RPC protocols.
pub struct Rpc;

impl ProtocolPlugin for Rpc {
    fn extract(&self, input: Input<'_>, out: &mut Vec<Endpoint>) {
        if input.file.path.ends_with(".ts") {
            typescript_frames(input, out);
            return;
        }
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

    fn bind(
        &self,
        files: &[Input<'_>],
        definitions: &(dyn Definitions + Sync),
        out: &mut Vec<Endpoint>,
    ) {
        let providers: BTreeMap<_, _> = out
            .iter()
            .filter(|e| e.protocol == "socket-op" && e.direction == Direction::Provider)
            .filter_map(|e| {
                let binding = e.rule.strip_prefix("tagged request ")?;
                Some((
                    (e.file, e.namespace.clone()?, binding.to_owned()),
                    e.key.clone()?,
                ))
            })
            .collect();
        receiver::bind(files, definitions, &providers, out);
        let variants: std::collections::BTreeSet<_> = providers
            .keys()
            .filter_map(|(_, _, binding)| binding.rsplit_once("::").map(|(_, variant)| variant))
            .collect();
        if variants.is_empty() {
            return;
        }
        // Parse only files that spell a tagged variant after a path separator; the others
        // cannot hold a scoped reference to one.
        let mentioned = Regex::new(&format!(
            r"::\s*(?:{})\b",
            variants
                .iter()
                .map(|variant| regex::escape(variant))
                .collect::<Vec<_>>()
                .join("|")
        ))
        .ok();
        let keep = |input: Input<'_>| {
            input.file.path.ends_with(".rs")
                && mentioned
                    .as_ref()
                    .map_or(input.file.body.contains("::"), |found| {
                        found.is_match(&input.file.body)
                    })
        };
        out.extend(per_file(files, keep, |input| {
            variant_references(input, files, definitions, &providers, &variants)
        }));
    }
}

/// Consumers that name a tagged request variant through its resolved enum in one file.
fn variant_references(
    input: Input<'_>,
    files: &[Input<'_>],
    definitions: &(dyn Definitions + Sync),
    providers: &receiver::TaggedProviders,
    variants: &std::collections::BTreeSet<&str>,
) -> Vec<Endpoint> {
    let mut out = Vec::new();
    let src = &input.file.body;
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return out;
    }
    let Some(tree) = parser.parse(src, None) else {
        return out;
    };
    walk(tree.root_node(), |node| {
        if !matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier") {
            return;
        }
        let (Some(path), Some(name)) = (
            node.child_by_field_name("path"),
            node.child_by_field_name("name"),
        ) else {
            return;
        };
        let variant = text(name, src);
        // The ancestor walk descends from the root each step; test the variant first.
        if !variants.contains(variant) || ancestor(node, "use_declaration").is_some() {
            return;
        }
        let path = text(path, src);
        let path = if path == "Self" {
            let Some(typ) = ancestor(node, "impl_item").and_then(|n| n.child_by_field_name("type"))
            else {
                return;
            };
            text(typ, src)
        } else {
            path
        };
        let line = node.start_position().row + 1;
        let defs = definitions.resolve(input.index, node.start_byte(), line, "rust-symbol", path);
        let mut candidates = Vec::new();
        for def in &defs {
            let Some(file) = files.get(def.file).copied() else {
                continue;
            };
            let namespace = type_namespace(file, def.line);
            let binding = format!("{}::{variant}", def.name);
            if let Some(key) = providers.get(&(def.file, namespace.clone(), binding)) {
                candidates.push((namespace, key.clone()));
            }
        }
        let [candidate] = candidates.as_slice() else {
            if candidates.len() > 1 || defs.len() > 1 && !candidates.is_empty() {
                let mut e = Endpoint::new(
                    input.index,
                    "socket-op",
                    Direction::Consumer,
                    line,
                    None,
                    format!("typed variant {path}::{variant}"),
                );
                e.unresolved = "ambiguous tagged request declaration";
                out.push(e);
            }
            return;
        };
        if defs.len() != 1 {
            return;
        }
        out.push(
            Endpoint::new(
                input.index,
                "socket-op",
                Direction::Consumer,
                line,
                Some(candidate.1.clone()),
                format!("typed request variant reference {path}::{variant}"),
            )
            .scoped(&candidate.0),
        );
    });
    out
}

re!(
    SOCKET_PATH,
    r#"/run/(agent-[a-z][a-z0-9-]*)/[a-zA-Z0-9_./-]+\.sock"#
);

/// Follow literal version-one frames into an explicit socket adapter with a
/// service-bound path. A bare method name cannot assign a destination.
fn typescript_frames(input: Input<'_>, out: &mut Vec<Endpoint>) {
    let source = &input.file.body;
    if !source.contains(".sock") || !source.contains("version") {
        return;
    }
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .is_err()
    {
        return;
    }
    let Some(tree) = parser.parse(source, None) else {
        return;
    };
    walk(tree.root_node(), |frame| {
        if frame.kind() != "object" {
            return;
        }
        let mut version = false;
        let mut operation = None;
        let mut cursor = frame.walk();
        for pair in frame
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "pair")
        {
            let (Some(key), Some(value)) = (
                pair.child_by_field_name("key"),
                pair.child_by_field_name("value"),
            ) else {
                continue;
            };
            let key = text(key, source).trim_matches(['\'', '"']);
            if key == "version" && text(value, source) == "1" {
                version = true;
            }
            if matches!(key, "op" | "method")
                && let Some(literal) = literal(text(value, source))
                && literal
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                operation = Some((key, literal));
            }
        }
        let Some((tag, op)) = operation.filter(|_| version) else {
            return;
        };
        let Some(function) = ancestor(frame, "function_declaration") else {
            return;
        };
        // Only a checked default socket parameter can establish authority.
        let Some(parameters) = function.child_by_field_name("parameters") else {
            return;
        };
        let namespaces: std::collections::BTreeSet<_> = SOCKET_PATH
            .captures_iter(text(parameters, source))
            .filter_map(|m| m.get(1))
            .map(|m| m.as_str())
            .collect();
        if namespaces.len() != 1 {
            return;
        }
        let Some(namespace) = namespaces.first() else {
            return;
        };
        let mut value = frame;
        while value.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                "ternary_expression" | "parenthesized_expression"
            )
        }) {
            let Some(parent) = value.parent() else {
                return;
            };
            value = parent;
        }
        let binding = value
            .parent()
            .filter(|parent| parent.kind() == "variable_declarator")
            .and_then(|decl| decl.child_by_field_name("name"))
            .filter(|name| name.kind() == "identifier")
            .map(|name| text(name, source));
        let mut sent = false;
        if let Some(body) = function.child_by_field_name("body") {
            walk(body, |call| {
                if call.kind() != "call_expression"
                    || ancestor(call, "function_declaration") != Some(function)
                {
                    return;
                }
                let Some(callee) = call.child_by_field_name("function") else {
                    return;
                };
                if !matches!(
                    text(callee, source),
                    "exchange" | "socketRequest" | "sendFrame" | "socketExchange"
                ) {
                    return;
                }
                let Some(args) = call.child_by_field_name("arguments") else {
                    return;
                };
                let mut cursor = args.walk();
                sent |= args.named_children(&mut cursor).any(|arg| {
                    arg == value || arg.kind() == "identifier" && binding == Some(text(arg, source))
                });
            });
        }
        if sent {
            let mut observed = Endpoint::new(
                input.index,
                "socket-op",
                Direction::Consumer,
                frame.start_position().row + 1,
                Some(format!("{tag}:{op}")),
                "version-one frame passed to socket adapter",
            )
            .scoped(*namespace);
            observed.anchor = true;
            out.push(observed);
        }
    });
}

/// A typed request binds to this enum declaration, not just another service with the same wire key.
fn type_namespace(file: Input<'_>, line: usize) -> String {
    format!(
        "{}@{}:{}:{line}",
        file.file.repo, file.file.rev, file.file.path
    )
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
            && matches!(function, "dispatch" | "handle_request" | "route_request"));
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
        let mut endpoint = Endpoint::new(
            input.index,
            "socket-op",
            Direction::Provider,
            line,
            Some(format!("{tag}:{}", key.as_str())),
            "socket dispatcher",
        )
        .scoped(repo);
        endpoint.anchor = true;
        out.push(endpoint);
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
        .scoped(type_namespace(input, node.start_position().row + 1));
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
        "call"
            if repo == "agent-run"
                && (callee == "dispatch::call" || callee.ends_with("::dispatch::call")) =>
        {
            ("agent-run", 1)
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
    let key = static_method(node, raw, src).map(str::to_owned);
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
    if input.file.repo == "agent-pool"
        && input.file.path == "src/chat.rs"
        && ancestor(node, "function_item")
            .and_then(|n| n.child_by_field_name("name"))
            .is_some_and(|n| text(n, src) == "private_method")
        && let Some(pattern) = PRIVATE_METHOD.captures(root).and_then(|m| m.get(1))
    {
        for literal in LITERAL.captures_iter(pattern.as_str()) {
            if let Some(method) = literal.get(1) {
                out.push(
                    Endpoint::new(
                        input.index,
                        "rpc",
                        Direction::Provider,
                        node.start_position().row + 1,
                        Some(method.as_str().into()),
                        "private socket method admission",
                    )
                    .scoped("agent-pool"),
                );
                out.push(
                    Endpoint::new(
                        input.index,
                        "socket-op",
                        Direction::Provider,
                        node.start_position().row + 1,
                        Some(format!("method:{}", method.as_str())),
                        "private socket method admission",
                    )
                    .scoped("agent-pool"),
                );
            }
        }
        return;
    }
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
        let key = static_method(node, raw, src);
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

/// Resolve an unescaped string or a uniquely visible immutable constant.
/// Parameters, local declarations, and duplicate names stop lookup instead of
/// silently falling back to an outer constant.
fn static_method<'a>(site: Node<'_>, raw: &'a str, source: &'a str) -> Option<&'a str> {
    if let Some(value) = literal(raw) {
        return Some(value);
    }
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let mut parent = site.parent();
    while let Some(scope) = parent {
        if scope.kind() == "function_item"
            && let Some(parameters) = scope.child_by_field_name("parameters")
        {
            let mut cursor = parameters.walk();
            if parameters.named_children(&mut cursor).any(|p| {
                p.child_by_field_name("pattern")
                    .is_some_and(|n| text(n, source) == raw)
            }) {
                return None;
            }
        }
        let mut cursor = scope.walk();
        let mut hits = scope
            .named_children(&mut cursor)
            .filter_map(|n| match n.kind() {
                "const_item" => (text(n.child_by_field_name("name")?, source) == raw)
                    .then(|| n.child_by_field_name("value")),
                "let_declaration" if n.start_byte() < site.start_byte() => {
                    (text(n.child_by_field_name("pattern")?, source) == raw).then(|| {
                        n.child_by_field_name("value")
                            .filter(|_| !text(n, source).trim_start().starts_with("let mut "))
                    })
                }
                _ => None,
            });
        if let Some(value) = hits.next() {
            if hits.next().is_some() {
                return None;
            }
            return literal(text(value?, source));
        }
        parent = scope.parent();
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_core::{classify::FileKind, source::SnapshotFile};

    /// A frame must reach the adapter with an explicit service path.
    #[test]
    fn typescript_socket_frame_requires_transport_and_authority() {
        let file = SnapshotFile {
            repo: "consumer".into(),
            rev: "a".repeat(40),
            path: "server/src/read.ts".into(),
            kind: FileKind::Code,
            body: concat!(
                "export async function read(path = '/run/agent-stats/read.sock') {\n",
                " const example = { version: 1, op: 'unused' };\n",
                " const request = { version: 1, op: 'model_stats' };\n",
                " return await exchange(path, request);\n",
                "}\n",
                "function unknown(path: string) { return exchange(path, {version: 1, op: 'unknown'}); }\n",
            ).into(),
        };
        let starts: Vec<_> = std::iter::once(0)
            .chain(file.body.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let mut endpoints = Vec::new();
        Rpc.extract(
            Input {
                file: &file,
                index: 0,
                primary: true,
                line_starts: &starts,
            },
            &mut endpoints,
        );
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].key.as_deref(), Some("op:model_stats"));
        assert_eq!(endpoints[0].namespace.as_deref(), Some("agent-stats"));
        assert_eq!(endpoints[0].line, 3);
    }
}
