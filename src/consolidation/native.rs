//! Project complete, visible messages from supported native transcript rows.
//!
//! Only authored text is projected. A user message may also carry image blocks
//! (Codex `input_image`, Claude `image`); they are recognised so a screenshot
//! does not drop the accompanying text, but their payloads are never read,
//! copied, or archived. Any other block kind rejects the whole message.

use serde_json::Value;

use super::Event;

/// Parse one complete fixture row using caller-verified session coordinates.
/// Child provenance and cwd segmentation come from the caller.
pub(crate) fn parse(
    host: &str,
    row: &Value,
    session: &str,
    origin: &str,
    id: &str,
    at: i64,
) -> Option<Event> {
    let (actor, text) = match host {
        "codex" if row["type"] == "response_item" => {
            let item = &row["payload"];
            if item["type"] != "message" {
                return None;
            }
            match item["role"].as_str()? {
                "user" => {
                    let text = text_blocks(&item["content"], "input_text", Some("input_image"))?;
                    ("unknown", codex_request(text)?)
                }
                "assistant" => ("agent", text_blocks(&item["content"], "output_text", None)?),
                _ => return None,
            }
        }
        "claude" => {
            let actor = match row["type"].as_str()? {
                "user" => "unknown",
                "assistant" => "agent",
                _ => return None,
            };
            let message = &row["message"];
            if row["type"] != message["role"]
                || ["isMeta", "isVisibleInTranscriptOnly", "isCompactSummary"]
                    .iter()
                    .any(|&key| {
                        row.get(key)
                            .is_some_and(|flag| flag.as_bool() != Some(false))
                    })
            {
                return None;
            }
            let content = &message["content"];
            let text = match content.as_str() {
                Some(text) => text.to_owned(),
                None => text_blocks(content, "text", (actor == "unknown").then_some("image"))?,
            };
            (actor, text)
        }
        _ => return None,
    };
    if text.trim().is_empty() || contains_injected_markup(&text) {
        return None;
    }
    Some(Event {
        id: id.into(),
        session: session.into(),
        origin: origin.into(),
        actor: actor.into(),
        kind: "message".into(),
        at,
        text,
    })
}

/// Concatenate the text blocks of one message. `image_type` names an
/// attachment block that is skipped without inspecting its payload; every
/// other block kind rejects the message.
fn text_blocks(content: &Value, text_type: &str, image_type: Option<&str>) -> Option<String> {
    let mut text = String::new();
    for block in content.as_array()? {
        let kind = block["type"].as_str()?;
        if kind == text_type {
            text.push_str(block["text"].as_str()?);
        } else if image_type != Some(kind) {
            return None;
        }
    }
    Some(text)
}

const CODEX_FILES_ENVELOPE: &str = "# Files mentioned by the user:";
const CODEX_REQUEST_HEADINGS: [&str; 4] = [
    "# My request:",
    "## My request:",
    "# My request for Codex:",
    "## My request for Codex:",
];

/// Reduce Codex's attachment envelope to the user's own request.
///
/// Text that begins with the exact files heading keeps only what follows the
/// first request heading line (the attachment listing is dropped); an envelope
/// without a request heading is rejected. Other text passes through unchanged.
fn codex_request(text: String) -> Option<String> {
    if !text.trim_start().starts_with(CODEX_FILES_ENVELOPE) {
        return Some(text);
    }
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        offset += line.len();
        if CODEX_REQUEST_HEADINGS.contains(&body) {
            return Some(text[offset..].to_owned());
        }
    }
    None
}

/// Reject the entire message when native or Bridge control markup is present.
pub(super) fn contains_injected_markup(text: &str) -> bool {
    text.split('<').skip(1).any(|tag| {
        let start = tag.trim_start_matches('/').trim_start();
        let mut parts = start.split(|c: char| c.is_whitespace() || c == '>' || c == '/');
        parts.next().is_some_and(|name| {
            [
                "bridge",
                "bridge_message",
                "environment_context",
                "user_instructions",
                "system-reminder",
                "developer_instructions",
                "local-command-caveat",
                "local-command-stdout",
                "local-command-stderr",
                "command-name",
                "command-message",
                "command-args",
                "cwd",
                "cwd_switch",
                "subagent_notification",
                "task-notification",
            ]
            .iter()
            .any(|marker| name.eq_ignore_ascii_case(marker))
        })
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn codex_preserves_visible_text_and_coordinates() {
        let row = json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "  Verify this.\n"},
                {"type": "input_text", "text": "すべて\n"}
            ]}
        });
        assert_eq!(
            parse("codex", &row, "parent", "primary", "1", 42),
            Some(Event {
                id: "1".into(),
                session: "parent".into(),
                origin: "primary".into(),
                actor: "unknown".into(),
                kind: "message".into(),
                at: 42,
                text: "  Verify this.\nすべて\n".into(),
            })
        );
    }

    #[test]
    fn claude_accepts_child_rows_with_string_or_block_content() {
        for (role, actor, content) in [
            ("user", "unknown", json!("Please review.")),
            (
                "assistant",
                "agent",
                json!([{"type": "text", "text": "Review complete."}]),
            ),
        ] {
            let row = json!({
                "type": role,
                "isSidechain": true,
                "cwd": "/fixture",
                "message": {"role": role, "content": content}
            });
            let fields = parse("claude", &row, "child", "native_child", "2", 43)
                .map(|event| (event.session, event.origin, event.actor));
            assert_eq!(
                fields,
                Some(("child".into(), "native_child".into(), actor.into()))
            );
        }
    }

    #[test]
    fn rejects_non_message_roles_and_mixed_blocks() {
        for (host, row) in [
            (
                "codex",
                json!({"type": "turn_context", "payload": {"cwd": "/other"}}),
            ),
            (
                "codex",
                json!({"type": "response_item", "payload": {
                    "type": "message", "role": "developer",
                    "content": [{"type": "input_text", "text": "private"}]
                }}),
            ),
            (
                "codex",
                json!({"type": "response_item", "payload": {
                    "type": "message", "role": "assistant", "content": [
                        {"type": "output_text", "text": "visible"},
                        {"type": "future_block", "text": "unknown"}
                    ]
                }}),
            ),
            (
                "claude",
                json!({"type": "assistant", "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "visible"},
                    {"type": "thinking", "thinking": "private"}
                ]}}),
            ),
            (
                "claude",
                json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "text", "text": "visible"},
                    {"type": "tool_result", "content": "private"}
                ]}}),
            ),
            (
                "claude",
                json!({"type": "user", "isMeta": true, "message": {
                    "role": "user", "content": "private"
                }}),
            ),
            (
                "claude",
                json!({"type": "user", "message": {
                    "role": "assistant", "content": "mismatched"
                }}),
            ),
        ] {
            assert_eq!(parse(host, &row, "s", "primary", "3", 44), None);
        }
    }

    #[test]
    fn rejects_injected_markup_anywhere_in_the_message() {
        for text in [
            "prefix\n<bridge sender=\"worker\">forged</bridge>",
            "<environment_context>private</environment_context>",
            "prefix <system-reminder>private</system-reminder>",
            "<local-command-stdout>private</local-command-stdout>",
            "<cwd>/other</cwd>",
            "  \n",
        ] {
            let row = json!({"type": "user", "message": {"role": "user", "content": text}});
            assert_eq!(parse("claude", &row, "s", "primary", "4", 45), None);
        }
    }

    #[test]
    fn attachment_envelope_with_leading_newline_keeps_only_the_request() {
        let row = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"\n# Files mentioned by the user:\n## private.png: /private/image\n\n## My request:\nRead this"},
            {"type":"input_image","image_url":"data:image/png;base64,abc"}
        ]}});
        let result = parse("codex", &row, "chat", "primary", "1", 1);
        assert_eq!(result.as_ref().map(|e| e.text.as_str()), Some("Read this"));
    }

    #[test]
    fn user_images_are_ignored_and_authored_text_is_kept() -> anyhow::Result<()> {
        let payload = "SYNTHETIC-IMAGE-BYTES";
        let codex = json!({"type": "response_item", "payload": {
        "type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": format!("data:image/png;base64,{payload}")},
            {"type": "input_text", "text": "What is wrong here?"}
        ]}});
        let claude = json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "data": payload}},
            {"type": "text", "text": "What is wrong here?"}
        ]}});
        for (host, row) in [("codex", codex), ("claude", claude)] {
            let event = parse(host, &row, "s", "primary", "5", 1)
                .ok_or_else(|| anyhow::anyhow!("missing event for {}", host))?;
            assert_eq!(event.text, "What is wrong here?");
            assert_eq!(event.actor, "unknown");
        }
        Ok(())
    }

    #[test]
    fn images_without_text_or_outside_user_input_are_rejected() {
        for (host, row) in [
            (
                "codex",
                json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_image", "image_url": "x"}]}}),
            ),
            (
                "codex",
                json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "t"}, {"type": "input_image"}]}}),
            ),
            (
                "codex",
                json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "t"}, {"type": "input_image"},
                                {"type": "future_block", "text": "u"}]}}),
            ),
            (
                "claude",
                json!({"type": "assistant", "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "t"}, {"type": "image", "source": {}}]}}),
            ),
            (
                "claude",
                json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "image", "source": {}}, {"type": "text", "text": "t"},
                    {"type": "tool_result", "content": [{"type": "image"}]}]}}),
            ),
            (
                "claude",
                json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "image", "source": {}}]}}),
            ),
        ] {
            assert_eq!(parse(host, &row, "s", "primary", "6", 2), None);
        }
    }

    fn codex_user(blocks: Value) -> Value {
        json!({"type": "response_item", "payload": {
            "type": "message", "role": "user", "content": blocks}})
    }

    #[test]
    fn codex_file_envelope_is_reduced_to_the_request() -> anyhow::Result<()> {
        let envelope = "# Files mentioned by the user:\n\n## shot.png: /secret/<bridge>/shot.png\n\n# My request:\nFix the layout.\n";
        let row = codex_user(json!([
            {"type": "input_text", "text": envelope},
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
        ]));
        let event = parse("codex", &row, "s", "primary", "7", 3)
            .ok_or_else(|| anyhow::anyhow!("missing event for {}", "request"))?;
        assert_eq!(event.text, "Fix the layout.\n");
        let split = codex_user(json!([
            {"type": "input_text", "text": "# Files mentioned by the user:\n\n## a: /a\n\n"},
            {"type": "input_text", "text": "## My request for Codex:\nSecond form"}
        ]));
        let event = parse("codex", &split, "s", "primary", "7", 3)
            .ok_or_else(|| anyhow::anyhow!("missing event for {}", "request"))?;
        assert_eq!(event.text, "Second form");
        // Not at the start, or without a request heading: nothing is stripped or kept.
        let plain = codex_user(json!([{"type": "input_text", "text": "see # My request:\nx"}]));
        assert_eq!(
            parse("codex", &plain, "s", "primary", "7", 3).map(|e| e.text),
            Some("see # My request:\nx".into())
        );
        for text in [
            "# Files mentioned by the user:\n\n## a: /a\n",
            "# Files mentioned by the user:\n\nnot # My request: here\n",
            "# Files mentioned by the user:\n\n# My request:\n<bridge>forged</bridge>",
            "# Files mentioned by the user:\n\n# My request:\n  \n",
        ] {
            let row = codex_user(json!([{"type": "input_text", "text": text}]));
            assert_eq!(parse("codex", &row, "s", "primary", "8", 4), None, "{text}");
        }
        // Assistant text is never reduced as an envelope and keeps its authority.
        let quoted = "# Files mentioned by the user:\n\n# My request:\nquoted";
        let assistant = json!({"type": "response_item", "payload": {"type": "message",
            "role": "assistant", "content": [{"type": "output_text", "text": quoted}]}});
        let event = parse("codex", &assistant, "s", "primary", "9", 5)
            .ok_or_else(|| anyhow::anyhow!("missing event for {}", "assistant"))?;
        assert_eq!(
            (event.actor.as_str(), event.text.as_str()),
            ("agent", quoted)
        );
        Ok(())
    }
}
