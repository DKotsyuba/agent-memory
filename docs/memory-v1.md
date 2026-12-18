# Memory v1 for local applications

This guide describes the local Memory v1 integration over MCP stdio.
The protocol is language-neutral. Use the [method reference](memory-v1-reference.md)
for individual schemas and the [TypeScript integration guide](memory-v1-typescript.md)
for a TypeScript walkthrough.

## Connect from a local application

Use a local `agent-memory` binary with v1 support, a configured resident
reachable through its Unix socket, and a registered workspace. The account
that starts the bridge needs permission to use the socket and the workspace.
For setup, see [workspace registration](workspaces.md) and [resident setup](resident.md).

Spawn the executable directly with an argument array and pipe stdin and stdout.
Use the intended service configuration and socket when more than one resident
is available.

```sh
agent-memory --service-config "$MEMORY_CONFIG" mcp --structured --api-v1 \
  --socket "$MEMORY_SOCKET"
```

Send one compact UTF-8 JSON-RPC message per line, terminated by LF. Read
protocol responses from stdout and drain diagnostic stderr separately. Keep
one request in flight for a simple implementation. If using concurrent
requests, correlate each response with its JSON-RPC ID. Use finite deadlines
and close and reap the bridge when it fails or the application exits.

Start with these messages, waiting for the response to each request before
continuing. `notifications/initialized` is a notification and has no response.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"local-app","version":"1"}}}
```

Verify that the `initialize` response selects an MCP protocol the client
supports before sending the notification and discovery request.

```json
{"jsonrpc":"2.0","method":"notifications/initialized"}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
```

Read each tool's `inputSchema` and `outputSchema`. The catalog describes
the bridge, while capabilities describe the connected workspace and scope.
Require the methods your workflow uses in both. The MCP protocol version,
Memory application API version, binary version, and resident socket envelope
version are independent.

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"}}}
```

Every call requires an explicit canonical `workspace`. Default capabilities
and `scope: "notes"` require only the workspace and discover the notes
scope. Read `api_version: 1`, the opaque notes `store_id`, the opaque
`general_space_id`, the enabled full method names in `methods`, and
`can_manage_spaces`. Subsequent notes calls supply the returned `store_id`.
Checkpoint scope discovery also needs the notes `store_id`. It returns
a separate checkpoint generation and its own method subset. The bridge
catalog has 18 tools on Step 5 builds. The notes scope lists 12 methods,
the checkpoint scope lists two, and the archive scope lists the granted
subset of four archive methods.

### Limits and response handling

Note batches accept up to 20 items and 196,608 bytes in the compact UTF-8
`items` array. Read `title_max_chars`, `body_max_bytes`,
`document_body_max_bytes`, and `field_max_bytes` from capabilities.
The raw stdio request limit is 1 MiB per JSON-RPC frame,
including the terminating LF. An oversized raw frame closes the connection
before dispatch.

The compact UTF-8 point-read `data` object is capped at 245,760 bytes
(240 KiB). Adds, updates, and publications are checked before commit with
all direct provenance, the longest lifecycle state, and room for a
19-digit revision number. An oversized mutation or point read returns
`note_too_large` with `retryable: false` and no note content. Withdrawal
remains available for an oversized legacy note.

A correlated JSON-RPC tool response puts the application envelope in
`result.structuredContent`. Use the Boolean `ok` to select the response
shape. A success contains `data`, and a mutation success also contains
Boolean `replayed`.
This example is the full response envelope for adding a task. The MCP
`content` array is for display, while `structuredContent` drives the client.

```json
{"jsonrpc":"2.0","id":4,"result":{"content":[],"structuredContent":{"ok":true,"data":{"items":[{"key":"t1","space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":1,"deduplicated":false}]},"replayed":false}}}
```

An application refusal sets `result.isError: true` and returns
`error.code`, `error.retryable`, and `error.details` inside the structured
envelope. Handle the code fields directly.

```json
{"jsonrpc":"2.0","id":5,"result":{"content":[],"isError":true,"structuredContent":{"ok":false,"error":{"code":"revision_conflict","retryable":false,"details":{"item_key":"t1","current_revision":2}}}}}
```

A JSON-RPC error instead has a top-level `error` and no `result`. For
example, after a failed resident exchange the bridge can return:

```json
{"jsonrpc":"2.0","id":6,"error":{"code":-32603,"message":"The resident did not return a v1 result. The operation outcome is unknown."}}
```

Treat a missing, malformed, or uncorrelated mutation response as unknown.
A top-level internal error can also leave the commit outcome unknown. A
typed refusal from the service conveys the specific application failure.
Ignore new optional response fields. Requests are strict, including
unknown fields, duplicate JSON keys and positional arguments. JSON integer
tokens must fit the signed or unsigned 64-bit range. Experiment parameters
preserve these integers exactly. Decimal and exponent literals must be finite
binary64 values with magnitude below 2^53. Experiment patches store every
`fields.metrics.<name>.value` as binary64, so that bound applies even to
integer metric values. A value of 9007199254740993 in a metric therefore
returns `invalid_arguments` without changing the note or reserving the operation
key. That integer remains exact in a parameter.

## Point reads and batches

The following examples show the tool's `arguments` and
`structuredContent`. Wrap the arguments in a `tools/call` request, as in
the discovery example above.

Add one task with `memory_v1_note_add_batch`. Each batch targets one space and
has a nonempty array of items with unique client item keys. Item keys are 1–64
ASCII letters, digits, or characters from `._:-`. Each note requires
`category`, `title`, and `body` and accepts optional `fields` and `external_id`. New `experiment` notes are unavailable
until the v1 add path supports their links. Authorized reads and patches of
existing experiment notes remain available.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9","items":[{"key":"t1","on_duplicate":"create","note":{"category":"task","title":"Recheck the source","body":"Compare the inputs with the journal.","fields":{"status":"open","priority":"p1"}}}]}
```

```json
{"ok":true,"data":{"items":[{"key":"t1","space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":1,"deduplicated":false}]},"replayed":false}
```

With `memory_v1_note_update_batch`, every item supplies its note ID, positive
`expect_revision`, and at least one of `title`, `body`, or `fields`. The
`fields` object patches individual fields. Omission preserves a value and
explicit null removes an optional field. Updates return the same receipt item
shape as adds, with `deduplicated: false`. A no-op update can return the
expected revision unchanged. A change can skip revision numbers if undo
restored an earlier head and newer revisions remain in history. This example
uses a stale revision.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","idempotency_key":"932cda75-4767-4895-8ac4-f069ce98da1f","items":[{"key":"t1","note_id":"note-42","expect_revision":1,"fields":{"status":"in_progress"}}]}
```

```json
{"ok":false,"error":{"code":"revision_conflict","retryable":false,"details":{"item_key":"t1","current_revision":2}}}
```

Read the current note with `memory_v1_note_get` after a conflict. Both latest
and exact reads require the `store_id` from capabilities. A missing ID returns
`invalid_arguments`, and a stale generation returns `store_mismatch` before
reading the note. An optional `revision` requests that exact version. An unavailable version returns
`revision_unavailable`. A note outside the supplied space returns `not_found`.
Mutations with an invalid space selection return `invalid_selection`.
The required `current_state` string reports the note's current lifecycle state,
even when the fields and content come from an older revision. Use it when
displaying historical data so a withdrawn note never appears active.

```json
{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000003","note_id":"note-42"}
```

```json
{"ok":true,"data":{"space_id":"sp_00000000000000000000000000000003","note_id":"note-42","revision":2,"current_state":"active","category":"task","title":"Recheck the source","body":"Compare the inputs with the journal.","fields":{"status":"in_progress","priority":"p1"},"published_from":[]}}
```

### IDs, retries and recovery

Treat workspace names, store generations, space and note IDs, revisions,
checkpoint task keys and cursors as separate values. Resolve names to IDs
through discovery or space listing. Carry the IDs in your own application
state and do not infer them from display labels or paths. On reconnect,
renegotiate MCP and rediscover the relevant scope before changing data.
Compare the original store generation, and for checkpoints compare both
store generations. A generation mismatch requires explicit reconciliation.

Use a UUIDv4 `idempotency_key` for each new write intent. Save the method,
arguments, and key before sending. A batch commits atomically with its receipt.
When mutation quota is metered, an entirely unchanged batch with a fresh key
uses one mutation unit for its receipt. Replaying an existing intent is free.
If a reply is interrupted, reconnect and rediscover the capabilities as the same
local account. Replay the same method and arguments, including the original key
and store generation. A matching receipt can be returned with `replayed: true`
even after the note advances. Treat the receipt as evidence of the original
write and use a point read for current state. Stop recovery if the store changes
or the result cannot be recovered. On a confirmed revision conflict, read the
current revision before choosing what to do. Follow `retryable` for transient
refusals such as `busy`, with bounded backoff and the same intent. Never replace
an unresolved intent with a fresh key. Keep the saved request and any local
journal private and avoid putting credentials, raw drafts, command history,
or incidental source data in diagnostic logs.

**Retries across a decoder upgrade.** Older versions could round a decimal or
exponent literal differently before computing the receipt fingerprint. A retry
of the same JSON can then return `note_conflict` on a legacy batch or
`idempotency_mismatch` on v1. The original key remains reserved. Stop the
retry and reconcile the committed revision with the saved intent. Do not
generate a replacement key for the retry or automatically recompute the
stored fingerprint.

## Space selection and lifecycle

A workspace has one general space. Resolve its ID through capabilities, or
look up the reserved `general` key through `memory_v1_space_list`. Names are
display labels. Every note belongs to one space for its lifetime. Selection
controls context and does not grant confidentiality, Run authority or owner
access. Legacy clients and the general index continue to see general notes.

Only an authorized resident owner sees `can_manage_spaces: true`. Other
applications use preprovisioned spaces. Capabilities report
`limits.max_open_spaces: 1024` and `open_spaces_remaining`. The limit counts
open non-general spaces. Closing a work space frees a slot, while its notes
remain stored.

- `memory_v1_space_create` takes `client_key`, `kind` (`work` or `durable`),
  `name`, and an operation key in `idempotency_key`. Client keys use the same
  grammar as batch item keys. A name has 1–120 Unicode scalars and no blank-only
  or control content. The key `general` is reserved for catalog lookup.
- `memory_v1_space_list` returns `items`, `next_cursor`, and `truncated` in
  immutable creation order. It includes all states by default. Optional
  filters are `client_key`, `kind`, and `state`. Set `limit` to 1–100
  (default 20) and pass a returned `cursor` to continue.
- `memory_v1_space_close` takes `space_id`, `expect_revision`, and
  `idempotency_key`. Only work spaces close. Open tasks cause `open_tasks`
  with `details.count`. A successful close is permanent.

Create and close return `space_id`, `client_key`, `kind`, `name`, `state`,
and `revision` in `data`. Replaying an original create returns its original
receipt, even after closure. A fresh operation with the same client key,
name and kind resolves the current space record, including closed state.
Use `include_closed: true` to read a closed space. Writes to it return
`space_closed`. A point read of an unknown space returns `invalid_selection`.
A note ID in a different known space returns `not_found`.

Batch writes select one space. Duplicate matching stays within that space.
An `external_id` is unique across the workspace. Parent and replacement
relationships stay in one space. Cross-space `mem:note-N` links embedded in
Markdown are refused as unresolved. Plain reference metadata outside the
selection may return an `outside_selection` stub.

## Scoped retrieval and handoff

`memory_v1_note_list`, `memory_v1_search`, and `memory_v1_brief` accept an
ordered `spaces` array of 1–8 distinct IDs, optional `include_closed`, and
`limit_per_space` from 1–50 (default 10). Invalid selections fail before
returning results. Note lists can filter by `category`, `status`, and
`label`. A missing `spaces` field returns `invalid_arguments`. Empty,
duplicate, or unknown selections return `invalid_selection`. Search needs a
nonblank `query` of up to 1,024 Unicode scalars and supports `mode: "lexical"`.
Briefs budget across all sections with
`budget_bytes` (default 32,768, maximum 131,072, minimum 1,024 per selected
space). Search reads the notes store directly and returns `mode: "lexical"`
and `lag: "current"` on each section.

Each section in `data.sections` has `space_id`, `items`, `next_cursor`, and
`truncated`. Each item carries its space and note IDs, revision, current
state, category, title, fields, excerpt, and truncation flag. Use a point
read for full content. To continue one section, send its `next_cursor` as
`cursor` with that section's `space_id`, preserving the original order and
filters. The response then includes only that section. Cursors are opaque,
expire after one hour, and are checked against the caller, store, workspace,
operation, and request. Expiration or stale ranked data returns
`stale_cursor`. A malformed cursor or changed binding returns
`invalid_arguments`.

## Resume a task or hand it off without Run

Save a resume pin containing the canonical workspace, notes generation,
space ID, note ID, and revision. Rediscover the notes store, then call
`memory_v1_note_get` using that exact revision. Check the returned IDs,
revision, category, and `current_state`. Handle a missing revision or a
withdrawn task explicitly. Read scoped context through list, search or brief
using only the areas intended for that run of the application. Repeating the
resume is read-only and does not execute any work.

For a handoff, select the destination work space explicitly. An application
or operator supplies the approved goal and next step. Put only that text
into a new B task. Omit source notes, transcripts, author hints, links and
other source metadata unless a separate workflow explicitly calls for them.
A single note-add batch with one item creates B atomically and leaves A
untouched. This request is for the destination space:

```json
{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"memory_v1_note_add_batch","arguments":{"workspace":"demo","store_id":"db_00000000000000000000000000000007","space_id":"sp_00000000000000000000000000000004","idempotency_key":"79f1b062-da80-41b5-ade8-4dec3d04fddf","items":[{"key":"handoff","note":{"category":"task","title":"Confirm the approved outcome","body":"Review the approved checklist."}}]}}}
```

Save the B request before sending. If the reply is lost, rediscover the notes
scope and retry the exact same request with the original operation key.
The receipt identifies B. Use it to address B's task later without repeating
the handoff. This flow needs no checkpoint store, Run identity, or assignment
service. Space management permission is only needed if the application
creates or closes spaces.

## Publication and withdrawal

`memory_v1_note_publish` creates a separately identified conclusion. Supply
`source: {space_id, note_id, expect_revision}` for a live exact head,
`target_space_id` for a different open durable or General space, and
`content` in the same shape as a batch-add `note`. Send an
`idempotency_key` for the whole operation. Only the supplied content is
written. Source text, fields, links and attachments stay with the source.
New conclusions default to `unverified`. The verified resident owner is
required for any publish request with `verified: true`, including a replay
of that request. Lifecycle state `active` alone does not establish owner
endorsement. Legacy General state changes and review operations retain their
existing permission rules. Set `include_closed: true` to publish from a
closed source space.

The default `on_duplicate: "reject"` refuses equivalent duplicates. Use
`create` to create a separate record. To attach evidence to existing equivalent
content and state, use `return_existing` with `target_note_id` and
`expect_target_revision`. The latter two arguments are required only for
`return_existing` and forbidden otherwise. A new source attachment advances
the target revision, which can skip numbers after undo. Attaching the same
pinned source again leaves the revision unchanged.
The receipt returns `space_id`, `note_id`, `revision`, `deduplicated`,
and `published_from` containing only the supplied immediate source and its
revision. A replay returns that same receipt even if the source is later
edited or closed, or the target is withdrawn. Legacy merge does not transfer
evidence between records.

`memory_v1_note_withdraw` takes `space_id`, `note_id`, `expect_revision`,
and `idempotency_key`. It withdraws the live head from scoped retrieval
while preserving its historical revisions. Withdrawn notes still count
toward workspace capacity and reserve their `external_id` until authorized
disposal. Automatic cleanup leaves these reservations intact. The receipt
gives the record ID, space ID, revision, and
`current_state: "withdrawn"`. A retry on the original key returns that
receipt. A fresh key cannot withdraw the same inactive head again. Historical
readers should use the current lifecycle state to mark withdrawn results.
A task in a work space must be `done` or `cancelled` before withdrawal.
An unfinished task returns `open_tasks` with `details.count: 1` and
`retryable: false`, leaving the task live. After a definitive refusal with
no commit, the same key can be used after correcting the revision pin. If
the outcome is unknown, retry only the original arguments under that key.
A legacy note whose point read returns `note_too_large` can still be
withdrawn using its ID and current revision. Closed target spaces accept
neither publication nor withdrawal.

### Reading evidence

A point read always returns `published_from`, which is empty if the requested
revision has no direct sources. It can expose up to 32 direct edges. Each
visible edge names `space_id`, `note_id`, exact source `revision`,
attachment `target_revision`, and `needs_recheck`. The attachment revision
allows applications to distinguish evidence attached to the displayed
revision from evidence inherited from an earlier target revision. An explicit
reject or triage of a source can set `needs_recheck: true` even if its
revision number stays the same. Each
unselected source is represented only by a deduplicated
`{"outside_selection": true}` stub. Point reads accept 1–7 additional
distinct `source_spaces` for evidence visibility. The primary `space_id`
still selects the note. Use `include_closed: true` when explicitly reading
closed spaces.

List, search and brief use the entire ordered space selection, including on
continuation. Their item provenance arrays contain at most two entries and
always include a `published_from_truncated` indicator on the item. Obtain a
point read before treating a section result as complete.

To inspect a visible chain, follow each source with a point read pinned to the
edge's exact revision, same store generation and explicit source selection.
Check the returned identity and revision before traversing further. Track
visited triples of space ID, note ID and revision. Collapse repeated roots
and avoid counting intermediate copies as independent evidence. A hidden or
truncated edge, unavailable revision, or edge marked `needs_recheck` leaves
that branch incomplete until resolved. Never count incomplete roots as
corroboration.

## Optional checkpoints

Checkpoints carry a bounded task draft and reconciled evidence observations for
authorized checkpoint owners and Run workers. They are separate from notes
and optional for a notes-only integration. Choose an opaque checkpoint task
key explicitly. A note ID or selected space does not grant checkpoint access.

To opt in, call capabilities with `scope: "checkpoints"` and the current
notes generation. An authorized checkpoint owner can provision a missing
checkpoint generation. A non-owner can discover an existing generation
only when permitted. Ordinary notes capabilities never provision the
checkpoint store. Archive has a separate [opt-in scope](#optional-archive-reads).

```json
{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo","scope":"checkpoints","store_id":"db_00000000000000000000000000000007"}}}
```

Checkpoint capabilities return the following structured data:

```json
{"ok":true,"data":{"api_version":1,"scope":"checkpoints","store_id":"db_00000000000000000000000000000007","checkpoint_store_id":"cp_00000000000000000000000000000009","methods":["memory_v1_checkpoint_get","memory_v1_checkpoint_save"],"can_manage_checkpoints":true}}
```

Both checkpoint tools require `workspace`, `store_id`,
`checkpoint_store_id`, and `task`. Omit `execution` for the currently
authorized checkpoint owner path. A worker supplies `"self"` or its exact
`ag-*` execution ID, and the resident checks its live ancestry and existing
assignment. The selector identifies the request; it does not prove identity.
The checkpoint owner is determined by the resident's socket policy, separately
from ordinary notes permissions. A shared socket requires configured owner
authority. Do not send `null` for an omitted selector.

`memory_v1_checkpoint_get` reads an existing store without provisioning it,
migrating it, or recording a lifecycle capture. It returns the task key and
revision, the authorized stored draft in `saved`, and freshly reconciled
permitted observations in `current`. An authorized owner can read permitted
saved content with Run unavailable; unavailable observations are reported as
unknown rather than widened or reused as evidence.

```json
{"ok":true,"data":{"task":"review-demo","revision":1,"saved":{"goal":"Confirm the approved outcome","stage":"Verify","assignee":"ag-synthetic","runs":[{"id":"ag-synthetic","review_required":false}],"experiments":[],"links":[],"remaining_checks":[]},"current":{"checked_at_ms":1797552000000,"runs":[{"id":"ag-synthetic","status":"unknown","report":null}],"experiments":[],"links":[]}}}
```

`memory_v1_checkpoint_save` adds `expect_revision`, a UUIDv4
`idempotency_key`, and a full replacement `draft`. Put `task` only at the
top level. Each save replaces the authored draft. Copy any values you mean
to retain into the new draft. The required fields are `goal`, `stage`, and
`assignee`. Optional lists are `runs`, `experiments`, `links`, and
`remaining_checks`. Omitting a list supplies `[]`, so it clears any earlier
entries in that list. Each `runs` entry supplies `id` and may supply
`review_required`, which defaults to false for that entry. Only the owner
can create at revision 0, with a visible
assigned execution. That assignment is immutable in v1. Updates use the
expected revision and preserve the assignment. Owner save and replay require
assignee visibility, and workers must reprove their live assignment.

```json
{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_v1_checkpoint_save","arguments":{"workspace":"demo","store_id":"db_00000000000000000000000000000007","checkpoint_store_id":"cp_00000000000000000000000000000009","task":"review-demo","expect_revision":0,"idempotency_key":"844542a2-6227-4e15-8462-352fd7c2d528","draft":{"goal":"Confirm the approved outcome","stage":"Verify","assignee":"ag-synthetic","runs":[{"id":"ag-synthetic"}]}}}}
```

```json
{"ok":true,"data":{"task":"review-demo","revision":1},"replayed":false}
```

In this save, the run's omitted `review_required` becomes `false`.
The omitted `experiments`, `links`, and `remaining_checks` become empty,
as shown in the GET result above.

An owner GET without an initialized checkpoint generation returns
`result_unavailable`. An unauthorized caller receives `forbidden`.
An authorized generation mismatch returns `store_mismatch`. Reconnect
and compare both generations before retrying an interrupted save. Use the
original request and operation key only. A matching receipt returns the
original task and revision, while `checkpoint_get` reports current data.
The checkpoint generation binds the canonical workspace and root, and each
head retains its notes generation. Rediscovery does not grant access to
retained tasks from an older notes generation.

A B checkpoint is a separate optional operation after the B note commits.
If interrupted between the two writes, recover the B note receipt and
address its existing task before deciding whether to save a checkpoint.
Each store commits its operation and receipt independently. For operator
backup or restoration, keep both private stores and their receipts with the
required SQLite sidecars. Restore procedures must rotate any generation
whose recorded history was lost before retries can resume. Use the
[migration and recovery guide](migration.md).

## Optional archive reads

Start the local bridge with a private archive client configuration for
the intended workspace. Archive permissions are independent of notes and
checkpoints. See the [archive runbook](conversations.md#enable-typed-memory-v1-archive-reads) for configuration.

```sh
agent-memory mcp --structured --api-v1 --conversations-config "$ARCHIVE_CLIENT_CONFIG"
```

After MCP initialization, check `tools/list` and call capabilities for
`scope: "archive"`. The catalog advertises the tool names even without
archive configuration. The scope reply lists the methods the configured
client can use. Keep the token in the private configuration.

```json
{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo","scope":"archive"}}}
```

Use a known exact session for a session-scoped grant. Only an explicit
owner-wide `read_v1` grant permits `memory_v1_sessions` enumeration.
Use `memory_v1_transcript` to page through events, `memory_v1_recall` to
filter by a literal case-sensitive substring, or `memory_v1_restore`
to read context from the same authorized session. Restore has no side
effects. Each request uses the canonical workspace and exact session,
independent of host chat metadata.

```json
{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"memory_v1_recall","arguments":{"workspace":"demo","session":"review-demo","query":"approved checklist","limit":20}}}
```

Transcript, recall, and restore can restrict the scan by event time with
inclusive `from_ms` or exclusive `until_ms` bounds in Unix milliseconds.
Preserve any time bounds on continuation and retry. See the [archive wire
reference](memory-v1-reference.md#methods-and-authority) for their input
constraints.

Read `data.items`, `data.next_cursor`, and `data.coverage`.
Events can span pages. Assemble their text by event ID and UTF-8 byte
offset. Continue with the same method and arguments, adding the returned
cursor, even when the page contains no items. A missing `next_cursor`
is malformed. If a reply is lost, repeat that read and cursor under the
same grant. Start a new walk without a cursor after expiry, staleness,
or an archive service restart. The first page fixes an ingestion
high-water mark, excluding later arrivals even if backdated. Current
authorization can remove rows from later pages. An explicit config path
that is missing or unusable, or an unreachable archive service, returns
`result_unavailable`; omitting the config flag returns `archive_disabled`.
An exhausted scan covers the authorized traversal. The coverage fields
describe capture limitations and order, including events reconstructed
without a proven causal order. See the
[archive wire reference](memory-v1-reference.md#archive-reads) for response
shapes, limits and errors.

## Review decisions

| ID | Contract |
| --- | --- |
| F1 | Independent records retain their `note-N` IDs, including through consolidation. A new add uses `reject` by default, `create` for a separate record, or `return_existing` for an unambiguous exact match of significant fields. |
| F2 | Keys are unique per notes store across UIDs. An authorized replay by a different UID receives `result_unavailable` without executing the operation again or revealing the receipt. Changed intent under an existing key returns `idempotency_mismatch` to the original authorized caller. |
| F3 | Fingerprint v1 freezes defaults, including `on_duplicate: "reject"`, omitted `fields` as an empty object, and default statuses of `open` for task and todo, `accepted` for decision, `should` for convention, and `draft` for document. Updates preserve omitted fields and permit explicit removal of optional fields. |
| F4 | `store_id` identifies the mutable store generation. A stale read or write gets `store_mismatch`. Supported offline restore operations must rotate the generation before reopening writes. Raw database file replacement is unsupported. |
| F5 | References outside the selection may expose only an `outside_selection` stub. Parent and replacement links stay within one space. Publication provenance records exact revisions. |
| F6 | The space quota counts open non-general spaces. The pilot uses preprovisioned spaces unless the application is authorized to manage them. |
| F7 | The response union uses `ok`. Sectioned search reports lag per section, continuation returns one section, and briefs share a total response budget. |
| F8 | `--api-v1` discovers only v1 tools and has no legacy fallback. Legacy note paths retain general-space scope and reject new selection fields on the updated service. |

## Release compatibility

Memory v1 is available in the development candidate. The candidate has
18 tools: 12 from Steps 1–3, two checkpoint tools added in Step 4, and
four archive tools added in Step 5. No newer build has been published.
The qualification covers the candidate and released 0.8.57, including
migration from a 0.8.57 notes store. Intermediate bridge or service
builds and intermediate v6 stores are outside that compatibility matrix.
For each tool your application uses, check both `tools/list` and that
tool's capability scope. A notes-only workflow needs only notes
discovery. See the [candidate qualification and measured baseline](memory-v1-qualification.md).

A 0.8.57 MCP process lacks the v1 flag and catalog. A newer MCP bridge connected
to a 0.8.57 resident receives no resident reply for v1 methods. The bridge
returns a correlated JSON-RPC `-32603` error, including when the resident is
replaced after discovery. A mutation that returns this protocol error has an
unknown outcome. Resume only after rediscovery confirms the same store and
reuse the original intent and key. Stop if that confirmation fails. Calls
that supply a `store_id` must use its canonical workspace name. A canonical
workspace mismatch returns `store_mismatch`. The client does not automatically
rename the workspace or rewrite a saved intent.
Existing clients retain their legacy general-space operations.

## Synthetic examples and tests

### Independent Node smoke

Run the [independent acceptance consumer](../tests/memory_v1_consumer.mts)
from the repository root with Node 26 and the candidate executable. Both
standalone modes are for an authorized, disposable offline fixture.
Use a fresh project registered as `memory-v1-synthetic`, dedicated
workspace and state paths, isolated home, XDG and Git settings, and
synthetic data only. Disable unrelated sources and embeddings.

Pass absolute paths to the candidate executable, service config and
running fixture resident's Unix socket. The supplied config and socket
must be canonical paths inside the config's private directory, which the
current UID owns. The same UID must own the socket and the private
regular config files. This interface takes the config and socket paths
explicitly. The notes mode requires a fresh store and owner permission
to create three spaces. It leaves synthetic notes and a private intent
journal in the fixture. The archive mode also takes a private archive
client config inside that fixture and an exact session with at least two
short synthetic events and a matching `read_v1` grant. It sends archive
reads only.

```sh
node tests/memory_v1_consumer.mts --synthetic "$MEMORY" "$MEMORY_CONFIG" "$MEMORY_SOCKET"
node tests/memory_v1_consumer.mts --synthetic-archive "$MEMORY" "$MEMORY_CONFIG" "$MEMORY_SOCKET" "$ARCHIVE_CONFIG" "$SESSION"
```

### Optional Python smoke and fixtures

The optional smoke example uses Python 3.9+ on Linux and the standard library.
Applications use the MCP protocol above independently. Run the offline
fake-subprocess checks from the repository root with your assigned writable
`TMPDIR`.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tests/memory_v1.py -v
```

For integration, provision an owner-only fixture directory at `$FIX` with
`memory.toml`, a fresh project registered as `memory-v1-synthetic`, and the
candidate resident listening at `$FIX/socket/m`. Use dedicated fixture
`workspaces` and `state_dir` paths, disable embeddings and unrelated sources,
and start the fixture resident with the same explicit config and
`AGENT_MEMORY_HERMETIC=1`. See [resident setup](resident.md). Use only disposable
synthetic data. With `$MEMORY` set to the candidate binary, run:

```sh
python3 examples/memory_v1.py --memory "$MEMORY" --fixture "$FIX" \
    --synthetic-workspace memory-v1-synthetic
```

The example requires the explicit synthetic workspace name and an owned private
fixture containing its own config and Unix socket. It leaves one synthetic
note and a per-run JSONL intent journal in the fixture. The example verifies
add, update, conflict, and point read. It uses five-second message deadlines and
a 1 MiB JSON line limit. After an interrupted write it reconnects once and
checks the store and space before resending. If recovery is unresolved, retain
the journal for the original intent. Starting the smoke again creates a new
intent. Add `--publication-smoke` to create a synthetic conclusion with two pinned sources and print the
point-read arguments for its combined evidence.

To provision and clean up the resident automatically, run the integration fixture
with a local candidate binary. Supply the released 0.8.57 binary to also
check the old/new bridge and resident pairings and v5-to-v6 migration. The
migration fixture creates and updates a General note on 0.8.57 and checks
that migration preserves its identity and revision. With the candidate
resident stopped, the old local CLI must refuse both `notes list` and
`notes undo` on the migrated store. The candidate then verifies the head
is intact, undoes the original update through `memory_note_undo`, and
checks the restored active note and retained later revision.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tests/memory_v1_live.py \
    --memory "$MEMORY" --old-memory "$OLD_MEMORY"
```

Omit `--old-memory` for candidate-only checks. The runner needs Linux, Git,
and an owned writable `TMPDIR` short enough for the Unix socket path. It
registers a fresh synthetic Git project, uses the example's smoke flow, checks
replayed receipts and rejected writes, and stops its fixture residents before
removing their temporary state.
