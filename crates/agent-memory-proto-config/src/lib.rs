//! Environment and setting accesses connected to explicit declarations.

use agent_memory_core::protocol::{Direction, Endpoint, Input, ProtocolPlugin};
use regex::Regex;
use std::sync::LazyLock;
macro_rules! re {
    ($name:ident,$value:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new($value).unwrap_or_else(|e| panic!("checked config regex: {e}"))
        });
    };
}
re!(
    ENV,
    r#"\b(?:std::)?(env::var_os|env::var|env::set_var|set_var|os\.getenv|os\.environ\.get|os\.putenv|Deno\.env\.get|env!|option_env!)\s*\(\s*(?:["']([A-Za-z_]\w*)["']|([^,\r\n)]{1,120}))"#
);
re!(CHILD, r#"\.env\(\s*["']([A-Za-z_]\w*)["']"#);
re!(
    MEMBER_ENV,
    r#"\b(?:process\.env|import\.meta\.env|os\.environ)(?:\.([A-Za-z_]\w*)|\[\s*['"]([A-Za-z_]\w*)['"]\s*\])"#
);
re!(
    MEMBER,
    r"\b(?:(?:self\.)?config|settings|cfg)((?:\s*\.\s*[a-zA-Z_]\w*)+)"
);
re!(
    LOOKUP,
    r#"\b(?:config|settings|cfg)\.get(?:_string|_int|_bool)?\(\s*['"]([\w.-]+)['"]"#
);
re!(SETTING, r#"(?m)^\s*([A-Za-z0-9_.-]+)\s*="#);
re!(TABLE, r"(?m)^\s*\[([A-Za-z0-9_.-]+)\]\s*");

/// Registry entry for environment and configuration contracts.
pub struct Config;

impl ProtocolPlugin for Config {
    fn extract(&self, i: Input<'_>, out: &mut Vec<Endpoint>) {
        let src = &i.file.body;
        let repo = &i.file.repo;
        let path = &i.file.path;
        if path.ends_with(".toml")
            && path.to_ascii_lowercase().contains("config")
            && !path.contains(".config/")
            && !path.contains(".cargo/")
        {
            let mut tables = TABLE.captures_iter(src).peekable();
            let mut table = "";
            for cap in SETTING.captures_iter(src) {
                let Some(name) = cap.get(1) else { continue };
                while tables
                    .peek()
                    .and_then(|m| m.get(0))
                    .is_some_and(|m| m.start() < name.start())
                {
                    table = tables
                        .next()
                        .and_then(|m| m.get(1))
                        .map_or("", |m| m.as_str());
                }
                let key = if table.is_empty() {
                    name.as_str().into()
                } else {
                    format!("{table}.{}", name.as_str())
                };
                out.push(
                    Endpoint::new(
                        i.index,
                        "config",
                        Direction::Provider,
                        i.line(name.start()),
                        Some(key),
                        "TOML assignment",
                    )
                    .scoped(repo),
                );
            }
        }
        if !matches!(
            path.rsplit('.').next(),
            Some("rs" | "ts" | "tsx" | "js" | "py" | "go" | "sh")
        ) {
            return;
        }
        for cap in ENV.captures_iter(src) {
            let Some(name) = cap.get(1) else { continue };
            let side = if name.as_str().contains("set_var") || name.as_str() == "os.putenv" {
                Direction::Provider
            } else {
                Direction::Consumer
            };
            out.push(
                Endpoint::new(
                    i.index,
                    "env",
                    side,
                    i.line(name.start()),
                    cap.get(2).map(|m| m.as_str().into()),
                    name.as_str(),
                )
                .scoped(repo),
            );
        }
        for cap in CHILD.captures_iter(src) {
            if let Some(name) = cap.get(1) {
                out.push(
                    Endpoint::new(
                        i.index,
                        "env",
                        Direction::Provider,
                        i.line(name.start()),
                        Some(name.as_str().into()),
                        "subprocess environment",
                    )
                    .scoped(format!("{repo}/subprocess")),
                );
            }
        }
        for cap in MEMBER_ENV.captures_iter(src) {
            if let Some(name) = cap.get(1).or_else(|| cap.get(2)) {
                out.push(
                    Endpoint::new(
                        i.index,
                        "env",
                        Direction::Consumer,
                        i.line(name.start()),
                        Some(name.as_str().into()),
                        "environment lookup",
                    )
                    .scoped(repo),
                );
            }
        }
        for (regex, confidence) in [(&*LOOKUP, 0.93), (&*MEMBER, 0.73)] {
            for cap in regex.captures_iter(src) {
                let Some(name) = cap.get(1) else { continue };
                if regex.as_str() == MEMBER.as_str()
                    && src[name.end()..].trim_start().starts_with('(')
                {
                    continue;
                }
                let name_text: String = name
                    .as_str()
                    .chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect();
                let mut e = Endpoint::new(
                    i.index,
                    "config",
                    Direction::Consumer,
                    i.line(name.start()),
                    Some(name_text.trim_start_matches('.').into()),
                    "configuration reader",
                )
                .scoped(repo);
                e.confidence = confidence;
                e.relation = Some("configures");
                out.push(e);
            }
        }
    }
}
