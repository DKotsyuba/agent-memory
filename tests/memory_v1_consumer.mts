/**
 * Independent Memory v1 acceptance smoke. Run from the repository root with Node 26.
 *
 * node tests/memory_v1_consumer.mts --synthetic "$MEMORY" "$MEMORY_CONFIG" "$MEMORY_SOCKET"
 * node tests/memory_v1_consumer.mts --synthetic-archive "$MEMORY" "$MEMORY_CONFIG" "$MEMORY_SOCKET" "$ARCHIVE_CONFIG" "$SESSION"
 *
 * Both switches attest that the operator provisioned a disposable, offline fixture
 * registered as memory-v1-synthetic, with no imported data or unrelated sources.
 * Supply absolute paths. The current UID must own a private service config directory
 * containing the config and Unix socket. Use dedicated workspace and state paths
 * and isolated HOME, XDG and Git settings.
 * Notes mode needs a fresh notes store and owner permission to create three spaces.
 * It leaves synthetic notes and a private intent journal in the fixture.
 * Archive mode needs a private client config in that fixture, with an exact-session
 * read_v1 grant and at least two short synthetic events in SESSION. It sends archive
 * reads only. The wire exposes the session and coverage, so synthetic origin and
 * the configured storage paths are fixture prerequisites verified by the operator.
 * A null cursor exhausts the authorized scan. Capture completeness is unknown.
 *
 * API contract: docs/memory-v1.md, docs/memory-v1-reference.md, and
 * docs/memory-v1-typescript.md. Historical task recovery uses an exact read.
 * Publication requires a live head pin. The brief byte bound covers items only.
 */

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { open, realpath, stat } from "node:fs/promises";
import { dirname, isAbsolute, join, relative, sep } from "node:path";
import type { Readable } from "node:stream";
import { isDeepStrictEqual } from "node:util";

/** An untrusted JSON object whose consumed fields still require validation. */
type Json = Record<string, unknown>;

/** The explicit fixture endpoints and optional exact-session archive grant. */
type Fixture = {
  binary: string; config: string; socket: string; dir: string;
  archive?: { config: string; session: string };
};

/** One serialized tool call, with the full v1 name added at the bridge boundary. */
type Call = (tool: string, args: Json) => Promise<{ data: Json; replayed: unknown }>;

const workspace = "memory-v1-synthetic";
const protocol = "2025-11-25";
const maxFrame = 1024 * 1024;
const noteTools = ["space_list", "space_create", "note_add_batch", "note_update_batch",
  "note_get", "note_list", "brief", "note_publish"];

/** Require an object without retaining malformed response values in errors. */
function object(value: unknown): Json {
  assert(value && typeof value === "object" && !Array.isArray(value), "Expected an object");
  return value as Json;
}

/** Require an array of objects, leaving field validation to the workflow. */
function records(value: unknown): Json[] {
  assert(Array.isArray(value), "Expected an array");
  return value.map(object);
}

/** Fail before spawning unless the caller explicitly selects an owned fixture. */
async function fixture(args: string[]): Promise<Fixture> {
  const [mode, binary, config, socket, archiveConfig, session] = args;
  const archive = mode === "--synthetic-archive";
  assert((mode === "--synthetic" && args.length === 4) || (archive && args.length === 6),
    "Use --synthetic BINARY CONFIG SOCKET or --synthetic-archive BINARY CONFIG SOCKET ARCHIVE_CONFIG SESSION");
  const paths = archive ? [binary, config, socket, archiveConfig] : [binary, config, socket];
  assert(paths.every(isAbsolute), "Fixture paths must be absolute");
  const canonical = await Promise.all(paths.map(path => realpath(path)));
  const dir = dirname(config);
  const uid = process.getuid?.();
  const info = await stat(dir);
  assert(info.isDirectory() && info.uid === uid && (info.mode & 0o077) === 0,
    "The service config directory must be private and owned by the current UID");
  for (const [index, path] of paths.entries()) {
    const file = await stat(path);
    if (index === 0) {
      assert(file.isFile() && (file.mode & 0o111) !== 0, "Expected an executable binary");
      continue;
    }
    const inside = relative(dir, path);
    assert(canonical[index] === path && inside && inside !== ".." &&
      !inside.startsWith(".." + sep) && !isAbsolute(inside) && file.uid === uid,
      "Configs and socket must be owned, canonical paths inside the fixture");
    assert(index === 2 ? file.isSocket() : file.isFile() && (file.mode & 0o077) === 0,
      "Expected a Unix socket and private regular config files");
  }
  if (archive) {
    assert(session.trim().length > 0 && Buffer.byteLength(session) <= 512 &&
      !/\p{Cc}/u.test(session), "Expected an exact synthetic session ID");
  }
  return { binary: canonical[0], config, socket, dir,
    archive: archive ? { config: archiveConfig, session } : undefined };
}

/** Decode complete, bounded LF frames and reject partial EOF. */
async function* frames(stdout: Readable) {
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let line = Buffer.alloc(0);
  for await (const chunk of stdout as AsyncIterable<Buffer>) {
    let start = 0;
    while (start < chunk.length) {
      const lf = chunk.indexOf(10, start);
      const end = lf === -1 ? chunk.length : lf;
      assert(line.length + end - start < maxFrame, "Oversized MCP response");
      line = Buffer.concat([line, chunk.subarray(start, end)]);
      if (lf === -1) break;
      yield decoder.decode(line);
      line = Buffer.alloc(0);
      start = end + 1;
    }
  }
  assert(line.length === 0, "Incomplete MCP frame");
}

/** A correlated Memory refusal, distinct from JSON-RPC and stream failures. */
class Refusal extends Error {
  readonly code: string;
  readonly retryable: boolean;

  /** Validate and retain only the public refusal code and retry flag. */
  constructor(error: Json) {
    assert(typeof error.code === "string" && /^[a-z_]{1,48}$/.test(error.code) &&
      typeof error.retryable === "boolean", "Malformed Memory refusal");
    object(error.details);
    super("Memory refused the call (" + error.code + ")");
    this.code = error.code;
    this.retryable = error.retryable;
  }
}

/** Negotiate one fresh child, run serialized calls, and close and reap it. */
async function bridge<T>(fix: Fixture, required: string[], run: (call: Call) => Promise<T>) {
  const args = ["--service-config", fix.config, "--workspace", workspace,
    "mcp", "--structured", "--api-v1", "--socket", fix.socket];
  if (fix.archive) args.push("--conversations-config", fix.archive.config);
  const inherited = ["PATH", "HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
    "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_GLOBAL", "GIT_TERMINAL_PROMPT"];
  const env = Object.fromEntries(inherited.map(key => [key, process.env[key]]));
  const child = spawn(fix.binary, args, {
    cwd: fix.dir,
    env: { ...env, AGENT_MEMORY_HERMETIC: "1",
      TMPDIR: fix.dir, TMP: fix.dir, TEMP: fix.dir },
    stdio: ["pipe", "pipe", "ignore"],
  });
  const closed = new Promise<void>(resolve => child.once("close", () => resolve()));
  const pipeFailed = () => child.stdout.destroy(new Error("MCP pipe failed"));
  child.on("error", pipeFailed);
  child.stdin.on("error", pipeFailed);
  child.stdout.on("error", () => {}); // The frame iterator surfaces errors to the caller.
  const input = frames(child.stdout);
  let nextId = 0;

  /** Write one compact request or notification. */
  function send(message: Json) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  }

  /** Skip notifications and require exactly the outstanding JSON-RPC reply ID. */
  async function reply(id: number) {
    for (;;) {
      const frame = await input.next();
      assert(!frame.done, "MCP stdout closed before reply");
      let parsed: unknown;
      try {
        parsed = JSON.parse(frame.value);
      } catch {
        throw new Error("Invalid MCP JSON");
      }
      const message = object(parsed);
      assert(message.jsonrpc === "2.0", "Unexpected MCP version");
      if (typeof message.method === "string" && !("id" in message) &&
          !("result" in message) && !("error" in message)) continue;
      assert(message.id === id && !("method" in message) &&
        ("result" in message) !== ("error" in message), "Uncorrelated MCP response");
      if ("error" in message) {
        const error = object(message.error);
        assert(Number.isSafeInteger(error.code) && typeof error.message === "string",
          "Malformed JSON-RPC error");
        throw new Error("JSON-RPC error " + error.code);
      }
      return message;
    }
  }

  /** Send a request and bound the wait for its correlated response. */
  async function rpc(method: string, params: Json): Promise<Json> {
    const id = ++nextId;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      send({ id, method, params });
      const response = await Promise.race([
        reply(id),
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => reject(new Error("MCP reply timed out")), 5000);
        }),
      ]);
      return object(response.result);
    } finally {
      clearTimeout(timer);
    }
  }

  /** Decode only the structured envelope and surface typed refusals. */
  const call: Call = async (tool, args) => {
    const result = await rpc("tools/call", { name: "memory_v1_" + tool, arguments: args });
    const envelope = object(result.structuredContent);
    if (envelope.ok === false && result.isError === true) throw new Refusal(object(envelope.error));
    assert(envelope.ok === true && (result.isError === undefined || result.isError === false),
      "Unexpected Memory envelope");
    return { data: object(envelope.data), replayed: envelope.replayed };
  };

  try {
    const init = await rpc("initialize", { protocolVersion: protocol, capabilities: {},
      clientInfo: { name: "memory-v1-consumer-smoke", version: "1" } });
    assert(init.protocolVersion === protocol, "Unexpected negotiated protocol");
    object(object(init.capabilities).tools);
    send({ method: "notifications/initialized" });
    const tools = records((await rpc("tools/list", {})).tools);
    for (const name of ["capabilities", ...required]) {
      const tool = tools.find(tool => tool.name === "memory_v1_" + name);
      assert(tool, "Required tool missing from MCP catalog (" + name + ")");
      object(tool.inputSchema);
      object(tool.outputSchema);
    }
    return await run(call);
  } finally {
    child.stdin.end();
    const terminate = setTimeout(() => child.kill("SIGTERM"), 250);
    const kill = setTimeout(() => child.kill("SIGKILL"), 1250);
    await closed;
    clearTimeout(terminate);
    clearTimeout(kill);
  }
}

/** Verify discovered v1 authority for the methods the workflow will call. */
function checkMethods(caps: Json, needed: string[]) {
  const { methods } = caps;
  assert(caps.api_version === 1 && Array.isArray(methods) &&
    needed.every(tool => methods.includes("memory_v1_" + tool)), "Missing v1 capabilities");
}

/** Validate a revision pin before reusing it as a numeric request field. */
function pin(note: Json, space: string) {
  const { note_id, revision } = note;
  assert(note.space_id === space && typeof note_id === "string" && note_id.length > 0 &&
    typeof revision === "number" && Number.isSafeInteger(revision) && revision > 0,
    "Invalid note pin");
  return { space_id: space, note_id, revision };
}

/** Check one typed nonretryable refusal. Protocol errors and EOF fail this assertion. */
async function refused(call: Call, tool: string, args: Json, code: string) {
  await assert.rejects(call(tool, args),
    error => error instanceof Refusal && error.code === code && error.retryable === false);
}

/** Exercise the notes-only consumer workflow against a fresh synthetic store. */
async function notesSmoke(fix: Fixture) {
  const catalog = [...noteTools, "transcript"];
  const journal = await open(join(fix.dir, "memory-v1-consumer-intents.jsonl"), "wx", 0o600);
  /** Read the data from a successful notes envelope. */
  const read = async (call: Call, tool: string, args: Json) => (await call(tool, args)).data;

  /** Save a new intent before sending it. Recovery reuses the saved arguments. */
  async function write(call: Call, tool: string, input: Json) {
    const args = { ...input, idempotency_key: randomUUID() };
    await journal.writeFile(JSON.stringify({ method: "memory_v1_" + tool, arguments: args }) + "\n");
    await journal.sync();
    const { data, replayed } = await call(tool, args);
    assert(replayed === false, "Expected a first-commit receipt");
    return { data, args };
  }

  /** Validate and pin the sole item in a batch receipt. */
  function batchPin(data: Json, space: string, key: string) {
    const items = records(data.items);
    assert(items.length === 1 && items[0].key === key && items[0].deduplicated === false,
      "Unexpected batch receipt");
    return pin(items[0], space);
  }

  /** Rediscover notes authority and bind requests to the opaque generation. */
  async function discover(call: Call) {
    const caps = await read(call, "capabilities", { workspace });
    checkMethods(caps, ["capabilities", ...noteTools]);
    const { store_id, general_space_id } = caps;
    assert(typeof store_id === "string" && store_id && typeof general_space_id === "string" &&
      general_space_id && caps.can_manage_spaces === true, "Expected an owner-managed notes store");
    return { scope: { workspace, store_id }, general: general_space_id };
  }

  /** Add a single synthetic note and keep the original intent for replay. */
  async function add(call: Call, scope: Json, space: string, key: string, note: Json) {
    const result = await write(call, "note_add_batch", { ...scope, space_id: space,
      items: [{ key, note }] });
    return { ...result, pin: batchPin(result.data, space, key) };
  }

  const outsideMarker = "Excluded synthetic work marker";
  const task = {
    category: "task", title: "Check the synthetic sample", body: "Check the sample. Draft annotation.",
    fields: { status: "open", assignee: "synthetic-author" },
  };
  const revisedBody = "Check the sample. Synthetic source-only annotation.";

  try {
    const saved = await bridge(fix, catalog, async call => {
      await refused(call, "transcript", { workspace, session: workspace }, "archive_disabled");
      const { scope, general } = await discover(call);
      const spaces = records((await read(call, "space_list", scope)).items);
      const initial = records((await read(call, "note_list", { ...scope, spaces: [general] })).sections);
      assert(spaces.length === 1 && spaces[0].client_key === "general" &&
        spaces[0].kind === "durable" && spaces[0].space_id === general &&
        initial.length === 1 && initial[0].space_id === general && records(initial[0].items).length === 0,
        "Expected a fresh synthetic workspace with only the built-in General space");

      /** Create a synthetic space and resolve its opaque ID from the receipt. */
      async function create(client_key: string, kind: "durable" | "work") {
        const { data } = await write(call, "space_create", { ...scope, client_key, kind, name: client_key });
        assert(data.client_key === client_key && data.kind === kind && data.state === "open" &&
          typeof data.space_id === "string" && data.space_id, "Unexpected space receipt");
        return data.space_id;
      }

      const durable = await create("synthetic-durable", "durable");
      const workA = await create("synthetic-a", "work");
      const workB = await create("synthetic-b", "work");
      assert(new Set([general, durable, workA, workB]).size === 4, "Expected four distinct spaces");

      // Five complete items put the General section over its tighter byte share.
      const generalNotes = [];
      for (const sample of [1, 2, 3, 4, 5]) {
        const note = await add(call, scope, general, "general-" + sample, {
          category: "fact", title: "Synthetic baseline sample " + sample,
          body: "The synthetic checklist records one completed sample.",
        });
        generalNotes.push(note.pin);
      }
      const excluded = await add(call, scope, workB, "excluded", {
        category: "fact", title: outsideMarker, body: outsideMarker,
      });
      const draft = await add(call, scope, workA, "draft", task);
      const twin = await add(call, scope, workB, "draft", task);
      assert(draft.pin.note_id !== twin.pin.note_id,
        "Identical drafts in distinct work spaces must have independent note IDs");
      const updated = await write(call, "note_update_batch", { ...scope, space_id: workA,
        items: [{ key: "draft", note_id: draft.pin.note_id, expect_revision: draft.pin.revision,
          body: revisedBody, fields: { status: "in_progress" } }] });
      const head = batchPin(updated.data, workA, "draft");
      assert(head.note_id === draft.pin.note_id && head.revision > draft.pin.revision,
        "Expected an updated draft revision");

      const control = await read(call, "brief", { ...scope, spaces: [workB], limit_per_space: 2 });
      const selection = { ...scope, spaces: [general, workA], limit_per_space: 10 };
      const sectionBudget = 1024;
      const loose = await read(call, "brief", { ...selection, budget_bytes: 8192 });
      const tight = await read(call, "brief", { ...selection, budget_bytes: sectionBudget * 2 });
      assert(JSON.stringify(control).includes(outsideMarker) &&
        !JSON.stringify(loose).includes(outsideMarker) &&
        !JSON.stringify(tight).includes(outsideMarker), "Brief did not respect the selection");

      const looseSections = records(loose.sections);
      const tightSections = records(tight.sections);
      assert([looseSections, tightSections].every(sections => sections.length === 2 &&
        sections[0].space_id === general && sections[1].space_id === workA), "Unexpected brief sections");
      const looseGeneral = records(looseSections[0].items).map(item => pin(item, general));
      assert(looseGeneral.length === generalNotes.length &&
        isDeepStrictEqual(new Set(looseGeneral), new Set(generalNotes)) &&
        looseSections[0].next_cursor === null &&
        Buffer.byteLength(JSON.stringify(looseSections[0].items)) > sectionBudget,
        "Loose brief did not establish byte pressure in General");
      const tightGeneral = records(tightSections[0].items).map(item => pin(item, general));
      assert(tightGeneral.length > 0 && tightGeneral.length < looseGeneral.length &&
        isDeepStrictEqual(tightGeneral, looseGeneral.slice(0, tightGeneral.length)) &&
        tightSections[0].truncated === true && typeof tightSections[0].next_cursor === "string" &&
        tightSections[0].next_cursor.length > 0, "Tight brief did not truncate the General section");
      assert(tightSections.every(section => Buffer.byteLength(JSON.stringify(section.items)) <= sectionBudget) &&
        isDeepStrictEqual(records(tightSections[1].items).map(item => pin(item, workA)), [head]),
        "Tight brief exceeded a section budget or lost the selected draft");
      return { scope, general, durable, workA, workB, draft: draft.pin, head,
        generalNotes, excluded: excluded.pin, twin: twin.pin };
    });

    await bridge(fix, catalog, async call => {
      const { scope, general } = await discover(call);
      assert(isDeepStrictEqual(scope, saved.scope) && general === saved.general,
        "Store or General identity changed during reconnect");
      const { draft, head, durable, workA, workB } = saved;
      const recovered = await read(call, "note_get", { ...scope, ...draft });
      assert(isDeepStrictEqual(pin(recovered, workA), draft) && recovered.body === task.body &&
        recovered.title === task.title && recovered.category === task.category && recovered.current_state === "active" &&
        object(recovered.fields).status === "open", "Exact draft recovery failed");
      const peer = await read(call, "note_get", { ...scope, ...saved.twin });
      assert(isDeepStrictEqual(pin(peer, workB), saved.twin) && peer.category === recovered.category &&
        peer.title === recovered.title && peer.body === recovered.body, "Cross-space draft content differs");

      const { data: publication } = await write(call, "note_publish", { ...scope, target_space_id: durable,
        source: { space_id: workA, note_id: head.note_id, expect_revision: head.revision },
        content: { category: "fact", title: "Synthetic result", body: "The sample was checked." } });
      const target = pin(publication, durable);
      const provenance = records(publication.published_from);
      assert(target.note_id !== head.note_id && publication.deduplicated === false && provenance.length === 1 &&
        isDeepStrictEqual(pin(provenance[0], workA), head),
        "Publication receipt lost the exact source pin");
      const hidden = await read(call, "note_get", { ...scope, ...target });
      assert(hidden.current_state === "unverified" && hidden.body === "The sample was checked." &&
        isDeepStrictEqual(hidden.published_from, [{ outside_selection: true }]),
        "Unexpected published content or hidden provenance");
      const expanded = await read(call, "note_get", { ...scope, ...target, source_spaces: [workA] });
      const edges = records(expanded.published_from);
      assert(edges.length === 1 && isDeepStrictEqual(pin(edges[0], workA), head) &&
        edges[0].target_revision === target.revision && edges[0].needs_recheck === false,
        "Expanded provenance lost the exact source or attachment pin");

      const approved = { category: "task", title: "Review the synthetic result",
        body: "Confirm the sample count." };
      const successor = await add(call, scope, workB, "successor", approved);
      const replay = await call("note_add_batch", successor.args);
      assert(replay.replayed === true && isDeepStrictEqual(replay.data, successor.data),
        "Successor replay did not return the original receipt");
      const note = await read(call, "note_get", { ...scope, ...successor.pin });
      assert(successor.pin.note_id !== head.note_id && isDeepStrictEqual(pin(note, workB), successor.pin) &&
        note.title === approved.title && note.body === approved.body && note.category === approved.category &&
        isDeepStrictEqual(note.fields, { status: "open" }) && records(note.published_from).length === 0,
        "Successor differs from the approved sanitized task");
      await refused(call, "note_get", { ...scope, space_id: workB, note_id: head.note_id }, "not_found");
      const original = await read(call, "note_get", { ...scope, space_id: workA, note_id: head.note_id });
      assert(isDeepStrictEqual(pin(original, workA), head) && original.current_state === "active" &&
        original.body === revisedBody && object(original.fields).status === "in_progress" &&
        object(original.fields).assignee === "synthetic-author", "Original task changed during handoff");

      const ordered = [durable, workB, general, workA];
      const { sections } = await read(call, "note_list", { ...scope, spaces: ordered, limit_per_space: 10 });
      const groups = records(sections);
      const expected = [[target], [saved.excluded, saved.twin, successor.pin], saved.generalNotes, [head]];
      assert(groups.length === ordered.length && groups.every((section, index) =>
        section.space_id === ordered[index] && section.next_cursor === null &&
        isDeepStrictEqual(records(section.items).map(item => pin(item, ordered[index])), expected[index])),
      "Notes were not partitioned into the requested spaces");
    });
  } finally {
    await journal.close();
  }
}

/** Check source coverage without treating an exhausted walk as complete capture. */
function coverageSources(value: unknown) {
  const sources = new Set<string>();
  for (const entry of records(value)) {
    const { source } = entry;
    assert(typeof source === "string" && ["native", "run", "pool", "bridge"].includes(source) &&
      !sources.has(source) && ["messages", "tool_calls", "tool_results"].every(key =>
        ["unknown", "partial", "not_captured"].some(coverage => coverage === entry[key])),
    "Malformed archive source coverage");
    sources.add(source);
  }
  assert(sources.size > 0, "Missing archive source coverage");
  return sources;
}

/** Read one provisioned exact session and require meaningful continuation and coverage. */
async function archiveSmoke(fix: Fixture, session: string) {
  await bridge(fix, ["transcript"], async call => {
    const { data: caps } = await call("capabilities", { workspace, scope: "archive" });
    checkMethods(caps, ["transcript"]);
    assert(caps.scope === "archive" && caps.workspace === workspace, "Unexpected archive scope");
    const supported = coverageSources(caps.sources);
    const request = { workspace, session, limit: 1 };
    const seen = new Set<string>();
    let cursor: string | null = null;
    let partial: { id: string; offset: number } | undefined;
    for (let page = 0; page < 64; page++) {
      const { data } = await call("transcript", cursor === null ? request : { ...request, cursor });
      const coverage = object(data.coverage);
      const sources = coverageSources(coverage.sources);
      assert(coverage.range === "authorized_scan" && coverage.order === "ingest_or_reconstructed" &&
        coverage.known_gaps === null, "Unexpected archive coverage");
      const next = data.next_cursor;
      assert(next === null || (typeof next === "string" && /^[\x00-\x7f]{1,256}$/.test(next)),
        "Missing or malformed archive cursor");
      const items = records(data.items);
      assert(items.length <= request.limit, "Archive page exceeded its limit");
      for (const item of items) {
        const { event_id, offset_bytes, source, text, more } = item;
        assert(item.session === session && typeof event_id === "string" && event_id &&
          typeof source === "string" && supported.has(source) && sources.has(source) &&
          typeof item.kind === "string" && (item.author === null || typeof item.author === "string") &&
          (item.event_time_ms === null || Number.isSafeInteger(item.event_time_ms)) &&
          typeof text === "string" && typeof more === "boolean" &&
          Number.isSafeInteger(offset_bytes) && offset_bytes === (partial?.offset ?? 0) &&
          (partial ? partial.id === event_id : !seen.has(event_id)), "Invalid exact-session event part");
        if (more) {
          const offset = Number(offset_bytes) + Buffer.byteLength(text);
          assert(next !== null && offset > Number(offset_bytes) && Number.isSafeInteger(offset),
            "Partial archive event lacks a usable continuation");
          partial = { id: event_id, offset };
        } else {
          seen.add(event_id);
          partial = undefined;
        }
      }
      if (next === null) {
        assert(!partial && page > 0 && seen.size >= 2, "Expected at least two complete synthetic events");
        return;
      }
      cursor = next;
    }
    throw new Error("Synthetic archive exceeded the 64-page smoke bound");
  });
}

try {
  const fix = await fixture(process.argv.slice(2));
  if (fix.archive) await archiveSmoke(fix, fix.archive.session);
  else await notesSmoke(fix);
  console.log("Memory v1 synthetic " + (fix.archive ? "archive" : "notes") + " smoke passed");
} catch (error) {
  console.error(error instanceof Error ? error.message : "Memory v1 smoke failed");
  process.exitCode = 1;
}
