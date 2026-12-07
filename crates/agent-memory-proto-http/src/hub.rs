//! Typed Hub HTTP selectors and observer resource translation.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

use agent_memory_core::{
    language::{literal, normalize, text, walk},
    protocol::{Direction, Endpoint, Handoff, Input},
};
use regex::Regex;
use tree_sitter::{Node, Parser, Tree};

macro_rules! re {
    ($name:ident,$pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new($pattern)
                .unwrap_or_else(|e| panic!("checked Hub pattern {}: {e}", stringify!($name)))
        });
    };
}
re!(ROUTE, r#"\b(\w+)\s*:\s*['"](/[^'"]+)['"]"#);
re!(STRING, r#"['"]([\w./:-]+)['"]"#);
re!(PREFIX, r#"\bAPI_PREFIX\s*=\s*['"]([^'"]+)['"]"#);
re!(HANDLER, r#"\b(?:await|return)\s+([A-Za-z_$][\w$]*)\("#);
re!(
    IMPORT,
    r#"(?m)import\s*\{([^}]+)\}\s*from\s*['"](\.[^'"]+)['"]"#
);
re!(FN, r"\bfunction\s+([A-Za-z_$][\w$]*)\s*\(");
re!(RENAMES, r#"#\[serde\(rename\s*=\s*"([\w.]+)"\)\]\s*(\w+)"#);
re!(
    MAPPING,
    r#"((?:Self::\w+\s*(?:\|\s*)?)+)\s*=>\s*"([\w./-]+)""#
);
re!(
    SINK,
    r"\b(run|quota|pool_socket)::call\([^;]{0,240}?request\.resource\.method\(\)"
);
re!(
    ALT,
    r"\bif\s+request\.resource\s*==\s*Resource::(\w+)\s*\{[ \n]*return\s+(\w+)::(\w+)\("
);

/// Pin the typed routes to the committed Hub table, dispatcher, and shared client.
pub(super) fn routes(files: &[Input<'_>], out: &mut Vec<Endpoint>) {
    let (Some(domain), Some(server), Some(client), Some(common)) = (
        file(files, "packages/domain/src/routes.ts"),
        file(files, "server/src/http.ts"),
        file(files, "packages/client/src/index.ts"),
        file(files, "packages/domain/src/common.ts"),
    ) else {
        return;
    };
    if !client.file.body.contains("API_ROUTES[route]")
        || !client.file.body.contains("method: 'GET'")
        || !server.file.body.contains(".method !== 'GET'")
    {
        return;
    }
    let Some(prefix) = PREFIX
        .captures(&common.file.body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
    else {
        return;
    };
    let Some(table) = domain
        .file
        .body
        .split_once("API_ROUTES = {")
        .and_then(|(_, body)| body.split_once("} as const"))
        .map(|(body, _)| body)
    else {
        return;
    };
    let routes: BTreeMap<_, _> = ROUTE
        .captures_iter(table)
        .filter_map(|m| Some((m.get(1)?.as_str(), m.get(2)?.as_str())))
        .collect();
    let accepted: BTreeSet<_> = file(files, "packages/domain/src/pools.ts")
        .and_then(|p| {
            p.file
                .body
                .split_once("POOL_SECTIONS = [")
                .and_then(|(_, part)| part.split_once(']'))
                .map(|(part, _)| part)
        })
        .into_iter()
        .flat_map(|part| {
            STRING
                .captures_iter(part)
                .filter_map(|c| c.get(1).map(|s| s.as_str()))
        })
        .collect();
    let Some(syntax) = parse(server) else { return };
    let mut arms = BTreeMap::new();
    walk(syntax.root_node(), |node| {
        if node.kind() != "switch_case" {
            return;
        }
        let Some(switch) = node
            .parent()
            .and_then(|n| n.parent())
            .filter(|n| n.kind() == "switch_statement")
        else {
            return;
        };
        if switch.child_by_field_name("value").is_none_or(|v| {
            text(v, &server.file.body).trim_matches(['(', ')', ' ']) != "query.route"
        }) {
            return;
        }
        let Some(operation) = node
            .child_by_field_name("value")
            .and_then(|v| literal(text(v, &server.file.body)))
        else {
            return;
        };
        if !routes.contains_key(operation) {
            return;
        }
        let action = if HANDLER.is_match(text(node, &server.file.body)) {
            node
        } else {
            node.next_named_sibling().unwrap_or(node)
        };
        let handler = HANDLER
            .captures(text(action, &server.file.body))
            .and_then(|m| m.get(1))
            .map(|v| v.as_str());
        arms.insert(operation, (node.start_position().row + 1, handler));
    });
    let route_key = |operation: &str, section: Option<&str>| {
        super::key("GET", &format!("{prefix}{}", routes[operation])).map(|base| {
            format!(
                "{base} op={operation}{}",
                section.map_or_else(String::new, |s| format!(" section={s}"))
            )
        })
    };
    for (&operation, &(line, handler)) in &arms {
        let sections: Vec<_> = if routes[operation].contains(":section") {
            accepted.iter().copied().map(Some).collect()
        } else {
            vec![None]
        };
        for section in sections {
            let mut e = Endpoint::new(
                server.index,
                "http-route",
                Direction::Provider,
                line,
                route_key(operation, section),
                "typed route table → GET dispatcher",
            )
            .scoped("agent-hub");
            e.anchor = true;
            e.confidence = 1.0;
            e.handoff = handler.and_then(|name| handler_at(files, server, name));
            out.push(e);
        }
    }
    for input in files.iter().copied().filter(|input| {
        hub(input)
            && ([
                "packages/client/src/",
                "src/web/",
                "terminal/src/",
                "server/src/",
            ]
            .iter()
            .any(|p| input.file.path.starts_with(p)))
    }) {
        let Some(tree) = parse(input) else { continue };
        let source = &input.file.body;
        let mut constants = BTreeMap::<&str, Vec<Node<'_>>>::new();
        walk(tree.root_node(), |node| {
            if node.kind() == "variable_declarator"
                && node
                    .parent()
                    .is_some_and(|n| text(n, source).trim_start().starts_with("const "))
                && let (Some(name), Some(value)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("value"),
                )
            {
                constants.entry(text(name, source)).or_default().push(value);
            }
        });
        walk(tree.root_node(), |node| {
            if node.kind() != "call_expression" {
                return;
            }
            let Some(call) = node
                .child_by_field_name("function")
                .map(|v| text(v, source))
            else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let Some(first) = args.named_child(0) else {
                return;
            };
            let line = node.start_position().row + 1;
            if call == "ctx.read" {
                let found = choices(first, source, &constants, 0);
                if found.is_empty() {
                    let mut e = Endpoint::new(
                        input.index,
                        "observer",
                        Direction::Consumer,
                        line,
                        None,
                        call,
                    )
                    .scoped("agent-hub");
                    e.unresolved = "dynamic observer resource";
                    out.push(e);
                } else {
                    for resource in found {
                        out.push(
                            Endpoint::new(
                                input.index,
                                "observer",
                                Direction::Consumer,
                                line,
                                Some(resource.into()),
                                call,
                            )
                            .scoped("agent-hub"),
                        );
                    }
                }
            }
            if ["fetch", "globalThis.fetch", "window.fetch"].contains(&call) {
                let url = if first.kind() == "new_expression"
                    && first
                        .child_by_field_name("constructor")
                        .is_some_and(|n| text(n, source) == "URL")
                {
                    first
                        .child_by_field_name("arguments")
                        .and_then(|n| n.named_child(0))
                        .unwrap_or(first)
                } else {
                    first
                };
                let method = if let Some(options) = args.named_child(1) {
                    property(options, "method", source).and_then(|n| literal(text(n, source)))
                } else {
                    Some("GET")
                };
                if method == Some("GET")
                    && let Some(path) = template(url, source, &constants)
                {
                    let siblings: Vec<_> = routes
                        .iter()
                        .filter(|(_, r)| {
                            super::key("GET", &format!("{prefix}{r}")) == super::key("GET", &path)
                        })
                        .map(|(&op, _)| op)
                        .collect();
                    if !siblings.is_empty() {
                        let known = match siblings.as_slice() {
                            [op] if !routes[op].contains(":section") => route_key(op, None),
                            _ => None,
                        };
                        let mut e = Endpoint::new(
                            input.index,
                            "http-route",
                            Direction::Consumer,
                            line,
                            known,
                            "literal/template fetch",
                        )
                        .scoped("agent-hub");
                        e.unresolved = "shared route requires operation or section";
                        out.push(e);
                    }
                }
            }
            let typed = [
                "client.get",
                "hub.get",
                "http.get",
                "client.request",
                "hub.request",
                "http.request",
            ]
            .iter()
            .any(|value| {
                call == *value || call.strip_suffix(value).is_some_and(|p| p.ends_with('.'))
            });
            if !(typed || input.file.path == "packages/client/src/index.ts" && call == "request") {
                return;
            }
            let ops = choices(first, source, &constants, 0)
                .into_iter()
                .filter(|op| routes.contains_key(op))
                .collect::<Vec<_>>();
            if ops.is_empty() {
                if typed && call.ends_with(".get") {
                    let mut e = Endpoint::new(
                        input.index,
                        "http-route",
                        Direction::Consumer,
                        line,
                        None,
                        call,
                    )
                    .scoped("agent-hub");
                    e.unresolved = "dynamic route selector";
                    out.push(e);
                }
                return;
            }
            for op in ops {
                let selections = if routes[op].contains(":section") {
                    let known = args
                        .named_child(1)
                        .and_then(|opts| property(opts, "params", source))
                        .and_then(|params| property(params, "section", source))
                        .map_or_else(BTreeSet::new, |node| choices(node, source, &constants, 0));
                    if known.is_empty() {
                        vec![None]
                    } else {
                        known.into_iter().map(Some).collect()
                    }
                } else {
                    vec![None]
                };
                for section in selections {
                    let resolved = if routes[op].contains(":section") && section.is_none() {
                        None
                    } else {
                        route_key(op, section)
                    };
                    let mut e = Endpoint::new(
                        input.index,
                        "http-route",
                        Direction::Consumer,
                        line,
                        resolved,
                        call,
                    )
                    .scoped("agent-hub");
                    e.unresolved = "dynamic route section";
                    out.push(e);
                }
            }
        });
    }
}

/// Resolve provider resource IDs through verified adapter method calls.
pub(super) fn observers(files: &[Input<'_>], out: &mut Vec<Endpoint>) {
    let (Some(contract), Some(adapter)) = (
        file(files, "src-tauri/src/contract.rs"),
        file(files, "server/observer/src/main.rs"),
    ) else {
        return;
    };
    let Some(method) = contract.file.body.find("fn method(self)") else {
        return;
    };
    let mapping = contract.file.body[method..]
        .split("\n    }")
        .next()
        .unwrap_or_default();
    let names: BTreeMap<_, _> = RENAMES
        .captures_iter(&contract.file.body[..method])
        .filter_map(|m| Some((m.get(2)?.as_str(), m.get(1)?.as_str())))
        .collect();
    let sinks: BTreeMap<_, _> = SINK
        .captures_iter(&adapter.file.body)
        .filter_map(|m| {
            let capture = m.get(1)?;
            Some((
                capture.as_str().trim_end_matches("_socket"),
                (adapter.index, adapter.line(capture.start())),
            ))
        })
        .collect();
    let mut overrides = BTreeMap::new();
    for m in ALT.captures_iter(&adapter.file.body) {
        let (Some(variant), Some(module), Some(function)) = (m.get(1), m.get(2), m.get(3)) else {
            continue;
        };
        let alternative = file(
            files,
            &format!("server/observer/src/{}.rs", module.as_str()),
        )
        .and_then(|src| {
            let at = src.file.body.find(&format!("fn {}", function.as_str()))?;
            let call = src.file.body[at..].find("request.resource.method()")?;
            Some((src.index, src.line(at + call)))
        });
        overrides.insert(variant.as_str(), alternative);
    }
    for m in MAPPING.captures_iter(mapping) {
        let (Some(variants), Some(name)) = (m.get(1), m.get(2)) else {
            continue;
        };
        let line = contract.line(method + variants.start());
        for variant in variants
            .as_str()
            .split('|')
            .filter_map(|v| v.trim().strip_prefix("Self::"))
        {
            let Some(&wire) = names.get(variant) else {
                continue;
            };
            let family = wire.split('.').next().unwrap_or_default();
            let sink = overrides
                .get(variant)
                .copied()
                .unwrap_or_else(|| sinks.get(family).copied());
            let mut e = Endpoint::new(
                contract.index,
                "observer",
                Direction::Provider,
                line,
                Some(wire.into()),
                "serde resource and method map",
            )
            .scoped("agent-hub");
            e.anchor = true;
            e.handoff = sink.map(|(file, line)| Handoff {
                file,
                line,
                kind: "translates",
                selector: Some(name.as_str().into()),
            });
            out.push(e);
            if let Some((file, sink_line)) = sink {
                let mut consumer = Endpoint::new(
                    file,
                    "rpc",
                    Direction::Consumer,
                    sink_line,
                    Some(name.as_str().into()),
                    format!("{wire} native adapter"),
                )
                .scoped(format!("agent-{family}"));
                consumer.anchor = true;
                out.push(consumer);
            } else {
                let mut e = Endpoint::new(
                    contract.index,
                    "rpc",
                    Direction::Consumer,
                    line,
                    None,
                    "observer resource map",
                );
                e.unresolved = "native transport not statically verified";
                out.push(e);
            }
        }
    }
}

/// Resolve handler imports against the committed sibling module and named declaration.
fn handler_at(files: &[Input<'_>], server: Input<'_>, handler: &str) -> Option<Handoff> {
    for m in IMPORT.captures_iter(&server.file.body) {
        let (Some(bindings), Some(path)) = (m.get(1), m.get(2)) else {
            continue;
        };
        if !bindings
            .as_str()
            .split(',')
            .any(|name| name.trim() == handler)
        {
            continue;
        }
        let path = normalize(&Path::new("server/src").join(path.as_str()));
        let target = file(files, path.to_str()?)?;
        let location = FN.captures_iter(&target.file.body).find_map(|m| {
            let name = m.get(1)?;
            (name.as_str() == handler).then_some(name.start())
        })?;
        return Some(Handoff {
            file: target.index,
            line: target.line(location),
            kind: "calls",
            selector: None,
        });
    }
    None
}

/// Return finite literals from local constants, branches, and explicitly typed parameters.
fn choices<'a>(
    node: Node<'_>,
    src: &'a str,
    constants: &BTreeMap<&str, Vec<Node<'_>>>,
    depth: usize,
) -> BTreeSet<&'a str> {
    if depth > 8 {
        return BTreeSet::new();
    }
    if let Some(value) = literal(text(node, src)) {
        return BTreeSet::from([value]);
    }
    if node.kind() == "ternary_expression" {
        return ["consequence", "alternative"]
            .iter()
            .filter_map(|f| node.child_by_field_name(f))
            .flat_map(|part| choices(part, src, constants, depth + 1))
            .collect();
    }
    if !matches!(node.kind(), "identifier" | "shorthand_property_identifier") {
        return BTreeSet::new();
    }
    let name = text(node, src);
    if let Some(values) = constants.get(name)
        && let [value] = values.as_slice()
    {
        return choices(*value, src, constants, depth + 1);
    }
    let mut enclosing = node.parent();
    while let Some(scope) = enclosing {
        if let Some(params) = scope.child_by_field_name("parameters") {
            let raw = text(params, src);
            let pattern = format!(
                r#"\b{}\??\s*:\s*((?:['"][\w./:-]+['"]\s*\|\s*)*['"][\w./:-]+['"])"#,
                regex::escape(name)
            );
            if let Ok(pattern) = Regex::new(&pattern)
                && let Some(found) = pattern.captures(raw).and_then(|m| m.get(1))
            {
                return STRING
                    .captures_iter(found.as_str())
                    .filter_map(|m| m.get(1).map(|v| v.as_str()))
                    .collect();
            }
        }
        enclosing = scope.parent();
    }
    BTreeSet::new()
}

/// Preserve unknown template pieces only when they account for an entire path segment.
fn template(
    node: Node<'_>,
    src: &str,
    constants: &BTreeMap<&str, Vec<Node<'_>>>,
) -> Option<String> {
    if let Some(value) = literal(text(node, src)) {
        return Some(value.into());
    }
    if node.kind() != "template_string" {
        return None;
    }
    let mut value = String::new();
    let mut cursor = node.walk();
    for part in node.named_children(&mut cursor) {
        match part.kind() {
            "string_fragment" => value.push_str(text(part, src)),
            "template_substitution" => {
                let known = part.named_child(0).map(|n| choices(n, src, constants, 0))?;
                if known.len() == 1 {
                    value.push_str(known.first()?);
                } else {
                    value.push('\0');
                }
            }
            _ => return None,
        }
    }
    let path = value.split('?').next()?;
    if path
        .split('/')
        .any(|segment| segment.contains('\0') && segment != "\0")
    {
        return None;
    }
    Some(path.replace('\0', "{}"))
}

/// Find a literal option field or a shorthand binding.
fn property<'a>(node: Node<'a>, name: &str, src: &str) -> Option<Node<'a>> {
    if node.kind() != "object" {
        return None;
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find_map(|part| {
        if part.kind() == "shorthand_property_identifier" && text(part, src) == name {
            return Some(part);
        }
        let key = part.child_by_field_name("key")?;
        (text(key, src).trim_matches(['\'', '"']) == name)
            .then(|| part.child_by_field_name("value"))
            .flatten()
    })
}

fn hub(input: &Input<'_>) -> bool {
    input.primary && input.file.repo == "agent-hub"
}
fn file<'a>(files: &[Input<'a>], path: &str) -> Option<Input<'a>> {
    files
        .iter()
        .copied()
        .find(|f| hub(f) && f.file.path == path)
}
fn parse(input: Input<'_>) -> Option<Tree> {
    let grammar = match input.file.path.rsplit('.').next()? {
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&grammar.into()).ok()?;
    parser.parse(&input.file.body, None)
}

re!(
    EXPORTED_PATH,
    r#"(?m)\bexport\s+const\s+([A-Z_]\w*)\s*=\s*['"](/[^'"]+)['"]"#
);
re!(
    LOCAL_PATH,
    r#"(?m)\bconst\s+([A-Z_]\w*)\s*=\s*['"](/[^'"]+)['"]"#
);
re!(
    DOMAIN_IMPORT,
    r#"(?s)\bimport\s*\{([^}]+)\}\s*from\s*['"](?:@agent-hub/domain|[^'"]*/domain/src/index(?:\.ts)?)['"]"#
);
re!(
    DOMAIN_EXPORT,
    r#"(?m)\bexport\s+(?:\*|\{([^}]+)\})\s+from\s*['"](\.[^'"]+)['"]"#
);

re!(
    PREFIX_TEMPLATE,
    r#"(?m)\bexport\s+const\s+([A-Z_]\w*)\s*=\s*\x60\$\{API_PREFIX\}(/[^\x60$]+)\x60"#
);
re!(
    PREFIX_IMPORT,
    r#"(?s)\bimport\s*\{[^}]*\bAPI_PREFIX\b[^}]*\}\s*from\s*['"]\./common(?:\.ts)?['"]"#
);

/// Ground single-path Hub routes in imported constants and structurally proven HTTP method guards.
pub(super) fn literal_routes(files: &[Input<'_>], out: &mut Vec<Endpoint>) {
    let Some(domain) = file(files, "packages/domain/src/index.ts") else {
        return;
    };
    let prefix = file(files, "packages/domain/src/common.ts").and_then(|input| {
        PREFIX
            .captures(&input.file.body)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str())
    });
    let mut exports = BTreeMap::<&str, Option<String>>::new();
    for export in DOMAIN_EXPORT.captures_iter(&domain.file.body) {
        let Some(path) = export.get(2) else { continue };
        let path = normalize(&Path::new("packages/domain/src").join(path.as_str()));
        let Some(module) = path.to_str().and_then(|path| file(files, path)) else {
            continue;
        };
        for constant in EXPORTED_PATH.captures_iter(&module.file.body) {
            let (Some(name), Some(value)) = (constant.get(1), constant.get(2)) else {
                continue;
            };
            if export.get(1).is_some_and(|items| {
                !items
                    .as_str()
                    .split(',')
                    .any(|item| item.trim() == name.as_str())
            }) {
                continue;
            }
            exports
                .entry(name.as_str())
                .and_modify(|known| *known = None)
                .or_insert(Some(value.as_str().into()));
        }
        if let Some(prefix) = prefix
            && PREFIX_IMPORT.is_match(&module.file.body)
        {
            for template in PREFIX_TEMPLATE.captures_iter(&module.file.body) {
                let (Some(name), Some(tail)) = (template.get(1), template.get(2)) else {
                    continue;
                };
                if export.get(1).is_some_and(|items| {
                    !items
                        .as_str()
                        .split(',')
                        .any(|item| item.trim() == name.as_str())
                }) {
                    continue;
                }
                exports
                    .entry(name.as_str())
                    .and_modify(|known| *known = None)
                    .or_insert_with(|| Some(format!("{prefix}{}", tail.as_str())));
            }
        }
    }
    for input in files.iter().copied().filter(|input| {
        hub(input)
            && (input.file.path == "server/src/http.ts"
                || input.file.path.starts_with("packages/client/src/")
                || input.file.path.starts_with("src/web/"))
    }) {
        let source = &input.file.body;
        if !source.contains("pathname") && !source.contains("fetch") {
            continue;
        }
        let Some(tree) = parse(input) else { continue };
        let mut constants = BTreeMap::new();
        for m in DOMAIN_IMPORT.captures_iter(source) {
            let Some(names) = m.get(1) else { continue };
            for binding in names.as_str().split(',') {
                let (raw, local) = binding
                    .trim()
                    .split_once(" as ")
                    .unwrap_or((binding.trim(), binding.trim()));
                if let Some(value) = exports.get(raw).and_then(|value| value.as_deref()) {
                    constants
                        .entry(local)
                        .and_modify(|seen| *seen = None)
                        .or_insert(Some(value));
                }
            }
        }
        for m in LOCAL_PATH.captures_iter(source) {
            if let (Some(name), Some(value)) = (m.get(1), m.get(2)) {
                constants
                    .entry(name.as_str())
                    .and_modify(|seen| *seen = None)
                    .or_insert(Some(value.as_str()));
            }
        }
        let mut aliases = BTreeSet::new();
        walk(tree.root_node(), |node| {
            if node.kind() == "variable_declarator"
                && let (Some(name), Some(value)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("value"),
                )
                && text(value, source).contains("globalThis.fetch")
            {
                aliases.insert(text(name, source));
            }
        });
        walk(tree.root_node(), |node| match node.kind() {
            "if_statement" => {
                let Some(condition) = node.child_by_field_name("condition") else {
                    return;
                };
                let Some((path, _)) = comparison(condition, source, "pathname", &constants, false)
                else {
                    return;
                };
                let method = comparison(condition, source, "method", &constants, false)
                    .map(|(value, _)| value)
                    .or_else(|| {
                        node.child_by_field_name("consequence").and_then(|body| {
                            if body.kind() != "statement_block" {
                                return None;
                            }
                            let mut cursor = body.walk();
                            let first = body
                                .named_children(&mut cursor)
                                .find(|child| child.kind() != "comment")?;
                            let method = first.child_by_field_name("condition")?;
                            let reject = first.child_by_field_name("consequence")?;
                            let mut cursor = reject.walk();
                            let exit =
                                matches!(reject.kind(), "return_statement" | "throw_statement")
                                    || (reject.kind() == "statement_block"
                                        && reject.named_children(&mut cursor).last().is_some_and(
                                            |last| {
                                                matches!(
                                                    last.kind(),
                                                    "return_statement" | "throw_statement"
                                                )
                                            },
                                        ));
                            if !exit {
                                return None;
                            }
                            comparison(method, source, "method", &constants, true)
                                .map(|(value, _)| value)
                        })
                    });
                let Some(key) = method.and_then(|m| super::key(m, path)) else {
                    return;
                };
                let mut e = Endpoint::new(
                    input.index,
                    "http",
                    Direction::Provider,
                    condition.start_position().row + 1,
                    Some(key),
                    "HTTP pathname and method guard",
                )
                .scoped("agent-hub");
                e.confidence = 0.98;
                out.push(e);
            }
            "call_expression" => {
                let Some(callee) = node
                    .child_by_field_name("function")
                    .map(|n| text(n, source))
                else {
                    return;
                };
                if !matches!(callee, "fetch" | "globalThis.fetch" | "window.fetch")
                    && !aliases.contains(callee)
                {
                    return;
                }
                let Some(args) = node.child_by_field_name("arguments") else {
                    return;
                };
                let Some(first) = args.named_child(0) else {
                    return;
                };
                let location = if first.kind() == "new_expression"
                    && first
                        .child_by_field_name("constructor")
                        .is_some_and(|n| text(n, source) == "URL")
                {
                    first
                        .child_by_field_name("arguments")
                        .and_then(|n| n.named_child(0))
                        .unwrap_or(first)
                } else {
                    first
                };
                let Some(path) = string_value(location, source, &constants) else {
                    return;
                };
                let method = if let Some(options) = args.named_child(1) {
                    property(options, "method", source)
                        .and_then(|n| string_value(n, source, &constants))
                } else {
                    Some("GET")
                };
                let Some(key) = method.and_then(|m| super::key(m, path)) else {
                    return;
                };
                out.push(
                    Endpoint::new(
                        input.index,
                        "http",
                        Direction::Consumer,
                        node.start_position().row + 1,
                        Some(key),
                        format!("static {callee} request"),
                    )
                    .scoped("agent-hub"),
                );
            }
            _ => {}
        });
    }
}

/// Read a direct conjunction or inequality. OR expressions don't prove whole-route method constraints.
fn comparison<'a>(
    node: Node<'_>,
    src: &'a str,
    field: &str,
    constants: &BTreeMap<&str, Option<&'a str>>,
    negated: bool,
) -> Option<(&'a str, usize)> {
    if node.kind() == "parenthesized_expression" {
        return comparison(node.named_child(0)?, src, field, constants, negated);
    }
    if node.kind() != "binary_expression" {
        return None;
    }
    let operator = text(node.child_by_field_name("operator")?, src);
    let lhs = node.child_by_field_name("left")?;
    let rhs = node.child_by_field_name("right")?;
    if operator == "&&" && !negated {
        return comparison(lhs, src, field, constants, false)
            .or_else(|| comparison(rhs, src, field, constants, false));
    }
    if (!negated && !matches!(operator, "===" | "=="))
        || (negated && !matches!(operator, "!==" | "!="))
    {
        return None;
    }
    let member = lhs.child_by_field_name("property")?;
    (text(member, src) == field)
        .then(|| {
            string_value(rhs, src, constants).map(|value| (value, node.start_position().row + 1))
        })
        .flatten()
}

/// Resolve a literal only through an unambiguous immutable local or imported binding.
fn string_value<'a>(
    node: Node<'_>,
    src: &'a str,
    constants: &BTreeMap<&str, Option<&'a str>>,
) -> Option<&'a str> {
    let value = text(node, src);
    literal(value).or_else(|| constants.get(value).copied().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_core::{classify::FileKind, source::SnapshotFile};

    /// Imported template paths and rejecting method guards resolve to the same authority.
    #[test]
    fn hub_literal_method_and_path() {
        let files=[
            ("packages/domain/src/index.ts","export * from './common.ts';\nexport * from './redeem.ts';"),
            ("packages/domain/src/common.ts","export const API_PREFIX = '/api/v1';"),
            ("packages/domain/src/redeem.ts","import { API_PREFIX } from './common.ts';\nexport const REDEEM_PATH = \x60${API_PREFIX}/redeem\x60;"),
            ("packages/client/src/redeem.ts","import { REDEEM_PATH } from '../../domain/src/index.ts';\nconst send = globalThis.fetch.bind(globalThis);\nsend(new URL(REDEEM_PATH, base), { method: 'POST' });"),
            ("server/src/http.ts","import { REDEEM_PATH } from '@agent-hub/domain';\nfunction fetch() {\n if (url.pathname === REDEEM_PATH) {\n   if (request.method !== 'POST') {return error();}\n   return redeem();\n }\n if (request.method === 'POST' || url.pathname === '/unproven') { return generic(); }\n}"),
        ].map(|(path,body)|SnapshotFile{repo:"agent-hub".into(),rev:"abc1234".into(),path:path.into(),kind:FileKind::Code,body:body.into()});
        let lines: Vec<Vec<_>> = files
            .iter()
            .map(|file| {
                std::iter::once(0)
                    .chain(file.body.match_indices('\n').map(|(i, _)| i + 1))
                    .collect()
            })
            .collect();
        let inputs: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(index, file)| Input {
                file,
                index,
                primary: true,
                line_starts: &lines[index],
            })
            .collect();
        let mut endpoints = Vec::new();
        literal_routes(&inputs, &mut endpoints);
        assert!(endpoints.iter().any(|e| e.direction == Direction::Consumer
            && e.key.as_deref() == Some("POST /api/v1/redeem")));
        assert!(endpoints.iter().any(|e| e.direction == Direction::Provider
            && e.key.as_deref() == Some("POST /api/v1/redeem")));
        assert!(
            !endpoints
                .iter()
                .any(|e| e.key.as_deref().is_some_and(|key| key.contains("unproven")))
        );
    }
}
