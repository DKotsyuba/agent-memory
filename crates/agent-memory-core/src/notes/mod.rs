//! Agent-written notes: the durable `notes.sqlite` store, its writer, reads, and the
//! projection into the main index.
//!
//! Notes are the first authored source. The store is the source of truth; the main index
//! only holds a projection (chunk, node and link edges per live note). Every mutation is
//! journaled with full before/after snapshots in the same transaction, so it can be undone.

pub mod batch;
pub mod brief;
pub mod curate;
mod db;
pub mod dependencies;
pub mod document;
pub mod experiment;
pub mod project;
pub mod read;
pub mod spaces_v1;
pub mod stale;
pub mod vacuum;
pub mod write;

#[cfg(test)]
mod brief_tests;
#[cfg(test)]
mod dependencies_tests;
#[cfg(test)]
mod document_tests;
#[cfg(test)]
mod mode_tests;
#[cfg(test)]
mod stale_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vacuum_tests;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use db::{
    UpgradeRequired, VERSION as SCHEMA_VERSION, open_current, open_readable, open_writable,
    path_for,
};

/// Field value types accepted in a category's `fields` object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Free text, redacted before storage and bounded by the field size limit.
    Text,
    /// A JSON object with category-specific validation.
    Object,
    /// One of a fixed set of lowercase values.
    Choice(&'static [&'static str]),
    /// The id of another note of the given category, written `note-N` or `N`.
    NoteRef(&'static str),
}

/// One category-specific field and its storage column in the extension table.
#[derive(Debug, Clone, Copy)]
pub struct FieldSpec {
    /// Field name in tool arguments and the extension table column.
    pub name: &'static str,
    /// Accepted values.
    pub kind: FieldKind,
    /// Value stored when a new note omits the field.
    pub default: Option<&'static str>,
    /// Whether the value is part of the full-text `extra` column.
    pub searchable: bool,
    /// Whether a new note must supply the field and an update may not clear it.
    pub required: bool,
    /// Longest accepted text value in characters, below the general field size limit.
    pub max_chars: Option<usize>,
}

/// Link target families accepted by the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetType {
    /// A line range of a file in the served snapshot: `repo@rev:path:A-B`.
    Code,
    /// A whole file in the served snapshot: `repo@rev:path`.
    File,
    /// An indexed declaration: `symbol:<symbol_key>`.
    Symbol,
    /// An indexed commit: `repo@<sha>`.
    Commit,
    /// A path glob inside one member: `repo:<glob>`. May match nothing.
    PathGlob,
    /// An archived Agent Run report: `ag-…`.
    Report,
    /// An archived Agent Pool record: `pool-…`.
    Pool,
    /// Another note: `note-N`.
    Note,
    /// A web page linked from a document body (`http(s)://…`); stored, never resolved.
    Url,
}

impl TargetType {
    /// Stable SQLite spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::File => "file",
            Self::Symbol => "symbol",
            Self::Commit => "commit",
            Self::PathGlob => "path_glob",
            Self::Report => "report",
            Self::Pool => "pool",
            Self::Note => "note",
            Self::Url => "url",
        }
    }

    /// Parse the stored spelling.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "code" => Self::Code,
            "file" => Self::File,
            "symbol" => Self::Symbol,
            "commit" => Self::Commit,
            "path_glob" => Self::PathGlob,
            "report" => Self::Report,
            "pool" => Self::Pool,
            "note" => Self::Note,
            "url" => Self::Url,
            _ => return None,
        })
    }
}

use FieldKind::{Choice, NoteRef, Text};
use TargetType::{Code, Commit, File, Note, PathGlob, Pool, Report, Symbol};

const fn text(name: &'static str, searchable: bool) -> FieldSpec {
    FieldSpec {
        name,
        kind: Text,
        default: None,
        searchable,
        required: false,
        max_chars: None,
    }
}

const fn choice(
    name: &'static str,
    values: &'static [&'static str],
    default: Option<&'static str>,
) -> FieldSpec {
    FieldSpec {
        name,
        kind: Choice(values),
        default,
        searchable: false,
        required: false,
        max_chars: None,
    }
}

const fn required_text(name: &'static str) -> FieldSpec {
    FieldSpec {
        required: true,
        ..text(name, true)
    }
}

const fn required_object(name: &'static str) -> FieldSpec {
    FieldSpec {
        kind: FieldKind::Object,
        required: true,
        ..text(name, false)
    }
}

/// One note category: its own list, extension table, fields and link vocabulary.
#[derive(Debug)]
pub struct Category {
    /// Category name used in tools, refs and the `note:<name>` node kind.
    pub name: &'static str,
    /// Category-specific fields, stored in the `note_<name>` extension table.
    pub fields: &'static [FieldSpec],
    /// Allowed link kinds and their target families.
    pub links: &'static [(&'static str, &'static [TargetType])],
    /// Whether the category answers "why" questions (ranked higher for rationale queries).
    pub rationale: f64,
}

impl Category {
    /// The extension table holding this category's fields.
    pub fn table(&self) -> String {
        format!("note_{}", self.name)
    }

    /// Field specification by name.
    pub fn field(&self, name: &str) -> Option<&FieldSpec> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Target families accepted for a link kind, if the kind is allowed.
    pub fn link(&self, kind: &str) -> Option<&'static [TargetType]> {
        self.links
            .iter()
            .find(|(name, _)| *name == kind)
            .map(|(_, targets)| *targets)
    }
}

const ABOUT: &[TargetType] = &[Code, File, Symbol, PathGlob];
/// What a decision governs, including notes and documents it makes outdated.
const AFFECTS: &[TargetType] = &[Code, File, Symbol, PathGlob, Note];
/// Where something was decided or came from: an archived Run report or Pool record, or a
/// repository document such as an ADR or a report file (`repo@rev:path[:A-B]`).
const RECORD: &[TargetType] = &[Report, Pool, Code, File];
const NOTE: &[TargetType] = &[Note];
/// Related reading: another note or a repository file or span. File and span targets are
/// anchored and checked for staleness like code anchors.
const SEE: &[TargetType] = &[Note, Code, File];

/// The category set. Adding a category is one entry here plus its `note_<name>` extension
/// table in the schema migration.
pub const CATEGORIES: &[Category] = &[
    Category {
        name: "fact",
        fields: &[text("source_hint", false)],
        links: &[
            ("about", ABOUT),
            ("source", &[Report, Pool, Commit, Code, File]),
            ("see", SEE),
        ],
        rationale: 1.30,
    },
    Category {
        name: "decision",
        fields: &[
            choice(
                "status",
                &["accepted", "rejected", "proposed"],
                Some("accepted"),
            ),
            choice("decided_by", &["owner", "orchestrator", "agent"], None),
            text("decided_at", false),
            text("rationale", true),
            text("alternatives", true),
        ],
        links: &[
            ("affects", AFFECTS),
            ("decided_in", RECORD),
            ("implemented_by", &[Commit]),
            ("see", SEE),
        ],
        rationale: 1.65,
    },
    Category {
        name: "convention",
        fields: &[choice("strength", &["must", "should"], Some("should"))],
        links: &[
            ("applies_to", &[PathGlob, File, Symbol]),
            ("example", &[Code]),
            ("see", SEE),
        ],
        rationale: 1.65,
    },
    Category {
        name: "gotcha",
        fields: &[
            text("symptom", true),
            text("trigger", true),
            text("workaround", true),
            choice("severity", &["low", "med", "high"], None),
        ],
        links: &[
            ("triggered_by", &[Code, Symbol]),
            ("fixed_by", &[Commit]),
            ("seen_in", &[Report]),
            ("see", SEE),
        ],
        rationale: 1.30,
    },
    Category {
        name: "howto",
        fields: &[
            text("command", true),
            text("verified_at", false),
            text("verified_by", false),
            text("prereqs", true),
        ],
        links: &[
            ("uses", &[Code, File]),
            ("verified_by", &[Report]),
            ("requires", NOTE),
        ],
        rationale: 1.0,
    },
    Category {
        name: "todo",
        fields: &[choice("status", &["open", "done"], Some("open"))],
        links: &[
            ("touches", &[Code, File, Symbol]),
            ("from", RECORD),
            ("done_by", &[Commit]),
            ("see", SEE),
        ],
        rationale: 1.0,
    },
    Category {
        name: "task",
        fields: &[
            choice(
                "status",
                &[
                    "backlog",
                    "open",
                    "in_progress",
                    "blocked",
                    "done",
                    "cancelled",
                ],
                Some("open"),
            ),
            choice("priority", &["p0", "p1", "p2", "p3"], None),
            text("assignee", false),
            FieldSpec {
                name: "parent",
                kind: NoteRef("task"),
                default: None,
                searchable: false,
                required: false,
                max_chars: None,
            },
        ],
        links: &[
            ("touches", &[Code, File, Symbol]),
            ("from", RECORD),
            ("done_by", &[Commit]),
            ("blocked_by", NOTE),
            ("see", SEE),
        ],
        rationale: 1.0,
    },
    Category {
        name: "document",
        fields: &[
            FieldSpec {
                required: true,
                ..choice("doc_kind", document::KINDS, None)
            },
            choice("status", document::STATUSES, Some("draft")),
            FieldSpec {
                required: true,
                max_chars: Some(document::SUMMARY_MAX_CHARS),
                ..text("summary", true)
            },
        ],
        // `mentions` and `source` links are derived from the Markdown body, never given.
        links: &[("about", ABOUT), ("see", SEE)],
        rationale: 1.30,
    },
    Category {
        name: experiment::CATEGORY,
        fields: &[
            required_text("subject"),
            required_text("hypothesis"),
            required_text("code_version"),
            required_text("dataset_id"),
            required_text("dataset_version"),
            required_text("period_start"),
            required_text("period_end"),
            required_text("methodology"),
            required_object("parameters"),
            required_object("metrics"),
            required_text("limitations"),
            required_text("verdict"),
            text("market_regime", true),
            text("cost_model", true),
        ],
        links: &[
            ("run", &[Report, Pool, Note]),
            ("report", &[Report, Code, File, Note]),
            ("source", &[Code, File, Commit, Report, Pool, Note]),
            ("known_issue", NOTE),
            ("fixes", NOTE),
            ("rerun_of", NOTE),
            ("see", SEE),
        ],
        rationale: 1.0,
    },
];

/// Look up a category by name.
pub fn category(name: &str) -> Option<&'static Category> {
    CATEGORIES.iter().find(|category| category.name == name)
}

/// Comma-separated category names for help and error text.
pub fn category_names() -> String {
    CATEGORIES
        .iter()
        .map(|category| category.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The default size limits of a note, as one help phrase.
pub fn limits_help() -> String {
    let limits = Limits::default();
    format!(
        "title ≤{} chars, body ≤{} bytes (task ≤{}, document ≤{}), labels ≤{}, links ≤{}",
        limits.title_max_chars,
        limits.body_max_bytes,
        limits.body_max_for("task"),
        limits.document_body_max_bytes,
        limits.max_labels,
        limits.max_links
    )
}

/// How document bodies link, as one help phrase for the note write tools.
pub fn document_help() -> &'static str {
    "Document body: Markdown; [text](mem:note-N), mem:note-N#section, mem:<code/commit/report ref> \
     links are checked on save and become mentions (shown as backlinks on the target); \
     http(s) links are kept as sources. Section slug: heading lowercased, spaces to -, \
     punctuation dropped"
}

/// Accepted link target spellings of each target family, in [`TargetType`] order.
const TARGET_SPELLING: [(&str, &str); 8] = [
    ("code", "repo@rev:path:A-B"),
    ("file", "repo@rev:path"),
    ("symbol", "symbol:<key>"),
    ("commit", "repo@<sha>"),
    ("path_glob", "repo:<glob>"),
    ("report", "ag-…"),
    ("pool", "pool-…"),
    ("note", "note-N"),
];

/// How to write each link target family: `code repo@rev:path:A-B · file repo@rev:path · …`.
pub fn target_help() -> String {
    TARGET_SPELLING
        .iter()
        .map(|(family, spelling)| format!("{family} {spelling}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn field_help(field: &FieldSpec) -> String {
    let text = field_values(field);
    match (field.required, field.max_chars) {
        (false, None) => text,
        (true, None) => format!("{text} (required)"),
        (false, Some(max)) => format!("{text} (≤{max} chars)"),
        (true, Some(max)) => format!("{text} (required, ≤{max} chars)"),
    }
}

fn field_values(field: &FieldSpec) -> String {
    match field.kind {
        FieldKind::Text => field.name.to_owned(),
        FieldKind::Object => format!("{}=object", field.name),
        FieldKind::Choice(values) => match field.default {
            Some(default) => format!(
                "{name}={values} (default {default})",
                name = field.name,
                values = values.join("|")
            ),
            None => format!("{}={}", field.name, values.join("|")),
        },
        FieldKind::NoteRef(wanted) => {
            format!("{name}=note-N of a {wanted} note", name = field.name)
        }
    }
}

/// The fields and link kinds every category accepts, derived from [`CATEGORIES`], as compact
/// help for the note tools: `fact: source_hint; links about(code|file|…) source(…) see(note). …`.
/// Target families are named as the writer stores them; [`target_help`] spells each out.
pub fn shape_help() -> String {
    CATEGORIES
        .iter()
        .map(|category| {
            let fields = category
                .fields
                .iter()
                .map(field_help)
                .collect::<Vec<_>>()
                .join(", ");
            let links = category
                .links
                .iter()
                .map(|(kind, targets)| {
                    let names: Vec<_> = targets.iter().map(|t| t.as_str()).collect();
                    format!("{kind}({})", names.join("|"))
                })
                .collect::<Vec<_>>()
                .join(" ");
            let advice = if category.name == "decision" {
                " Link each document or note this decision makes outdated with affects."
            } else {
                ""
            };
            format!(
                "{name}: {fields}; links {links}.{advice}",
                name = category.name,
                fields = if fields.is_empty() {
                    "no fields"
                } else {
                    &fields
                }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Lifecycle state of a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Live and ranked like documentation.
    Active,
    /// Live but doubtful; always ranked below code and doc seeds.
    Unverified,
    /// Replaced by a newer note; readable through show and history only.
    Superseded,
    /// Soft-deleted; readable through show and the journal, undoable.
    Forgotten,
}

impl State {
    /// Stable SQLite spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Unverified => "unverified",
            Self::Superseded => "superseded",
            Self::Forgotten => "forgotten",
        }
    }

    /// Parse the stored spelling.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "active" => Self::Active,
            "unverified" => Self::Unverified,
            "superseded" => Self::Superseded,
            "forgotten" => Self::Forgotten,
            _ => return None,
        })
    }

    /// Live notes are projected into the main index and take part in dedupe.
    pub const fn live(self) -> bool {
        matches!(self, Self::Active | Self::Unverified)
    }
}

/// How many atomic notes' worth of body a task holds.
pub const TASK_BODY_FACTOR: usize = 4;

/// Size limits and quotas, configurable through `[notes]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// `false` refuses note writes and stops projection.
    pub enabled: bool,
    /// Maximum title length in characters.
    pub title_max_chars: usize,
    /// Maximum body size in bytes.
    pub body_max_bytes: usize,
    /// Maximum Markdown body size of a `document` in bytes.
    pub document_body_max_bytes: usize,
    /// Maximum size of one field value in bytes.
    pub field_max_bytes: usize,
    /// Maximum labels per note.
    pub max_labels: usize,
    /// Maximum links per note.
    pub max_links: usize,
    /// New notes per author per hour.
    pub adds_per_hour: u32,
    /// Mutations of any kind per author per hour.
    pub mutations_per_hour: u32,
    /// New notes per workspace per day.
    pub adds_per_day: u32,
    /// Live notes per workspace; adds are refused at the limit.
    pub max_live: u32,
    /// Size of the unverified queue (used by vacuum, phase 3).
    pub max_unverified: u32,
    /// Age in days after which a howto is flagged `stale: unverified-age`.
    pub howto_reverify_days: u32,
    /// Journal retention (pruned by vacuum, phase 3).
    pub journal_retention_days: u32,
    /// Note seeds per search page unless the query is about notes.
    pub max_note_seeds: usize,
    /// The `[notes.vacuum]` table.
    pub vacuum: VacuumSettings,
    /// Manual migration mode of the workspace, set only from the resident's workspace
    /// settings and never read from `[notes]`. Writes by non-exempt authors skip the hourly
    /// and daily rate quotas and are recorded as unmetered; every other limit still applies.
    #[serde(skip)]
    pub migration_mode: bool,
}

/// `[notes.vacuum]`: when a vacuum batch is due and what it may do.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct VacuumSettings {
    /// `false` makes `vacuum plan` never due (a forced apply still works).
    pub enabled: bool,
    /// Daily window of the resident's scheduler, `daily HH:MM` (one hour) or
    /// `daily HH:MM-HH:MM`, local time. The scheduler runs only when the workspace enables
    /// `[agents.jobs.vacuum]`; absent means `daily 03:00-05:00`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// Interval hint for the launcher instead of `schedule`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_hours: Option<u32>,
    /// A batch is due only with at least this many work items.
    pub min_work: usize,
    /// Model an external launcher of `notes vacuum apply` should use. The resident's own
    /// scheduler takes its models from the workspace `[agents]` chain instead.
    pub model: String,
    /// Reasoning effort for an external launcher, like `model`.
    pub effort: String,
    /// Agent Run profile the resident's scheduler starts the vacuum agent with; it selects
    /// the memory MCP run as `agent-memory mcp --notes-profile vacuum --batch open`.
    pub run_profile: String,
    /// Mutating tool calls per batch, enforced by the resident.
    pub max_actions: u32,
    /// Minutes after which the batch refuses mutations and closes.
    pub max_minutes: u32,
    /// Superseded notes and done todos older than this may be forgotten.
    pub forget_after_days: u32,
}

impl Default for VacuumSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            schedule: None,
            interval_hours: None,
            min_work: 10,
            model: "claude-haiku-5-5".into(),
            effort: "low".into(),
            run_profile: "memory-vacuum".into(),
            max_actions: 60,
            max_minutes: 20,
            forget_after_days: 30,
        }
    }
}

impl Limits {
    /// Maximum body size of a note of `category`. A task keeps a journal of its progress in
    /// `append` paragraphs, so it holds [`TASK_BODY_FACTOR`] times an atomic note, within
    /// the document limit and never less than `body_max_bytes`.
    pub fn body_max_for(&self, category: &str) -> usize {
        if category == document::CATEGORY {
            self.document_body_max_bytes
        } else if category == "task" {
            self.body_max_bytes
                .saturating_mul(TASK_BODY_FACTOR)
                .min(self.document_body_max_bytes)
                .max(self.body_max_bytes)
        } else {
            self.body_max_bytes
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            enabled: true,
            title_max_chars: 120,
            body_max_bytes: 4000,
            document_body_max_bytes: 65_536,
            field_max_bytes: 1000,
            max_labels: 8,
            max_links: 16,
            adds_per_hour: 20,
            mutations_per_hour: 60,
            adds_per_day: 300,
            max_live: 5000,
            max_unverified: 300,
            howto_reverify_days: 90,
            journal_retention_days: 180,
            max_note_seeds: 2,
            vacuum: VacuumSettings::default(),
            migration_mode: false,
        }
    }
}

/// A user-correctable note failure with a stable code and a safe message.
///
/// Messages name fields and limits but never echo submitted values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoteError {
    /// `note_invalid`, `note_unresolved_ref`, `note_too_large`, `note_quota`,
    /// `note_conflict`, `note_not_found`, `note_forbidden` or `notes_disabled`.
    pub code: &'static str,
    /// The offending argument, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// What to change.
    pub reason: String,
}

impl NoteError {
    fn new(code: &'static str, field: Option<&str>, reason: impl Into<String>) -> Self {
        Self {
            code,
            field: field.map(str::to_owned),
            reason: reason.into(),
        }
    }

    /// Validation failure of one argument.
    pub fn invalid(field: &str, reason: impl Into<String>) -> Self {
        Self::new("note_invalid", Some(field), reason)
    }

    /// A size limit was exceeded.
    pub fn too_large(field: &str, reason: impl Into<String>) -> Self {
        Self::new("note_too_large", Some(field), reason)
    }

    /// A link target does not resolve in the served snapshot.
    pub fn unresolved(reason: impl Into<String>) -> Self {
        Self::new("note_unresolved_ref", Some("links"), reason)
    }

    /// A quota is exhausted.
    pub fn quota(reason: impl Into<String>) -> Self {
        Self::new("note_quota", None, reason)
    }

    /// An optimistic concurrency or uniqueness conflict.
    pub fn conflict(reason: impl Into<String>) -> Self {
        Self::new("note_conflict", None, reason)
    }

    /// A profile or vacuum rule refuses the mutation.
    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::new("note_forbidden", None, reason)
    }

    /// No note has the requested id.
    pub fn not_found(id: i64) -> Self {
        Self::new(
            "note_not_found",
            Some("id"),
            format!("note-{id} does not exist"),
        )
    }

    /// Notes are disabled for the workspace.
    pub fn disabled() -> Self {
        Self::new(
            "notes_disabled",
            None,
            "notes are disabled for this workspace ([notes] enabled = false)",
        )
    }
}

impl fmt::Display for NoteError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(out, "{}: {field}: {}", self.code, self.reason),
            None => write!(out, "{}: {}", self.code, self.reason),
        }
    }
}

impl std::error::Error for NoteError {}

/// Parse `note-N` (or a bare positive number) into a note id.
pub fn parse_ref(text: &str) -> Option<i64> {
    let digits = text.strip_prefix("note-").unwrap_or(text);
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|id| *id > 0)
}

/// Parse a note id argument that must carry the `note-` prefix or be a bare number.
pub fn note_id(text: &str) -> Result<i64, NoteError> {
    parse_ref(text.trim()).ok_or_else(|| NoteError::invalid("id", "expected note-N"))
}

/// Who performed a mutation. Identity is attribution, not access control.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Author {
    /// `run`, `session`, `cli`, `vacuum` or `owner`.
    pub kind: String,
    /// Run agent id (lineage when verified) or session id.
    pub id: Option<String>,
    /// `AGENT_RUN_LAUNCH_ID` reported by the MCP front end.
    pub launch: Option<String>,
    /// Model name, verified when possible.
    pub model: Option<String>,
    /// Kernel peer UID.
    pub uid: u32,
    /// Whether Run confirmed launch → agent/model.
    pub verified: bool,
    /// MCP clientInfo `name/version`.
    pub client: Option<String>,
    /// The service owner and the CLI are exempt from quotas.
    pub exempt: bool,
}

impl Author {
    /// The CLI acting as the service owner.
    pub fn cli(uid: u32) -> Self {
        Self {
            kind: "cli".into(),
            uid,
            exempt: true,
            ..Self::default()
        }
    }

    /// Quota key: the verified Run lineage, else UID + client + launch or session id.
    pub fn key(&self) -> String {
        if self.verified
            && let Some(id) = &self.id
        {
            return format!("run:{id}");
        }
        format!(
            "uid:{}|{}|{}",
            self.uid,
            self.client.as_deref().unwrap_or("-"),
            self.launch.as_deref().or(self.id.as_deref()).unwrap_or("-")
        )
    }

    /// Short display form for lists: agent/session id tail and model.
    pub fn display(&self) -> String {
        let who = match (&self.id, self.kind.as_str()) {
            (Some(id), _) => tail(id, 12),
            (None, kind) => kind.to_owned(),
        };
        match &self.model {
            Some(model) => format!("{who} {}", model.trim_start_matches("claude-")),
            None => who,
        }
    }
}

/// Keep the end of a long identifier, marking the cut.
fn tail(text: &str, keep: usize) -> String {
    let count = text.chars().count();
    if count <= keep {
        return text.to_owned();
    }
    let rest: String = text.chars().skip(count - keep).collect();
    format!("…{rest}")
}

/// Normalize text for exact-duplicate digests: lowercase with collapsed whitespace.
pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Lowercase alphanumeric terms used for near-duplicate overlap and FTS expressions.
pub(crate) fn terms(text: &str) -> std::collections::BTreeSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().count() > 2)
        .map(str::to_lowercase)
        .collect()
}

/// Format unix milliseconds as an ISO date.
pub fn date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", if m <= 2 { y + 1 } else { y })
}

/// Parse `YYYY-MM-DD` as unix milliseconds at UTC midnight.
pub fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400_000)
}

/// Current unix time in milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
