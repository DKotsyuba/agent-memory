//! SQLite/SQL query and migration evidence grounded in static statements.

use agent_memory_core::protocol::{Direction, Endpoint, Input, ProtocolPlugin};
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
macro_rules! re {
    ($name:ident,$value:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new($value).unwrap_or_else(|e| panic!("checked SQL regex: {e}"))
        });
    };
}
re!(
    DDL,
    r#"(?i)\b(CREATE\s+TABLE(?:\s+IF\s+NOT\s+EXISTS)?|ALTER\s+TABLE)\s+([A-Z_]\w*|"[A-Z_]\w*"|\x60[A-Z_]\w*\x60|\[[A-Z_]\w*\])\s*(\(|ADD\s+(?:COLUMN\s+)?)"#
);
re!(
    CALL,
    r"\b(query(?:_row|_as|_scalar)?|prepare(?:_cached)?|execute(?:_batch|many|script)?)\s*\(\s*"
);
re!(OP, r"(?i)^\s*(SELECT|WITH|INSERT|REPLACE|UPDATE|DELETE)\b");
re!(
    TABLE,
    r#"(?i)\b(FROM|JOIN|UPDATE|INTO)\s+("[A-Z_]\w*"|\x60[A-Z_]\w*\x60|\[[A-Z_]\w*\]|[A-Z_]\w*)(?:\s+(?:AS\s+)?([A-Z_]\w*))?"#
);
re!(QUALIFIED, r"(?i)\b([A-Z_]\w*)\.([A-Z_]\w*)\b");
re!(
    FIELD,
    r#"(?i)\b[A-Z_]\w*\b|"[A-Z_]\w*"|\x60[A-Z_]\w*\x60|\[[A-Z_]\w*\]"#
);
re!(
    WITH,
    r"(?i)(?:\bWITH|,)\s+(?:RECURSIVE\s+)?([A-Z_]\w*)\s+AS\s*\("
);

/// Registry entry for SQL migration and query observations.
pub struct Sql;

impl ProtocolPlugin for Sql {
    fn extract(&self, i: Input<'_>, out: &mut Vec<Endpoint>) {
        let src = &i.file.body;
        if i.file.path.ends_with(".sql") {
            if i.file.kind == agent_memory_core::classify::FileKind::Migration
                || i.file.path.contains("/migrations/")
                || i.file.path.starts_with("migrations/")
            {
                declarations(i, src, out);
            }
            statements(i, src, 0, out);
            return;
        }
        if !matches!(
            i.file.path.rsplit('.').next(),
            Some("rs" | "ts" | "tsx" | "js" | "go" | "py")
        ) {
            return;
        }
        for capture in CALL.captures_iter(src) {
            let (Some(site), Some(name)) = (capture.get(0), capture.get(1)) else {
                continue;
            };
            let raw = &src[site.end()..];
            if let Some((statement, offset)) = quoted(raw) {
                if OP.is_match(statement) {
                    statements(i, statement, site.end() + offset, out);
                }
            } else if matches!(
                name.as_str(),
                "query_row" | "query_scalar" | "prepare_cached"
            ) || src[..site.start()].ends_with("conn.")
                || src[..site.start()].ends_with("tx.")
            {
                let mut e = Endpoint::new(
                    i.index,
                    "sql",
                    Direction::Consumer,
                    i.line(site.start()),
                    None,
                    name.as_str(),
                )
                .scoped(&i.file.repo);
                e.unresolved = "dynamic SQL statement";
                out.push(e);
            }
        }
    }
}

/// Keep table and column declarations at their migration evidence.
fn declarations(i: Input<'_>, src: &str, out: &mut Vec<Endpoint>) {
    for cap in DDL.captures_iter(src) {
        let (Some(site), Some(op), Some(table), Some(shape)) =
            (cap.get(0), cap.get(1), cap.get(2), cap.get(3))
        else {
            continue;
        };
        let key = identifier(table.as_str());
        if op.as_str().to_ascii_uppercase().starts_with("CREATE") {
            let mut e = Endpoint::new(
                i.index,
                "sql",
                Direction::Provider,
                i.line(table.start()),
                Some(key.clone()),
                "CREATE TABLE",
            )
            .scoped(&i.file.repo);
            e.confidence = 1.0;
            e.anchor = true;
            out.push(e);
        }
        let end = if shape.as_str() == "(" {
            closing(src, site.end()).unwrap_or(site.end())
        } else {
            src[site.end()..]
                .find(';')
                .map_or(src.len(), |pos| site.end() + pos)
        };
        let body = &src[site.end()..end];
        for (offset, definition) in top_fields(body) {
            let Some(name) = FIELD.find(definition.trim_start()) else {
                continue;
            };
            let name = identifier(name.as_str());
            if keyword(&name) {
                continue;
            }
            let col = format!("{key}.{name}");
            let mut e = Endpoint::new(
                i.index,
                "sql",
                Direction::Provider,
                i.line(site.end() + offset),
                Some(col),
                "migration column",
            )
            .scoped(&i.file.repo);
            e.confidence = 1.0;
            e.anchor = true;
            out.push(e);
        }
    }
}

/// Parse static statement relations and bind columns through an explicit alias or a single table.
fn statements(i: Input<'_>, src: &str, offset: usize, out: &mut Vec<Endpoint>) {
    for (start, statement) in statements_split(src) {
        let Some(op) = OP
            .captures(statement)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str().to_ascii_uppercase())
        else {
            continue;
        };
        let relation = if matches!(op.as_str(), "INSERT" | "REPLACE" | "UPDATE" | "DELETE") {
            "writes"
        } else {
            "reads"
        };
        let cte: BTreeSet<_> = WITH
            .captures_iter(statement)
            .filter_map(|m| m.get(1).map(|name| identifier(name.as_str())))
            .collect();
        let mut aliases = BTreeMap::new();
        let mut ranges = Vec::new();
        let mut first_table = None;
        for cap in TABLE.captures_iter(statement) {
            let (Some(token), Some(verb), Some(table)) = (cap.get(0), cap.get(1), cap.get(2))
            else {
                continue;
            };
            let key = identifier(table.as_str());
            if keyword(&key) || cte.contains(&key) {
                continue;
            }
            if first_table.is_none() {
                first_table = Some(table);
            }
            ranges.push(token.start()..token.end());
            let alias = cap
                .get(3)
                .map(|m| identifier(m.as_str()))
                .filter(|name| !keyword(name))
                .unwrap_or_else(|| key.clone());
            aliases.insert(alias, key.clone());
            aliases.insert(key.clone(), key.clone());
            let effect = if verb.as_str().eq_ignore_ascii_case("JOIN")
                || verb.as_str().eq_ignore_ascii_case("FROM") && op != "DELETE"
            {
                "reads"
            } else {
                relation
            };
            emit(i, key, offset + start + table.start(), effect, out);
        }
        if aliases.is_empty() {
            continue;
        }
        let tables: BTreeSet<_> = aliases.values().collect();
        let single = tables.first().copied().filter(|_| tables.len() == 1);
        let mut qualified = Vec::new();
        for cap in QUALIFIED.captures_iter(statement) {
            let (Some(item), Some(alias), Some(column)) = (cap.get(0), cap.get(1), cap.get(2))
            else {
                continue;
            };
            if let Some(table) = aliases.get(&identifier(alias.as_str())) {
                qualified.push(item.start()..item.end());
                emit(
                    i,
                    format!("{table}.{}", identifier(column.as_str())),
                    offset + start + column.start(),
                    relation,
                    out,
                );
            }
        }
        let fields = if op == "INSERT" || op == "REPLACE" {
            first_table
                .and_then(|table| {
                    statement[table.end()..]
                        .find('(')
                        .map(|n| table.end() + n + 1)
                })
                .and_then(|a| closing(statement, a).map(|b| (a, &statement[a..b])))
        } else if let Some(end) = statement.to_ascii_uppercase().find(" FROM ") {
            let from = statement
                .to_ascii_uppercase()
                .find("SELECT")
                .map_or(0, |p| p + 6);
            statement.get(from..end).map(|part| (from, part))
        } else if op == "UPDATE" {
            statement
                .to_ascii_uppercase()
                .find(" SET ")
                .map(|p| (p + 5, &statement[p + 5..]))
        } else {
            None
        };
        let Some((field_offset, fields)) = fields else {
            continue;
        };
        for token in FIELD.find_iter(fields) {
            let begin = field_offset + token.start();
            if ranges
                .iter()
                .chain(&qualified)
                .any(|range| range.contains(&begin))
                || keyword(&identifier(token.as_str()))
                || fields[token.end()..].trim_start().starts_with('(')
            {
                continue;
            }
            let name = identifier(token.as_str());
            if let Some(table) = single {
                emit(
                    i,
                    format!("{table}.{name}"),
                    offset + start + begin,
                    relation,
                    out,
                );
            } else {
                let mut e = Endpoint::new(
                    i.index,
                    "sql",
                    Direction::Consumer,
                    i.line(offset + start + begin),
                    None,
                    relation,
                )
                .scoped(&i.file.repo);
                e.unresolved = "ambiguous SQL column owner";
                out.push(e);
            }
        }
    }
}

fn emit(i: Input<'_>, key: String, offset: usize, relation: &'static str, out: &mut Vec<Endpoint>) {
    let mut e = Endpoint::new(
        i.index,
        "sql",
        Direction::Consumer,
        i.line(offset),
        Some(key),
        relation,
    )
    .scoped(&i.file.repo);
    e.relation = Some(relation);
    out.push(e);
}
fn identifier(raw: &str) -> String {
    raw.trim_matches(['"', '\x60', '[', ']'])
        .to_ascii_lowercase()
}
fn keyword(value: &str) -> bool {
    matches!(
        value,
        "select"
            | "from"
            | "join"
            | "left"
            | "right"
            | "inner"
            | "outer"
            | "cross"
            | "where"
            | "on"
            | "group"
            | "order"
            | "by"
            | "limit"
            | "offset"
            | "set"
            | "as"
            | "and"
            | "or"
            | "not"
            | "null"
            | "is"
            | "case"
            | "when"
            | "then"
            | "else"
            | "end"
            | "distinct"
            | "values"
            | "returning"
            | "having"
            | "union"
            | "all"
            | "primary"
            | "foreign"
            | "unique"
            | "constraint"
            | "check"
            | "references"
            | "into"
            | "update"
            | "delete"
            | "insert"
            | "conflict"
            | "do"
            | "excluded"
            | "default"
            | "exists"
    )
}

/// Read a literal SQL argument, including Rust raw strings and multiline strings.
fn quoted(mut raw: &str) -> Option<(&str, usize)> {
    let original = raw;
    if let Some(rest) = raw.strip_prefix('r') {
        let width = rest.bytes().take_while(|b| *b == b'#').count();
        let body = rest[width..].strip_prefix('"')?;
        let terminator = format!("\"{}", "#".repeat(width));
        let end = body.find(&terminator)?;
        return Some((&body[..end], width + 2));
    }
    let quote = raw.as_bytes().first().copied()?;
    if !matches!(quote, b'\'' | b'"' | b'\x60') {
        return None;
    }
    let prefix = if raw
        .as_bytes()
        .get(..3)
        .is_some_and(|p| p.iter().all(|b| *b == quote))
    {
        3
    } else {
        1
    };
    raw = &raw[prefix..];
    let mut escaped = false;
    for (i, b) in raw.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if b == quote
            && (prefix == 1
                || raw
                    .as_bytes()
                    .get(i..i + 3)
                    .is_some_and(|p| p.iter().all(|b| *b == quote)))
        {
            let body = &raw[..i];
            return (!body.contains(concat!("$", "{")))
                .then_some((body, original.len() - raw.len()));
        }
    }
    None
}

/// Return comma-separated top-level column declarations and their offsets.
fn top_fields(body: &str) -> Vec<(usize, &str)> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    for (i, ch) in body.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                result.push((start, &body[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    result.push((start, &body[start..]));
    result
}
fn closing(src: &str, offset: usize) -> Option<usize> {
    let mut depth = 1usize;
    for (i, ch) in src[offset..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(offset + i);
                }
            }
            _ => {}
        }
    }
    None
}
fn statements_split(src: &str) -> Vec<(usize, &str)> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut quote = None;
    for (i, ch) in src.char_indices() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() {
            if matches!(ch, '\'' | '"' | '\x60') {
                quote = Some(ch);
            } else if ch == ';' {
                result.push((start, &src[start..i]));
                start = i + 1;
            }
        }
    }
    result.push((start, &src[start..]));
    result
}
