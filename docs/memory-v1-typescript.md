# Memory v1 from TypeScript

Desk and other Node services can use a long-lived `agent-memory` MCP child
over stdio. The example uses Node 26.13.0 with native TypeScript type stripping
and built-in modules. See the [Memory v1 guide](memory-v1.md) and
[API reference](memory-v1-reference.md) for the application contract. The
[independent consumer smoke](memory-v1.md#independent-node-smoke)
runs both fixture modes against the candidate over the same protocol.

Save the first block as `memory-read.mts`. Supply the paths to the binary,
service config, and resident socket, plus the canonical workspace name. The
last argument is a provisioned work-space ID or the literal `general` to
explicitly select the workspace's General space. Keep the executable and
service settings under application control.

```sh
node memory-read.mts "$MEMORY" "$SERVICE_CONFIG" "$SOCKET" "$WORKSPACE" general
```

The example sends one scoped note list and prints the count for that page only.
It sends no note or space mutations. Calling capabilities can initialize or
migrate the workspace's notes store, including assigning its store and General
space IDs. Use an authorized local account and an explicit resident endpoint.

```ts
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import type { Readable } from "node:stream";

const [, , binary, config, socket, workspace, selection] = process.argv;
assert(binary && config && socket && workspace && selection,
  "Usage: node memory-read.mts BINARY CONFIG SOCKET WORKSPACE SPACE_ID|general");

function object(value: unknown): Record<string, unknown> {
  assert(value && typeof value === "object" && !Array.isArray(value),
    "Expected an MCP object");
  return value as Record<string, unknown>;
}

const maxFrame = 1024 * 1024;
async function* frames(stdout: Readable) {
  const utf8 = new TextDecoder("utf-8", { fatal: true });
  let line = Buffer.alloc(0);
  for await (const chunk of stdout as AsyncIterable<Buffer>) {
    let start = 0;
    while (start < chunk.length) {
      const lf = chunk.indexOf(10, start);
      const end = lf === -1 ? chunk.length : lf;
      assert(line.length + end - start < maxFrame, "MCP reply too large");
      line = Buffer.concat([line, chunk.subarray(start, end)]);
      if (lf === -1) break;
      yield utf8.decode(line);
      line = Buffer.alloc(0);
      start = lf + 1;
    }
  }
  assert(line.length === 0, "Incomplete MCP frame");
}

const child = spawn(binary, ["--service-config", config, "--workspace", workspace,
  "mcp", "--structured", "--api-v1", "--socket", socket],
  { stdio: ["pipe", "pipe", "ignore"] });
const closed = new Promise<void>(resolve => child.once("close", () => resolve()));
const pipeError = () => child.stdout.destroy(new Error("MCP pipe failed"));
child.on("error", pipeError);
child.stdin.on("error", pipeError);
child.stdout.on("error", () => {}); // The iterator reports stdout errors.
const incoming = frames(child.stdout);
let nextId = 0;

function send(message: Record<string, unknown>) {
  const frame = JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n";
  assert(Buffer.byteLength(frame) <= maxFrame, "MCP request too large");
  child.stdin.write(frame);
}

async function reply(id: number) {
  for (;;) {
    const frame = await incoming.next();
    assert(!frame.done, "MCP stdout closed before reply");
    // Parse errors may include response text, so keep that text out of diagnostics.
    let parsed: unknown;
    try {
      parsed = JSON.parse(frame.value);
    } catch {
      throw new Error("Invalid MCP JSON");
    }
    const message = object(parsed);
    assert(message.jsonrpc === "2.0", "Unexpected MCP envelope");
    if (typeof message.method === "string" && !("id" in message) &&
        !("result" in message) && !("error" in message)) continue;
    assert(message.id === id && !("method" in message) &&
      ("result" in message) !== ("error" in message), "Unexpected MCP reply");
    if ("error" in message) {
      const error = object(message.error);
      assert(Number.isSafeInteger(error.code) && typeof error.message === "string",
        "Malformed JSON-RPC error");
      throw new Error(`JSON-RPC error ${error.code}`);
    }
    return object(message.result);
  }
}

async function rpc(method: string, params: Record<string, unknown>) {
  const id = ++nextId;
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    send({ id, method, params });
    return await Promise.race([
      reply(id),
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error("MCP reply timed out")), 5000);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

class MemoryRefusal extends Error {
  readonly retryable: boolean;

  constructor(code: string, retryable: boolean) {
    super(`Memory refused the call (${/^[a-z_]+$/.test(code) ? code : "unknown"})`);
    this.retryable = retryable;
  }
}

async function read(name: string, args: Record<string, unknown>) {
  const result = await rpc("tools/call", { name, arguments: args });
  const envelope = object(result.structuredContent);
  if (envelope.ok === false && result.isError === true) {
    const error = object(envelope.error);
    assert(typeof error.code === "string" && typeof error.retryable === "boolean",
      "Malformed Memory refusal");
    object(error.details);
    throw new MemoryRefusal(error.code, error.retryable);
  }
  assert(envelope.ok === true && (result.isError === undefined || result.isError === false),
    "Unexpected Memory result");
  return object(envelope.data);
}

try {
  const protocolVersion = "2025-11-25";
  const init = await rpc("initialize", { protocolVersion, capabilities: {},
    clientInfo: { name: "memory-typescript-quickstart", version: "1" } });
  assert(init.protocolVersion === protocolVersion, "Unsupported MCP version");
  object(object(init.capabilities).tools);
  send({ method: "notifications/initialized" });

  const capabilities = "memory_v1_capabilities";
  const noteList = "memory_v1_note_list";
  const needed = [capabilities, noteList];
  const { tools } = await rpc("tools/list", {});
  assert(Array.isArray(tools), "Missing MCP tool catalog");
  const names = tools.map(tool => object(tool).name);
  assert(needed.every(name => names.includes(name)), "Required MCP tool missing");

  const caps = await read(capabilities, { workspace });
  const { methods, store_id, general_space_id } = caps;
  assert(caps.api_version === 1 && Array.isArray(methods) &&
    needed.every(name => methods.includes(name)) &&
    typeof store_id === "string" && store_id &&
    typeof general_space_id === "string" && general_space_id,
    "Unsupported Memory capabilities");

  const spaceId = selection === "general" ? general_space_id : selection;
  const page = await read(noteList, { workspace, store_id, spaces: [spaceId],
    limit_per_space: 10 });
  assert(Array.isArray(page.sections) && page.sections.length === 1,
    "Expected one Memory section");
  const section = object(page.sections[0]);
  assert(section.space_id === spaceId && Array.isArray(section.items),
    "Unexpected Memory section");
  for (const item of section.items) {
    const note = object(item);
    assert(note.space_id === spaceId && typeof note.note_id === "string",
      "Unexpected note identity");
    assert(typeof note.revision === "number" && Number.isSafeInteger(note.revision) &&
      note.revision > 0, "Note revision exceeds JavaScript's safe integer range or is invalid");
  }
  console.log(`Read ${section.items.length} notes on the first page`);
} catch (error) {
  if (error instanceof MemoryRefusal) console.error(error.message);
  else console.error("MCP session failed:", error instanceof Error ? error.message : "unknown error");
  process.exitCode = 1;
} finally {
  child.stdin.end();
  const terminate = setTimeout(() => child.kill("SIGTERM"), 250);
  const kill = setTimeout(() => child.kill("SIGKILL"), 1250);
  await closed;
  clearTimeout(terminate);
  clearTimeout(kill);
}
```

The example accepts a subset of the advertised methods in both discovery
responses. Default workspace capabilities advertise the 12 workspace methods.
On a build with Step 4, checkpoint tools appear separately in the MCP catalog
and use their own scope. Step 5 adds four read-only archive tools for a
static catalog of 18. See the [checkpoint reference](memory-v1-reference.md#checkpoints)
for discovery and call arguments. An application should require only the methods it uses.
For a long-lived session, serialize calls as above or route replies by ID
if you multiplex. Close and reconnect after a timeout, lost pipe, mismatched
ID, or malformed reply. JSON-RPC errors are protocol-level responses.
A valid `structuredContent.ok: false` gives a Memory error code, retry flag,
and details through a separate application-level channel.

For pagination, keep the same workspace, store generation, ordered `spaces`
array, tool, filters and limit. To continue a section, add `cursor` from its
`next_cursor` and `space_id` from that same section. That call returns only
the continued section. A null cursor ends the section. Cursors are opaque,
caller-bound and expire after one hour. Discard a stale cursor and restart the
read from page one. If the store changed, rediscover it before starting a new
read. Preserve the order of the selection during each traversal.

## Read an authorized archive

For an archive client, use the same direct stdio transport and start the
bridge with `mcp --structured --api-v1 --conversations-config PATH`. Use a
private configured client for the workspace. Call capabilities with
`workspace` and `scope: "archive"` and check its granted methods against
`tools/list`. Leave notes and checkpoint store IDs out of archive calls.
An exact known session can be read under its own grant. Enumerating
sessions requires separate owner-wide listing authority. See the
[archive wire reference](memory-v1-reference.md#archive-reads).

Validate the page's items, cursor, and coverage before using them. Retain
integer precision for event timestamps and offsets. For event parts,
track offsets in UTF-8 bytes using `Buffer.byteLength(text, "utf8")`;
string length counts UTF-16 code units. Only the first item in a
continuation response can have a nonzero offset. To join parts, check
the event ID and that the next offset equals the previous offset plus
the previous part's UTF-8 byte length. Use the same tool and effective
arguments with each returned cursor, including when `items` is empty.
A null cursor ends the walk. A missing `next_cursor` is a malformed
reply. After a lost reply, rediscover the same grant and repeat the same
read. Start a fresh scan if the cursor is stale or the archive service
restarts. The first page fixes the ingestion high-water mark and later
pages recheck row authorization. Coverage describes the limits of
captured evidence. See [archive pages and coverage](memory-v1-reference.md#archive-pages-and-coverage).

## Create and update a task

Use a provisioned open work space, selected explicitly. To resolve a configured
client key, call `memory_v1_space_list` with that exact `client_key` and confirm
the returned ID, kind and state. A separate owner workflow can provision spaces
when `can_manage_spaces` permits it. Use the same `workspace` and `store_id`
for the space lookup, writes and subsequent point reads.

These payload builders are optional additions for a write-capable integration.
Verify that both batch methods appear in the catalog and capabilities before
sending. The example assumes a single-item receipt already validated against
its batch key, space ID and note ID shape.

```ts
import { randomUUID } from "node:crypto";

type Scope = { workspace: string; store_id: string; space_id: string };
type TaskReceipt = { key: string; space_id: string; note_id: string; revision: number };

function createTask(scope: Scope, title: string, body: string) {
  return {
    name: "memory_v1_note_add_batch",
    arguments: { ...scope, idempotency_key: randomUUID(),
      items: [{ key: "task", on_duplicate: "create",
        note: { category: "task", title, body, fields: { status: "open" } } }] },
  };
}

function startTask(scope: Scope, receipt: TaskReceipt) {
  if (receipt.space_id !== scope.space_id || receipt.key !== "task" ||
      !Number.isSafeInteger(receipt.revision) || receipt.revision < 1) {
    throw new Error("Unexpected task receipt or unsafe revision");
  }
  return {
    name: "memory_v1_note_update_batch",
    arguments: { ...scope, idempotency_key: randomUUID(),
      items: [{ key: "task", note_id: receipt.note_id, expect_revision: receipt.revision,
        fields: { status: "in_progress" } }] },
  };
}
```

Send each returned object as the params of `tools/call`. Before sending,
persist the method name and complete arguments, including the UUIDv4
`idempotency_key`, in an application-private journal. The example's `read()`
returns only `data` and discards `replayed`. Process the full
`structuredContent` envelope when writing. On success, require
Boolean `replayed` alongside `ok: true` and validate the item in `data.items`
before using its note ID or revision. A receipt records the original write.
For current state, use `memory_v1_note_get` with the same scope and the
returned `note_id`.

- After an interrupted or unusable write reply, the outcome may be unknown.
  Reconnect as the same local account and rediscover the required method and
  original workspace and store generation. If they match, resend the saved
  params unchanged, with a new JSON-RPC request ID. This can recover the
  original receipt with `replayed: true`. Stop and retain the saved intent if
  identity changed, recovery is unavailable, or replay reports
  `idempotency_mismatch`. Generating a fresh UUID would create a new intent.
- Honor `retryable` on structured failures. Use bounded backoff with the same
  saved intent for a transient refusal. For `revision_conflict`, point-read the
  latest note and reconcile the edit before making a new revision-checked
  intent. Never substitute `current_revision` from a conflict and retry blindly.
- Treat numeric revisions, including provenance pins and conflict details,
  as positive safe integers before using them in commands. This quickstart
  checks the revisions it consumes and discards other note fields. A broader
  integration that handles 64-bit experiment parameters needs a JSON codec
  that preserves integer tokens before conversion, or must reject inputs it
  cannot represent exactly. Plain JavaScript `number` cannot preserve them.
- Space selection scopes context. The resident's local authorization policy
  governs access. Keep note bodies, fields, cursor tokens and saved write
  arguments out of routine logs. Include only the context a reader needs when
  publishing into another space.
