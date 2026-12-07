//! MCP discovery catalogs and explicitly named invocations.

use agent_memory_core::protocol::{Direction, Endpoint, Input, ProtocolPlugin};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

macro_rules! re {
    ($name:ident,$value:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new($value).unwrap_or_else(|e| panic!("checked MCP regex: {e}"))
        });
    };
}
re!(QUALIFIED, r"\bmcp__([\w-]+?)__([a-zA-Z][\w.-]*)");
re!(NAME, r#"["']?name["']?\s*:\s*"([\w.-]+)""#);
re!(
    CALL,
    r#"\b(call_tool|callTool|invoke_mcp_tool|Tool::new|ToolDefinition::new)\s*\(\s*(?:\{\s*name\s*:\s*)?(['"][\w.-]+['"]|[^,\r\n)]{1,100})"#
);
re!(
    ENVELOPE,
    r#"(?s)"method"\s*:\s*"tools/call".{0,180}?"name"\s*:\s*"([\w.-]+)""#
);
re!(
    OBJECT,
    r#"(?s)\{[^{}]{0,40}["']?name["']?\s*:\s*['"]([\w.-]+)['"][^{}]{0,240}(?:inputSchema|input_schema)\s*[:"]"#
);

re!(CATALOG_CONTEXT, r"(?i)\b(?:MCP|tools?|catalog)\b");
re!(BACKTICK, r"\x60([A-Za-z][\w.-]*)\x60");
re!(
    CONST_NAME,
    r#"(?m)\bconst\s+([A-Z][A-Z_0-9]*)\s*(?::\s*[^=;\r\n]{1,60})?=\s*['"]([\w.-]+)['"]"#
);
/// Registry entry for MCP tool catalogs and invocations.
pub struct Mcp;

impl ProtocolPlugin for Mcp {
    fn extract(&self, input: Input<'_>, out: &mut Vec<Endpoint>) {
        let src = &input.file.body;
        let path = input.file.path.as_str();
        let repo = input.file.repo.as_str();
        if path.ends_with(".json") && (path.contains("schemas/") || path.contains("registry")) {
            if let Ok(value) = serde_json::from_str::<Value>(src) {
                let entries = value
                    .as_array()
                    .or_else(|| value.get("tools").and_then(Value::as_array))
                    .map_or_else(|| vec![&value], |items| items.iter().collect());
                for entry in entries {
                    let Some(name) = entry["name"].as_str() else {
                        continue;
                    };
                    if !entry["description"].is_string()
                        || (entry.get("inputSchema").is_none()
                            && entry.get("input_schema").is_none())
                        || entry["surface"].as_str() == Some("socket")
                        || entry.get("legacyFor").is_some()
                    {
                        continue;
                    }
                    if let Some(at) = NAME
                        .captures_iter(src)
                        .find_map(|m| m.get(1).filter(|m| m.as_str() == name).map(|m| m.start()))
                    {
                        let namespace = if path.ends_with("worker-tools.json") {
                            format!("{repo}/worker")
                        } else {
                            repo.into()
                        };
                        let mut e = Endpoint::new(
                            input.index,
                            "mcp",
                            Direction::Provider,
                            input.line(at),
                            Some(name.into()),
                            "MCP discovery schema",
                        )
                        .scoped(namespace);
                        e.confidence = 1.0;
                        out.push(e);
                    }
                }
            }
            return;
        }
        if !matches!(
            path.rsplit('.').next(),
            Some("md" | "rs" | "ts" | "tsx" | "js" | "py" | "toml")
        ) {
            return;
        }
        for capture in QUALIFIED.captures_iter(src) {
            let (Some(site), Some(server), Some(name)) =
                (capture.get(0), capture.get(1), capture.get(2))
            else {
                continue;
            };
            let mut e = Endpoint::new(
                input.index,
                "mcp",
                Direction::Consumer,
                input.line(site.start()),
                Some(name.as_str().into()),
                "qualified MCP reference",
            )
            .scoped(namespace(server.as_str()));
            e.confidence = 0.85;
            out.push(e);
        }
        if path.ends_with(".md") {
            return;
        }
        let mut constants = std::collections::BTreeMap::<&str, Option<&str>>::new();
        for m in CONST_NAME.captures_iter(src) {
            let (Some(name), Some(value)) = (m.get(1), m.get(2)) else {
                continue;
            };
            constants
                .entry(name.as_str())
                .and_modify(|existing| *existing = None)
                .or_insert(Some(value.as_str()));
        }
        for m in CALL.captures_iter(src) {
            let (Some(callee), Some(arg)) = (m.get(1), m.get(2)) else {
                continue;
            };
            let name = arg
                .as_str()
                .strip_prefix(['\'', '"'])
                .and_then(|s| s.strip_suffix(['\'', '"']))
                .or_else(|| constants.get(arg.as_str().trim()).copied().flatten());
            let (role, scope) = if callee.as_str().ends_with("::new") {
                (Direction::Provider, Some(repo.into()))
            } else {
                (Direction::Consumer, name.and_then(|v| split(v).0))
            };
            let mut e = Endpoint::new(
                input.index,
                "mcp",
                role,
                input.line(callee.start()),
                name.map(|n| split(n).1.to_owned()),
                callee.as_str(),
            );
            e.namespace = scope;
            out.push(e);
        }
        for cap in ENVELOPE.captures_iter(src) {
            if let Some(name) = cap.get(1) {
                let (scope, key) = split(name.as_str());
                let mut e = Endpoint::new(
                    input.index,
                    "mcp",
                    Direction::Consumer,
                    input.line(name.start()),
                    Some(key.into()),
                    "tools/call envelope",
                );
                e.namespace = scope;
                out.push(e);
            }
        }
        for cap in OBJECT.captures_iter(src) {
            if let Some(name) = cap.get(1) {
                let mut e = Endpoint::new(
                    input.index,
                    "mcp",
                    Direction::Provider,
                    input.line(name.start()),
                    Some(name.as_str().into()),
                    "tool catalog object",
                )
                .scoped(repo);
                e.confidence = 0.8;
                out.push(e);
            }
        }
    }
    fn workspace(&self, files: &[Input<'_>], out: &mut Vec<Endpoint>) {
        let candidates: std::collections::BTreeSet<_> = out
            .iter()
            .filter(|e| e.protocol == "mcp" && e.direction == Direction::Provider)
            .filter_map(|e| e.key.clone())
            .collect();
        for input in files
            .iter()
            .copied()
            .filter(|input| input.file.kind == agent_memory_core::classify::FileKind::Doc)
        {
            for (i, line) in input.file.body.lines().enumerate() {
                if !CATALOG_CONTEXT.is_match(line) {
                    continue;
                }
                for token in BACKTICK.captures_iter(line).filter_map(|m| m.get(1)) {
                    let key = token.as_str();
                    if !candidates.contains(key) {
                        continue;
                    }
                    let mut e = Endpoint::new(
                        input.index,
                        "mcp",
                        Direction::Consumer,
                        i + 1,
                        Some(key.into()),
                        "MCP catalog mention",
                    );
                    e.confidence = 0.72;
                    out.push(e);
                }
            }
        }
    }
}

/// Normalize explicit family MCP host namespaces.
fn namespace(raw: &str) -> String {
    match raw {
        "run" | "agent_run" => "agent-run".into(),
        "agent_run_worker" => "agent-run/worker".into(),
        "pool" | "agent_pool" => "agent-pool".into(),
        "bridge" | "agent_bridge" => "agent-bridge".into(),
        "quota" | "agent_quota" => "agent-quota".into(),
        "stats" | "agent_stats" => "agent-stats".into(),
        _ => raw.into(),
    }
}
fn split(raw: &str) -> (Option<String>, &str) {
    raw.strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map_or((None, raw), |(server, name)| {
            (Some(namespace(server)), name)
        })
}
