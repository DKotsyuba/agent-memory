//! HTTP method/path contracts and Hub's typed route and observer adapters.

mod hub;
use agent_memory_core::protocol::{Direction, Endpoint, Input, ProtocolPlugin};
use regex::Regex;
use std::sync::LazyLock;

static ROUTES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?x)\b(app|router|server|axios|requests|httpx|reqwest)\s*(?:\.|::)\s*(get|post|put|delete|patch|head|options)\s*\(\s*['"](/[^'"]+)['"]| \broute\s*\(\s*['"](/[^'"]+)['"]\s*,\s*(get|post|put|delete|patch|head|options)\s*\("#
).unwrap_or_else(|e|panic!("checked HTTP routes: {e}"))
});
static FETCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"\b(?:fetch|globalThis\.fetch|window\.fetch|this\.fetch|options\.fetch)\s*\(\s*(?:new\s+(?:URL|Request)\s*\(\s*)?(['"][^'"]*['"]|[^,\r\n)]{1,160})"#
).unwrap_or_else(|e|panic!("checked fetch pattern: {e}"))
});
static METHODS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)^\s*,\s*\{.{0,400}?\bmethod\s*:\s*['"]([A-Z]+)['"]"#)
        .unwrap_or_else(|e| panic!("checked HTTP methods: {e}"))
});
static PARAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(:[A-Za-z_]\w*|\{[A-Za-z_]\w*\})$")
        .unwrap_or_else(|e| panic!("checked route parameter: {e}"))
});

static GUARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?m)\bif\s*\(([^\r\n]{0,400}?\.pathname\s*===?\s*['"](/[^'"]+)['"][^\r\n]{0,250}?)\)\s*\{"#
).unwrap_or_else(|e|panic!("checked path guard: {e}"))
});
static GUARD_METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\.method\s*===?\s*['"]([A-Z]+)['"]"#)
        .unwrap_or_else(|e| panic!("checked method guard: {e}"))
});
static REJECT_METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\bif\s*\(\s*[\w.]+\.method\s*!==?\s*['"]([A-Z]+)['"]\s*\)\s*\{?\s*(?:throw|return)\b"#,
    )
    .unwrap_or_else(|e| panic!("checked method rejection: {e}"))
});

/// Registry entry for HTTP routes and observer handoffs.
pub struct Http;

impl ProtocolPlugin for Http {
    fn extract(&self, input: Input<'_>, out: &mut Vec<Endpoint>) {
        if !matches!(
            input.file.path.rsplit('.').next(),
            Some("rs" | "ts" | "tsx" | "js" | "py")
        ) {
            return;
        }
        for m in ROUTES.captures_iter(&input.file.body) {
            let Some(site) = m.get(0) else { continue };
            let get = |i| m.get(i).map_or("", |x| x.as_str());
            let (side, path, method) = if m.get(3).is_some() {
                (
                    if matches!(get(1), "app" | "router" | "server") {
                        Direction::Provider
                    } else {
                        Direction::Consumer
                    },
                    get(3),
                    get(2),
                )
            } else {
                (Direction::Provider, get(4), get(5))
            };
            out.push(
                Endpoint::new(
                    input.index,
                    "http",
                    side,
                    input.line(site.start()),
                    key(method, path),
                    "literal route call",
                )
                .scoped(&input.file.repo),
            );
        }
        for m in GUARD.captures_iter(&input.file.body) {
            let (Some(site), Some(condition), Some(path)) = (m.get(0), m.get(1), m.get(2)) else {
                continue;
            };
            let method = if condition.as_str().contains("||") {
                None
            } else {
                GUARD_METHOD
                    .captures(condition.as_str())
                    .and_then(|m| m.get(1))
                    .map(|m| m.as_str())
            };
            let prefix = &input.file.body[..site.start()];
            let recent = prefix
                .char_indices()
                .rev()
                .take(400)
                .last()
                .map_or(prefix, |(i, _)| &prefix[i..]);
            let method = method.or_else(|| {
                REJECT_METHOD
                    .captures_iter(recent)
                    .last()
                    .and_then(|m| m.get(1))
                    .map(|m| m.as_str())
            });
            let mut e = Endpoint::new(
                input.index,
                "http",
                Direction::Provider,
                input.line(site.start()),
                method.and_then(|m| key(m, path.as_str())),
                "pathname guard",
            )
            .scoped(&input.file.repo);
            e.unresolved = "HTTP method not proven";
            out.push(e);
        }
        for m in FETCH.captures_iter(&input.file.body) {
            let (Some(site), Some(raw)) = (m.get(0), m.get(1)) else {
                continue;
            };
            let text = raw.as_str();
            let url = text
                .strip_prefix(['\'', '"'])
                .and_then(|v| v.strip_suffix(['\'', '"']));
            let tail = &input.file.body[site.end()..];
            let method = METHODS
                .captures(tail)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str());
            let method = method.or_else(|| (!tail.trim_start().starts_with(',')).then_some("GET"));
            let observed = match (method, url) {
                (Some(method), Some(path)) => key(method, path),
                _ => None,
            };
            let mut endpoint = Endpoint::new(
                input.index,
                "http",
                Direction::Consumer,
                input.line(site.start()),
                observed,
                "fetch request",
            )
            .scoped(&input.file.repo);
            endpoint.unresolved = if url.is_some_and(|s| s.contains("://") || s.starts_with("//")) {
                "remote HTTP authority not mapped"
            } else if method.is_none() {
                "HTTP method not proven"
            } else {
                "dynamic or non-absolute path"
            };
            out.push(endpoint);
        }
    }

    fn workspace(&self, files: &[Input<'_>], out: &mut Vec<Endpoint>) {
        hub::routes(files, out);
        hub::observers(files, out);
        hub::literal_routes(files, out);
    }
}

/// Normalize full placeholders without assigning an HTTP method to dynamic paths.
fn key(method: &str, path: &str) -> Option<String> {
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    let method = method.to_ascii_uppercase();
    if !["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"].contains(&method.as_str()) {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let path = path
        .split('/')
        .map(|part| if PARAM.is_match(part) { "{}" } else { part })
        .collect::<Vec<_>>()
        .join("/");
    Some(format!("{method} {path}"))
}
