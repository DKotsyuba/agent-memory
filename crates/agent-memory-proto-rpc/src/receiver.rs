//! Map versioned socket frames to their actual typed dispatch sites.

use std::collections::BTreeMap;

use agent_memory_core::{
    language::{text, walk},
    protocol::{Definition, Definitions, Direction, Endpoint, Input, per_file},
};
use tree_sitter::{Node, Parser, Tree};

use super::{ancestor, attributes, type_namespace};

pub(super) type TaggedProviders = BTreeMap<(usize, String, String), String>;

/// Publish a service-scoped provider only for a socket's proven request enum.
pub(super) fn bind(
    files: &[Input<'_>],
    definitions: &(dyn Definitions + Sync),
    providers: &TaggedProviders,
    out: &mut Vec<Endpoint>,
) {
    let keep = |input: Input<'_>| {
        input.file.path.ends_with(".rs")
            && input.file.body.contains("UnixListener::bind")
            && input.file.body.contains("serde_json::from_slice")
    };
    out.extend(per_file(files, keep, |input| {
        dispatch_sites(input, files, definitions, providers)
    }));
}

/// Typed dispatch providers for the request frames decoded in one listener file.
fn dispatch_sites(
    input: Input<'_>,
    files: &[Input<'_>],
    definitions: &(dyn Definitions + Sync),
    providers: &TaggedProviders,
) -> Vec<Endpoint> {
    let mut out = Vec::new();
    let source = &input.file.body;
    let Some(tree) = rust_tree(source) else {
        return out;
    };
    walk(tree.root_node(), |binding| {
        let Some(selector) = from_frame(binding, input, files, definitions) else {
            return;
        };
        let Some(function) = ancestor(binding, "function_item") else {
            return;
        };
        let selected = format!("{}.{}", selector.binding, selector.field);
        walk(function, |dispatch| {
            if dispatch.kind() != "match_expression"
                || dispatch.start_byte() < binding.end_byte()
                || dispatch
                    .child_by_field_name("value")
                    .is_none_or(|value| text(value, source) != selected)
            {
                return;
            }
            let (explicit, fallback) = arms(dispatch, function, source, &selector.enum_name);
            for ((file, namespace, key), wire) in providers {
                if *file != selector.enum_file || namespace != &selector.namespace {
                    continue;
                }
                let Some((name, variant)) = key.split_once("::") else {
                    continue;
                };
                if name != selector.enum_name {
                    continue;
                }
                let Some(line) = explicit.get(variant).copied().or(fallback) else {
                    continue;
                };
                let mut endpoint = Endpoint::new(
                    input.index,
                    "socket-op",
                    Direction::Provider,
                    line,
                    Some(wire.clone()),
                    format!("typed socket dispatch of {name}::{variant}"),
                )
                .scoped(&input.file.repo);
                endpoint.anchor = true;
                out.push(endpoint);
            }
        });
    });
    out
}

struct Selector {
    binding: String,
    field: String,
    enum_file: usize,
    enum_name: String,
    namespace: String,
}

/// Follow only an explicit request binding into a unique flattened enum.
fn from_frame(
    binding: Node<'_>,
    input: Input<'_>,
    files: &[Input<'_>],
    definitions: &(dyn Definitions + Sync),
) -> Option<Selector> {
    let source = &input.file.body;
    if binding.kind() != "let_declaration" {
        return None;
    }
    let name = binding.child_by_field_name("pattern")?;
    let typ = binding.child_by_field_name("type")?;
    let value = binding.child_by_field_name("value")?;
    if name.kind() != "identifier"
        || !text(value, source)
            .trim_start()
            .starts_with("serde_json::from_slice(")
    {
        return None;
    }
    let request = definitions.resolve(
        input.index,
        typ.start_byte(),
        typ.start_position().row + 1,
        "rust-symbol",
        text(typ, source),
    );
    let [definition] = request.as_slice() else {
        return None;
    };
    let schema = files.get(definition.file).copied()?;
    let (field, enumeration) = flattened(schema, definition, definitions)?;
    let enumeration_file = files.get(enumeration.file).copied()?;
    Some(Selector {
        binding: text(name, source).into(),
        field,
        enum_file: enumeration.file,
        namespace: type_namespace(enumeration_file, enumeration.line),
        enum_name: enumeration.name,
    })
}

fn flattened(
    schema: Input<'_>,
    definition: &Definition,
    definitions: &(dyn Definitions + Sync),
) -> Option<(String, Definition)> {
    let source = &schema.file.body;
    let tree = rust_tree(source)?;
    let mut fields = Vec::new();
    walk(tree.root_node(), |node| {
        if node.kind() != "struct_item"
            || node.start_position().row + 1 != definition.line
            || node
                .child_by_field_name("name")
                .is_none_or(|name| text(name, source) != definition.name)
        {
            return;
        }
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        let mut cursor = body.walk();
        for field in body
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "field_declaration")
        {
            if !attributes(field, source).contains("serde(flatten") {
                continue;
            }
            if let (Some(name), Some(typ)) = (
                field.child_by_field_name("name"),
                field.child_by_field_name("type"),
            ) {
                fields.push((text(name, source), typ));
            }
        }
    });
    let [(name, typ)] = fields.as_slice() else {
        return None;
    };
    let mut enumeration = definitions.resolve(
        schema.index,
        typ.start_byte(),
        typ.start_position().row + 1,
        "rust-symbol",
        text(*typ, source),
    );
    (enumeration.len() == 1)
        .then(|| enumeration.pop())
        .flatten()
        .map(|en| (name.to_string(), en))
}

fn rust_tree(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    parser.parse(source, None)
}

fn arms(
    dispatch: Node<'_>,
    function: Node<'_>,
    source: &str,
    typ: &str,
) -> (BTreeMap<String, usize>, Option<usize>) {
    let mut explicit = BTreeMap::new();
    let mut fallback = None;
    let Some(body) = dispatch.child_by_field_name("body") else {
        return (explicit, fallback);
    };
    let mut cursor = body.walk();
    let prefix = format!("{typ}::");
    for arm in body.named_children(&mut cursor) {
        let Some(pattern) = arm.child_by_field_name("pattern") else {
            continue;
        };
        let raw = text(pattern, source);
        if let Some(variant) = raw.strip_prefix(&prefix) {
            // A guarded or alternative pattern does not prove a dedicated arm.
            if raw.contains('|') || raw.contains(" if ") {
                continue;
            }
            let name = variant
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or_default();
            if !name.is_empty() {
                explicit.insert(name.to_owned(), arm.start_position().row + 1);
            }
        } else if raw.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            && arm
                .child_by_field_name("value")
                .is_some_and(|value| text(value, source) == raw)
        {
            fallback = forwarded_site(dispatch, function, source);
        }
    }
    (explicit, fallback)
}

/// The fallback passes its operation unchanged into exactly one scoped call.
fn forwarded_site(dispatch: Node<'_>, function: Node<'_>, source: &str) -> Option<usize> {
    let parent = dispatch.parent()?;
    if parent.kind() != "let_declaration" || parent.child_by_field_name("value") != Some(dispatch) {
        return None;
    }
    let binding = parent.child_by_field_name("pattern")?;
    if binding.kind() != "identifier" || text(parent, source).trim_start().starts_with("let mut ") {
        return None;
    }
    let name = text(binding, source);
    let mut lines = Vec::new();
    let mut shadowed = false;
    walk(function, |node| {
        if node.start_byte() < parent.end_byte() {
            return;
        }
        if node.kind() == "let_declaration"
            && node
                .child_by_field_name("pattern")
                .is_some_and(|p| text(p, source) == name)
        {
            shadowed = true;
        }
        if node.kind() != "call_expression" {
            return;
        }
        let (Some(callee), Some(args)) = (
            node.child_by_field_name("function"),
            node.child_by_field_name("arguments"),
        ) else {
            return;
        };
        if callee.kind() != "scoped_identifier" {
            return;
        }
        let mut cursor = args.walk();
        if args
            .named_children(&mut cursor)
            .any(|arg| arg.kind() == "identifier" && text(arg, source) == name)
        {
            lines.push(node.start_position().row + 1);
        }
    });
    match lines.as_slice() {
        [line] if !shadowed => Some(*line),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_memory_core::{classify::FileKind, source::SnapshotFile};

    struct Fixture;
    impl Definitions for Fixture {
        fn resolve(
            &self,
            _: usize,
            _: usize,
            _: usize,
            _: &'static str,
            name: &str,
        ) -> Vec<Definition> {
            let line = match name {
                "Request" => 1,
                "Operation" => 5,
                _ => return Vec::new(),
            };
            vec![Definition {
                file: 0,
                name: name.into(),
                line,
            }]
        }
    }

    /// Keep a dedicated match arm and a proven default handler distinct.
    #[test]
    fn typed_socket_receiver_binds_explicit_and_forwarded_operations() {
        let file = |path: &str, body: &str| SnapshotFile {
            repo: "owner".into(),
            rev: "a".repeat(40),
            path: path.into(),
            kind: FileKind::Code,
            body: body.into(),
        };
        let schema = file(
            "api.rs",
            "struct Request {\n #[serde(flatten)]\n operation: Operation,\n}\nenum Operation { Record, Read }",
        );
        let receiver = file(
            "socket.rs",
            concat!(
                "fn bind() { UnixListener::bind(path); }\n",
                "fn dispatch(input: &[u8]) {\n",
                " let request: Request = serde_json::from_slice(input)?;\n",
                " let op = match request.operation {\n",
                "  Operation::Record => return store::record(),\n",
                "  fallback => fallback,\n",
                " };\n",
                " api::read(op);\n",
                "}\n",
            ),
        );
        let inputs = [
            Input {
                file: &schema,
                index: 0,
                primary: true,
                line_starts: &[],
            },
            Input {
                file: &receiver,
                index: 1,
                primary: true,
                line_starts: &[],
            },
        ];
        let namespace = type_namespace(inputs[0], 5);
        let providers = BTreeMap::from([
            (
                (0, namespace.clone(), "Operation::Record".into()),
                "op:record".into(),
            ),
            ((0, namespace, "Operation::Read".into()), "op:read".into()),
        ]);
        let mut endpoints = Vec::new();
        bind(&inputs, &Fixture, &providers, &mut endpoints);
        assert!(
            endpoints
                .iter()
                .any(|e| e.key.as_deref() == Some("op:record") && e.line == 5)
        );
        assert!(
            endpoints
                .iter()
                .any(|e| e.key.as_deref() == Some("op:read") && e.line == 8)
        );
        assert_eq!(endpoints.len(), 2);
    }
}
