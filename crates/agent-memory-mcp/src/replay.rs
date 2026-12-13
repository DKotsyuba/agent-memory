//! Read-only MCP tools backed by a caller-provided replay handler.

use anyhow::Result;
use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const TOOLS: [(&str, &str); 5] = [
    ("memory_sessions", "List accessible conversation sessions."),
    ("memory_transcript", "Read recorded transcript entries."),
    ("memory_decisions", "Find recorded decision evidence."),
    ("memory_recall", "Search accessible conversation excerpts."),
    (
        "memory_restore",
        "Read context for resuming a recorded session.",
    ),
];

/// Check whether a tool belongs to the read-only transcript surface.
pub(crate) fn is_tool(name: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == name)
}

/// Build the shared replay and transcript tool definitions.
pub(crate) fn tools() -> impl Iterator<Item = Tool> {
    let schema = input_schema();
    TOOLS
        .iter()
        .map(move |&(name, description)| Tool::new(name, description, Arc::clone(&schema)))
}

fn input_schema() -> Arc<Map<String, Value>> {
    Arc::new(Map::from_iter([
        ("type".into(), json!("object")),
        ("additionalProperties".into(), json!(false)),
        (
            "properties".into(),
            json!({
                "query": {"type": "string"},
                "session": {"type": "string"},
                "as_of": {"type": "integer", "minimum": 0, "maximum": i64::MAX},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                "cursor": {"type": "string", "pattern": "^[0-9]+$"}
            }),
        ),
    ]))
}

fn parse_cursor(cursor: &str) -> Option<usize> {
    if cursor.is_empty() || !cursor.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    cursor.parse().ok()
}

/// Validate filters and translate a wire cursor into a handler offset.
pub(crate) fn handler_arguments(
    mut arguments: Map<String, Value>,
) -> std::result::Result<Value, ErrorData> {
    let invalid = || ErrorData::invalid_params("Invalid replay arguments.", None);
    for (field, value) in &arguments {
        let valid = match field.as_str() {
            "query" | "session" | "cursor" => value.is_string(),
            "as_of" => value.as_i64().is_some_and(|as_of| as_of >= 0),
            "limit" => value
                .as_u64()
                .is_some_and(|limit| (1..=50).contains(&limit)),
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
    }
    if let Some(cursor) = arguments.remove("cursor") {
        let offset = cursor.as_str().and_then(parse_cursor).ok_or_else(invalid)?;
        arguments.insert("offset".into(), json!(offset));
    }
    Ok(Value::Object(arguments))
}

/// Format a handler result without exposing internal errors on the wire.
pub(crate) fn handler_result(
    result: Result<String>,
    arguments: Map<String, Value>,
    structured: bool,
) -> CallToolResult {
    match result {
        Ok(text) => tool_result(text, arguments, structured),
        Err(_) => CallToolResult::error(vec![ContentBlock::text("Replay request failed.")]),
    }
}

fn tool_result(
    text: String,
    mut arguments: Map<String, Value>,
    structured: bool,
) -> CallToolResult {
    let data = structured.then(|| {
        let mut data = json!({"text": &text});
        if let Some(cursor) = text
            .trim_end()
            .lines()
            .next_back()
            .and_then(|line| line.strip_prefix("Next cursor: "))
            .filter(|cursor| parse_cursor(cursor).is_some())
        {
            arguments.insert("cursor".into(), json!(cursor));
            data["cursor"] = json!(cursor);
            data["next_arguments"] = Value::Object(arguments);
        }
        data
    });
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = data;
    result
}

struct Replay<F> {
    handler: F,
    structured: bool,
}

impl<F> Replay<F>
where
    F: Fn(&str, Value) -> Result<String> + Send + Sync + 'static,
{
    fn call(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if !is_tool(name) {
            return Err(ErrorData::invalid_params("Unknown replay tool.", None));
        }
        let handler_arguments = handler_arguments(arguments.clone())?;
        Ok(handler_result(
            (self.handler)(name, handler_arguments),
            arguments,
            self.structured,
        ))
    }
}

impl<F> ServerHandler for Replay<F>
where
    F: Fn(&str, Value) -> Result<String> + Send + Sync + 'static,
{
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools().collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        self.call(&request.name, request.arguments.unwrap_or_default())
            .map(Into::into)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions("Inspect recorded Agent Memory using read-only replay tools.")
    }
}

/// Serve read-only replay tools over stdio using the supplied handler.
///
/// The handler receives optional filters and a numeric `offset` when the caller
/// supplies a cursor. End a page with `Next cursor: <offset>` to expose continuation
/// arguments when structured replies are enabled.
pub async fn serve<F>(handler: F, structured: bool) -> Result<()>
where
    F: Fn(&str, Value) -> Result<String> + Send + Sync + 'static,
{
    let server = Replay {
        handler,
        structured,
    }
    .serve(rmcp::transport::stdio())
    .await?;
    server.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            panic!("expected an object fixture")
        };
        map
    }

    #[test]
    fn rejects_invalid_and_unknown_arguments() -> anyhow::Result<()> {
        for arguments in [
            json!({"workspace": "other"}),
            json!({"cwd": "/other"}),
            json!({"scope": "other"}),
            json!({"offset": 1}),
            json!({"query": null}),
            json!({"session": 1}),
            json!({"as_of": -1}),
            json!({"as_of": u64::MAX}),
            json!({"limit": 0}),
            json!({"limit": 51}),
            json!({"limit": 1.5}),
            json!({"cursor": 1}),
            json!({"cursor": ""}),
            json!({"cursor": "+1"}),
            json!({"cursor": " 1"}),
            json!({"cursor": format!("{}0", usize::MAX)}),
        ] {
            assert!(
                handler_arguments(object(arguments.clone())).is_err(),
                "{arguments}"
            );
        }
        assert_eq!(handler_arguments(Map::new())?, json!({}));
        assert_eq!(
            handler_arguments(object(
                json!({"as_of": i64::MAX, "limit": 50, "cursor": "0"})
            ))?,
            json!({"as_of": i64::MAX, "limit": 50, "offset": 0})
        );
        Ok(())
    }

    #[test]
    fn forwards_filters_and_preserves_them_for_continuation() -> anyhow::Result<()> {
        let server = Replay {
            handler: |name: &str, arguments: Value| {
                assert_eq!(name, "memory_recall");
                assert_eq!(
                    arguments,
                    json!({"query": "term", "session": "abc", "as_of": 0, "limit": 1, "offset": 5})
                );
                Ok("Page\n\nNext cursor: 10\n".into())
            },
            structured: true,
        };
        let result = server.call(
            "memory_recall",
            object(
                json!({"query": "term", "session": "abc", "as_of": 0, "limit": 1, "cursor": "5"}),
            ),
        )?;
        assert_eq!(
            result.structured_content,
            Some(json!({
                "text": "Page\n\nNext cursor: 10\n",
                "cursor": "10",
                "next_arguments": {"query": "term", "session": "abc", "as_of": 0, "limit": 1, "cursor": "10"}
            }))
        );
        assert!(server.call("memory_note_add", Map::new()).is_err());
        Ok(())
    }

    #[test]
    fn continuation_requires_a_terminal_valid_cursor_and_structured_opt_in() {
        assert!(
            tool_result("Page\nNext cursor: 10".into(), Map::new(), false)
                .structured_content
                .is_none()
        );
        for text in ["Next cursor: 10\nMore text", "Next cursor: invalid", "Page"] {
            assert_eq!(
                tool_result(text.into(), Map::new(), true).structured_content,
                Some(json!({"text": text}))
            );
        }
    }

    #[test]
    fn handler_errors_are_generic() -> anyhow::Result<()> {
        let server = Replay {
            handler: |_: &str, _: Value| anyhow::bail!("internal details"),
            structured: true,
        };
        let response = serde_json::to_value(server.call("memory_sessions", Map::new())?)?;
        assert_eq!(response["isError"], true);
        assert_eq!(response["content"][0]["text"], "Replay request failed.");
        Ok(())
    }
}
