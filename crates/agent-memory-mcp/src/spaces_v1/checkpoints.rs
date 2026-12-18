//! Checkpoint wire shape shared by stdio and the resident.

use serde_json::{Value, json};

use super::{Call, Operation, closed, object, revision_schema};
use crate::CheckpointDraft;

const TASK_PATTERN: &str = "^[A-Za-z0-9_-]{1,80}$";
const RUN_PATTERN: &str = "^ag-[A-Za-z0-9_-]{0,125}$";
const EXECUTION_PATTERN: &str = "^(self|ag-[A-Za-z0-9_-]{0,125})$";
const STORE_PATTERN: &str = "^db_[0-9a-f]{32}$";
const CHECKPOINT_STORE_PATTERN: &str = "^cp_[0-9a-f]{32}$";

/// Checkpoint requests use an explicit generation and an optional worker
/// claim. The resident verifies the claim and the draft's referenced evidence.
pub(super) fn input(operation: Operation, idempotency_key: Value) -> (Value, Vec<&'static str>) {
    let mut properties = json!({
        "store_id":{"type":"string","pattern":STORE_PATTERN},
        "checkpoint_store_id":{"type":"string","pattern":CHECKPOINT_STORE_PATTERN},
        "task":{"type":"string","pattern":TASK_PATTERN},
        "execution":{"type":"string","pattern":EXECUTION_PATTERN,
                     "description":"Omit for checkpoint-owner access. Workers use self or their exact execution ID."}
    });
    let mut required = vec!["checkpoint_store_id", "task"];
    if operation == Operation::CheckpointSave {
        properties["expect_revision"] = json!({"type":"integer","minimum":0,"maximum":i64::MAX-1});
        properties["idempotency_key"] = idempotency_key;
        properties["draft"] = draft(false);
        required.extend(["expect_revision", "idempotency_key", "draft"]);
    }
    (properties, required)
}

/// The separate checkpoint catalog requires a bound notes generation.
pub(super) fn capability_input() -> Value {
    json!({
        "scope":{"enum":["notes","checkpoints"],"default":"notes"},
        "store_id":{"type":"string","pattern":STORE_PATTERN}
    })
}

/// Describe discovery from the checkpoint store, independently of note-space grants.
pub(super) fn capabilities() -> Value {
    object(
        json!({
            "api_version":{"type":"integer","const":1},
            "scope":{"const":"checkpoints"},
            "store_id":{"type":"string","pattern":STORE_PATTERN},
            "checkpoint_store_id":{"type":"string","pattern":CHECKPOINT_STORE_PATTERN},
            "methods":{"type":"array","minItems":2,"maxItems":2,"uniqueItems":true,
                       "items":{"enum":Operation::CHECKPOINTS.map(Operation::name)}},
            "can_manage_checkpoints":{"type":"boolean"}
        }),
        &[
            "api_version",
            "scope",
            "store_id",
            "checkpoint_store_id",
            "methods",
            "can_manage_checkpoints",
        ],
    )
}

/// Describe a save receipt or an authorized draft with freshly reconciled evidence.
pub(super) fn data(operation: Operation) -> Value {
    let mut properties = json!({
        "task":{"type":"string","pattern":TASK_PATTERN},
        "revision":revision_schema()
    });
    let mut required = vec!["task", "revision"];
    if operation == Operation::CheckpointGet {
        properties["saved"] = draft(true);
        properties["current"] = current();
        required.extend(["saved", "current"]);
    }
    object(properties, &required)
}

/// Use the same authored fields for saves and reads. A saved draft includes defaults.
fn draft(saved: bool) -> Value {
    let list = |items| json!({"type":"array","maxItems":8,"items":items,"default":[]});
    let text = |maximum| {
        json!({"type":"string","minLength":1,"maxLength":maximum,"pattern":r"\S",
                               "not":{"pattern":r"[\x00-\x1f\x7f-\x9f]"}})
    };
    let object = if saved { object } else { closed };
    let runs = object(
        json!({
            "id":{"type":"string","pattern":RUN_PATTERN},
            "review_required":{"type":"boolean","default":false}
        }),
        if saved {
            &["id", "review_required"][..]
        } else {
            &["id"][..]
        },
    );
    let links = object(
        json!({
            "kind":{"enum":["report","file","note"]},
            "reference":{"type":"string","minLength":1,"maxLength":256}
        }),
        &["kind", "reference"],
    );
    object(
        json!({
            "goal":text(600), "stage":text(240), "assignee":{"type":"string","pattern":RUN_PATTERN},
            "runs":list(runs),
            "experiments":list(json!({"type":"string","pattern":"^note-[1-9][0-9]{0,18}$"})),
            "links":list(links), "remaining_checks":list(text(240))
        }),
        if saved {
            &[
                "goal",
                "stage",
                "assignee",
                "runs",
                "experiments",
                "links",
                "remaining_checks",
            ]
        } else {
            &["goal", "stage", "assignee"]
        },
    )
}

/// The checkpoint read reports current evidence, without lifecycle capture history.
fn current() -> Value {
    let status = json!({"enum":["completed","active","review","recorded","unknown"]});
    let list = |items| json!({"type":"array","maxItems":8,"items":items});
    object(
        json!({
            "checked_at_ms":{"type":"integer"},
            "runs":list(object(json!({
                "id":{"type":"string","pattern":RUN_PATTERN},"status":status,"report":{"type":["string","null"]}
            }), &["id","status","report"])),
            "experiments":list(object(json!({
                "id":{"type":"string"},"status":status,"revision":{"type":["integer","null"]}
            }), &["id","status","revision"])),
            "links":list(object(json!({
                "kind":{"enum":["report","file","note"]},"reference":{"type":"string"},"available":{"type":"boolean"}
            }), &["kind","reference","available"]))
        }),
        &["checked_at_ms", "runs", "experiments", "links"],
    )
}

/// Check the exact public generation syntax without examining stored identities.
fn generation_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Reject malformed selectors and unknown or positional fields before dispatch.
/// Storage checks generation equality, evidence and membership.
pub(super) fn valid_arguments(call: &Call) -> bool {
    let Some(arguments) = call.arguments.as_object() else {
        return false;
    };
    let string = |field| arguments.get(field).and_then(Value::as_str);
    if call.workspace().is_none() || !string("store_id").is_some_and(|id| generation_id(id, "db_"))
    {
        return false;
    }
    if call.operation == Operation::Capabilities {
        return string("scope") == Some("checkpoints")
            && arguments
                .keys()
                .all(|key| matches!(key.as_str(), "workspace" | "scope" | "store_id"));
    }
    let save = call.operation == Operation::CheckpointSave;
    if !arguments.keys().all(|key| match key.as_str() {
        "workspace" | "store_id" | "checkpoint_store_id" | "task" | "execution" => true,
        "expect_revision" | "idempotency_key" | "draft" => save,
        _ => false,
    }) || !string("checkpoint_store_id").is_some_and(|id| generation_id(id, "cp_"))
        || !string("task")
            .is_some_and(|task| task.len() <= 80 && agent_memory_core::archive::valid_id(task))
        || arguments.get("execution").is_some_and(|value| {
            !value.as_str().is_some_and(|claim| {
                claim == "self"
                    || (claim.starts_with("ag-") && agent_memory_core::archive::valid_id(claim))
            })
        })
    {
        return false;
    }
    if !save {
        return true;
    }
    let Some(draft) = arguments.get("draft").filter(|value| value.is_object()) else {
        return false;
    };
    // Serde supports positional structs even with deny_unknown_fields.
    let object_items = |field| {
        draft.get(field).is_none_or(|value| {
            value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_object))
        })
    };
    arguments
        .get("expect_revision")
        .and_then(Value::as_u64)
        .is_some_and(|value| value < i64::MAX as u64)
        && string("idempotency_key").is_some()
        && object_items("runs")
        && object_items("links")
        && serde_json::from_value::<CheckpointDraft>(draft.clone()).is_ok()
}
