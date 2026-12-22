//! Structured integration catalog and its private resident request.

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

mod archive;
mod checkpoints;

/// Raw v1 stdio frame ceiling in bytes, including the line feed.
const MAX_STDIO_FRAME: usize = 1024 * 1024;

/// Public methods carried by the private socket method `spaces_v1`.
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
    /// Create a space or resolve an existing client key.
    #[serde(rename = "memory_v1_space_create")]
    SpaceCreate,
    /// List matching spaces in creation order.
    #[serde(rename = "memory_v1_space_list")]
    SpaceList,
    /// Close a work space by expected revision.
    #[serde(rename = "memory_v1_space_close")]
    SpaceClose,
    /// List notes by explicitly selected space.
    #[serde(rename = "memory_v1_note_list")]
    NoteList,
    /// Search selected spaces in the notes store.
    #[serde(rename = "memory_v1_search")]
    Search,
    /// Read bounded sections of notes from the selected spaces.
    #[serde(rename = "memory_v1_brief")]
    Brief,
    /// Publish explicit content from a pinned source to a different open durable space.
    #[serde(rename = "memory_v1_note_publish")]
    NotePublish,
    /// Withdraw a live note by expected revision while preserving history.
    #[serde(rename = "memory_v1_note_withdraw")]
    NoteWithdraw,
    /// Restore the authorized task checkpoint and reconcile current evidence.
    #[serde(rename = "memory_v1_checkpoint_get")]
    CheckpointGet,
    /// Atomically save a task checkpoint with an immutable retry receipt.
    #[serde(rename = "memory_v1_checkpoint_save")]
    CheckpointSave,
    /// Enumerate sessions under an explicit archive listing grant.
    #[serde(rename = "memory_v1_sessions")]
    Sessions,
    /// Read recorded events in one explicitly selected session.
    #[serde(rename = "memory_v1_transcript")]
    Transcript,
    /// Filter one session by a literal substring.
    #[serde(rename = "memory_v1_recall")]
    Recall,
    /// Read recorded context for resuming one explicitly selected session.
    #[serde(rename = "memory_v1_restore")]
    Restore,
}

use Operation::*;

impl Operation {
    /// Tools in the default notes capability scope, in catalog order.
    pub const NOTES: [Self; 12] = [
        Capabilities,
        NoteGet,
        NoteAddBatch,
        NoteUpdateBatch,
        SpaceCreate,
        SpaceList,
        SpaceClose,
        NoteList,
        Search,
        Brief,
        NotePublish,
        NoteWithdraw,
    ];

    /// Tools in the checkpoint capability scope.
    pub const CHECKPOINTS: [Self; 2] = [CheckpointGet, CheckpointSave];

    /// Tools in the explicitly configured archive capability scope.
    pub const ARCHIVE: [Self; 4] = [Sessions, Transcript, Recall, Restore];

    /// Schemas listed by the v1 profile. Scope-specific capabilities report availability.
    pub fn catalog() -> impl Iterator<Item = Self> {
        Self::NOTES
            .into_iter()
            .chain(Self::CHECKPOINTS)
            .chain(Self::ARCHIVE)
    }

    /// The public name, also used by the storage contract.
    pub const fn name(self) -> &'static str {
        match self {
            Capabilities => "memory_v1_capabilities",
            NoteGet => "memory_v1_note_get",
            NoteAddBatch => "memory_v1_note_add_batch",
            NoteUpdateBatch => "memory_v1_note_update_batch",
            SpaceCreate => "memory_v1_space_create",
            SpaceList => "memory_v1_space_list",
            SpaceClose => "memory_v1_space_close",
            NoteList => "memory_v1_note_list",
            Search => "memory_v1_search",
            Brief => "memory_v1_brief",
            NotePublish => "memory_v1_note_publish",
            NoteWithdraw => "memory_v1_note_withdraw",
            CheckpointGet => "memory_v1_checkpoint_get",
            CheckpointSave => "memory_v1_checkpoint_save",
            Sessions => "memory_v1_sessions",
            Transcript => "memory_v1_transcript",
            Recall => "memory_v1_recall",
            Restore => "memory_v1_restore",
        }
    }

    /// Whether a successful result carries a mutation receipt.
    pub const fn writes(self) -> bool {
        matches!(
            self,
            NoteAddBatch
                | NoteUpdateBatch
                | SpaceCreate
                | SpaceClose
                | NotePublish
                | NoteWithdraw
                | CheckpointSave
        )
    }

    /// Whether this operation requires resident-owner space management permission.
    pub const fn manages_spaces(self) -> bool {
        matches!(self, SpaceCreate | SpaceClose)
    }

    /// Whether this method belongs only to the archive scope.
    pub const fn is_archive(self) -> bool {
        matches!(self, Sessions | Transcript | Recall | Restore)
    }

    /// Find a v1 operation by its public name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::catalog().find(|operation| operation.name() == name)
    }

    /// State what the tool returns and the selection it applies.
    fn description(self) -> &'static str {
        match self {
            Capabilities => {
                "Discover the selected workspace's notes methods by default, or select checkpoint or archive capabilities explicitly."
            }
            NoteGet => {
                "Read a note by ID in one store generation and space, optionally at an exact revision. Includes its current lifecycle state. Select additional spaces to see their direct provenance."
            }
            NoteAddBatch => {
                "Atomically add notes to one explicit space. Retry with the original operation key and arguments."
            }
            NoteUpdateBatch => {
                "Atomically update notes in one explicit space using expected revisions. Omitted fields are preserved. An unchanged note can return the same revision."
            }
            SpaceCreate => {
                "Create a durable or work space as the resident owner. Resolve a lost space ID by client key."
            }
            SpaceList => {
                "List spaces in creation order. Continue with the same filters and the returned cursor."
            }
            SpaceClose => {
                "Close a work space as the resident owner once it has no unfinished tasks."
            }
            NoteList => {
                "List notes in explicit spaces. Continue one section with its space ID, cursor and original selection and filters."
            }
            Search => {
                "Search notes lexically in explicit spaces. Each section reports its mode and freshness."
            }
            Brief => {
                "Read a brief from explicit spaces under a shared byte budget. Each section has its own continuation."
            }
            NotePublish => {
                "Publish explicit content from a pinned source revision to a different open durable space. Only the resident owner can request verified publication."
            }
            NoteWithdraw => {
                "Withdraw a live note from recommendations using its expected revision. History is preserved."
            }
            CheckpointGet => {
                "Restore one authorized task checkpoint without changes and reconcile its current evidence. Discover the checkpoints scope first."
            }
            CheckpointSave => {
                "Save the full draft of an authorized task using the expected revision. Only the checkpoint owner can create a task. Retry with the original operation key and arguments."
            }
            Sessions => "List accessible archive sessions with an explicit listing grant.",
            Transcript => "Read a page of recorded events from one exact authorized session.",
            Recall => {
                "Read matching recorded events from one authorized session using a literal case-sensitive substring."
            }
            Restore => "Read recorded context for resuming one exact authorized session.",
        }
    }

    /// Describe the strict input object, including store and section selection.
    fn input(self) -> Value {
        let nonempty = json!({"type":"string","minLength":1});
        let key = json!({"type":"string","pattern":"^[A-Za-z0-9._:-]{1,64}$"});
        let idempotency_key = json!({
            "type":"string",
            "pattern":"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-4[0-9A-Fa-f]{3}-[89ABab][0-9A-Fa-f]{3}-[0-9A-Fa-f]{12}$"
        });
        let (mut properties, mut required) = match self {
            Capabilities => (checkpoints::capability_input(), vec![]),
            NoteGet => (
                json!({"space_id":nonempty, "note_id":note_id_schema(), "revision":revision_schema(),
                       "include_closed":include_closed_schema(),
                       "source_spaces":{"type":"array","minItems":1,"maxItems":7,"uniqueItems":true,
                                        "items":nonempty,
                                        "description":"Additional provenance spaces, excluding the primary space."}}),
                vec!["space_id", "note_id"],
            ),
            NoteAddBatch | NoteUpdateBatch => {
                let item = if self == NoteAddBatch {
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
                            "key":key, "note_id":note_id_schema(), "expect_revision":revision_schema(),
                            "title":nonempty, "body":nonempty, "fields":patch_schema()
                        }),
                        &["key", "note_id", "expect_revision"],
                    );
                    item["anyOf"] = json!([
                        {"required":["title"]}, {"required":["body"]}, {"required":["fields"]}
                    ]);
                    item
                };
                (
                    json!({
                        "space_id":nonempty, "idempotency_key":idempotency_key,
                        "items":{"type":"array","minItems":1,"maxItems":20,"items":item,
                                 "description":"Unique item keys. At most 196608 bytes for the items array encoded as compact UTF-8 JSON."}
                    }),
                    vec!["space_id", "idempotency_key", "items"],
                )
            }
            SpaceCreate => {
                let mut create_key = key;
                create_key["not"] = json!({"const":"general"});
                (
                    json!({
                        "client_key":create_key, "kind":{"enum":["durable","work"]},
                        "name":{"type":"string","minLength":1,"maxLength":120,"pattern":r"\S",
                                "not":{"pattern":r"[\x00-\x1f\x7f-\x9f]"}},
                        "idempotency_key":idempotency_key
                    }),
                    vec!["client_key", "kind", "name", "idempotency_key"],
                )
            }
            SpaceList => (
                json!({
                    "client_key":key,"kind":{"enum":["durable","work"]},
                    "state":{"enum":["open","closed"]},
                    "limit":{"type":"integer","minimum":1,"maximum":100,"default":20},
                    "cursor":cursor_schema()
                }),
                vec![],
            ),
            SpaceClose => (
                json!({
                    "space_id":nonempty,"expect_revision":revision_schema(),
                    "idempotency_key":idempotency_key
                }),
                vec!["space_id", "expect_revision", "idempotency_key"],
            ),
            NotePublish => (
                json!({
                    "source":closed(
                        json!({"space_id":nonempty,"note_id":note_id_schema(),"expect_revision":revision_schema()}),
                        &["space_id","note_id","expect_revision"],
                    ),
                    "target_space_id":nonempty,
                    "content":add_note_schema(),
                    "include_closed":{"type":"boolean","default":false,
                                      "description":"Allow a closed source. The target must be open."},
                    "verified":{"type":"boolean","default":false,"description":"Requires the verified resident owner."},
                    "on_duplicate":{"enum":["reject","create","return_existing"],"default":"reject"},
                    "target_note_id":note_id_schema(),
                    "expect_target_revision":revision_schema(),
                    "idempotency_key":idempotency_key
                }),
                vec!["source", "target_space_id", "content", "idempotency_key"],
            ),
            NoteWithdraw => (
                json!({
                    "space_id":nonempty,"note_id":note_id_schema(),"expect_revision":revision_schema(),
                    "idempotency_key":idempotency_key
                }),
                vec!["space_id", "note_id", "expect_revision", "idempotency_key"],
            ),
            NoteList | Search | Brief => self.section_input(),
            CheckpointGet | CheckpointSave => checkpoints::input(self, idempotency_key),
            Sessions | Transcript | Recall | Restore => archive::input(self),
        };
        properties["workspace"] = json!({
            "type":"string","pattern":"^[A-Za-z0-9._-]+$","not":{"enum":[".",".."]}
        });
        required.insert(0, "workspace");
        if self != Capabilities && !self.is_archive() {
            if !matches!(self, CheckpointGet | CheckpointSave) {
                properties["store_id"] = nonempty;
            }
            required.insert(1, "store_id");
        }
        let mut schema = closed(properties, &required);
        if self == Capabilities {
            schema["if"] = json!({
                "required":["scope"],"properties":{"scope":{"const":"checkpoints"}}
            });
            schema["then"] = json!({"required":["store_id"]});
            schema["else"] = json!({"not":{"required":["store_id"]}});
        }
        if matches!(self, NoteList | Search | Brief) {
            schema["dependentRequired"] = json!({"cursor":["space_id"],"space_id":["cursor"]});
        }
        if self == NotePublish {
            schema["if"] = json!({
                "required":["on_duplicate"], "properties":{"on_duplicate":{"const":"return_existing"}}
            });
            schema["then"] = json!({"required":["target_note_id","expect_target_revision"]});
            schema["else"] = json!({
                "not":{"anyOf":[{"required":["target_note_id"]},{"required":["expect_target_revision"]}]}
            });
        }
        schema
    }

    /// The ordered selection and a continuation pair shared by the three section reads.
    fn section_input(self) -> (Value, Vec<&'static str>) {
        let mut properties = json!({
            "spaces":{"type":"array","minItems":1,"maxItems":8,"uniqueItems":true,
                      "items":{"type":"string","minLength":1}},
            "include_closed":include_closed_schema(),
            "limit_per_space":{"type":"integer","minimum":1,"maximum":50,"default":10},
            "cursor":cursor_schema(),
            "space_id":{"type":"string","minLength":1,"description":"Selected space to continue."}
        });
        let mut required = vec!["spaces"];
        match self {
            NoteList => {
                let categories: Vec<_> = agent_memory_core::notes::CATEGORIES
                    .iter()
                    .map(|category| category.name)
                    .collect();
                properties["category"] = json!({"enum":categories});
                properties["status"] = json!({"type":"string","minLength":1,"maxLength":64});
                properties["label"] = properties["status"].clone();
            }
            Search => {
                properties["query"] =
                    json!({"type":"string","minLength":1,"maxLength":1024,"pattern":r"\S"});
                properties["mode"] = json!({"const":"lexical","default":"lexical"});
                required.push("query");
            }
            Brief => {
                properties["budget_bytes"] = json!({
                    "type":"integer","minimum":1024,"maximum":131072,"default":32768,
                    "description":"Total compact UTF-8 budget for the items, with at least 1024 bytes per selected space."
                });
            }
            _ => unreachable!("section arguments are only defined for section operations"),
        }
        (properties, required)
    }

    /// The response union discriminated by `ok`. Responses may gain optional fields.
    fn output(self) -> Value {
        let string = json!({"type":"string"});
        let count = json!({"type":"integer","minimum":0});
        let data = match self {
            Capabilities => json!({"oneOf":[object(
                json!({
                    "api_version":{"const":1},
                    "scope":{"const":"notes"},
                    "store_id":{"type":"string","pattern":"^db_[0-9a-f]{32}$"},
                    "general_space_id":{"type":"string","pattern":"^sp_[0-9a-f]{32}$"},
                    "methods":{"type":"array","uniqueItems":true,
                               "items":{"enum":Self::NOTES.map(Self::name)}},
                    "can_manage_spaces":{"type":"boolean"},
                    "open_spaces_remaining":{"type":"integer","minimum":0,"maximum":1024},
                    "limits":object(
                        json!({
                            "max_items":count, "max_bytes":count, "title_max_chars":count,
                            "body_max_bytes":count, "document_body_max_bytes":count, "field_max_bytes":count,
                            "max_open_spaces":{"type":"integer","const":1024},
                            "max_note_bytes":{
                                "type":"integer","minimum":1,
                                "description":"Maximum bytes of note_get.data encoded as compact UTF-8 JSON."
                            }
                        }),
                        &["max_items","max_bytes","title_max_chars","body_max_bytes","document_body_max_bytes","field_max_bytes","max_note_bytes","max_open_spaces"]
                    )
                }),
                &[
                    "api_version",
                    "store_id",
                    "general_space_id",
                    "methods",
                    "can_manage_spaces",
                    "open_spaces_remaining",
                    "limits",
                ],
            ), checkpoints::capabilities(), archive::capabilities()]}),
            NoteGet => object(
                json!({
                    "space_id":string, "note_id":note_id_schema(), "revision":revision_schema(),
                    "current_state":{"type":"string","description":"Current lifecycle state, independent of the requested revision."},
                    "category":string, "title":string, "body":string, "fields":{"type":"object"},
                    "published_from":{"type":"array","maxItems":32,"items":provenance_schema()}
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
                    "published_from",
                ],
            ),
            SpaceCreate | SpaceClose => space_schema(),
            SpaceList => object(
                json!({
                    "items":{"type":"array","items":space_schema()},
                    "next_cursor":{"type":["string","null"]},
                    "truncated":{"type":"boolean"}
                }),
                &["items", "next_cursor", "truncated"],
            ),
            NoteList | Search | Brief => object(
                json!({
                    "sections":{"type":"array","minItems":1,"maxItems":8,
                                "items":section_schema(self == Search)}
                }),
                &["sections"],
            ),
            NoteAddBatch | NoteUpdateBatch => object(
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
            NotePublish => object(
                json!({
                    "space_id":string, "note_id":note_id_schema(), "revision":revision_schema(),
                    "deduplicated":{"type":"boolean"},
                    "published_from":{"type":"array","minItems":1,"maxItems":1,"items":source_revision_schema()}
                }),
                &[
                    "space_id",
                    "note_id",
                    "revision",
                    "deduplicated",
                    "published_from",
                ],
            ),
            NoteWithdraw => object(
                json!({
                    "space_id":string, "note_id":note_id_schema(), "revision":revision_schema(),
                    "current_state":{"const":"withdrawn"}
                }),
                &["space_id", "note_id", "revision", "current_state"],
            ),
            CheckpointGet | CheckpointSave => checkpoints::data(self),
            Sessions | Transcript | Recall | Restore => archive::data(self),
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
                        "item_key":string, "current_revision":revision_schema(), "note_id":note_id_schema(),
                        "count":count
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

/// Closed spaces are selected only by explicit opt-in.
fn include_closed_schema() -> Value {
    json!({"type":"boolean","default":false})
}

/// Opaque short-lived continuation token supplied by the resident.
fn cursor_schema() -> Value {
    json!({"type":"string","minLength":1,"maxLength":2048,"pattern":r"^[\x00-\x7f]+$"})
}

/// The catalog and mutation receipts carry the same space representation.
fn space_schema() -> Value {
    object(
        json!({
            "space_id":{"type":"string"}, "client_key":{"type":"string"}, "name":{"type":"string"},
            "kind":{"enum":["durable","work"]}, "state":{"enum":["open","closed"]},
            "revision":revision_schema()
        }),
        &[
            "space_id",
            "client_key",
            "name",
            "kind",
            "state",
            "revision",
        ],
    )
}

/// Each section carries independent pagination, and search adds its mode and freshness.
fn section_schema(search: bool) -> Value {
    let mut properties = json!({
        "space_id":{"type":"string"},
        "items":{"type":"array","items":object(
            json!({
                "space_id":{"type":"string"}, "note_id":note_id_schema(), "revision":revision_schema(),
                "current_state":{"type":"string"}, "category":{"type":"string"}, "title":{"type":"string"},
                "fields":{"type":"object"}, "excerpt":{"type":"string"}, "truncated":{"type":"boolean"},
                "published_from":{"type":"array","maxItems":2,"items":provenance_schema()},
                "published_from_truncated":{"type":"boolean"}
            }),
            &["space_id","note_id","revision","current_state","category","title","fields","excerpt","truncated",
              "published_from","published_from_truncated"],
        )},
        "next_cursor":{"type":["string","null"]},
        "truncated":{"type":"boolean"}
    });
    let mut required = vec!["space_id", "items", "next_cursor", "truncated"];
    if search {
        properties["mode"] = json!({"const":"lexical"});
        properties["lag"] = json!({"const":"current"});
        required.extend(["mode", "lag"]);
    }
    object(properties, &required)
}

/// Immediate source named by a publication receipt.
fn source_revision_schema() -> Value {
    object(
        json!({"space_id":{"type":"string"},"note_id":note_id_schema(),"revision":revision_schema()}),
        &["space_id", "note_id", "revision"],
    )
}

/// Read provenance provides pinned visible source IDs or an opaque outside-selection marker.
fn provenance_schema() -> Value {
    let mut visible = source_revision_schema();
    visible["properties"]["target_revision"] = revision_schema();
    visible["properties"]["target_revision"]["description"] =
        "Target revision that attached the source. A different returned revision inherits the edge.".into();
    visible["properties"]["needs_recheck"] = json!({"type":"boolean"});
    visible["required"] = json!([
        "space_id",
        "note_id",
        "revision",
        "target_revision",
        "needs_recheck"
    ]);
    json!({"oneOf":[visible,
        closed(json!({"outside_selection":{"const":true}}), &["outside_selection"])
    ]})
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

/// Publish the supported methods and their input and structured result schemas.
pub(crate) fn tools() -> Vec<Tool> {
    Operation::catalog()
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

    /// Checkpoint operations and their explicit discovery use separate authority.
    pub fn is_checkpoint(&self) -> bool {
        matches!(self.operation, CheckpointGet | CheckpointSave)
            || self.operation == Capabilities
                && self.arguments.get("scope").and_then(Value::as_str) == Some("checkpoints")
    }

    /// Validate checkpoint wire shape before routing to the checkpoint store.
    pub fn valid_checkpoint_arguments(&self) -> bool {
        self.is_checkpoint() && checkpoints::valid_arguments(self)
    }

    /// Archive methods and explicit archive discovery use the dedicated archive client.
    pub fn is_archive(&self) -> bool {
        archive_scope(self.operation, &self.arguments)
    }
}

/// Determine which capability scope owns the call before validating arguments.
fn archive_scope(operation: Operation, arguments: &Value) -> bool {
    operation.is_archive() || operation == Capabilities && arguments["scope"] == "archive"
}

/// Validate the strict arguments accepted by both the stdio bridge and archive service.
pub fn valid_archive_arguments(method: &str, args: &Value) -> bool {
    Operation::from_name(method).is_some_and(|operation| {
        archive_scope(operation, args) && archive::valid_arguments(operation, args)
    })
}

/// Accept a typed archive response to the given call, without accepting legacy results.
pub fn valid_archive_response(method: &str, args: &Value, envelope: &Value) -> bool {
    Operation::from_name(method).is_some_and(|operation| {
        archive_scope(operation, args)
            && (envelope["ok"] == false || archive::valid_arguments(operation, args))
            && archive::valid_response(operation, args, envelope)
    })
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

/// Send a size-checked request to its authenticated v1 backend. An uncertain
/// archive read is reported as unavailable. Mutations retain transport uncertainty.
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
    if call.is_checkpoint() && !call.valid_checkpoint_arguments() {
        return tool_result(operation, failure("invalid_arguments", false));
    }
    let archive_arguments = if call.is_archive() {
        if !valid_archive_arguments(operation.name(), &call.arguments) {
            return tool_result(operation, failure("invalid_arguments", false));
        }
        Some(call.arguments.clone())
    } else {
        None
    };
    if matches!(operation, NoteAddBatch | NoteUpdateBatch)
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
    let response = backend(request).await;
    if let Some(args) = archive_arguments {
        let data = response
            .ok()
            .and_then(|page| page.data)
            .filter(|data| valid_archive_response(operation.name(), &args, data))
            .unwrap_or_else(|| failure("result_unavailable", false));
        return tool_result(operation, data);
    }
    let data = match response {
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

    /// Pin the catalog, store requirements and success/error result discriminants.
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
                "memory_v1_note_update_batch",
                "memory_v1_space_create",
                "memory_v1_space_list",
                "memory_v1_space_close",
                "memory_v1_note_list",
                "memory_v1_search",
                "memory_v1_brief",
                "memory_v1_note_publish",
                "memory_v1_note_withdraw",
                "memory_v1_checkpoint_get",
                "memory_v1_checkpoint_save",
                "memory_v1_sessions",
                "memory_v1_transcript",
                "memory_v1_recall",
                "memory_v1_restore"
            ]
        );
        for (tool, operation) in tools.iter().zip(Operation::catalog()) {
            let input = &tool.input_schema;
            assert_eq!(input["additionalProperties"], false);
            let required = input["required"]
                .as_array()
                .context("missing input requirements")?;
            assert!(required.contains(&json!("workspace")));
            assert_eq!(
                required.contains(&json!("store_id")),
                operation != Capabilities && !operation.is_archive()
            );
            assert!(crate::Profile::ApiV1.offers(&tool.name));
            assert!(!crate::Profile::Default.offers(&tool.name));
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
        let caps_data = &Capabilities.output()["oneOf"][0]["properties"]["data"]["oneOf"][0];
        let limits = &caps_data["properties"]["limits"];
        assert!(
            limits["required"]
                .as_array()
                .context("missing limit requirements")?
                .contains(&json!("max_note_bytes"))
        );
        assert_eq!(limits["properties"]["max_note_bytes"]["type"], "integer");
        assert_eq!(
            limits["properties"]["max_open_spaces"],
            json!({"type":"integer","const":1024})
        );
        assert_eq!(
            caps_data["properties"]["can_manage_spaces"]["type"],
            "boolean"
        );
        assert!(
            caps_data["required"]
                .as_array()
                .context("missing capability requirements")?
                .contains(&json!("open_spaces_remaining"))
        );
        assert_eq!(
            Operation::NoteGet.input()["properties"]["include_closed"]["default"],
            false
        );
        assert_eq!(
            Operation::SpaceList.input()["properties"]["limit"]["maximum"],
            100
        );
        for operation in [NoteList, Search, Brief] {
            let input = operation.input();
            assert_eq!(input["properties"]["spaces"]["uniqueItems"], true);
            assert_eq!(input["properties"]["spaces"]["maxItems"], 8);
            assert_eq!(input["dependentRequired"]["cursor"], json!(["space_id"]));
            assert_eq!(input["dependentRequired"]["space_id"], json!(["cursor"]));
            let out = operation.output();
            let section = &out["oneOf"][0]["properties"]["data"]["properties"]["sections"]["items"];
            assert_eq!(
                section["properties"].get("mode").is_some(),
                operation == Search
            );
            assert_eq!(
                section["properties"]["next_cursor"]["type"],
                json!(["string", "null"])
            );
        }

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

    /// Schema discovery lists checkpoint tools separately and gives get and save
    /// distinct results without exposing legacy lifecycle records.
    #[test]
    fn spaces_v1_checkpoint_schemas() {
        assert_eq!(
            Capabilities.input()["then"]["required"],
            json!(["store_id"])
        );
        let output = Capabilities.output();
        let scopes = &output["oneOf"][0]["properties"]["data"]["oneOf"];
        assert_eq!(
            scopes[0]["properties"]["methods"]["items"]["enum"],
            json!(Operation::NOTES.map(Operation::name))
        );
        assert_eq!(
            scopes[1]["properties"]["methods"]["items"]["enum"],
            json!(Operation::CHECKPOINTS.map(Operation::name))
        );
        assert_eq!(
            scopes[1]["properties"]["can_manage_checkpoints"]["type"],
            "boolean"
        );

        assert_eq!(
            CheckpointGet.input()["required"],
            json!(["workspace", "store_id", "checkpoint_store_id", "task"])
        );
        let get = CheckpointGet.output();
        let data = &get["oneOf"][0]["properties"]["data"];
        assert_eq!(
            data["required"],
            json!(["task", "revision", "saved", "current"])
        );
        assert!(
            data["properties"]["saved"]["properties"]
                .get("last_capture")
                .is_none()
        );
        assert_eq!(
            data["properties"]["current"]["required"],
            json!(["checked_at_ms", "runs", "experiments", "links"])
        );
        assert_eq!(
            CheckpointSave.input()["required"],
            json!([
                "workspace",
                "store_id",
                "checkpoint_store_id",
                "task",
                "expect_revision",
                "idempotency_key",
                "draft"
            ])
        );
        let save = CheckpointSave.input();
        let draft = &save["properties"]["draft"];
        let experiment_id = json!({"type":"string","pattern":"^note-[1-9][0-9]{0,17}$"});
        assert_eq!(draft["properties"]["experiments"]["items"], experiment_id);
        assert_eq!(
            data["properties"]["saved"]["properties"]["experiments"]["items"],
            experiment_id
        );
        assert_eq!(
            data["properties"]["current"]["properties"]["experiments"]["items"]["properties"]["id"],
            experiment_id
        );
        assert_eq!(draft["additionalProperties"], false);
        assert_eq!(draft["properties"]["runs"]["default"], json!([]));
        assert_eq!(
            draft["properties"]["runs"]["items"]["properties"]["review_required"]["default"],
            false
        );
        let save = CheckpointSave.output();
        assert_eq!(
            save["oneOf"][0]["required"],
            json!(["ok", "data", "replayed"])
        );
        assert_eq!(
            save["oneOf"][0]["properties"]["data"]["required"],
            json!(["task", "revision"])
        );
    }

    /// Archive tools require no notes generation and advertise only their scope's methods.
    #[test]
    fn spaces_v1_archive_schemas() {
        let scopes = &Capabilities.output()["oneOf"][0]["properties"]["data"]["oneOf"];
        assert_eq!(scopes[2]["properties"]["scope"]["const"], "archive");
        assert_eq!(
            scopes[2]["properties"]["methods"]["items"]["enum"],
            json!(Operation::ARCHIVE.map(Operation::name))
        );
        assert_eq!(
            scopes[2]["properties"]["limits"]["properties"]["max_page_bytes"]["const"],
            98_304
        );
        assert_eq!(Sessions.input()["required"], json!(["workspace"]));
        assert_eq!(
            Recall.input()["required"],
            json!(["workspace", "session", "query"])
        );
        assert_eq!(Recall.input()["properties"]["cursor"]["maxLength"], 256);
        let result = Transcript.output();
        let data = &result["oneOf"][0]["properties"]["data"];
        assert_eq!(
            data["required"],
            json!(["items", "next_cursor", "coverage"])
        );
        let coverage = &data["properties"]["coverage"]["properties"];
        assert_eq!(coverage["known_gaps"]["type"], "null");
        assert_eq!(
            coverage["sources"]["items"]["then"]["properties"]["tool_calls"]["const"],
            "not_captured"
        );
    }

    /// Pin publication's exact source, duplicate policy and bounded scoped provenance.
    #[test]
    fn spaces_v1_publication_schemas() {
        let input = NotePublish.input();
        assert_eq!(
            input["required"],
            json!([
                "workspace",
                "store_id",
                "source",
                "target_space_id",
                "content",
                "idempotency_key"
            ])
        );
        let fields = &input["properties"];
        assert_eq!(fields["source"]["additionalProperties"], false);
        assert_eq!(
            fields["source"]["required"],
            json!(["space_id", "note_id", "expect_revision"])
        );
        assert_eq!(fields["content"], add_note_schema());
        assert_eq!(fields["verified"]["default"], false);
        assert_eq!(fields["include_closed"]["default"], false);
        assert_eq!(fields["on_duplicate"]["default"], "reject");
        assert_eq!(input["if"]["required"], json!(["on_duplicate"]));
        assert_eq!(
            input["then"]["required"],
            json!(["target_note_id", "expect_target_revision"])
        );
        assert_eq!(
            input["else"]["not"]["anyOf"],
            json!([{"required":["target_note_id"]},{"required":["expect_target_revision"]}])
        );
        assert_eq!(
            NoteWithdraw.input()["required"],
            json!([
                "workspace",
                "store_id",
                "space_id",
                "note_id",
                "expect_revision",
                "idempotency_key"
            ])
        );
        let receipt = &NotePublish.output()["oneOf"][0];
        assert_eq!(receipt["required"], json!(["ok", "data", "replayed"]));
        let sources = &receipt["properties"]["data"]["properties"]["published_from"];
        assert_eq!(sources["maxItems"], 1);
        assert_eq!(
            sources["items"]["required"],
            json!(["space_id", "note_id", "revision"])
        );
        let withdraw = &NoteWithdraw.output()["oneOf"][0];
        assert_eq!(withdraw["required"], json!(["ok", "data", "replayed"]));
        assert_eq!(
            withdraw["properties"]["data"]["properties"]["current_state"]["const"],
            "withdrawn"
        );

        assert_eq!(
            NoteGet.input()["properties"]["source_spaces"]["maxItems"],
            7
        );
        assert_eq!(
            NoteGet.input()["properties"]["source_spaces"]["uniqueItems"],
            true
        );
        let point = &NoteGet.output()["oneOf"][0]["properties"]["data"];
        assert_eq!(point["required"][8], "published_from");
        assert_eq!(point["properties"]["published_from"]["maxItems"], 32);
        let provenance = &point["properties"]["published_from"]["items"]["oneOf"];
        assert_eq!(
            provenance[0]["required"],
            json!([
                "space_id",
                "note_id",
                "revision",
                "target_revision",
                "needs_recheck"
            ])
        );
        assert_eq!(provenance[1]["additionalProperties"], false);
        assert_eq!(
            provenance[1]["properties"]["outside_selection"]["const"],
            true
        );
        for operation in [NoteList, Search, Brief] {
            let output = operation.output();
            let item = &output["oneOf"][0]["properties"]["data"]["properties"]["sections"]["items"]
                ["properties"]["items"]["items"];
            assert_eq!(item["required"][9], "published_from");
            assert_eq!(item["required"][10], "published_from_truncated");
            assert_eq!(item["properties"]["published_from"]["maxItems"], 2);
            assert_eq!(
                item["properties"]["published_from_truncated"]["type"],
                "boolean"
            );
        }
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
                let nth = count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    call.operation,
                    [NoteAddBatch, NotePublish, NoteWithdraw][nth]
                );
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
        assert!(invoke(&backend, NotePublish, args.clone()).await.is_err());
        assert!(invoke(&backend, NoteWithdraw, args).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 3);
        Ok(())
    }
}
