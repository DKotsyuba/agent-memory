//! Strict request decoding shared by resident preflight and transactional execution.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    ADD, BRIEF, CAPABILITIES, CLOSE, CREATE, Failure, GET, LIST, NOTE_LIST, PUBLISH, SEARCH,
    UPDATE, WITHDRAW, catalog, publication, sections,
};
use crate::{
    notes::{
        self, FieldKind, batch,
        write::{self, OnDuplicate},
    },
    redact::Redactor,
};

/// An explicit null is legal only inside a fields patch.
pub(super) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// All methods require explicit routing. Decode each method separately to reject extra keys.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capabilities {
    workspace: String,
}

/// Reads always pin both the store generation and space, even for the current revision.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Get {
    pub workspace: String,
    pub store_id: String,
    pub space_id: String,
    pub note_id: String,
    #[serde(default, deserialize_with = "present")]
    pub revision: Option<i64>,
    #[serde(default)]
    pub include_closed: bool,
    #[serde(default, deserialize_with = "present")]
    pub source_spaces: Option<Vec<String>>,
}

/// Items remain separate during decoding to attribute shape errors to a safe key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    workspace: String,
    space_id: String,
    store_id: String,
    idempotency_key: String,
    items: Vec<Value>,
}

/// The subset of a draft exposed by API v1.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Note {
    category: String,
    title: String,
    body: String,
    #[serde(default)]
    fields: Map<String, Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    external_id: Option<String>,
}

impl Note {
    /// Validate explicit add and publication content before receipt admission.
    /// Experiment additions require evidence links unavailable in this API.
    pub(super) fn validate(&self) -> Result<(), Failure> {
        let category = notes::category(&self.category).ok_or_else(Failure::invalid)?;
        if category.name == notes::experiment::CATEGORY
            || self.title.trim().is_empty()
            || self.body.trim().is_empty()
            || self
                .external_id
                .as_deref()
                .is_some_and(|id| !write::valid_external_id(id))
            || !fields_valid(Some(category), &self.fields, false)
            || category
                .fields
                .iter()
                .any(|field| field.required && !self.fields.contains_key(field.name))
        {
            return Err(Failure::invalid());
        }
        Ok(())
    }

    /// Freeze v1 defaults independently of future category registry changes.
    pub(super) fn defaults_v1(&mut self) {
        let (name, value) = match self.category.as_str() {
            "decision" => ("status", "accepted"),
            "convention" => ("strength", "should"),
            "todo" | "task" => ("status", "open"),
            "document" => ("status", "draft"),
            _ => return,
        };
        self.fields
            .entry(name)
            .or_insert_with(|| Value::from(value));
    }

    /// Construct a draft only from the supplied target content.
    pub(super) fn draft(self) -> write::Draft {
        write::Draft {
            category: self.category,
            title: self.title,
            body: self.body,
            fields: self.fields,
            external_id: self.external_id,
            ..Default::default()
        }
    }
}

/// Explicit creation policy and client correlation key.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Add {
    key: String,
    #[serde(default)]
    on_duplicate: OnDuplicate,
    note: Note,
}

/// Patches preserve omitted fields, including absent category defaults.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    key: String,
    note_id: String,
    expect_revision: i64,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    title: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    body: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    fields: Option<Map<String, Value>>,
}

/// Method-directed decoding prevents add and update from being mixed.
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Item {
    Add(Add),
    Update(Update),
}

/// A checked, ordered request. Attribution comes exclusively from the caller.
pub(super) struct Batch {
    pub workspace: String,
    pub space_id: String,
    pub store_id: String,
    pub idempotency_key: String,
    pub items: Vec<Item>,
}

/// Shape-checked inputs. Authorization and database-dependent checks follow separately.
pub(super) enum Request {
    Capabilities(String),
    Get(Get),
    Batch(Batch),
    Control(catalog::Control),
    List(catalog::List),
    Sections(Value),
    Publication(publication::Command),
}

/// Require the canonical public form even though legacy tools also accept numbers.
pub(super) fn note_id(value: &str) -> Result<i64, Failure> {
    notes::parse_ref(value)
        .filter(|id| value == format!("note-{id}"))
        .ok_or_else(Failure::invalid)
}

/// Enforce the version and RFC variant as well as hyphen positions and hex digits.
pub(super) fn uuid_v4(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Bound values that will be stored as binary64, including integer metric tokens.
fn valid_binary64(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|n| n.is_finite() && n.abs() < 9_007_199_254_740_992.0)
}

/// Retain exact i64/u64 parameters. The JSON decoder may represent out-of-range
/// integer tokens as f64, which must not collapse distinct writes onto one fingerprint.
fn valid_numbers(value: &Value) -> bool {
    match value {
        Value::Number(number) if number.is_f64() => valid_binary64(value),
        Value::Object(object) => object.values().all(valid_numbers),
        Value::Array(values) => values.iter().all(valid_numbers),
        _ => true,
    }
}

/// Check v1 field types before hashing. Metrics pass through f64 in the writer,
/// while parameters retain exact integer tokens. Updates narrow to the target category under lock.
fn fields_valid(
    category: Option<&notes::Category>,
    fields: &Map<String, Value>,
    patch: bool,
) -> bool {
    fields.iter().all(|(key, value)| {
        let accepts = |category: &notes::Category| {
            category.field(key).is_some_and(|spec| {
                if value.is_null() {
                    return patch && !spec.required;
                }
                match spec.kind {
                    FieldKind::Text => value.as_str().is_some_and(|text| !text.trim().is_empty()),
                    FieldKind::Choice(choices) => {
                        value.as_str().is_some_and(|text| choices.contains(&text))
                    }
                    FieldKind::Object if key == "metrics" => {
                        value.as_object().is_some_and(|metrics| {
                            metrics
                                .values()
                                .all(|metric| metric.get("value").is_some_and(valid_binary64))
                        })
                    }
                    FieldKind::Object => value.is_object() && valid_numbers(value),
                    FieldKind::NoteRef(_) => {
                        value.as_str().is_some_and(|text| note_id(text).is_ok())
                    }
                }
            })
        };
        match category {
            Some(category) => accepts(category),
            None => notes::CATEGORIES.iter().any(accepts),
        }
    })
}

/// Parse one item without echoing input. New experiments require evidence links
/// that are absent from this API, but existing experiments can still be patched.
fn parse_item(method: &str, value: Value, targets: &mut BTreeSet<String>) -> Result<Item, Failure> {
    if method == ADD {
        // Serde also accepts positional structs and externally tagged enum objects.
        // The published schema requires a note object and a string policy.
        if !value.get("note").is_some_and(Value::is_object)
            || value
                .get("on_duplicate")
                .is_some_and(|policy| !policy.is_string())
        {
            return Err(Failure::invalid());
        }
        let item: Add = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
        item.note.validate()?;
        Ok(Item::Add(item))
    } else {
        let item: Update = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
        note_id(&item.note_id)?;
        if !targets.insert(item.note_id.clone())
            || item.expect_revision < 1
            || (item.title.is_none() && item.body.is_none() && item.fields.is_none())
            || [item.title.as_ref(), item.body.as_ref()]
                .into_iter()
                .flatten()
                .any(|text| text.trim().is_empty())
            || item
                .fields
                .as_ref()
                .is_some_and(|fields| !fields_valid(None, fields, true))
        {
            return Err(Failure::invalid());
        }
        Ok(Item::Update(item))
    }
}

/// Validate the complete public argument object before any operation can use its IDs.
pub(super) fn parse(method: &str, value: Value, redactor: &Redactor) -> Result<Request, Failure> {
    if value
        .get("workspace")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err(Failure::invalid());
    }
    match method {
        CAPABILITIES => {
            let args: Capabilities =
                serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            Ok(Request::Capabilities(args.workspace))
        }
        CREATE | CLOSE => Ok(Request::Control(catalog::Control::parse(
            method, value, redactor,
        )?)),
        LIST => Ok(Request::List(catalog::List::parse(value, redactor)?)),
        PUBLISH | WITHDRAW => Ok(Request::Publication(publication::Command::parse(
            method, value, redactor,
        )?)),
        NOTE_LIST | SEARCH | BRIEF => {
            if value
                .get("store_id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(Failure::invalid());
            }
            sections::validate(method, &value)?;
            Ok(Request::Sections(value))
        }
        GET => {
            let args: Get = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            note_id(&args.note_id)?;
            if let Some(spaces) = &args.source_spaces {
                let mut unique = BTreeSet::from([&args.space_id]);
                if !(1..=7).contains(&spaces.len())
                    || spaces.iter().any(|s| s.is_empty() || !unique.insert(s))
                {
                    return Err(Failure::invalid());
                }
            }
            if args.store_id.is_empty()
                || args.space_id.is_empty()
                || args.revision.is_some_and(|rev| rev <= 0)
            {
                return Err(Failure::invalid());
            }
            Ok(Request::Get(args))
        }
        ADD | UPDATE => {
            let args: Envelope = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            if args.space_id.is_empty()
                || args.store_id.is_empty()
                || !uuid_v4(&args.idempotency_key)
                || !(1..=batch::MAX_ITEMS).contains(&args.items.len())
                || serde_json::to_vec(&args.items)
                    .map_err(|_| Failure::invalid())?
                    .len()
                    > batch::MAX_BYTES
            {
                return Err(Failure::invalid());
            }
            let idempotency_key = args.idempotency_key.to_ascii_lowercase();
            batch::validate_key(redactor, "idempotency_key", &idempotency_key)?;
            let mut keys = BTreeSet::new();
            let mut targets = BTreeSet::new();
            let mut items = Vec::with_capacity(args.items.len());
            for value in args.items {
                let key = value
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(Failure::invalid)?
                    .to_owned();
                batch::validate_key(redactor, "key", &key)?;
                if !keys.insert(key.clone()) {
                    return Err(Failure::invalid().item(&key));
                }
                items.push(parse_item(method, value, &mut targets).map_err(|e| e.item(&key))?);
            }
            Ok(Request::Batch(Batch {
                workspace: args.workspace,
                space_id: args.space_id,
                store_id: args.store_id,
                idempotency_key,
                items,
            }))
        }
        _ => Err(Failure::new("unsupported_feature")),
    }
}

/// Fingerprint a normalized request using the frozen v1 encoding.
pub(super) fn digest(mut canonical: Value) -> [u8; 32] {
    canonical.sort_all_objects();
    Sha256::digest(canonical.to_string().as_bytes()).into()
}

impl Batch {
    /// Fingerprint v1 fixes defaults independently of future writer settings. Hash compact
    /// serde_json UTF-8 with recursively sorted keys, exact strings and ordered arrays.
    pub fn fingerprint(&mut self, version: i64, method: &str) -> Result<[u8; 32], Failure> {
        if version != 1 {
            return Err(Failure::new("result_unavailable"));
        }
        for item in &mut self.items {
            if let Item::Add(add) = item {
                add.note.defaults_v1();
            }
        }
        Ok(digest(json!({
            "api_version": 1, "method": method, "workspace": self.workspace,
            "store_id": self.store_id, "space_id": self.space_id, "items": self.items,
        })))
    }
}

impl Item {
    /// Correlation keys survive failures and replay without storing raw requests.
    pub fn key(&self) -> &str {
        match self {
            Self::Add(item) => &item.key,
            Self::Update(item) => &item.key,
        }
    }

    /// Apply one item inside the caller's batch. No current state is consulted on replay.
    pub fn apply(
        self,
        tx: &rusqlite::Transaction<'_>,
        ctx: &write::Context<'_>,
        author: &notes::Author,
        slot: i64,
    ) -> Result<write::Outcome, Failure> {
        match self {
            Self::Add(item) => {
                let draft = item.note.draft();
                Ok(write::add_independent(
                    tx,
                    ctx,
                    author,
                    &draft,
                    item.on_duplicate,
                    slot,
                )?)
            }
            Self::Update(item) => {
                let (id, category) =
                    super::live_pin(tx, slot, &item.note_id, item.expect_revision)?;
                let category = notes::category(&category).ok_or_else(Failure::invalid)?;
                if item
                    .fields
                    .as_ref()
                    .is_some_and(|fields| !fields_valid(Some(category), fields, true))
                {
                    return Err(Failure::invalid());
                }
                let change = write::Change {
                    expect_revision: Some(item.expect_revision),
                    fields: item.fields,
                    title: item.title,
                    body: item.body,
                    ..Default::default()
                };
                Ok(write::update_in(
                    tx, ctx, author, id, &change, "update", slot,
                )?)
            }
        }
    }
}
