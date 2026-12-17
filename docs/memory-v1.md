# Memory v1 for local applications

Launch `agent-memory mcp --structured --api-v1` over MCP stdio. Negotiate the
MCP protocol with `initialize`, send `notifications/initialized`, call
`tools/list`, then call `memory_v1_capabilities` for the workspace. The MCP
protocol version, Memory application contract version, binary version, and
internal socket envelope version are independent. Confirm the methods you need
in both discovery results before writing.

Step 1 exposes four tools and accepts the discovered general space only. Every
call requires an explicit `workspace`. Capabilities returns `api_version: 1`,
an opaque `store_id`, an opaque `general_space_id`, the full names of the enabled
`methods`, and `can_manage_spaces: false`. Read the advertised `limits` for
`max_items`, `max_bytes`, `title_max_chars`, `body_max_bytes`,
`document_body_max_bytes`, `field_max_bytes`, and `max_note_bytes`. Step 1 caps batches at 20
items and 196,608 bytes of compact UTF-8 encoded items. The independent raw
stdio request limit is 1 MiB per JSON-RPC frame, including the terminating LF.
An oversized raw frame closes the connection before dispatch. The Python
client sends compact UTF-8 JSON. The full compact UTF-8 point-read `data`
object is capped at 245,760 bytes (240 KiB). Writes that would exceed this cap
account for the longest lifecycle state before committing. An oversized
write or existing point read returns `note_too_large` with
`retryable: false` and no note content.

Read `structuredContent` as a union discriminated by `ok`. Success contains
`data` and write success also contains boolean `replayed`. Application refusals
carry `error` with `code`, `retryable`, and `details`, and set the MCP result's
`isError` to true. A lost or malformed reply after sending a mutation leaves its
outcome uncertain. Ignore new optional response fields. Requests are strict at
every level, including unknown fields and duplicate JSON keys. JSON integer
tokens must fit the signed or unsigned 64-bit range. Experiment parameters
preserve these integers exactly. Decimal and exponent literals must be finite
binary64 values with magnitude below 2^53. Experiment patches store every
`fields.metrics.<name>.value` as binary64, so that bound applies even to
integer metric values. A value of 9007199254740993 in a metric therefore
returns `invalid_arguments` without changing the note or reserving the operation
key. That integer remains exact in a parameter.

## Step 1 examples

Send the capabilities call through JSON-RPC as follows. The remaining examples
show the tool's `arguments` and `structuredContent`.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_v1_capabilities","arguments":{"workspace":"demo"}}}
```

Add one task with `memory_v1_note_add_batch`. Each batch targets one space and
has a nonempty array of items with unique client item keys. Item keys are 1–64
ASCII letters, digits, or characters from `._:-`. Each note requires
`category`, `title`, and `body` and accepts optional `fields` and `external_id`. New `experiment` notes are unavailable
until the v1 add path supports their links. Authorized reads and patches of
existing experiment notes remain available.

```json
{"workspace":"demo","store_id":"db_07","space_id":"sp_03","idempotency_key":"6bc4ff11-f395-424e-ae33-0932499c20f9","items":[{"key":"t1","on_duplicate":"create","note":{"category":"task","title":"Recheck the source","body":"Compare the inputs with the journal.","fields":{"status":"open","priority":"p1"}}}]}
```

```json
{"ok":true,"data":{"items":[{"key":"t1","space_id":"sp_03","note_id":"note-42","revision":1,"deduplicated":false}]},"replayed":false}
```

With `memory_v1_note_update_batch`, every item supplies its note ID, positive
`expect_revision`, and at least one of `title`, `body`, or `fields`. The
`fields` object patches individual fields. Omission preserves a value and
explicit null removes an optional field. Updates return the same receipt item
shape as adds, with `deduplicated: false`. A no-op update can return the
expected revision unchanged. This example uses a stale revision.

```json
{"workspace":"demo","store_id":"db_07","space_id":"sp_03","idempotency_key":"932cda75-4767-4895-8ac4-f069ce98da1f","items":[{"key":"t1","note_id":"note-42","expect_revision":1,"fields":{"status":"in_progress"}}]}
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
{"workspace":"demo","store_id":"db_07","space_id":"sp_03","note_id":"note-42"}
```

```json
{"ok":true,"data":{"space_id":"sp_03","note_id":"note-42","revision":2,"current_state":"active","category":"task","title":"Recheck the source","body":"Compare the inputs with the journal.","fields":{"status":"in_progress","priority":"p1"}}}
```

Use a UUIDv4 `idempotency_key` for each new write intent. Save the method,
arguments, and key before sending. A batch commits atomically with its receipt.
When mutation quota is metered, an entirely unchanged batch with a fresh key
uses one mutation unit for its receipt. Replaying an existing intent is free.
If a reply is interrupted, reconnect and rediscover the capabilities as the same
local account. Replay the same method and arguments, including the original key
and store generation. A matching receipt can be returned with `replayed: true`
even after the note advances. Treat the receipt as evidence of the original
write and use a point read for current state. Stop recovery if the store changes
or the result cannot be recovered. A confirmed conflict calls for a fresh read
and an explicit new intent before any further edit.

**Retries across a decoder upgrade.** Older versions could round a decimal or
exponent literal differently before computing the receipt fingerprint. A retry
of the same JSON can then return `note_conflict` on a legacy batch or
`idempotency_mismatch` on v1. The original key remains reserved. Stop the
retry and reconcile the committed revision with the saved intent. Do not
generate a replacement key for the retry or automatically recompute the
stored fingerprint.

## Review decisions

| ID | Contract |
| --- | --- |
| F1 | Independent records retain their `note-N` IDs, including through consolidation. A new add uses `reject` by default, `create` for a separate record, or `return_existing` for an unambiguous exact match of significant fields. |
| F2 | Keys are unique per notes store across UIDs. An authorized replay by a different UID receives `result_unavailable` without executing the operation again or revealing the receipt. Changed intent under an existing key returns `idempotency_mismatch` to the original authorized caller. |
| F3 | Fingerprint v1 freezes defaults, including `on_duplicate: "reject"`, omitted `fields` as an empty object, and default statuses of `open` for task and todo, `accepted` for decision, `should` for convention, and `draft` for document. Updates preserve omitted fields and permit explicit removal of optional fields. |
| F4 | `store_id` identifies the mutable store generation. A stale read or write gets `store_mismatch`. Supported offline restore operations must rotate the generation before reopening writes. Raw database file replacement is unsupported. |
| F5 | When scoped link output ships, plain links outside the selection expose only `outside_selection`. Parent and replacement links stay within one space. Publication provenance is separate. |
| F6 | Future space quotas count open spaces only. The pilot uses preprovisioned spaces unless the application is authorized to manage them. |
| F7 | The response union uses `ok`. Future sectioned search reports projection lag per section, continuation returns one section, and briefs share a total response budget. |
| F8 | `--api-v1` discovers only v1 tools and has no legacy fallback. Legacy note paths retain general-space scope and reject new selection fields on the updated service. |

An older MCP process may lack the flag or catalog. A newer MCP bridge connected
to a 0.8.57 resident receives no resident reply for v1 methods. The bridge
returns a correlated JSON-RPC `-32603` error, including when the resident is
replaced after discovery. A mutation that returns this protocol error has an
unknown outcome. Resume only after rediscovery confirms the same store and
reuse the original intent and key. Stop if that confirmation fails. Calls
that supply a `store_id` must use its canonical workspace name. A canonical
workspace mismatch returns `store_mismatch`. The client does not automatically
rename the workspace or rewrite a saved intent.
Existing clients retain their legacy general-space operations. Space
management, scoped list/search/brief, withdrawal, publication, checkpoint and
handoff flows, and archive history operations are future work. The release plan
ships Steps 1–3 together after the migration and scope checks.

## Run the client

The example uses Python 3.9+ on Linux and the standard library. Run the offline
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
intent.

To provision and clean up the resident automatically, run the integration fixture
with a local candidate binary. Supply a pre-v1 binary, such as 0.8.57, to also
check both old/new bridge and resident pairings.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tests/memory_v1_live.py \
    --memory "$MEMORY" --old-memory "$OLD_MEMORY"
```

Omit `--old-memory` for candidate-only checks. The runner needs Linux, Git,
and an owned writable `TMPDIR` short enough for the Unix socket path. It
registers a fresh synthetic Git project, uses the example's smoke flow, checks
replayed receipts and rejected writes, and stops its fixture residents before
removing their temporary state.
