# Memory v1 wire reference

Use the MCP stdio profile `agent-memory mcp --structured --api-v1` with
a configured resident. A client can use any language that supports MCP
stdio and the JSON number ranges below. See the [integration guide](memory-v1.md),
[TypeScript guide](memory-v1-typescript.md), and [resident setup](resident.md).

## Discovery and envelopes

Negotiate MCP with `initialize`, send `notifications/initialized`, call
`tools/list`, then call `memory_v1_capabilities` for the workspace. The
running bridge advertises `inputSchema` for arguments and `outputSchema`
for the structured tool payload. Use the programmatic
[`tools/list` exchange](memory-v1.md#connect-from-a-local-application) for
the running bridge's schemas. Capabilities describes the workspace's
contract version, store generation, limits, and management permission.
The Step 5 MCP catalog has 18 tools. The notes scope lists 12 methods,
the [checkpoint scope](#checkpoint-capabilities) lists two, and the
[archive scope](#archive-capabilities) lists the granted subset of four
archive methods. Check for the methods you need in both the
catalog and the relevant scope. The service also
checks rules that depend on redaction, stored data, quotas, or caller
identity. MCP's negotiated protocol version, the Memory API version, and
the binary version are independent.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"}}}
```

Correlate replies by JSON-RPC `id`. Read `result.structuredContent`;
`result.content` includes a text block with the same JSON payload.
The payload is a discriminated union:

| Case | Required fields |
| --- | --- |
| Read success | `ok: true`, `data: object` |
| Write success | `ok: true`, `data: object`, `replayed: boolean` |
| Application refusal | `ok: false`, `error: {code: string, retryable: boolean, details: object}`. MCP `result.isError` is true. |

Accept additional optional response fields. The notes scope has six write
methods (space create and close, both note batches, publish, and withdraw).
The checkpoint scope has one write method (checkpoint save), for seven in
the full catalog. All four archive methods are reads.
A JSON-RPC error, disconnect, timeout, or malformed result after sending a
write can leave its outcome unknown. A bridge that receives no usable
resident reply can return a correlated JSON-RPC `-32603`. See
[write recovery](#write-recovery) and the [integration guide](memory-v1.md)
for compatibility across bridge and resident versions.

## Common arguments and types

Unless specified, each input row below lists only fields in addition to
these common arguments. Response fields listed for each shape are required.

| Name | Wire type and constraints |
| --- | --- |
| `workspace` | Required for every method. Use the canonical workspace name, with one or more characters from `A–Z a–z 0–9 . _ -` and excluding `.` and `..`. |
| `store_id` | Required for notes operations except notes capabilities, and for all checkpoint operations and checkpoint discovery. Omit for archive calls. Use that workspace's current opaque notes generation string from discovery, shaped as `db_` plus 32 lowercase hex digits. |
| Space ID | Nonempty string. Use the opaque catalog ID, shaped as `sp_` plus 32 lowercase hex digits. Names and client keys serve different fields. |
| Note ID | String matching `^note-[1-9][0-9]{0,17}$`. |
| Revision | JSON integer from 1 through 9223372036854775807. Round-trip the exact token when pinning a revision. |
| `idempotency_key` | Required for writes. UUIDv4 string in hyphenated RFC variant form. Hex case is normalized to lowercase. |
| `key`, `client_key` | 1–64 ASCII characters from `A–Z a–z 0–9 . _ : -`. These identifiers and operation keys must pass the service's redaction checks. |
| `include_closed` | Boolean, defaults to false where offered. |

Send input objects with unique keys and only the documented fields at each
level. Omit unused optionals. A note patch can use null to clear an optional
category field. Free-form experiment parameter values can also contain JSON
null. All lengths in bytes refer to UTF-8. Character limits count Unicode
scalars.

The raw JSON-RPC frame, including its terminating LF, may be at most 1 MiB.
An oversized frame closes stdio before dispatch. The bridge also rejects a
compact request that exceeds the resident frame limit of 262,144 bytes
including LF. Batch and point-read limits apply independently.

### Numeric precision

Wire integer tokens are accepted in the signed or unsigned 64-bit range
(`-9223372036854775808` through `18446744073709551615`, subject to each field's
own bounds). Decimal and exponent tokens must parse to finite binary64 with
absolute value less than `2^53`. Experiment parameters retain accepted
64-bit integers exactly. Experiment metric values are stored as binary64,
so the same strict magnitude limit applies to integer metric tokens.
For example, the integer `9007199254740993` is valid in a parameter and
invalid as a metric value. Use a lossless parser and serializer for full
integer range support in runtimes with binary64 numbers. Quoting an integer
changes its wire type.

## Notes capabilities

`memory_v1_capabilities` requires `workspace`. Omit `scope` or send
`scope: "notes"`. Omit `store_id` for this scope. The notes `data`
shape has no `scope` field.

| Field | Type and meaning |
| --- | --- |
| `api_version` | Integer literal `1`. |
| `store_id`, `general_space_id` | Opaque store generation and General space IDs. |
| `methods` | Array of unique full tool names. The notes catalog advertises its twelve names for all admitted callers. |
| `can_manage_spaces` | Boolean. True for an authenticated resident owner. |
| `open_spaces_remaining` | Integer 0–1024. Counts remaining open non-General slots. |
| `limits` | Object with the required integer fields below. |

| Limit | Current value or configuration default |
| --- | --- |
| `max_items` | 20 items per batch. |
| `max_bytes` | 196,608 bytes for the compact JSON `items` array. |
| `max_note_bytes` | 245,760 bytes for compact `memory_v1_note_get.data`. |
| `max_open_spaces` | 1024 open non-General spaces. |
| `title_max_chars` | 120 Unicode scalars by default. |
| `body_max_bytes` | 4000 bytes by default for ordinary bodies. |
| `document_body_max_bytes` | 65,536 bytes by default for document bodies. |
| `field_max_bytes` | 1000 bytes by default for a text field or compact experiment object field. |

```json
{"ok":true,"data":{"api_version":1,"store_id":"db_00000000000000000000000000000007","general_space_id":"sp_00000000000000000000000000000003","methods":["memory_v1_capabilities","memory_v1_note_get","memory_v1_note_add_batch","memory_v1_note_update_batch","memory_v1_space_create","memory_v1_space_list","memory_v1_space_close","memory_v1_note_list","memory_v1_search","memory_v1_brief","memory_v1_note_publish","memory_v1_note_withdraw"],"can_manage_spaces":false,"open_spaces_remaining":1023,"limits":{"max_items":20,"max_bytes":196608,"max_note_bytes":245760,"max_open_spaces":1024,"title_max_chars":120,"body_max_bytes":4000,"document_body_max_bytes":65536,"field_max_bytes":1000}}}
```

Use the returned limits. An admitted caller uses preprovisioned spaces when
`can_manage_spaces` is false. Create, close, and publication with
`verified: true` require the resident owner on both initial calls and
replays. The resident authenticates the local peer. A space selection
scopes context within the workspace. [Resident setup and MCP](resident.md)

## Space catalog

| Method | Required | Optional and defaults | `data` |
| --- | --- | --- | --- |
| `memory_v1_space_create` | `client_key`, `kind`, `name`, `idempotency_key` | None | Space |
| `memory_v1_space_list` | None beyond common arguments | `client_key`, `kind`, `state` filter only when present. `limit` integer 1–100, default 20. `cursor` continues a page. | `{items: Space[], next_cursor: string or null, truncated: boolean}` |
| `memory_v1_space_close` | `space_id`, `expect_revision`, `idempotency_key` | None | Space |

Catalog pagination follows the [shared cursor rules](#scoped-retrieval).
A Space has `space_id`, `client_key`, `name` (strings), `kind`
(`work` or `durable`), `state` (`open` or `closed`), and `revision`
(positive integer). A create name must have 1–120 scalars, contain
non-whitespace, contain no control characters, and pass redaction checks.
The reserved `general` key identifies the built-in durable space and is
valid for catalog lookup. A fresh create with an existing key and identical
kind and name returns the current Space, including closed state. A different
kind or name yields `client_key_conflict`. Replaying an original create
returns the original snapshot.

Only work spaces can close. The exact catalog revision is required.
Unfinished live tasks block closure, including tasks in backlog or with
missing status. Closing frees one open-space slot and preserves the
space's notes and key. Closing an already closed work space with its current
revision returns its existing Space. Closure is permanent. Read closed
spaces with `include_closed: true` wherever the method offers it.

For example, an owner can create a work space with these arguments:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","client_key":"release-review","kind":"work","name":"Release review","idempotency_key":"b3d81ab3-6dd1-4124-b033-fe0e98715676"}
```

When the space's tasks are finished, use the actual Space ID and revision
to close it:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000004","expect_revision":1,"idempotency_key":"1fb13cab-b9f4-4a2d-b74a-1b7eb8c31304"}
```

The catalog orders results by creation and includes open and closed spaces
by default. A scan captures a creation ceiling on its first page and applies
filters to each page's current view. Continue with the same filters and
limit. A new scan picks up newer spaces. Look up General using
`memory_v1_space_list`:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","client_key":"general"}
```

```json
{"ok":true,"data":{"items":[{"space_id":"sp_00000000000000000000000000000003","client_key":"general","kind":"durable","name":"General","state":"open","revision":1}],"next_cursor":null,"truncated":false}}
```

## Point reads and batches

| Method | Required | Optional and defaults | `data` |
| --- | --- | --- | --- |
| `memory_v1_note_get` | `space_id`, `note_id` | `revision` defaults to the current revision. `include_closed` defaults to false. `source_spaces` is an array of 1–7 distinct additional Space IDs, excluding the primary space. Omission selects only the primary space. | Note |
| `memory_v1_note_add_batch` | `space_id`, `idempotency_key`, `items` | None at top level | `{items: BatchItemReceipt[]}` |
| `memory_v1_note_update_batch` | `space_id`, `idempotency_key`, `items` | None at top level | `{items: BatchItemReceipt[]}` |

A Note has `space_id`, `note_id`, `revision`, `current_state: string`,
`category: string`, `title: string`, `body: string`, `fields: object`,
and `published_from` (array of [provenance entries](#publication-and-withdrawal)).
The primary `space_id` selects the note. Additional spaces only expand the
visibility of direct provenance. Validate all selected spaces, including
closed sources, by using their catalog IDs and the appropriate
`include_closed` flag. The note must belong to the primary space.
An exact read returns retained revision content and today's lifecycle state
(`active`, `unverified`, `superseded`, `forgotten`, or `withdrawn`).
History that cannot be read yields `revision_unavailable`; a missing or
wrong-space note yields `not_found`. A point read exceeding
`max_note_bytes` returns `note_too_large`.

Both batches execute in array order with 1–20 items, unique per-batch
`key` strings, and one open target space. The compact UTF-8 array may
occupy up to 196,608 bytes. The entire batch and its receipt commit
atomically. Each BatchItemReceipt has `key: string`, `space_id`,
`note_id`, `revision`, and `deduplicated: boolean`, in input order.

| Item | Required | Optional and defaults |
| --- | --- | --- |
| Add | `key`, `note` (draft) | `on_duplicate`: `reject` (default), `create`, or `return_existing`. |
| Update | `key`, `note_id`, `expect_revision`, and at least one of `title`, `body`, `fields` | The other patch fields, whose omission preserves their current values. |

New batch additions start `active`. Add's `reject` refuses a live match of the category and normalized title
and body in the target space. `create` writes an independent record
subject to tracker ID uniqueness and other constraints. `return_existing`
returns a single equivalent match as `deduplicated: true`, refuses an
ambiguous or materially different match, and creates a record when there is
no match. Equivalence includes prepared content, lifecycle state, category
fields, tracker ID, and other stored metadata such as labels and links.

Update needs a live head and each target ID must occur at most once.
`fields` patches individual fields of the stored category. Removing an
optional field uses null. Any supplied object-valued field replaces that
field wholesale. Category and tracker ID are outside the patch shape.
Update receipts carry `deduplicated: false`. An unchanged head can retain
its revision. A changed head can skip revision numbers after undo has
restored earlier content. Adds, patches, and publications are checked
against the full point-read size bound before commit, allowing room for all
direct evidence, the longest lifecycle spelling, and a 19-digit revision.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9","items":[{"key":"task-1","note":{"category":"task","title":"Review release notes","body":"Compare the draft to the current behavior.","fields":{"priority":"p1"}}}]}
```

```json
{"ok":true,"data":{"items":[{"key":"task-1","space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":1,"deduplicated":false}]},"replayed":false}
```

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","idempotency_key":"932cda75-4767-4895-8ac4-f069ce98da1f","items":[{"key":"task-1","note_id":"note-42","expect_revision":1,"fields":{"status":"in_progress","priority":null}}]}
```

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":1}
```

```json
{"ok":true,"data":{"space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":1,"current_state":"active","category":"task","title":"Review release notes","body":"Compare the draft to the current behavior.","fields":{"status":"open","priority":"p1"},"published_from":[]}}
```

### Draft and category fields

A draft has required `category`, `title`, and `body` strings, optional
`fields` (object, defaults to empty before category defaults), and
optional `external_id` (tracker ID, 1–64 bytes without whitespace or
control characters, subject to redaction checks). Tracker IDs are unique
across the workspace among live and withdrawn records. Titles collapse
whitespace; bodies and text fields are trimmed. Use nonblank values and
the discovery limits, which apply to normalized, redacted text. A draft can
contain only the category fields below. Enum spellings are exact and
case-sensitive. All fields are optional except those listed as required.
Defaults apply to add and publish.

| Category | Text fields | Other field types and defaults | Required fields |
| --- | --- | --- | --- |
| `fact` | `source_hint` | — | — |
| `decision` | `decided_at`, `rationale`, `alternatives` | `status`: `accepted` (default), `rejected`, `proposed`. `decided_by`: `owner`, `orchestrator`, `agent`. | — |
| `convention` | — | `strength`: `must`, `should` (default). | — |
| `gotcha` | `symptom`, `trigger`, `workaround` | `severity`: `low`, `med`, `high`. | — |
| `howto` | `command`, `verified_at`, `verified_by`, `prereqs` | — | — |
| `todo` | — | `status`: `open` (default), `done`. | — |
| `task` | `assignee` | `status`: `backlog`, `open` (default), `in_progress`, `blocked`, `done`, `cancelled`. `priority`: `p0`, `p1`, `p2`, `p3`. `parent`: note ID of an existing task in this space, subject to cycle checks. | — |
| `document` | `summary` (max 300 scalars) | `doc_kind`: `plan`, `research`, `analysis`, `review`, `spec`. `status`: `draft` (default), `current`, `superseded`. | `doc_kind`, `summary` |

Document bodies are Markdown with validated `mem:` links. Note links
in those bodies resolve in the same space. Invalid links return
`invalid_arguments` through v1. The draft shape excludes explicit
labels, links, authorship, and a lifecycle override. See
[Documents](notes.md#documents) for body references and derived links.

Existing `experiment` notes can be read and patched. Their required
text fields are `subject`, `hypothesis`, `code_version`, `dataset_id`,
`dataset_version`, `period_start`, `period_end`, `methodology`,
`limitations`, and `verdict`. Optional text fields are `market_regime`
and `cost_model`. Required object fields are `parameters` (arbitrary
JSON object, use `{}` for no parameters) and `metrics` (nonempty map
from safe names to `{value: number, unit: string, source: string,
cost_basis?: "before_costs" or "after_costs"}`). A metric source must match a
retained `run`, `report`, or `source` link. When supplied, use one of the
listed strings for `cost_basis`; the metric decoder also accepts null as
absent. An `after_costs` metric requires an explicit `cost_model` including
fees. Identity fields `subject`, `code_version`, `dataset_id`,
`dataset_version`, and `market_regime` use single-line identifiers up to
128 bytes and the configured field bound. Code and dataset versions must
identify immutable inputs. The increasing UTC interval uses matching
precision at both endpoints (`YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SSZ`).
Creation through add or publish is unavailable because experiments require
evidence links. [Experiment notes and handoff](notes.md#experiment-conflicts-and-handoff)

## Scoped retrieval

All three methods require `spaces`, an ordered array of 1–8 distinct
Space IDs. They accept `include_closed` (false by default),
`limit_per_space` (integer 1–50, default 10), and the continuation pair
`cursor: string` and `space_id` (one member of `spaces`). Supply both
continuation fields or omit both. Validation covers the full space selection
before any section is returned.

| Method | Additional required | Other optional fields and defaults | Order inside a section |
| --- | --- | --- | --- |
| `memory_v1_note_list` | None | `category` filter (a category from the draft table or `experiment`), `status` and `label` filters (nonblank strings, max 64 scalars each). Omission applies no filter. Status is trimmed; label is trimmed and ASCII-lowercased. | Note creation order, bounded by the initial creation ceiling. Filters apply to each page's current view. |
| `memory_v1_search` | `query`: nonblank string, max 1024 scalars | `mode`: only `lexical`, the default | Lexical relevance (FTS5 BM25), then ascending note ID. |
| `memory_v1_brief` | None | `budget_bytes`: integer, default 32,768, max 131,072, min 1024 times the length of `spaces`. | Most recently updated first, then descending note ID. |

All three return `data: {sections: Section[]}`. The first page has one
section per space, in request order, including empty sections.
Continuation returns only the named section. All include live notes
(`active` and `unverified`). A Section has `space_id`,
`items: SectionItem[]`, `next_cursor: string or null`, and
`truncated: boolean`. A search Section also has `mode: "lexical"`
and `lag: "current"` because it reads the notes store directly.

A SectionItem has `space_id`, `note_id`, `revision`,
`current_state: string`, `category: string`, `title: string`,
`fields: object`, `excerpt: string`, `truncated: boolean`,
`published_from` (array of up to two provenance entries), and
`published_from_truncated: boolean`. A typed parent or note-valued
metric source outside the selection or missing from the store is
represented by `{"outside_selection":true}`. Item `truncated` indicates
clipped text or omitted fields. The provenance flag tracks clipped
provenance separately. Use point reads for complete content.

Each method divides its compact items byte budget evenly across the original
selection, including during continuation. List and search use 131,072 bytes.
The budget covers section item arrays and excludes the enclosing result
metadata. Page `truncated: true` means more items exist and
`next_cursor` carries a continuation. A null cursor marks exhaustion.
The cursor is an opaque string of up to 2048 bytes, bound to the workspace,
store generation, local UID, method, and request filters and limits.
For section reads, preserve the entire ordered selection and send its
continuation token with the corresponding `space_id`. Each token expires
one hour after issue. Ranked search or brief data can become stale before
expiry. Restart the scan on `stale_cursor`. A malformed cursor or changed
binding yields `invalid_arguments` when the request otherwise passes
selection and store checks.

List in-progress tasks with `memory_v1_note_list`:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","spaces":["sp_00000000000000000000000000000003"],"category":"task","status":"in_progress"}
```

Read a short two-space brief with `memory_v1_brief`:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","spaces":["sp_00000000000000000000000000000003","sp_00000000000000000000000000000004"],"budget_bytes":4096}
```

Search General with `memory_v1_search`:

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","spaces":["sp_00000000000000000000000000000003"],"query":"release notes","limit_per_space":5}
```

```json
{"ok":true,"data":{"sections":[{"space_id":"sp_00000000000000000000000000000003","items":[{"space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":2,"current_state":"active","category":"task","title":"Review release notes","fields":{"status":"in_progress"},"excerpt":"Compare the draft to the current behavior.","truncated":false,"published_from":[],"published_from_truncated":false}],"next_cursor":null,"truncated":false,"mode":"lexical","lag":"current"}]}}
```

## Publication and withdrawal

| Method | Required | Optional and defaults | `data` |
| --- | --- | --- | --- |
| `memory_v1_note_publish` | `source: {space_id, note_id, expect_revision}`, `target_space_id`, `content` (draft), `idempotency_key` | `include_closed` (false), `verified` (boolean, false), `on_duplicate` (`reject`, default, `create`, or `return_existing`). With `return_existing`, require `target_note_id` and `expect_target_revision`. Omit both target pins for other policies. | `{space_id, note_id, revision, deduplicated: boolean, published_from: [{space_id, note_id, revision}]}` |
| `memory_v1_note_withdraw` | `space_id`, `note_id`, `expect_revision`, `idempotency_key` | None | `{space_id, note_id, revision, current_state: "withdrawn"}` |

Publish pins an exact live source head and writes the supplied draft in a
different open durable space, including General. `include_closed: true`
allows a closed source space. A new publication defaults to `unverified`.
`verified: true` requires the authenticated owner and selects `active`.
An `active` lifecycle value alone does not establish owner verification.
The target stores the supplied content and a pinned source edge. The source
keeps its text, category fields, labels, links, and attachments.

With `reject` or `create`, publication follows the corresponding add
policy. The pinned `return_existing` policy requires the nominated
target's exact live head and a unique equivalent match in the target space,
including lifecycle state. A new direct attachment advances the target
revision. Attaching the same exact pin again leaves the revision unchanged.
`deduplicated` is true in both reuse cases. A target revision can retain
up to 32 direct attachments. The publish receipt always names just the
one supplied immediate source and its revision.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","source":{"space_id":"sp_00000000000000000000000000000004","note_id":"note-51","expect_revision":1},"target_space_id":"sp_00000000000000000000000000000003","content":{"category":"fact","title":"Release notes reviewed","body":"The draft matches the checked behavior."},"idempotency_key":"196ffced-6e62-4320-96db-e2bef2676db9"}
```

```json
{"ok":true,"data":{"space_id":"sp_00000000000000000000000000000003","note_id":"note-52","revision":1,"deduplicated":false,"published_from":[{"space_id":"sp_00000000000000000000000000000004","note_id":"note-51","revision":1}]},"replayed":false}
```

Withdraw checks the exact live head in an open space, advances its revision,
and excludes it from retrieval. Earlier revisions remain readable with
`current_state: "withdrawn"`. A work-space task must be `done` or
`cancelled` first. A fresh key cannot withdraw an already inactive head.
Withdrawal is available for an oversized legacy note with a known current
revision. Withdrawn records retain workspace capacity and tracker ID
reservations until authorized disposal. For General undo and the legacy
forget distinction, see [Withdrawal and storage capacity](notes.md#withdrawal-and-storage-capacity).

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","note_id":"note-52","expect_revision":1,"idempotency_key":"d46adfbf-a208-420f-9a9a-ea0ed7c69d8e"}
```

```json
{"ok":true,"data":{"space_id":"sp_00000000000000000000000000000003","note_id":"note-52","revision":2,"current_state":"withdrawn"},"replayed":false}
```

### Reading multi-hop provenance

The `published_from` in a point or section read is an array of direct
entries for the displayed revision. It is empty when there are no edges.
A visible entry has `space_id`, `note_id`, `revision` (exact source
pin), `target_revision` (revision that attached this pin), and
`needs_recheck: boolean`. When the displayed revision differs from
`target_revision`, the displayed revision inherited the edge. Edges
from unselected spaces collapse to one trailing
`{"outside_selection":true}` stub when room permits. Point reads return
up to 32 entries. Section items return up to two and indicate truncation
with `published_from_truncated`.

`needs_recheck` can reflect a changed head, missing revision, inactive
source, explicit review or triage of the same head, or a stale ancestor.
To inspect a visible edge, point-read its exact note and revision using its
space as the primary `space_id`, the same workspace and store generation,
and explicit additional `source_spaces` as needed. Check returned
identity and revision, then repeat for each visible edge. Track visited
triples of space, note, and revision so an ancestral pin shared by
multiple paths counts once. Treat hidden, truncated, unavailable or
flagged branches as incomplete evidence until resolved. Intermediate
publications that share a root do not provide independent corroboration.

## Errors and write recovery

Application failures use stable codes and safe details. They carry
neither submitted note content nor storage diagnostics. Details can
include `item_key: string` for a validated failing batch key,
`current_revision` for a conflict, `note_id` for a permitted duplicate
within the selected space, or `count: integer` for unfinished tasks.
Details may be empty.

```json
{"ok":false,"error":{"code":"revision_conflict","retryable":false,"details":{"item_key":"task-1","current_revision":2}}}
```

| Code | Meaning and recovery |
| --- | --- |
| `invalid_arguments` | Shape, range, category validation, reference validation, or cursor binding failure. Correct the request after a definitive refusal. |
| `invalid_selection` | Workspace or space selection could not be resolved or is invalid for this operation. Rediscover and choose explicitly. |
| `store_mismatch` | Wrong store generation or store binding. Stop recovery and reconcile with the original store. |
| `forbidden` | Local peer, owner authorization, policy, or lifecycle operation disallows this call. |
| `space_closed` | A selected space is closed and this call requires it open. Read with `include_closed` where allowed. |
| `not_found` | Note is absent in the primary space, or the operation requires a live head and the note is inactive. |
| `revision_unavailable` | Exact revision data is unavailable. A write pin requires retained evidence at the pinned head. |
| `revision_conflict` | An expected note or space revision differs from the current revision. Read current state before creating a new intent. |
| `duplicate` | Duplicate policy refused to create or reuse a record. Inspect the selected record if an ID is supplied. |
| `external_id_conflict` | Workspace tracker ID is already reserved. Details omit holders in other spaces. |
| `client_key_conflict` | The catalog key already has a different kind or name. |
| `open_tasks` | Unfinished work-space tasks block closure or withdrawal. The response includes `details.count`. |
| `note_too_large` | Content or the full point payload exceeds a size bound. |
| `quota_exceeded` | A workspace, rate, open-space, or evidence attachment limit was reached. The response includes no reset timestamp. |
| `stale_cursor` | Authenticated continuation expired or ranked data changed. Start over from the first page. |
| `idempotency_mismatch` | The original caller's key is bound to another method or normalized intent. Reconcile against the original request. |
| `result_unavailable` | The receipt cannot be used, for example when it belongs to another UID or its fingerprint or result format cannot be recovered. Stop automatic recovery. |
| `busy`, `unavailable` | Contention or temporary service failure. Use a bounded retry with backoff and the same write intent. |
| `unsupported_feature` | An incompatible method or resident contract reached the service. Check discovery and version pairing. A tool name absent from the bridge catalog can instead fail at the MCP layer. |

Only `busy` and `unavailable` have `retryable: true`. See [checkpoint recovery](#checkpoint-recovery) for checkpoint-specific cases. For an interrupted
or malformed write reply, reconnect as the same local UID and confirm the
original canonical workspace, store generation, and required API method.

### Write recovery

Persist the full method, arguments, and UUIDv4 before sending a write.
The key is unique across v1 notes mutations in a notes store, including
across UIDs. [Checkpoint receipts](#checkpoint-recovery) use a separate
namespace.
Replay the original method and arguments, including the same idempotency
key and generation. A matching replay returns the original `data` with
`replayed: true`, even after subsequent edits, space closure, or note
withdrawal. Check current state via a read. If recovery remains
unresolved, retain the saved intent and stop sending new writes for it.
Generation rotation is part of supported offline restore. See
[Store upgrade and migration](migration.md).

The service fingerprints normalized requests using frozen v1 defaults,
with order preserved for arrays. The client can save and replay the
original wire arguments without computing this fingerprint. A definitive
refusal rolls back the attempted write and creates no new receipt.
An existing key remains reserved if replay returns `idempotency_mismatch`
or `result_unavailable`. Older decoders could round numeric literals
differently and cause a fingerprint mismatch across upgrades. Reconcile
the existing intent and revision before attempting any new write.

### Quotas and lifecycle

Metered changes use the resident's per-actor rolling hourly add and
mutation limits, workspace rolling daily add limit, and workspace
capacity. Default limits are 20 adds and 60 mutations per actor per hour,
300 adds per workspace per day, and 5000 capacity-counted notes. Changed
batch items consume quota for their journaled changes. An entirely
unchanged batch, space management request, or unchanged publication
attachment uses one mutation unit for its fresh receipt when metered.
Receipt replay uses no additional quota. A refused batch leaves both
notes and quota unchanged. For migration mode and usage reporting, see
[Bulk writes](notes.md#bulk-writes-migration-mode).

Space closure releases open-space quota while preserving notes and their
capacity usage. A note keeps its space and ID across revisions. Legacy
note interfaces and the General index remain General-scoped. Scoped
retrieval keeps withdrawn notes out of recommendations, and exact
reads preserve their current withdrawal state. [Notes lifecycle](notes.md#withdrawal-and-storage-capacity)

## Checkpoints

Checkpoint tasks are separate from notes and legacy checkpoint heads.
Use a checkpoint task key and both store generation IDs. A selected space,
note ID, or execution claim conveys no checkpoint permission.

### Checkpoint capabilities

Call `memory_v1_capabilities` with `workspace`, `scope: "checkpoints"`,
and the current notes `store_id` from notes capabilities. These are all
the accepted fields in this mode. Archive discovery uses its own
[capability scope](#archive-capabilities).

| Required response field | Type and meaning |
| --- | --- |
| `api_version` | Integer literal `1`. |
| `scope` | String literal `checkpoints`. |
| `store_id` | The current notes generation. |
| `checkpoint_store_id` | Opaque checkpoint generation, matching `^cp_[0-9a-f]{32}$`. |
| `methods` | The two strings `memory_v1_checkpoint_get` and `memory_v1_checkpoint_save`. |
| `can_manage_checkpoints` | Boolean. True for the authenticated checkpoint owner. |

Only this discovery call, made by the checkpoint owner, can provision a
missing checkpoint generation. It checks the current notes store first.
An admitted non-owner can discover an existing checkpoint identity with
the matching notes generation. Discovery supplies no task authority.
An absent store or generation yields `forbidden` for a non-owner.

```json
{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo","scope":"checkpoints","store_id":"db_00000000000000000000000000000007"}}}
```

```json
{"ok":true,"data":{"api_version":1,"scope":"checkpoints","store_id":"db_00000000000000000000000000000007","checkpoint_store_id":"cp_00000000000000000000000000000009","methods":["memory_v1_checkpoint_get","memory_v1_checkpoint_save"],"can_manage_checkpoints":true}}
```

### Task operations

Both methods require `workspace`, `store_id`, `checkpoint_store_id`,
and `task`. Use the exact IDs returned by checkpoint discovery. A malformed
`checkpoint_store_id` is invalid input. The notes ID has the shape
advertised by discovery and is checked against the current notes store.
The task key matches `^[A-Za-z0-9_-]{1,80}$` and must pass
the resident's identifier redaction checks. Both accept optional
`execution` (omit for owner mode, or supply `"self"` or the exact Run
execution ID for worker mode). Run IDs start with `ag-` and contain
1–128 ASCII letters, digits, underscores, or hyphens in total, including
the prefix. Use the actual ID from Run. Explicit null is invalid.

| Method | Additional required arguments | Required `data` fields |
| --- | --- | --- |
| `memory_v1_checkpoint_get` | None | `task: string`, `revision` (positive integer), `saved` (draft), `current` (observations). |
| `memory_v1_checkpoint_save` | `expect_revision` (integer 0–9223372036854775806), `idempotency_key` (UUIDv4), `draft` (object below) | `task: string`, `revision` (positive integer). Write success also includes top-level `replayed: boolean`. |

On a private socket without allowed peers, the resident UID owns
checkpoints. On a shared socket, the configured
`service.checkpoint_owner_uid` must be an admitted UID distinct from the
resident UID. Checkpoint ownership is separate from note-space
management. An owner who supplies `execution` uses worker mode. Worker
mode requires Linux with Run source support and verification of the
socket peer's live Run ancestry, workspace membership, and assignment to
an existing task. The supplied claim must match the verified execution
unless it is `"self"`. The proposed assignee must match the verified
execution.

Only an owner can create, using `expect_revision: 0`. Owner save and
replay require the assignee to be currently visible in that workspace's
Run source. Owner GET can return an authorized saved draft when Run is
unavailable. The assignment is immutable through this API. Every fresh
save replaces the full draft and increments the revision by one, even if
the draft is unchanged. Omitted arrays become empty on replacement.

GET opens existing checkpoint storage for reading and reconciles evidence at
request time. GET and SAVE require an existing current-schema notes store.
Neither initializes or migrates either store, writes notes, transfers
legacy checkpoint data, or appends a lifecycle capture. The checkpoint
generation binds the registered workspace and root, and each task head
pins the notes generation. A fresh discovery after a notes restore cannot
make an older task head valid against the new notes generation.

### Draft fields

| Field | Save requirement and shape |
| --- | --- |
| `goal` | Required nonblank single-line string, max 600 UTF-8 bytes. |
| `stage` | Required nonblank single-line string, max 240 UTF-8 bytes. |
| `assignee` | Required exact Run execution ID. |
| `runs` | Optional array of objects. Each has required `id` (exact Run execution ID) and optional Boolean `review_required` (default false). IDs must be unique within the array. |
| `experiments` | Optional array of unique canonical note IDs with at most 18 digits. See [common types](#common-arguments-and-types). |
| `links` | Optional array of objects with required `kind: "report" or "file" or "note"` and `reference: string` of up to 256 UTF-8 bytes. Each kind/reference pair must be unique. |
| `remaining_checks` | Optional ordered array of nonblank single-line strings, each up to 240 UTF-8 bytes. |

The four arrays default to `[]` and each allows 0–8 items. The compact
JSON encoding of the sanitized draft, including defaults, must fit in
16,384 UTF-8 bytes. Goal, stage, and checks are trimmed and redacted,
with the byte bounds applied before and after sanitation. Control
characters are disallowed. IDs and references must pass redaction checks.
Only run entries carry `review_required`.

A report reference is a Run ID. A note reference is a canonical note ID.
A file reference uses `repo@full-commit:path` with a 40- or 64-digit hex
commit, a valid eligible path, and no line or part suffix. Save validates
the syntax of these references. Retrieval checks their availability.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","checkpoint_store_id":"cp_00000000000000000000000000000009","task":"review-demo","expect_revision":0,"idempotency_key":"79f1b062-da80-41b5-ade8-4dec3d04fddf","draft":{"goal":"Review the approved outcome","stage":"Verify","assignee":"ag-synthetic","runs":[{"id":"ag-synthetic"},{"id":"ag-second","review_required":true}],"links":[{"kind":"note","reference":"note-42"}],"remaining_checks":["Review the approved checklist."]}}
```

```json
{"ok":true,"data":{"task":"review-demo","revision":1},"replayed":false}
```

### Checkpoint read data

`saved` has the draft's three strings and all four arrays, including
`review_required: boolean` on every saved run entry. `current` has
required `checked_at_ms` (integer Unix milliseconds) and the three arrays
below, each containing up to eight observations in draft order.

| Array | Required fields per entry |
| --- | --- |
| `runs` | `id: string`, `status: string`, `report: string or null`. A report value is the exact execution ID when an eligible indexed report is available. |
| `experiments` | `id: string`, `status: string`, `revision: integer or null`. A found note can retain its revision when a dependency check results in `unknown`. |
| `links` | `kind: "report" or "file" or "note"`, `reference: string`, `available: boolean`. |

The advertised status values are `completed`, `active`, `review`,
`recorded`, and `unknown`. Run observations use `completed` for verified
terminal success without a review flag, `review` for terminal success
with that flag or finished failure, timeout, cancellation, or loss, and
`active` for verified live starting or running executions. Otherwise
they use `unknown`. Experiment observations use `recorded` for active,
non-stale evidence without unresolved dependency warnings, `review` for
evidence needing review, and `unknown` when current evidence cannot be
established. Experiment and note lookup is confined to General.
Run evidence is filtered by current workspace membership and exclusions.
Missing Run or index evidence produces unknown observations, null report
references or unavailable links as applicable. A note link reports
availability only. Its shape omits note content and revision. The compact
structured checkpoint result must be smaller than 261,120 UTF-8 bytes.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","checkpoint_store_id":"cp_00000000000000000000000000000009","task":"review-demo"}
```

```json
{"ok":true,"data":{"task":"review-demo","revision":1,"saved":{"goal":"Review the approved outcome","stage":"Verify","assignee":"ag-synthetic","runs":[{"id":"ag-synthetic","review_required":false},{"id":"ag-second","review_required":true}],"experiments":[],"links":[{"kind":"note","reference":"note-42"}],"remaining_checks":["Review the approved checklist."]},"current":{"checked_at_ms":1797552000000,"runs":[{"id":"ag-synthetic","status":"completed","report":null},{"id":"ag-second","status":"review","report":null}],"experiments":[],"links":[{"kind":"note","reference":"note-42","available":true}]}}}
```

### Checkpoint recovery

Save commits the head and minimal task/revision receipt atomically in the
checkpoint store. Its UUID namespace spans tasks and callers in that
store and is independent of the notes receipt namespace. Replay checks
the local UID, owner mode or verified execution, and the original
intent. Preserve the exact arguments, including the `execution` spelling.
Changing between `"self"` and the explicit ID changes the fingerprint
even when both resolve to the same worker. Fingerprinting normalizes UUID
case and fills default arrays and per-run review flags. It preserves
authored text before redaction, array order, and both store IDs.

Authorization and generation checks precede receipt lookup. For task
operations, a non-owner omitting `execution` is refused immediately.
Worker verification and assignment checks precede comparison of the
supplied generation IDs once the stores are open and their bindings are
readable. Save also checks proposed assignment and owner visibility
before receipt lookup. Receipt checks precede the current-revision
comparison. A replay returns the original revision after later saves,
provided the current authorization and both generation bindings pass.

| Result | Checkpoint behavior |
| --- | --- |
| `invalid_arguments` | Malformed shape, selector, draft, or size. Draft syntax and bounds are validated before task store access. |
| `invalid_selection` | The requested workspace could not be selected. |
| `forbidden` | Access, notes policy, worker verification, visibility, or assignment check failed. A worker querying an unknown or unassigned task receives this code. |
| `store_mismatch` | The notes or checkpoint generation or registration binding differs. Stop replay on either generation change. |
| `not_found` | Authorized GET found no task, or owner save used a positive expected revision for a missing task. |
| `revision_conflict` | Fresh save targets an existing task at the wrong revision. Only an authorized task conflict includes `details.current_revision`. |
| `idempotency_mismatch` | Same receipt principal and operation key, different fingerprint. |
| `result_unavailable` | Missing generation for an owner task call, unreadable or outdated required storage, unusable receipt, another receipt principal, or oversized result. |
| `busy` | Lane or SQLite contention. The checkpoint service marks this code retryable. |
| `unsupported_feature` | Unsupported contract. |

The bridge can also report retryable `unavailable` if the resident is
absent. After an interrupted save, rediscover both generations as the
original caller and resend only the saved intent under the same key.
Use GET for current state. If authority, a generation, or the receipt
cannot be recovered, stop automatic replay. Notes and checkpoints use
independent transactions. If an application writes both, recover each
commit separately. For private and shared resident setup, see
[checkpoint ownership configuration](notes.md#experiment-conflicts-and-handoff).

## Archive reads

Step 5 makes archive reads available to local MCP stdio clients.
Start `agent-memory mcp --structured --api-v1 --conversations-config PATH`
with the intended private archive client configuration. The MCP catalog
lists all four archive tools even without that flag. Use archive
capabilities to determine the connected client's grants. This path uses
the configured archive client and an explicit workspace and session.
It has no chat metadata requirement and no legacy fallback. Notes and
checkpoint permissions and store IDs confer no archive grant. See the
[conversation archive runbook](conversations.md#enable-typed-memory-v1-archive-reads) for private client setup.

### Archive capabilities

Call `memory_v1_capabilities` with exactly `workspace` and
`scope: "archive"`. Its read-success `data` has the following fields.

| Field | Type and meaning |
| --- | --- |
| `api_version` | Integer literal `1`. |
| `scope` | String literal `archive`. |
| `workspace` | String identifying the configured workspace. |
| `methods` | Array of granted full tool names from the table below. |
| `sources` | Array of supported [source coverage entries](#archive-pages-and-coverage). It advertises source support without disclosing records. |
| `limits` | Object with integer fields `max_items: 50`, `max_query_bytes: 512`, `cursor_ttl_seconds: 3600`, and `max_page_bytes: 98304`. |

```json
{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo","scope":"archive"}}}
```

This example shows discovery with a session-scoped grant. Step 5
advertises all four supported sources regardless of enrollment or stored
rows.

```json
{"ok":true,"data":{"api_version":1,"scope":"archive","workspace":"demo","methods":["memory_v1_transcript","memory_v1_recall","memory_v1_restore"],"sources":[{"source":"native","messages":"unknown","tool_calls":"not_captured","tool_results":"not_captured"},{"source":"run","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"},{"source":"pool","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"},{"source":"bridge","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"}],"limits":{"max_items":50,"max_query_bytes":512,"cursor_ttl_seconds":3600,"max_page_bytes":98304}}}
```

### Methods and authority

| Method | Required arguments | Item type and traversal |
| --- | --- | --- |
| `memory_v1_sessions` | `workspace` | One `{session: string}` per session with an authorized row. Requires owner-wide listing authority. |
| `memory_v1_transcript` | `workspace`, `session` | Event parts from the exact session, in ascending ingestion traversal. |
| `memory_v1_recall` | `workspace`, `session`, `query` | Event parts from the exact session selected by a literal case-sensitive substring match on event text. |
| `memory_v1_restore` | `workspace`, `session` | Read-only context reconstruction with the same ascending ingestion traversal as transcript. |

All four methods accept optional `limit` (integer 1–50, default 20) and
`cursor` (omit on the first request). The workspace must match the private
client configuration and any explicit CLI `--workspace` selection. A
mismatch returns `forbidden` before the bridge contacts the archive. `session` must be a nonblank string of at most
512 UTF-8 bytes with no control characters. Its untrimmed value is used
for the exact match. `query` must occupy 1–512 UTF-8 bytes and contain
non-whitespace. It has no operators, wildcards, or semantic expansion.
Transcript, recall, and restore also accept optional `from_ms`
(inclusive) and `until_ms` (exclusive) event-time bounds. Each is a
signed Unix millisecond JSON integer from −9007199254740991 through
9007199254740991. Omit either bound to leave that side unbounded.
Explicit null, a reversed interval, or equal bounds returns
`invalid_arguments`. Session enumeration rejects both fields.

With either bound present, events with unknown times are excluded.
The filter preserves ascending ingestion traversal and the same
ingestion high-water mark. The output shape is unchanged, and
`coverage.range: "authorized_scan"` describes the scan under the
requested filters. Send only fields accepted by the method, omitting
unused optionals including an absent cursor.

Use a session the application already knows when its grant is restricted
to that session. Enumeration requires an explicit `read_v1` owner-wide
grant. An archive service forwards only authorized rows under its current
project and row rules. A configured archive client must pass the peer UID
and token checks, the startup `permissions = ["read_v1"]` grant, and the
current policy grant for `op: "read_v1"`. Use an exact `session` in that
grant, or `owner_wide: true` for enumeration. An owner-wide grant also allows the three exact-session methods. Legacy `read` grants do
not confer v1 access. The bridge handles the private capability via its
configuration. Keep tokens out of MCP arguments and logs.

Restore returns captured context for the consumer. It changes no archive
state and does not start or resume an execution.

### Archive pages and coverage

All four methods return the following read-success `data`.

| Field | Type |
| --- | --- |
| `items` | Array of session items or event parts, depending on the method. |
| `next_cursor` | Required opaque string, or null at the end of the walk. A missing field is a malformed response. |
| `coverage` | Object with `sources` (source coverage array), `known_gaps: null` (gaps are unassessed in Step 5), `order: "ingest_or_reconstructed"`, and `range: "authorized_scan"`. |

Each source coverage entry has `source` (`native`, `run`, `pool`, or
`bridge`) and `messages`, `tool_calls`, and `tool_results` coverage
values. Values are `unknown` when coverage is unassessed, `partial` for
known omissions, or `not_captured` for event types the source did not
capture. The current service reports `unknown` except for native tool calls and
results, which it reports as `not_captured`. A native
message may identify its source generically as `native` if its host is
uncertain. Use the coverage fields independently of the page length.
`authorized_scan` describes the range the service can scan under the
current grant. A null cursor marks exhaustion of that walk. Neither
establishes complete capture or original causal order.

| Event part field | Type and meaning |
| --- | --- |
| `event_id`, `session` | Strings. An event keeps its ID across parts. |
| `source`, `kind` | Strings. Source uses the vocabulary above. Kind is `unknown` when the service cannot classify it. |
| `event_time_ms` | Signed 64-bit Unix milliseconds or null if unavailable. The current service emits the stored timestamp. |
| `author` | String or null. The current service exposes the actor labels `agent` and `owner`, and returns null for other actors. |
| `text` | String containing a UTF-8-safe part of event text. |
| `offset_bytes` | Nonnegative integer byte offset within that event's UTF-8 text. |
| `more` | Boolean. True if the event has text after this part. |

Use `event_id` and `offset_bytes` to assemble parts, including parts
on different pages. A nonzero offset is allowed only on the first item
of a cursor request. If assembling an event from an earlier page, check
that the next part has the same event ID and starts at the preceding
offset plus that part's UTF-8 text length. The bridge validates the shape
of each page. The consumer verifies continuity across pages before
using an assembled event. `more` describes the event, while
`next_cursor` describes the page walk. An
event part with `more: true` must be the final item on the page and
requires a non-null `next_cursor`. A partial event at EOF is malformed.
The compact `data` page cap is 98,304 bytes (96 KiB), which can stop
the page before its item limit. The entire compact archive envelope
is capped at 131,072 bytes (128 KiB).

```json
{"workspace":"demo","session":"review-demo","from_ms":1797552000000,"until_ms":1797638400000,"limit":20}
```

One possible `memory_v1_transcript` response for that synthetic session:

```json
{"ok":true,"data":{"items":[{"event_id":"demo-event-1","session":"review-demo","source":"native","kind":"message","event_time_ms":1797552000000,"author":null,"text":"Review the approved checklist.","offset_bytes":0,"more":false}],"next_cursor":null,"coverage":{"sources":[{"source":"native","messages":"unknown","tool_calls":"not_captured","tool_results":"not_captured"},{"source":"run","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"},{"source":"pool","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"},{"source":"bridge","messages":"unknown","tool_calls":"unknown","tool_results":"unknown"}],"known_gaps":null,"order":"ingest_or_reconstructed","range":"authorized_scan"}}}
```

### Archive pagination and errors

Continue with the returned cursor and the same method, workspace,
effective limit, session, query, and event-time bounds wherever present. A cursor must be
nonempty ASCII of at most 256 bytes. Its contents are opaque. The
one-hour expiry applies to the whole walk and does not renew with each
page. The first page fixes the ingestion high-water mark. Later ingested
events are outside the walk even if they carry earlier event timestamps.
Each page checks current authorization and row proofs. A continuation
can omit rows that were revoked after the previous page. If a split
event's saved position can no longer be resumed, the service returns
`stale_cursor`. An archive service restart also invalidates existing
cursors.

Continue with every non-null cursor even when `items` is empty. The
scan can reach its work budget before finding an authorized match.
For a transcript continuation, copy the exact token in place of
`SERVER_CURSOR` below.

```json
{"workspace":"demo","session":"review-demo","from_ms":1797552000000,"until_ms":1797638400000,"limit":20,"cursor":"SERVER_CURSOR"}
```

| Code | Meaning and recovery |
| --- | --- |
| `archive_disabled` | The bridge started without `--conversations-config`. |
| `invalid_arguments` | Malformed request or cursor type or shape. Correct the input. |
| `forbidden` | The peer, workspace, operation or exact session is outside the current grant. |
| `stale_cursor` | Cursor contents are invalid for this walk or the walk expired. Start a new authorized walk without the cursor. |
| `unsupported_feature` | The archive store has not been upgraded for this read contract. |
| `result_unavailable` | The explicit configuration path is missing or unusable, its archive service is unreachable, or the backend reply is missing, malformed or incompatible. |
| `busy` | Read lane, archive lease or storage contention, or pending forget-ledger recovery. Use a bounded retry with backoff. |

The archive uses the [common v1 error envelope](#discovery-and-envelopes)
with empty error details. Only `busy` is retryable.
After a lost or malformed reply, reconnect as needed, confirm archive
capabilities, and repeat the same read and cursor. These calls use no
operation key. Deduplicate any previously processed page items by session
for enumeration, or by event ID and byte offset for event parts. If the
walk has expired, restart under the same authorization and treat the
new walk as a fresh scan.
