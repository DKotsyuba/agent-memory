//! Step-one structured integration catalog and its private resident request.

use std::{fmt, sync::Arc};

use rmcp::model::{CallToolResult, ContentBlock, ErrorData, RequestId, Tool};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::{
    Backend, MAX_DOCUMENT_FRAME, Method, PACKAGE_VERSION, Page, Request, ResidentError, Selection,
    VERSION,
};

/// Raw v1 stdio frame ceiling in bytes, including the line feed.
const MAX_STDIO_FRAME: usize = 1024 * 1024;

/// Public step-one methods carried by the private socket method `spaces_v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Operation {
    /// Discover a workspace's store and available methods.
    #[serde(rename = "memory_v1_capabilities")]
    Capabilities,
    /// Read one explicitly selected note revision.
    #[serde(rename = "memory_v1_note_get")]
    NoteGet,
    /// Atomically create notes.
    #[serde(rename = "memory_v1_note_add_batch")]
    NoteAddBatch,
    /// Atomically patch notes by expected revision.
    #[serde(rename = "memory_v1_note_update_batch")]
    NoteUpdateBatch,
}

use Operation::*;

impl Operation {
    /// Tools available in the step-one profile, in catalog order.
    pub const ALL: [Self; 4] = [Capabilities, NoteGet, NoteAddBatch, NoteUpdateBatch];

    /// The public name, also used by the storage contract.
    pub const fn name(self) -> &'static str {
        match self {
            Capabilities => "memory_v1_capabilities",
            NoteGet => "memory_v1_note_get",
            NoteAddBatch => "memory_v1_note_add_batch",
            NoteUpdateBatch => "memory_v1_note_update_batch",
        }
    }

    /// Whether a successful result carries a mutation receipt.
    pub const fn writes(self) -> bool {
        matches!(self, NoteAddBatch | NoteUpdateBatch)
    }

    /// Find a step-one operation by its public name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|operation| operation.name() == name)
    }

    /// State what the tool returns and the selection it applies.
    fn description(self) -> &'static str {
        match self {
            Capabilities => {
                "Discover the selected workspace's v1 methods, store ID, general space ID and write limits."
            }
            NoteGet => {
                "Read a note by ID in one store generation and space, optionally at an exact revision. Includes the note's current lifecycle state."
            }
            NoteAddBatch => {
                "Atomically add notes to one explicit space. Retry with the original operation key and arguments."
            }
            NoteUpdateBatch => {
                "Atomically update notes in one explicit space using expected revisions. Omitted fields are preserved. An unchanged note can return the same revision."
            }
        }
    }

    /// The public inputs, including the closed object shapes used at each level.
    fn input(self) -> Value {
        let nonempty = json!({"type": "string", "minLength": 1});
        let workspace = json!({
            "type":"string", "pattern":"^[A-Za-z0-9._-]+$", "not":{"enum":[".",".."]}
        });
        let note_id = note_id_schema();
        let revision = revision_schema();
        let key = json!({"type":"string","pattern":"^[A-Za-z0-9._:-]{1,64}$"});
        match self {
            Capabilities => closed(json!({"workspace":workspace}), &["workspace"]),
            NoteGet => closed(
                json!({"workspace":workspace, "store_id":nonempty, "space_id":nonempty, "note_id":note_id, "revision":revision}),
                &["workspace", "store_id", "space_id", "note_id"],
            ),
            operation => {
                let item = if operation == NoteAddBatch {
                    closed(
                        json!({
                            "key":key,
                            "on_duplicate":{"enum":["reject","create","return_existing"],"default":"reject"},
                            "note":add_note_schema()
                        }),
                        &["key", "note"],
                    )
                } else {
                    let mut item = closed(
                        json!({
                            "key":key, "note_id":note_id, "expect_revision":revision,
                            "title":nonempty, "body":nonempty, "fields":patch_schema()
                        }),
                        &["key", "note_id", "expect_revision"],
                    );
                    item["anyOf"] = json!([
                        {"required":["title"]}, {"required":["body"]}, {"required":["fields"]}
                    ]);
                    item
                };
                closed(
                    json!({
                        "workspace":workspace, "space_id":nonempty, "store_id":nonempty,
                        "idempotency_key":{"type":"string","pattern":"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-4[0-9A-Fa-f]{3}-[89ABab][0-9A-Fa-f]{3}-[0-9A-Fa-f]{12}$"},
                        "items":{"type":"array","minItems":1,"maxItems":20,"items":item,
                                 "description":"Unique item keys. At most 196608 bytes for the items array encoded as compact UTF-8 JSON."}
                    }),
                    &[
                        "workspace",
                        "space_id",
                        "store_id",
                        "idempotency_key",
                        "items",
                    ],
                )
            }
        }
    }

    /// The response union discriminated by `ok`. Responses may gain optional fields.
    fn output(self) -> Value {
        let string = json!({"type":"string"});
        let count = json!({"type":"integer","minimum":0});
        let data = match self {
            Capabilities => object(
                json!({
                    "api_version":{"const":1},
                    "store_id":{"type":"string","pattern":"^db_[0-9a-f]{32}$"},
                    "general_space_id":{"type":"string","pattern":"^sp_[0-9a-f]{32}$"},
                    "methods":{"type":"array","uniqueItems":true,
                               "items":{"enum":Self::ALL.map(Self::name)}},
                    "can_manage_spaces":{"const":false},
                    "limits":object(
                        json!({
                            "max_items":count, "max_bytes":count, "title_max_chars":count,
                            "body_max_bytes":count, "document_body_max_bytes":count, "field_max_bytes":count,
                            "max_note_bytes":{
                                "type":"integer","minimum":1,
                                "description":"Maximum bytes of note_get.data encoded as compact UTF-8 JSON."
                            }
                        }),
                        &["max_items","max_bytes","title_max_chars","body_max_bytes","document_body_max_bytes","field_max_bytes","max_note_bytes"]
                    )
                }),
                &[
                    "api_version",
                    "store_id",
                    "general_space_id",
                    "methods",
                    "can_manage_spaces",
                    "limits",
                ],
            ),
            NoteGet => object(
                json!({
                    "space_id":string, "note_id":note_id_schema(), "revision":revision_schema(),
                    "current_state":{"type":"string","description":"Current lifecycle state, independent of the requested revision."},
                    "category":string, "title":string, "body":string, "fields":{"type":"object"}
                }),
                &[
                    "space_id",
                    "note_id",
                    "revision",
                    "current_state",
                    "category",
                    "title",
                    "body",
                    "fields",
                ],
            ),
            _ => object(
                json!({
                    "items":{"type":"array","minItems":1,"items":object(
                        json!({
                            "key":string, "space_id":string, "note_id":note_id_schema(),
                            "revision":revision_schema(), "deduplicated":{"type":"boolean"}
                        }),
                        &["key","space_id","note_id","revision","deduplicated"]
                    )}
                }),
                &["items"],
            ),
        };
        let success = if self.writes() {
            object(
                json!({"ok":{"const":true},"data":data,"replayed":{"type":"boolean"}}),
                &["ok", "data", "replayed"],
            )
        } else {
            object(json!({"ok":{"const":true},"data":data}), &["ok", "data"])
        };
        let error = object(
            json!({"ok":{"const":false},"error":object(
                json!({
                    "code":string, "retryable":{"type":"boolean"},
                    "details":{"type":"object","properties":{
                        "item_key":string, "current_revision":revision_schema(), "note_id":note_id_schema()
                    }}
                }),
                &["code","retryable","details"]
            )}),
            &["ok", "error"],
        );
        json!({"type":"object","oneOf":[success,error]})
    }
}

/// Construct an extensible output object with explicit required fields.
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required})
}

/// Construct an input object that rejects unknown names.
fn closed(properties: Value, required: &[&str]) -> Value {
    let mut schema = object(properties, required);
    schema["additionalProperties"] = false.into();
    schema
}

/// Note IDs preserve the legacy stable textual form.
fn note_id_schema() -> Value {
    json!({"type":"string","pattern":"^note-[1-9][0-9]{0,17}$"})
}

/// Revisions are positive SQLite integers.
fn revision_schema() -> Value {
    json!({"type":"integer","minimum":1,"maximum":i64::MAX})
}

/// Type of one category field before write-time redaction and storage checks.
fn field_schema(kind: agent_memory_core::notes::FieldKind) -> Value {
    use agent_memory_core::notes::FieldKind;
    match kind {
        FieldKind::Text => json!({"type":"string","minLength":1}),
        FieldKind::Choice(choices) => json!({"enum":choices}),
        FieldKind::NoteRef(_) => note_id_schema(),
        FieldKind::Object => json!({"type":"object"}),
    }
}

/// The add draft sets exact fields for each offered category. Experiments require links
/// that the v1 add contract does not accept.
fn add_note_schema() -> Value {
    use agent_memory_core::notes::{CATEGORIES, experiment};
    let mut schema = closed(
        json!({
            "category":{"type":"string"},
            "title":{"type":"string","minLength":1},
            "body":{"type":"string","minLength":1},
            "external_id":{"type":"string","minLength":1,"maxLength":64},
            "fields":{"type":"object"}
        }),
        &["category", "title", "body"],
    );
    schema["oneOf"] = Value::Array(
        CATEGORIES
            .iter()
            .filter(|category| category.name != experiment::CATEGORY)
            .map(|category| {
                let properties: Map<_, _> = category
                    .fields
                    .iter()
                    .map(|field| (field.name.to_owned(), field_schema(field.kind)))
                    .collect();
                let required: Vec<_> = category
                    .fields
                    .iter()
                    .filter(|field| field.required)
                    .map(|field| field.name)
                    .collect();
                let mut variant = json!({"properties":{
                    "category":{"const":category.name},
                    "fields":closed(Value::Object(properties), &required)
                }});
                if !required.is_empty() {
                    variant["required"] = json!(["fields"]);
                }
                variant
            })
            .collect(),
    );
    schema
}

/// Describe the union of writable fields. Storage narrows it to the target note's category.
fn patch_schema() -> Value {
    use agent_memory_core::notes::CATEGORIES;

    let mut alternatives: Map<String, Value> = Map::new();
    for field in CATEGORIES.iter().flat_map(|category| category.fields) {
        let options = alternatives
            .entry(field.name.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(options) = options.as_array_mut() {
            let schema = field_schema(field.kind);
            if !options.contains(&schema) {
                options.push(schema);
            }
            let clear = json!({"type":"null"});
            if !field.required && !options.contains(&clear) {
                options.push(clear);
            }
        }
    }
    let properties = alternatives
        .into_iter()
        .map(|(key, options)| (key, json!({"anyOf":options})))
        .collect();
    closed(Value::Object(properties), &[])
}

/// Publish the four supported methods and their input and structured result schemas.
pub(crate) fn tools() -> Vec<Tool> {
    Operation::ALL
        .into_iter()
        .map(|operation| {
            let mut tool = Tool::new(
                operation.name(),
                operation.description(),
                Arc::new(operation.input().as_object().cloned().unwrap_or_default()),
            );
            tool.output_schema = operation.output().as_object().cloned().map(Arc::new);
            tool
        })
        .collect()
}

/// Method-specific part of the private `spaces_v1` socket request.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    /// The public v1 operation.
    pub operation: Operation,
    /// The complete, unmodified public argument object.
    pub arguments: Value,
}

impl Call {
    /// Read only the explicit valid workspace name. Storage validates the rest of the arguments.
    pub fn workspace(&self) -> Option<&str> {
        self.arguments
            .get("workspace")
            .and_then(Value::as_str)
            .filter(|workspace| agent_memory_core::reference::valid_repo(workspace))
    }
}

/// Convert the service response to MCP text plus structured content. The text mirrors the
/// structured result for MCP clients that only consume content blocks.
fn tool_result(operation: Operation, data: Value) -> Result<CallToolResult, ErrorData> {
    let content = vec![ContentBlock::text(data.to_string())];
    let mut result = match data.get("ok").and_then(Value::as_bool) {
        Some(true)
            if data.get("data").is_some_and(Value::is_object)
                && (!operation.writes() || data.get("replayed").is_some_and(Value::is_boolean)) =>
        {
            CallToolResult::success(content)
        }
        Some(false)
            if data["error"]["code"].is_string()
                && data["error"]["retryable"].is_boolean()
                && data["error"]["details"].is_object() =>
        {
            CallToolResult::error(content)
        }
        _ => {
            return Err(ErrorData::internal_error(
                "Invalid resident response. The operation outcome is unknown.",
                None,
            ));
        }
    };
    result.structured_content = Some(data);
    Ok(result)
}

/// Produce a safe public failure with the same envelope as core business errors.
pub fn failure(code: &str, retryable: bool) -> Value {
    json!({"ok":false,"error":{"code":code,"retryable":retryable,"details":{}}})
}

/// Place a v1 envelope inside the existing resident response page.
pub fn page(data: Value) -> Page {
    Page {
        text: "Memory v1 result".into(),
        cursor: None,
        data: Some(data),
    }
}

/// Send a size-checked request only to the authenticated v1 resident backend.
/// A size refusal is conclusive before dispatch. Later transport failures preserve uncertainty.
pub(crate) async fn invoke(
    backend: &Backend,
    operation: Operation,
    arguments: Value,
) -> Result<CallToolResult, ErrorData> {
    let call = Call {
        operation,
        arguments,
    };
    let Some(workspace) = call.workspace() else {
        return tool_result(operation, failure("invalid_arguments", false));
    };
    if operation.writes()
        && let Some(items) = call.arguments.get("items")
        && compact_len(items)? > agent_memory_core::notes::batch::MAX_BYTES
    {
        return tool_result(operation, failure("invalid_arguments", false));
    }
    let request = Request {
        version: VERSION,
        selection: Selection {
            workspace: Some(workspace.to_owned()),
            cwd: None,
        },
        cursor: None,
        client: Some(PACKAGE_VERSION.into()),
        method: Method::SpacesV1(call),
    };
    // The resident serializes the same Request and appends a newline.
    if compact_len(&request)? >= MAX_DOCUMENT_FRAME {
        return tool_result(operation, failure("invalid_arguments", false));
    }
    let data = match backend(request).await {
        Ok(page) => page.data.unwrap_or(Value::Null),
        Err(error) => match error.downcast_ref::<ResidentError>() {
            Some(ResidentError::Unauthorized) => failure("forbidden", false),
            Some(ResidentError::Unavailable) => failure("unavailable", true),
            Some(ResidentError::Busy) => failure("busy", true),
            _ => {
                return Err(ErrorData::internal_error(
                    "The resident did not return a v1 result. The operation outcome is unknown.",
                    None,
                ));
            }
        },
    };
    tool_result(operation, data)
}

/// Count the bytes in the same compact UTF-8 JSON sent to the resident.
fn compact_len(value: &impl Serialize) -> Result<usize, ErrorData> {
    serde_json::to_vec(value)
        .map(|wire| wire.len())
        .map_err(|_| ErrorData::internal_error("Could not encode v1 request.", None))
}

/// Decode v1 JSON, rejecting duplicate members and numbers outside the v1 contract
/// before either can affect routing or a write fingerprint.
pub fn unique_json(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice::<UniqueJson>(bytes).map(|item| item.0)
}

/// A JSON value checked for duplicate keys and numeric bounds at every depth.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Validate keys and number tokens while reading every nested value.
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = UniqueJson;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("v1 JSON with unique keys and supported numbers")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                // serde_json also visits out-of-range integer tokens as f64. Their
                // rounded values cannot fall inside the v1 binary64 interval.
                const LIMIT: f64 = 9_007_199_254_740_992.0;
                if value.is_finite() && value.abs() < LIMIT {
                    Ok(UniqueJson(value.into()))
                } else {
                    Err(E::custom("JSON number is outside the v1 range"))
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueJson(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(Value::Array(values)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                    let UniqueJson(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(UniqueJson(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(Unique)
    }
}

/// Check bounded raw frames before rmcp converts tool arguments to a map. Duplicate
/// keys and invalid v1 call params get a correlated refusal when the routing fields
/// are unambiguous. A frame exceeding 1 MiB including LF closes this input without
/// dispatching it or any following frames.
pub(crate) async fn check_stdio(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut frame = Vec::new();
    loop {
        frame.clear();
        (&mut reader)
            .take(MAX_STDIO_FRAME as u64)
            .read_until(b'\n', &mut frame)
            .await?;
        if frame.last() != Some(&b'\n') {
            return Ok(());
        }
        match unique_json(&frame) {
            // rmcp accepts lines up to 16 MiB. Keep the validated raw frame and its
            // ID intact. The resident exchange serializes the arguments compactly.
            Ok(value) if !invalid_v1_call(&value) => output.write_all(&frame).await?,
            _ => output.write_all(&invalid_stdio_call(&frame)).await?,
        }
    }
}

/// Check the raw envelope and params of an addressed v1 tool before rmcp drops
/// unknown keys or rejects incorrectly typed arguments. Protocol metadata stays opaque.
fn invalid_v1_call(frame: &Value) -> bool {
    if frame.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    let Some(params) = frame.get("params").and_then(Value::as_object) else {
        return false;
    };
    params
        .get("name")
        .and_then(Value::as_str)
        .and_then(Operation::from_name)
        .is_some()
        && (frame.as_object().is_some_and(|envelope| {
            envelope
                .keys()
                .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        }) || params.iter().any(|(field, value)| match field.as_str() {
            "name" => false,
            "arguments" | "_meta" => !value.is_object(),
            _ => true,
        }))
}

/// Retain only unambiguous routing fields from a rejected frame. This emits no original
/// arguments and always forces v1 validation to fail.
fn invalid_stdio_call(frame: &[u8]) -> Vec<u8> {
    #[derive(Deserialize)]
    struct ToolFrame {
        jsonrpc: String,
        method: String,
        id: RequestId,
        params: ToolName,
    }
    #[derive(Deserialize)]
    struct ToolName {
        name: String,
    }

    let response = match serde_json::from_slice::<ToolFrame>(frame) {
        Ok(call)
            if call.jsonrpc == "2.0"
                && call.method == "tools/call"
                && Operation::from_name(&call.params.name).is_some() =>
        {
            json!({"jsonrpc":"2.0","id":call.id,"method":"tools/call",
                   "params":{"name":call.params.name,"arguments":{}}})
        }
        _ => json!({}),
    };
    let mut wire = response.to_string().into_bytes();
    wire.push(b'\n');
    wire
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Pin the step-one catalog and the success/error result discriminants.
    #[test]
    fn spaces_v1_schemas() -> Result<()> {
        let tools = tools();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "memory_v1_capabilities",
                "memory_v1_note_get",
                "memory_v1_note_add_batch",
                "memory_v1_note_update_batch"
            ]
        );
        for tool in &tools {
            let input = &tool.input_schema;
            assert_eq!(input["additionalProperties"], false);
            let output = tool
                .output_schema
                .as_ref()
                .context("missing output schema")?;
            assert_eq!(output["oneOf"][0]["properties"]["ok"]["const"], true);
            let error = &output["oneOf"][1]["properties"];
            assert_eq!(error["ok"]["const"], false);
            assert_eq!(
                error["error"]["required"],
                json!(["code", "retryable", "details"])
            );
        }
        let limits = &Operation::Capabilities.output()["oneOf"][0]["properties"]["data"]["properties"]
            ["limits"];
        assert!(
            limits["required"]
                .as_array()
                .context("missing limit requirements")?
                .contains(&json!("max_note_bytes"))
        );
        assert_eq!(limits["properties"]["max_note_bytes"]["type"], "integer");
        assert!(
            tools[1].input_schema["required"]
                .as_array()
                .context("missing note_get requirements")?
                .contains(&json!("store_id"))
        );
        let get_data = &Operation::NoteGet.output()["oneOf"][0]["properties"]["data"];
        assert!(
            get_data["required"]
                .as_array()
                .context("missing note data requirements")?
                .contains(&json!("current_state"))
        );
        assert_eq!(get_data["properties"]["current_state"]["type"], "string");
        let add = &tools[2].input_schema["properties"]["items"]["items"];
        assert_eq!(add["properties"]["note"]["additionalProperties"], false);
        assert_eq!(add["properties"]["on_duplicate"]["default"], "reject");
        let alternatives = add["properties"]["note"]["oneOf"]
            .as_array()
            .context("missing add categories")?;
        assert!(
            alternatives
                .iter()
                .any(|category| category["properties"]["category"]["const"] == "document")
        );
        assert!(
            !alternatives
                .iter()
                .any(|category| category["properties"]["category"]["const"] == "experiment")
        );
        let update = &tools[3].input_schema["properties"]["items"]["items"];
        assert_eq!(
            update["required"],
            json!(["key", "note_id", "expect_revision"])
        );
        assert!(update["properties"].get("note").is_none());
        assert!(update["properties"]["fields"]["properties"]["parameters"].is_object());
        Ok(())
    }

    /// The raw ceiling includes LF. A line one byte over closes the input without
    /// forwarding or continuing to the next otherwise valid frame.
    #[tokio::test]
    async fn spaces_v1_stdio_frame_limit() -> Result<()> {
        let wire = br#"{"jsonrpc":"2.0","id":"boundary","method":"tools/list"}"#;
        let mut exact = wire.to_vec();
        exact.resize(MAX_STDIO_FRAME - 1, b' ');
        exact.push(b'\n');
        let mut output = Vec::new();
        check_stdio(exact.as_slice(), &mut output).await?;
        assert_eq!(output, exact);

        let mut oversized = exact.clone();
        oversized.insert(MAX_STDIO_FRAME - 1, b' ');
        oversized.extend_from_slice(&exact);
        output.clear();
        check_stdio(oversized.as_slice(), &mut output).await?;
        assert!(output.is_empty());
        Ok(())
    }

    /// The locked serde_json parser rounds integers above u64 when used without the
    /// v1 visitor. The visitor rejects oversize integers and large binary64 values.
    #[test]
    fn spaces_v1_numeric_bounds() -> Result<()> {
        let first = "18446744073709551616";
        let second = "18446744073709551617";
        let ordinary = |raw| serde_json::from_str::<Value>(raw);
        assert_eq!(ordinary(first)?, ordinary(second)?);
        for raw in [
            first,
            second,
            "-9223372036854775809",
            "9007199254740992.0",
            "1e16",
        ] {
            assert!(unique_json(raw.as_bytes()).is_err(), "{raw}");
        }
        for raw in [
            "-9223372036854775808",
            "18446744073709551615",
            "123",
            "3.25",
            "2e3",
        ] {
            assert_eq!(unique_json(raw.as_bytes())?, ordinary(raw)?, "{raw}");
        }
        Ok(())
    }

    /// The stdio guard catches duplicates including escaped equivalents, preserves unrelated
    /// valid frames, and forwards only a correlated validation error for a bad tool call.
    #[tokio::test]
    async fn spaces_v1_duplicate_keys() -> Result<()> {
        let original = br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_v1_note_update_batch","arguments":{"workspace":"demo","items":[{"fields":{"status":"open","\u0073tatus":"done"}}]}}}
{"jsonrpc":"2.0","id":10,"method":"tools/list"}
"#;
        assert!(unique_json(br#"{"a":[{"x":1,"x":2}]}"#).is_err());
        let mut output = Vec::new();
        check_stdio(original.as_slice(), &mut output).await?;
        let mut frames = output.split(|byte| *byte == b'\n');
        let refused = unique_json(frames.next().context("invalid call response")?)?;
        assert_eq!(
            refused,
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{
                "name":"memory_v1_note_update_batch","arguments":{}
            }})
        );
        let list = unique_json(frames.next().context("list frame")?)?;
        assert_eq!(list, json!({"jsonrpc":"2.0","id":10,"method":"tools/list"}));
        Ok(())
    }

    /// A v1 operation sends exactly one private dispatch and preserves failure semantics
    /// when a resident refuses it or closes without returning an envelope.
    #[tokio::test]
    async fn spaces_v1_refusal_and_no_fallback() -> Result<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let backend: Backend = Arc::new({
            let count = Arc::clone(&count);
            move |request| {
                assert_eq!(request.selection.workspace.as_deref(), Some("demo"));
                assert!(request.selection.cwd.is_none());
                let Method::SpacesV1(call) = request.method else {
                    panic!("legacy fallback");
                };
                assert_eq!(call.operation, NoteAddBatch);
                let nth = count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if nth == 0 {
                        Ok(page(failure("store_mismatch", false)))
                    } else {
                        anyhow::bail!("invalid socket frame");
                    }
                })
            }
        });
        let result = invoke(&backend, NoteAddBatch, json!({})).await?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(failure("invalid_arguments", false))
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);

        let args = json!({"workspace":"demo"});
        let result = invoke(&backend, NoteAddBatch, args.clone()).await?;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(failure("store_mismatch", false))
        );
        assert!(invoke(&backend, NoteAddBatch, args).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
