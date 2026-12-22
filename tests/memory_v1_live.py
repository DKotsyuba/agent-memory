#!/usr/bin/env python3
"""Qualify candidate Memory binaries against disposable synthetic MCP residents."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
from threading import Event
import time
from unittest.mock import patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from memory_v1 import (
    ApplicationError, JsonRpcError, LIMIT_KEYS, PROTOCOL, ProtocolError, Session, Stdio,
    PREFIX, PUBLICATION_METHODS, SPACE_METHODS, is_synthetic, mutate,
    publication_receipt, publication_smoke,
    receipt, require, smoke, space_receipt, spaces_smoke, withdrawal_receipt, write_intent,
)


WORKSPACE = "memory-v1-synthetic"
CHECKPOINT_METHODS = {"memory_v1_checkpoint_get", "memory_v1_checkpoint_save"}
ARCHIVE_METHODS = {"memory_v1_sessions", "memory_v1_transcript", "memory_v1_recall", "memory_v1_restore"}
ARCHIVE_SOURCES = {"native", "run", "pool", "bridge"}
ARCHIVE_LIMITS = {"max_items": 50, "max_query_bytes": 512, "cursor_ttl_seconds": 3600,
                  "max_page_bytes": 98304}
ARCHIVE_TIME_FIELDS = {"from_ms", "until_ms"}
ARCHIVE_MAX_TIME_MS = (1 << 53) - 1
ARCHIVE_SCOPE = {"workspace": WORKSPACE, "scope": "archive"}
ARCHIVE_SESSION = " Synthetic archive session "


def run(command, cwd):
    """Run a bounded fixture setup command with diagnostics on stderr."""
    subprocess.run(command, cwd=cwd, stdin=subprocess.DEVNULL, check=True, timeout=60)


def initialize(wire):
    """Negotiate MCP independently of any workspace capability call."""
    reply = wire.rpc("initialize", {
        "protocolVersion": PROTOCOL, "capabilities": {},
        "clientInfo": {"name": "memory-v1-live", "version": "1"},
    })
    require(reply.get("protocolVersion") == PROTOCOL, "Unsupported MCP protocol")
    wire.rpc("notifications/initialized", {}, notify=True)


def initialize_legacy(wire):
    """Negotiate ordinary MCP and return the legacy tool names."""
    initialize(wire)
    return {entry["name"] for entry in wire.rpc("tools/list", {})["tools"]}


def tool(wire, name, arguments):
    """Call a named MCP tool with the supplied argument object."""
    return wire.rpc("tools/call", {"name": name, "arguments": arguments})


class Fixture:
    """Own a synthetic Git project, resident configuration, and socket."""

    def __init__(self, base, *, endpoint=None):
        """Create independent fixture state, optionally reusing a sibling's socket path."""
        self.base = base
        base.mkdir(mode=0o700)
        self.project = base / "projects" / WORKSPACE
        self.project.mkdir(parents=True)
        self.socket = endpoint if endpoint is not None else base / "m"
        require(len(os.fsencode(self.socket)) < 108,
                "Unix socket path is too long. Use a shorter private TMPDIR.")
        self.config = base / "memory.toml"
        projects, state, endpoint = [
            json.dumps(str(path), ensure_ascii=False)
            for path in (self.project.parent, base / "state", self.socket)
        ]
        self.config.write_text(
            f"[service]\nregister_roots = [{projects}]\n"
            f"state_dir = {state}\nsocket = {endpoint}\n"
            "bm25 = true\nfetch_seconds = 0\nrefresh_seconds = 3600\n",
            encoding="utf-8",
        )
        (self.project / "README.md").write_text("# Synthetic Memory fixture\n", encoding="utf-8")
        run(["git", "init", "--quiet", "--template=", "-b", "main"], self.project)
        run(["git", "add", "README.md"], self.project)
        run(["git", "-c", "user.name=Memory fixture", "-c", "user.email=fixture@example.invalid",
             "commit", "--quiet", "-m", "Synthetic fixture"], self.project)

    def command(self, binary, *args):
        """Pin the service configuration and socket for the selected binary."""
        return [str(binary), "--service-config", str(self.config), *args,
                "--socket", str(self.socket)]

    def mcp(self, binary, *, v1=True, conversations_config=None, workspace=WORKSPACE):
        """Return a bounded MCP client with an explicit fixture workspace and socket."""
        flags = ["--structured", "--api-v1"] if v1 else ["--structured"]
        if conversations_config is not None:
            flags.extend(["--conversations-config", str(conversations_config)])
        return Stdio(self.command(binary, "--root", str(self.project),
                                  "--workspace", workspace, "mcp", *flags), 5)

    @contextmanager
    def resident(self, binary, *, register=True):
        """Serve the private fixture, optionally registering it before yielding."""
        process = subprocess.Popen(
            self.command(binary, "serve"), cwd=self.base, stdin=subprocess.DEVNULL,
            start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 15
            with socket.socket(socket.AF_UNIX) as probe:
                probe.settimeout(0.25)
                while True:
                    require(process.poll() is None, "Fixture resident exited before readiness")
                    try:
                        probe.connect(str(self.socket))
                        break
                    except (FileNotFoundError, ConnectionRefusedError, TimeoutError):
                        require(time.monotonic() < deadline, "Fixture resident readiness timed out")
                        time.sleep(0.05)
            if register:
                run(self.command(binary, "--root", str(self.project), "--workspace", WORKSPACE,
                                 "init", "--embeddings", "off"), self.base)
            yield
        finally:
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=3)
            finally:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait(timeout=3)

    def legacy_total(self, binary):
        """Read the exact live-note count using the legacy MCP catalog."""
        with self.mcp(binary, v1=False) as wire:
            catalog = initialize_legacy(wire)
            require("memory_note_list" in catalog and not any(name.startswith("memory_v1_") for name in catalog),
                    "Unexpected legacy tool catalog")
            reply = tool(wire, "memory_note_list", {"limit": 1})
            data = reply.get("structuredContent")
            require(not reply.get("isError") and isinstance(data, dict)
                    and type(data.get("total")) is int, "Legacy note list failed")
            return data["total"]


def refused(session, operation, args, *expected):
    """Return a structured application refusal with an allowed code."""
    try:
        session.call(operation, args)
    except ApplicationError as error:
        require(error.error["code"] in expected,
                f"Expected {expected}, received {error.error['code']}")
        return error.error
    else:
        raise ProtocolError(f"{operation} unexpectedly succeeded, expected {expected}")


def check_catalog_names(catalog):
    """Require the complete unpaginated v1 catalog independently of scope discovery."""
    expected_catalog = PUBLICATION_METHODS | CHECKPOINT_METHODS | ARCHIVE_METHODS
    require(len(catalog["tools"]) == len(expected_catalog) and not catalog.get("nextCursor")
            and {spec["name"] for spec in catalog["tools"]} == expected_catalog,
            "Unexpected v1 tool catalog")


def check_catalog(wire):
    """Check declared input closure and the key success and refusal shapes used by the fixture."""
    catalog = wire.rpc("tools/list", {})
    check_catalog_names(catalog)
    for tool_spec in catalog["tools"]:
        name = tool_spec["name"]
        input_schema = tool_spec["inputSchema"]
        require(input_schema["type"] == "object" and input_schema["additionalProperties"] is False
                and "workspace" in input_schema["required"], f"Open input schema for {name}")
        outcomes = tool_spec["outputSchema"]["oneOf"]
        successes = [entry for entry in outcomes if entry["properties"]["ok"]["const"] is True]
        failure, = [entry for entry in outcomes if entry["properties"]["ok"]["const"] is False]
        success = successes[0]
        success_props, failure_props = success["properties"], failure["properties"]
        require(success_props["ok"]["const"] is True and failure_props["ok"]["const"] is False
                and {"ok", "data"} <= set(success["required"])
                and {"ok", "error"} <= set(failure["required"]), f"Invalid result union for {name}")
        error = failure_props["error"]
        require({"code", "retryable", "details"} <= set(error["required"])
                and [error["properties"][key]["type"] for key in ("code", "retryable", "details")]
                == ["string", "boolean", "object"], f"Invalid error schema for {name}")
        data = success_props["data"]
        fields = data.get("properties", {})
        if name == "memory_v1_capabilities":
            check_capability_schema(input_schema, data)
        elif name == "memory_v1_note_get":
            require("store_id" in input_schema["required"]
                    and {"note_id", "revision", "current_state", "fields", "published_from"} <= set(data["required"])
                    and fields["current_state"]["type"] == "string"
                    and fields["revision"]["type"] == "integer"
                    and fields["fields"]["type"] == "object", "Invalid point-read schema")
        elif name in {"memory_v1_note_add_batch", "memory_v1_note_update_batch"}:
            item = input_schema["properties"]["items"]["items"]
            nested_key = "note" if name == "memory_v1_note_add_batch" else "fields"
            require(item["additionalProperties"] is False
                    and item["properties"][nested_key]["additionalProperties"] is False,
                    f"Open batch item schema for {name}")
            if nested_key == "note":
                variants = item["properties"]["note"]["oneOf"]
                require(all(variant["properties"]["category"]["const"] != "experiment"
                            for variant in variants), "Add schema advertises unsupported experiments")
            receipt_item = fields["items"]["items"]
            require("replayed" in success["required"] and success_props["replayed"]["type"] == "boolean"
                    and fields["items"]["type"] == "array"
                    and {"key", "space_id", "note_id", "revision", "deduplicated"}
                    <= set(receipt_item["required"])
                    and receipt_item["properties"]["revision"]["type"] == "integer"
                    and receipt_item["properties"]["deduplicated"]["type"] == "boolean",
                    f"Invalid receipt schema for {name}")
        elif name in CHECKPOINT_METHODS:
            required = {"workspace", "store_id", "checkpoint_store_id", "task"}
            data_required = {"task", "revision"}
            if name == "memory_v1_checkpoint_save":
                required.update({"idempotency_key", "expect_revision", "draft"})
                require("replayed" in success["required"]
                        and success_props["replayed"]["type"] == "boolean",
                        "Checkpoint save receipt has no replay flag")
                draft = input_schema["properties"]["draft"]
                require(draft["additionalProperties"] is False, "Checkpoint save accepts extra draft fields")
            else:
                data_required.update({"saved", "current"})
                draft = fields["saved"]
                require({"checked_at_ms", "runs", "experiments", "links"}
                        <= set(fields["current"]["required"]), "Invalid checkpoint observations schema")
            draft_fields = draft["properties"]
            require({"goal", "stage", "assignee"} <= set(draft["required"])
                    and "review_required" not in draft_fields
                    and draft_fields["runs"]["items"]["properties"]["review_required"] == {
                        "type": "boolean", "default": False,
                    }
                    and all(draft_fields[key]["default"] == []
                            for key in ("runs", "experiments", "links", "remaining_checks")),
                    "Invalid checkpoint draft schema")
            require(required <= set(input_schema["required"])
                    and data_required <= set(data["required"])
                    and "execution" in input_schema["properties"]
                    and "execution" not in input_schema["required"],
                    f"Unexpected checkpoint selector or result schema for {name}")
        elif name in ARCHIVE_METHODS:
            require("replayed" not in success_props, f"Unexpected replay schema for {name}")
            check_archive_page_schema(name, input_schema, data)


def check_capability_schema(input_schema, data):
    """Check each capability branch's required keys rather than the union wrapper."""
    variants = data.get("oneOf", [])
    require(len(variants) == 3, "Expected notes, checkpoint and archive capability branches")
    by_scope = {branch["properties"]["scope"]["const"]: branch for branch in variants}
    require(by_scope.keys() == {"notes", "checkpoints", "archive"}, "Unexpected capability scopes")
    conditional = input_schema.get("then", {})
    require(set(input_schema["properties"]["scope"]["enum"]) == by_scope.keys()
            and input_schema["if"]["properties"]["scope"]["const"] == "checkpoints"
            and "scope" in input_schema["if"]["required"]
            and "store_id" in conditional.get("required", [])
            and "store_id" in input_schema["else"]["not"]["required"]
            and "store_id" not in input_schema["required"], "Unexpected capability scope selector")
    notes = by_scope["notes"]
    checkpoints = by_scope["checkpoints"]
    fields = notes["properties"]
    cp_fields = checkpoints["properties"]
    require({"api_version", "scope", "store_id", "can_manage_checkpoints",
             "checkpoint_store_id", "methods"} <= set(checkpoints["required"])
            and cp_fields["can_manage_checkpoints"]["type"] == "boolean"
            and set(cp_fields["methods"]["items"]["enum"]) == CHECKPOINT_METHODS,
            "Checkpoint capability schema is missing scoped discovery")
    require({"api_version", "store_id", "general_space_id", "can_manage_spaces",
             "open_spaces_remaining", "limits", "methods"} <= set(notes["required"])
            and set(fields["methods"]["items"]["enum"]) == PUBLICATION_METHODS
            and fields["open_spaces_remaining"]["type"] == "integer",
            "Notes capability schema is missing required fields")
    limits = fields["limits"]
    keys = (*LIMIT_KEYS, "max_open_spaces")
    require(set(keys) <= set(limits["required"])
            and all(limits["properties"][key]["type"] == "integer" for key in keys)
            and type(limits["properties"]["max_open_spaces"]["const"]) is int
            and limits["properties"]["max_open_spaces"]["const"] == 1024,
            "Capabilities limits schema differs from the client contract")
    archive = by_scope["archive"]
    fields = archive["properties"]
    require(set(archive["required"]) == {"api_version", "scope", "workspace", "methods", "sources", "limits"}
            and fields["api_version"]["const"] == 1 and fields["workspace"]["type"] == "string"
            and not {"store_id", "checkpoint_store_id"} & fields.keys()
            and fields["methods"]["type"] == "array"
            and set(fields["methods"]["items"]["enum"]) == ARCHIVE_METHODS,
            "Archive capability schema is missing scoped discovery")
    limits = fields["limits"]
    require(set(limits["required"]) == ARCHIVE_LIMITS.keys()
            and all(limits["properties"][key]["const"] == value for key, value in ARCHIVE_LIMITS.items()),
            "Archive limits schema differs from the client contract")
    check_archive_source_schema(fields["sources"])


def check_archive_source_schema(schema):
    """Check the shared archive coverage vocabulary in discovery and pages."""
    item = schema["items"]
    fields = item["properties"]
    facets = {"messages", "tool_calls", "tool_results"}
    native = item.get("then", {}).get("properties", {})
    require(schema["type"] == "array" and set(item["required"]) == facets | {"source"}
            and set(fields["source"].get("enum", [])) == ARCHIVE_SOURCES
            and fields["source"].get("type", "string") == "string"
            and all(set(fields[key]["enum"]) == {"unknown", "partial", "not_captured"} for key in facets)
            and item.get("if", {}).get("properties", {}).get("source", {}).get("const") == "native"
            and all(native.get(key, {}).get("const") == "not_captured" for key in ("tool_calls", "tool_results")),
            "Invalid archive source coverage schema")


def check_archive_page_schema(name, input_schema, data):
    """Check strict archive selectors and distinguish continuation from terminal pages."""
    required = {"workspace"}
    time_fields = set()
    if name != "memory_v1_sessions":
        required.add("session")
        time_fields = ARCHIVE_TIME_FIELDS
    if name == "memory_v1_recall":
        required.add("query")
    inputs = input_schema["properties"]
    require(set(input_schema["required"]) == required
            and set(inputs) == required | {"limit", "cursor"} | time_fields
            and all(inputs[key]["type"] == "string" for key in required | {"cursor"})
            and all(inputs["limit"][key] == value for key, value in {
                "type": "integer", "minimum": 1, "maximum": 50, "default": 20,
            }.items()), f"Invalid archive selector schema for {name}")
    for key in time_fields:
        bound = inputs[key]
        require(bound.get("type") == "integer" and bound.get("minimum") == -ARCHIVE_MAX_TIME_MS
                and bound.get("maximum") == ARCHIVE_MAX_TIME_MS,
                f"Invalid archive time bound schema for {name}.{key}")
    fields = data["properties"]
    cursor = inputs["cursor"]
    cursor_branches = fields["next_cursor"].get("oneOf", [])
    require(set(data["required"]) == {"items", "next_cursor", "coverage"}
            and fields["items"]["type"] == "array"
            and cursor.get("minLength") == 1 and cursor.get("maxLength") == 256
            and cursor.get("pattern") == r"^[\x00-\x7f]+$"
            and len(cursor_branches) == 2 and cursor in cursor_branches and {"type": "null"} in cursor_branches,
            f"Invalid archive page schema for {name}")
    coverage = fields["coverage"]
    coverage_fields = coverage["properties"]
    require(set(coverage["required"]) == {"sources", "known_gaps", "order", "range"}
            and (coverage_fields["known_gaps"].get("type") == "null"
                 or "const" in coverage_fields["known_gaps"] and coverage_fields["known_gaps"]["const"] is None)
            and coverage_fields["order"]["const"] == "ingest_or_reconstructed"
            and coverage_fields["range"]["const"] == "authorized_scan", "Invalid archive page coverage schema")
    check_archive_source_schema(coverage_fields["sources"])
    item = fields["items"]["items"]
    item_types = {"session": {"string"}}
    if name != "memory_v1_sessions":
        item_types.update(event_id={"string"}, source={"string"}, kind={"string"}, text={"string"},
                          event_time_ms={"integer", "null"}, author={"string", "null"},
                          offset_bytes={"integer"}, more={"boolean"})
    require(set(item["required"]) == item_types.keys() and item["properties"].keys() == item_types.keys(),
            f"Invalid archive item schema for {name}")
    for key, expected_types in item_types.items():
        value_schema = item["properties"][key]
        if key == "source":
            require(set(value_schema.get("enum", [])) == ARCHIVE_SOURCES, "Invalid archive event source schema")
        actual = value_schema.get("type", "string" if key == "source" else ())
        require(({actual} if isinstance(actual, str) else set(actual)) == expected_types,
                f"Invalid archive item type for {name}.{key}")


def check_candidate(fixture, candidate):
    """Run the example, replay its receipts, and exercise Step 1 scope validation."""
    journal_path = fixture.base / "intents.jsonl"
    before = fixture.legacy_total(candidate)
    with journal_path.open("x", encoding="utf-8") as journal:
        note_id, add_replayed, update_replayed = smoke(
            lambda: fixture.mcp(candidate), WORKSPACE, journal,
        )
    require(not add_replayed and not update_replayed, "Happy path required a write replay")
    add, update, _ = [json.loads(line)["arguments"]
                      for line in journal_path.read_text(encoding="utf-8").splitlines()]
    with fixture.mcp(candidate) as wire:
        session = Session(wire, WORKSPACE)
        check_catalog(wire)
        for operation, args in (("note_add_batch", add), ("note_update_batch", update)):
            replay = session.call(operation, args)
            item = receipt(replay, args["items"][0], session.space)
            require(replay.get("replayed") is True and item["note_id"] == note_id,
                    f"{operation} did not return its original receipt")
            if operation == "note_add_batch":
                require(item["revision"] == update["items"][0]["expect_revision"],
                        "Add replay returned the updated revision")
        changed_item = dict(add["items"][0], note=dict(add["items"][0]["note"], body="Changed."))
        refused(session, "note_add_batch", dict(add, items=[changed_item]), "idempotency_mismatch")

        fresh = dict(add, idempotency_key=str(uuid.uuid4()))
        missing = {key: value for key, value in fresh.items() if key != "space_id"}
        refused(session, "note_add_batch", missing, "invalid_arguments")
        wrong_space = "sp_" + "0" * 32
        refused(session, "note_add_batch", dict(fresh, space_id=wrong_space), "invalid_selection")
        refused(session, "note_add_batch", dict(fresh, space_id=""),
                "invalid_arguments", "invalid_selection")
        refused(session, "note_add_batch", dict(fresh, spaces=[session.space, wrong_space]),
                "invalid_arguments")
        refused(session, "note_add_batch", dict(fresh, store_id="db_" + "0" * 32),
                "store_mismatch")
        point_read = {"workspace": WORKSPACE, "space_id": session.space, "note_id": note_id}
        refused(session, "note_get", point_read, "invalid_arguments")
        refused(session, "note_get", dict(point_read, store_id="db_" + "0" * 32),
                "store_mismatch")
        refused(session, "note_get", dict(
            point_read, store_id="db_" + "0" * 32, revision=update["items"][0]["expect_revision"],
        ), "store_mismatch")
        refused(session, "note_get", dict(point_read, store_id=session.store, space_id=wrong_space),
                "invalid_selection")
        revision = update["items"][0]["expect_revision"] + 1
        no_op = dict(update["items"][0], expect_revision=revision)
        result = session.call("note_update_batch", dict(
            update, idempotency_key=str(uuid.uuid4()), items=[no_op],
        ))
        require(receipt(result, no_op, session.space)["revision"] == revision
                and result["replayed"] is False, "No-op update changed the revision")
        current = session.call("note_get", dict(point_read, store_id=session.store))["data"]
        require(current["revision"] == revision and current["current_state"] == "active",
                "Synthetic task did not remain active at the updated revision")
        historical = session.call("note_get", dict(
            point_read, store_id=session.store, revision=revision - 1,
        ))["data"]
        require(historical["revision"] == revision - 1 and historical["current_state"] == "active"
                and historical["fields"]["status"] == "open",
                "Historical read did not return original fields and current lifecycle state")

    require(fixture.legacy_total(candidate) == before + 1, "Rejected or replayed request wrote a note")
    check_legacy_selection(fixture, candidate, wrong_space)


def check_lost_replies(fixture, candidate):
    """Simulate reply loss after a real commit, then check replay after a clean restart."""
    operations = {"memory_v1_note_add_batch", "memory_v1_note_update_batch"}
    discarded = {}
    recovered = set()

    @contextmanager
    def connect():
        """Wrap each real MCP subprocess and close it on the simulated transport failure."""
        with fixture.mcp(candidate) as wire:
            rpc = wire.rpc

            def intercept(method, params, *, notify=False):
                """Discard each operation's first successful reply before the client sees it."""
                response = rpc(method, params, notify=notify)
                name = params.get("name")
                if method != "tools/call" or name not in operations:
                    return response
                arguments = params["arguments"]
                reply = response.get("structuredContent", {})
                if name not in discarded and reply.get("ok") is True:
                    item = receipt(reply, arguments["items"][0], arguments["space_id"])
                    require(reply["replayed"] is False, "Expected a new committed write")
                    discarded[name] = (arguments, item, wire.process)
                    raise ProtocolError(f"Simulated loss of committed {name} response")
                if name in discarded and name not in recovered:
                    original, item, child = discarded[name]
                    require(arguments == original, "Retry changed the original write arguments")
                    require(child is not wire.process and child.poll() is not None,
                            "Replay did not reconnect in a new MCP process")
                    require(receipt(reply, arguments["items"][0], arguments["space_id"]) == item
                            and reply["replayed"] is True, "Retry changed the committed receipt")
                    recovered.add(name)
                return response

            wire.rpc = intercept
            yield wire

    with fixture.resident(candidate):
        require(fixture.legacy_total(candidate) == 0, "Reply-loss fixture must start empty")
        with (fixture.base / "lost-intents.jsonl").open("x", encoding="utf-8") as journal:
            note_id, add_replayed, update_replayed = smoke(connect, WORKSPACE, journal)
        require(recovered == operations and add_replayed and update_replayed,
                "Client did not recover both discarded replies")
        require(fixture.legacy_total(candidate) == 1, "Reply recovery did not leave exactly one note")

    with fixture.resident(candidate, register=False):
        with fixture.mcp(candidate) as wire:
            session = Session(wire, WORKSPACE)
            for name, (arguments, item, _) in discarded.items():
                require((session.store, session.space) == (arguments["store_id"], arguments["space_id"]),
                        "Restart did not reopen the same notes store")
                replay = session.call(name.removeprefix("memory_v1_"), arguments)
                require(receipt(replay, arguments["items"][0], session.space) == item
                        and replay["replayed"] is True, "Restart did not preserve the committed receipt")
            _, added, _ = discarded["memory_v1_note_add_batch"]
            _, updated, _ = discarded["memory_v1_note_update_batch"]
            current = session.call("note_get", {
                "workspace": WORKSPACE, "store_id": session.store,
                "space_id": session.space, "note_id": note_id,
            })["data"]
            require(current["note_id"] == updated["note_id"] == added["note_id"] == note_id
                    and current["revision"] == updated["revision"] == added["revision"] + 1
                    and current["current_state"] == "active",
                    "Replay or restart changed note identity, revision, or lifecycle state")
        require(fixture.legacy_total(candidate) == 1, "Restart replay did not leave exactly one note")


def check_legacy_selection(fixture, candidate, wrong_space):
    """Prove the legacy batch rejects a v1 selection and accepts the same unscoped batch."""
    before = fixture.legacy_total(candidate)
    name = "memory_note_add_batch"
    payload = {
        "idempotency_key": str(uuid.uuid4()),
        "items": [{"key": "legacy", "note": {
            "category": "fact", "title": "Legacy selection control", "body": "Synthetic.",
        }}],
    }
    with fixture.mcp(candidate, v1=False) as wire:
        require(name in initialize_legacy(wire), "Legacy batch tool is missing")
        try:
            tool(wire, name, dict(payload, space_id=wrong_space))
        except JsonRpcError as error:
            require(error.code == -32602, f"Unexpected legacy selection error: {error.code}")
        else:
            raise ProtocolError("Legacy batch did not reject the v1 selection as invalid params")
        require(fixture.legacy_total(candidate) == before, "Illegal legacy selection wrote a note")
        reply = tool(wire, name, payload)
        receipt = reply.get("structuredContent")
        require(not reply.get("isError") and isinstance(receipt, dict)
                and receipt.get("replayed") is False, "Unscoped legacy batch did not commit")
    require(fixture.legacy_total(candidate) == before + 1, "Legacy control did not add one note")


def check_legacy_scope(fixture, candidate, note_id, marker):
    """Prove legacy list, point read, update and forget leave scoped notes alone."""
    require(fixture.legacy_total(candidate) == 1, "Legacy list counted a work-area note")
    with fixture.mcp(candidate, v1=False) as wire:
        catalog = initialize_legacy(wire)
        reply = tool(wire, "memory_note_list", {"limit": 20})
        require(not reply.get("isError") and marker not in json.dumps(reply),
                "Legacy list revealed the work marker")
        for operation, args in (
            ("memory_show", {"reference": note_id}),
            ("memory_note_update", {"id": note_id, "body": "Unexpected legacy update."}),
            ("memory_note_forget", {"id": note_id, "reason": "Synthetic scope check"}),
        ):
            require(operation in catalog, f"Missing legacy control {operation}")
            reply = tool(wire, operation, args)
            require(reply.get("isError") is True and marker not in json.dumps(reply),
                    f"Legacy {operation} exposed or mutated a work-area note")


def check_sections(session, selection, a, b, note_a, note_b, extra, general_note):
    """Exercise ordered selection, lexical modes, isolation and continuation."""
    for operation, options in (("note_list", {}), ("search", {"query": "scoped"}),
                               ("brief", {"budget_bytes": 4096})):
        arguments = dict(selection, spaces=[b, a], limit_per_space=10, **options)
        sections = session.call(operation, arguments)["data"]["sections"]
        require([section["space_id"] for section in sections] == [b, a],
                f"{operation} changed section order")
        require("Scoped work marker" not in json.dumps(sections[0])
                and "Scoped source" not in json.dumps(sections[0])
                and "Scoped successor" not in json.dumps(sections[1])
                and "Scoped general marker" not in json.dumps(sections),
                f"{operation} leaked an unselected marker")
        for section, expected in zip(sections, ({note_b}, {note_a, extra})):
            require({item["note_id"] for item in section["items"]} == expected
                    and all(item["space_id"] == section["space_id"] for item in section["items"])
                    and general_note not in {item["note_id"] for item in section["items"]},
                    f"{operation} crossed a space boundary")
            if operation == "search":
                require(section["mode"] == "lexical" and section["lag"] == "current",
                        "Unexpected scoped search mode or freshness")
    args = dict(selection, spaces=[a, b], limit_per_space=1)
    first, other = session.call("note_list", args)["data"]["sections"]
    cursor = first["next_cursor"]
    require(isinstance(cursor, str) and cursor and first["truncated"] is True
            and other["next_cursor"] is None, "Missing section continuation")
    rest, = session.call("note_list", dict(args, space_id=a, cursor=cursor))["data"]["sections"]
    require(rest["space_id"] == a and rest["next_cursor"] is None
            and {item["note_id"] for page in (first, rest) for item in page["items"]} == {note_a, extra},
            "Continuation skipped, repeated or crossed a section")
    refused(session, "note_list", dict(args, spaces=[b, a], space_id=a, cursor=cursor),
            "invalid_arguments")
    refused(session, "brief", dict(selection, spaces=[a, b], budget_bytes=1024),
            "invalid_arguments")


def check_spaces(fixture, candidate):
    """Use a fresh store to test scoped handoff, replay, selection and closing."""
    def connect():
        """Open a candidate MCP process against the independent spaces fixture."""
        return fixture.mcp(candidate)

    with (fixture.base / "spaces-intents.jsonl").open("x+", encoding="utf-8") as journal:
        areas, notes, handoff = spaces_smoke(connect, WORKSPACE, journal)
        a, b = [area["space_id"] for area in areas]
        note_a, note_b = [note["note_id"] for note in notes]
        selection = {key: handoff[key] for key in ("workspace", "store_id")}
        store = selection["store_id"]
        with connect() as wire:
            owner = Session(wire, WORKSPACE, needed=SPACE_METHODS)
            remaining = owner.open_spaces_remaining
            require(owner.can_manage_spaces and owner.methods == PUBLICATION_METHODS
                    and type(owner.limits["max_open_spaces"]) is int
                    and owner.limits["max_open_spaces"] == 1024
                    and remaining == owner.limits["max_open_spaces"] - 2,
                    "Unexpected fixture owner capabilities")
            general = owner.space

        def add(space, marker):
            """Add one marker fact to its explicit space."""
            item = {"key": "marker", "note": {
                "category": "fact", "title": marker, "body": marker,
            }}
            note, _ = mutate(connect, WORKSPACE, store, space, "note_add_batch", item, journal)
            return note["note_id"]

        marker = "Scoped work marker"
        extra = add(a, marker)
        general_note = add(general, "Scoped general marker")
        check_legacy_scope(fixture, candidate, extra, marker)

        journal.seek(0)
        intents = [json.loads(line) for line in journal]
        journal.seek(0, os.SEEK_END)
        original = intents[0]["arguments"]
        target = dict(selection, space_id=a, note_id=note_a)
        close = {"space_id": a, "expect_revision": areas[0]["revision"]}
        with connect() as wire:
            session = Session(wire, WORKSPACE, needed=SPACE_METHODS)
            require(session.call("note_get", target)["data"]["revision"] == notes[0]["revision"],
                    "Source task changed after handoff")
            point = session.call("note_get", dict(target, note_id=extra))["data"]
            require(point["body"] == marker and point["current_state"] == "active",
                    "Legacy controls changed a scoped marker")
            check_sections(session, selection, a, b, note_a, note_b, extra, general_note)
            refused(session, "note_get", dict(target, space_id=b), "not_found")
            point_args = dict(selection, spaces=[a, "sp_" + "0" * 32])
            refused(session, "note_list", point_args, "invalid_selection")
            refused(session, "note_list", selection, "invalid_arguments")
            for invalid in ([], [a, a]):
                refused(session, "note_list", dict(selection, spaces=invalid), "invalid_selection")
            listed = session.call("space_list", dict(selection, client_key=areas[0]["client_key"]))
            require(listed["data"]["items"] == [areas[0]], "Space lookup did not recover its ID")
            general_entry, = session.call("space_list", dict(selection, client_key="general"))["data"]["items"]
            require(general_entry["space_id"] == general and general_entry["name"] == "General",
                    "General catalog entry differs from capabilities")
            refused(session, "space_create",
                    dict(original, client_key="general", idempotency_key=str(uuid.uuid4())),
                    "invalid_arguments")
            refused(session, "space_close", dict(
                selection, space_id=general, expect_revision=general_entry["revision"],
                idempotency_key=str(uuid.uuid4()),
            ), "forbidden")
            forbidden_close = dict(selection, **close, idempotency_key=str(uuid.uuid4()))
            try:
                session.call("space_close", forbidden_close)
            except ApplicationError as error:
                require(error.error["code"] == "open_tasks"
                        and type(error.error["details"].get("count")) is int
                        and error.error["details"]["count"] == 1, "Wrong open-task close refusal")
            else:
                raise ProtocolError("Closed a space with an open task")

        mutate(connect, WORKSPACE, store, a, "note_update_batch", {
            "key": "task", "note_id": note_a, "expect_revision": notes[0]["revision"],
            "fields": {"status": "done"},
        }, journal)
        expected = {"space_id": a, "state": "closed"}
        write_intent(connect, WORKSPACE, store, "space_close", close, journal,
                     validate=lambda value: space_receipt(value, expected=expected))
        with connect() as wire:
            session = Session(wire, WORKSPACE, needed=SPACE_METHODS)
            require(session.open_spaces_remaining == remaining + 1, "Close did not free a slot")
            replay = session.call("space_create", original)
            require(replay.get("replayed") is True and replay["data"] == areas[0],
                    "Original create receipt changed after close")
            existing = session.call("space_create", dict(original, idempotency_key=str(uuid.uuid4())))
            require(existing.get("replayed") is False
                    and space_receipt(existing, expected=expected)["revision"] > close["expect_revision"],
                    "Fresh create by client key did not resolve the closed space")
            refused(session, "note_get", target, "space_closed")
            require(session.call("note_get", dict(target, include_closed=True))["data"]["note_id"] == note_a,
                    "Explicit closed-space read failed")
            add_args = dict(intents[1]["arguments"], idempotency_key=str(uuid.uuid4()))
            refused(session, "note_add_batch", add_args, "space_closed")
            refused(session, "note_list", dict(selection, spaces=[b, a]), "space_closed")


def check_publication(fixture, candidate):
    """Simulate a lost publish reply and exercise direct provenance and target withdrawal."""
    discarded = {}

    @contextmanager
    def connect():
        """Discard the first committed publish reply and validate the cross-process replay."""
        with fixture.mcp(candidate) as wire:
            rpc = wire.rpc

            def intercept(method, params, *, notify=False):
                """Drop the application-visible reply only after receiving real success."""
                result = rpc(method, params, notify=notify)
                if method != "tools/call" or params.get("name") != "memory_v1_note_publish":
                    return result
                args = params["arguments"]
                reply = result.get("structuredContent", {})
                if not discarded and reply.get("ok") is True:
                    publication_receipt(reply, args)
                    require(reply["replayed"] is False, "Expected a new publication")
                    discarded.update(args=args, data=reply["data"], child=wire.process)
                    raise ProtocolError("Simulated loss of committed publication reply")
                if discarded and not discarded.get("recovered"):
                    require(discarded["args"] == args and discarded["child"] is not wire.process
                            and discarded["child"].poll() is not None, "Publication retry changed intent or child")
                    publication_receipt(reply, args)
                    require(reply["replayed"] is True and reply["data"] == discarded["data"],
                            "Publication retry did not return the original receipt")
                    discarded["recovered"] = True
                return result

            wire.rpc = intercept
            yield wire

    with (fixture.base / "publish-intents.jsonl").open("x", encoding="utf-8") as journal:
        read, replayed = publication_smoke(connect, WORKSPACE, journal)
        require(replayed and discarded.get("recovered"), "Publication reply loss was not recovered")
        check_publication_lifecycle(fixture, candidate, read, discarded, journal)


def withdraw_publication(connect, workspace, store, payload, journal):
    """Withdraw and recover the exact journaled arguments for the fixture's replay."""
    result = write_intent(connect, workspace, store, "note_withdraw", payload, journal,
                          validate=lambda value: withdrawal_receipt(value, payload))
    # write_intent flushes and fsyncs before dispatch. Read separately so the
    # fixture's exclusive write-only journal remains positioned for appends.
    logged = {}
    with Path(journal.name).open(encoding="utf-8") as entries:
        for line in entries:
            logged = json.loads(line)
    arguments = logged.get("arguments", {})
    require(logged.get("method") == "memory_v1_note_withdraw"
            and {key: value for key, value in arguments.items() if key != "idempotency_key"}
            == dict(payload, workspace=workspace, store_id=store)
            and isinstance(arguments.get("idempotency_key"), str),
            "Withdrawal intent was not recorded at the end of the journal")
    return result, arguments


def check_publication_lifecycle(fixture, candidate, read, discarded, journal):
    """Check selected visibility, frozen receipt, and live head after retiring a publication."""
    def connect():
        """Use a fresh candidate MCP process for each mutation attempt."""
        return fixture.mcp(candidate)

    store = read["store_id"]
    selection = {"workspace": WORKSPACE, "store_id": store}
    source = discarded["args"]["source"]
    first = source["space_id"]
    target = read["space_id"]
    with connect() as wire:
        session = Session(wire, WORKSPACE, needed=PUBLICATION_METHODS)
        original_revision = discarded["data"]["revision"]
        original = session.call("note_get", dict(read, revision=original_revision))["data"]
        pin, = original["published_from"]
        require(pin["space_id"] == first and pin["note_id"] == source["note_id"]
                and pin["revision"] == source["expect_revision"]
                and pin["target_revision"] == original_revision,
                "A later attachment appeared in the original target revision")
        hidden_args = {key: value for key, value in read.items() if key != "source_spaces"}
        hidden = session.call("note_get", hidden_args)["data"]
        require(hidden["published_from"] == [{"outside_selection": True}],
                "Point read exposed an unselected source")
        for spaces in ([target], [target, *read["source_spaces"]]):
            sections = session.call("note_list", dict(selection, spaces=spaces))["data"]["sections"]
            item, = sections[0]["items"]
            visible = item["published_from"]
            require(item["note_id"] == read["note_id"] and item["published_from_truncated"] is False,
                    "Unexpected publication section item")
            if len(spaces) == 1:
                require(visible == [{"outside_selection": True}], "Section leaked a source identity")
            else:
                require({edge["space_id"] for edge in visible} == set(read["source_spaces"])
                        and all(edge["needs_recheck"] is False for edge in visible),
                        "Explicitly selected sources were not visible")
        area, = session.call("space_list", dict(selection, kind="work"))["data"]["items"][:1]
        require(area["space_id"] == first, "Expected the original source work space first")
        source_read = dict(selection, space_id=first, note_id=source["note_id"])
        error = refused(session, "note_withdraw", dict(
            source_read, expect_revision=source["expect_revision"], idempotency_key=str(uuid.uuid4()),
        ), "open_tasks")
        count = error["details"].get("count")
        require(error["retryable"] is False and type(count) is int and count == 1,
                "Unfinished task withdrawal did not report one open task")
        live = session.call("note_get", source_read)["data"]
        require(live["note_id"] == source["note_id"] and live["space_id"] == first
                and live["revision"] == source["expect_revision"] and live["current_state"] == "active"
                and live["fields"]["status"] == "open",
                "Refused withdrawal changed the open source task")

    mutate(connect, WORKSPACE, store, first, "note_update_batch", {
        "key": "task", "note_id": source["note_id"], "expect_revision": source["expect_revision"],
        "fields": {"status": "done"},
    }, journal)
    write_intent(connect, WORKSPACE, store, "space_close", {
        "space_id": first, "expect_revision": area["revision"],
    }, journal, validate=lambda value: space_receipt(value, expected={"space_id": first, "state": "closed"}))
    with connect() as wire:
        session = Session(wire, WORKSPACE, needed=PUBLICATION_METHODS)
        refused(session, "note_publish",
                dict(discarded["args"], idempotency_key=str(uuid.uuid4())), "space_closed")
        refused(session, "note_publish", dict(
            discarded["args"], idempotency_key=str(uuid.uuid4()), include_closed=True,
        ), "revision_conflict")
        retry = session.call("note_publish", discarded["args"])
        require(retry.get("replayed") is True and retry["data"] == discarded["data"],
                "Closed and edited source invalidated its historical receipt")
        visible = session.call("note_get", dict(read, include_closed=True))["data"]["published_from"]
        changed, = [edge for edge in visible if edge.get("space_id") == first]
        require(changed["revision"] == source["expect_revision"] and changed["needs_recheck"] is True
                and changed["target_revision"] == discarded["data"]["revision"],
                "Source drift did not retain and flag its original pinned edge")

    withdraw = {"space_id": target, "note_id": read["note_id"], "expect_revision": read["revision"]}
    retired, withdrawal_args = withdraw_publication(connect, WORKSPACE, store, withdraw, journal)
    with connect() as wire:
        session = Session(wire, WORKSPACE, needed=PUBLICATION_METHODS)
        replay = session.call("note_publish", discarded["args"])
        require(replay.get("replayed") is True and replay["data"] == discarded["data"],
                "Replay changed a withdrawn publication receipt")
        repeat = session.call("note_withdraw", withdrawal_args)
        require(repeat.get("replayed") is True and repeat["data"] == retired["data"],
                "Withdrawal retry did not return its historical receipt")
        refused(session, "note_withdraw", dict(
            withdrawal_args, idempotency_key=str(uuid.uuid4()),
            expect_revision=retired["data"]["revision"],
        ), "not_found")
        historical = session.call("note_get", dict(read, include_closed=True))["data"]
        require(historical["revision"] == read["revision"] and historical["current_state"] == "withdrawn",
                "Historical point read presented a withdrawn publication as live")
        section, = session.call("note_list", dict(selection, spaces=[target]))["data"]["sections"]
        require(not section["items"], "Withdrawal or replay left a live conclusion")


def create_work_space(connect, workspace, store, label, journal):
    """Provision one synthetic work space with a fresh client key."""
    specification = {"client_key": f"{label}-{uuid.uuid4().hex}", "name": f"Synthetic {label}",
                     "kind": "work"}
    expected = dict(specification, state="open")
    created = write_intent(connect, workspace, store, "space_create", specification,
                           journal, validate=lambda value: space_receipt(value, expected=expected))
    return space_receipt(created, expected=expected)


def resume_task(connect, pin):
    """Read an exact task revision in a new session without provisioning or writing."""
    with connect() as wire:
        session = Session(wire, pin["workspace"], needed={PREFIX + "note_get"})
        require(session.store == pin["store_id"], "Store changed since the task was pinned")
        point = session.call("note_get", pin)["data"]
    require(all(point.get(key) == pin[key] for key in ("space_id", "note_id", "revision"))
            and point.get("category") == "task" and point["current_state"] in {"active", "unverified"},
            "Pinned task is unavailable for resume")
    return point


def handoff_smoke(connect, workspace, journal):
    """Resume A twice and create one B task from separately approved text without Run."""
    require(is_synthetic(workspace), "An explicit memory-v1-synthetic workspace is required")
    with connect() as wire:
        initial = Session(wire, workspace, needed={PREFIX + method for method in (
            "space_create", "note_add_batch", "note_get", "note_list",
        )})
    first, second = [create_work_space(connect, workspace, initial.store, label, journal)["space_id"]
                     for label in ("handoff-source", "handoff-destination")]
    marker = "A-only synthetic context"
    source, _ = mutate(connect, workspace, initial.store, first, "note_add_batch", {
        "key": "source", "note": {"category": "task", "title": marker, "body": marker,
                                  "fields": {"priority": "p1"}},
    }, journal)
    selection = {"workspace": workspace, "store_id": initial.store}
    source_pin = dict(selection, **{key: source[key] for key in ("space_id", "note_id", "revision")})
    first_read = resume_task(connect, source_pin)
    require(resume_task(connect, source_pin) == first_read, "Repeated resume changed the source view")

    # The caller supplies approved text explicitly. Nothing from first_read is
    # used to construct B's note, including links, assignees and metadata.
    goal = "Confirm the synthetic outcome"
    next_step = "Review the approved checklist."
    target, replayed = mutate(connect, workspace, initial.store, second, "note_add_batch", {
        "key": "handoff", "note": {"category": "task", "title": goal, "body": next_step},
    }, journal)
    target_pin = dict(selection, **{key: target[key] for key in ("space_id", "note_id", "revision")})
    point = resume_task(connect, target_pin)
    require(first != second and source["note_id"] != target["note_id"]
            and point["title"] == goal and point["body"] == next_step
            and point["fields"] == {"status": "open"} and point["published_from"] == [],
            "Handoff copied source content or metadata")
    with connect() as wire:
        session = Session(wire, workspace, needed={PREFIX + "note_list"})
        section, = session.call("note_list", dict(selection, spaces=[second]))["data"]["sections"]
        require(section["space_id"] == second and not section["truncated"]
                and [item["note_id"] for item in section["items"]] == [target["note_id"]]
                and marker not in json.dumps(section), "Handoff did not leave exactly one clean B task")
    require(resume_task(connect, source_pin) == first_read, "Handoff changed the source view")
    return source_pin, target_pin, replayed


def check_handoff(fixture, candidate):
    """Exercise replay and read-only resume, then return the source pin for later checks."""
    dropped = {}
    recovered = []
    writes = []

    @contextmanager
    def connect():
        """Use a fresh MCP child and record only the fixture's note adds."""
        with fixture.mcp(candidate) as wire:
            rpc = wire.rpc

            def intercept(method, params, *, notify=False):
                """Drop the first successful B add reply and check its exact replay."""
                result = rpc(method, params, notify=notify)
                if method != "tools/call" or params.get("name") != "memory_v1_note_add_batch":
                    return result
                args = params["arguments"]
                writes.append(args)
                if args["items"][0]["key"] != "handoff":
                    return result
                reply = result["structuredContent"]
                if not dropped and reply.get("ok") is True:
                    dropped.update(args=args, data=reply["data"], child=wire.process)
                    raise ProtocolError("Simulated loss of the committed handoff reply")
                require(dropped["args"] == args and dropped["child"] is not wire.process
                        and dropped["child"].poll() is not None and reply.get("replayed") is True
                        and reply["data"] == dropped["data"], "Handoff retry changed intent or receipt")
                recovered.append(args)
                return result

            wire.rpc = intercept
            yield wire

    with (fixture.base / "handoff-intents.jsonl").open("x", encoding="utf-8") as journal:
        source, target, replayed = handoff_smoke(connect, WORKSPACE, journal)
    require(replayed and len(recovered) == 1 and len(writes) == 3,
            "Handoff did not execute one source add and one receipt-backed destination add")
    with fixture.mcp(candidate) as wire:
        session = Session(wire, WORKSPACE)
        latest = {key: value for key, value in source.items() if key != "revision"}
        point = session.call("note_get", latest)["data"]
        require(point["revision"] == source["revision"] and point["fields"]["status"] == "open"
                and target["revision"] == 1, "Resume or handoff edited a task unexpectedly")
    return source


def tool_refused(wire, operation, args, expected):
    """Check the typed refusal returned by a directly invoked v1 tool."""
    reply = tool(wire, f"memory_v1_{operation}", args)
    structured = reply.get("structuredContent", {})
    error = structured.get("error", {})
    require(reply.get("isError") is True and structured.get("ok") is False
            and error.get("code") == expected and type(error.get("retryable")) is bool
            and isinstance(error.get("details"), dict),
            f"Expected {expected} for {operation}, received {error.get('code')}")


def check_checkpoints_without_run(fixture, candidate):
    """Check owner provisioning and unauthorized reads and writes, then return discovery."""
    checkpoint_path = fixture.project / ".agent-memory" / "checkpoints.sqlite"
    with fixture.mcp(candidate) as wire:
        session = Session(wire, WORKSPACE)
        require(not (session.methods & (CHECKPOINT_METHODS | ARCHIVE_METHODS)),
                "Notes discovery advertised checkpoint or archive tools")
        stale = {"workspace": WORKSPACE, "store_id": session.store,
                 "checkpoint_store_id": "cp_" + "0" * 32, "task": "synthetic-handoff"}
        require(not checkpoint_path.exists(), "Fresh fixture already has checkpoints")
        tool_refused(wire, "checkpoint_get", stale, "result_unavailable")
        require(not checkpoint_path.exists(), "Checkpoint GET provisioned a store")
        caps = session.call("capabilities", {
            "workspace": WORKSPACE, "scope": "checkpoints", "store_id": session.store,
        })["data"]
        require(caps["api_version"] == 1 and caps["scope"] == "checkpoints"
                and set(caps["methods"]) == CHECKPOINT_METHODS
                and caps["store_id"] == session.store and caps["can_manage_checkpoints"] is True,
                "Invalid checkpoint capabilities for the fixture owner")
        tool_refused(wire, "checkpoint_get", stale, "store_mismatch")
        worker = dict(stale, checkpoint_store_id=caps["checkpoint_store_id"], execution="self")
        tool_refused(wire, "checkpoint_get", worker, "forbidden")
        tool_refused(wire, "checkpoint_save", dict(
            worker, expect_revision=0, idempotency_key=str(uuid.uuid4()),
            draft={"goal": "Check synthetic handoff", "stage": "Verify", "assignee": "ag-synthetic"},
        ), "forbidden")
        return caps


def check_archive_unavailable(wire, expected):
    """Exercise archive calls and validate strict selectors even when its backend is unavailable."""
    workspace = {"workspace": WORKSPACE}
    point = dict(workspace, session=ARCHIVE_SESSION)
    requests = {
        "capabilities": ARCHIVE_SCOPE, "sessions": workspace, "transcript": point,
        "recall": dict(point, query="évidence"), "restore": point,
    }
    for operation, args in requests.items():
        tool_refused(wire, operation, args, expected)
    tool_refused(wire, "transcript", dict(point, from_ms=ARCHIVE_MAX_TIME_MS), expected)
    tool_refused(wire, "recall", dict(point, query="évidence", until_ms=-ARCHIVE_MAX_TIME_MS), expected)
    tool_refused(wire, "restore", dict(point, from_ms=-1, until_ms=0), expected)
    for operation, args in (
        ("capabilities", dict(ARCHIVE_SCOPE, store_id="db_" + "0" * 32)),
        ("sessions", dict(workspace, session=ARCHIVE_SESSION)),
        ("sessions", dict(workspace, limit=True)),
        ("sessions", dict(workspace, limit=51)),
        ("sessions", dict(workspace, cursor="")),
        ("sessions", dict(workspace, cursor="a" * 257)),
        ("sessions", dict(workspace, cursor="é")),
        ("sessions", dict(workspace, from_ms=0)),
        ("sessions", dict(workspace, until_ms=0)),
        ("transcript", workspace),
        ("transcript", dict(point, session="  ")),
        ("transcript", dict(point, session="bad\nname")),
        ("transcript", dict(point, session="é" * 257)),
        ("transcript", dict(point, from_ms=None)),
        ("transcript", dict(point, from_ms=-ARCHIVE_MAX_TIME_MS - 1)),
        ("recall", point),
        ("recall", dict(point, query=" ")),
        ("recall", dict(point, query="é" * 257)),
        ("recall", dict(point, query="x", until_ms=ARCHIVE_MAX_TIME_MS + 1)),
        ("recall", dict(point, query="x", until_ms=0.5)),
        ("restore", dict(point, spaces=["general"])),
        ("restore", dict(point, from_ms=0, until_ms=0)),
        ("restore", dict(point, from_ms=1, until_ms=0)),
    ):
        tool_refused(wire, operation, args, "invalid_arguments")


def check_archive_isolation(fixture, candidate, source, checkpoint_caps):
    """Verify archive failures leave notes and checkpoint discovery independently usable."""
    broken = fixture.base / "broken-archive.toml"
    broken.write_text("[syntactically incomplete\n", encoding="utf-8")
    broken.chmod(0o600)
    missing = fixture.base / "missing-archive.toml"
    require(not missing.exists(), "Expected an absent explicit archive client file")
    before = fixture.legacy_total(candidate)
    previous = resume_task(lambda: fixture.mcp(candidate), source)
    for config, expected in ((None, "archive_disabled"), (broken, "result_unavailable"),
                             (missing, "result_unavailable")):
        with fixture.mcp(candidate, conversations_config=config) as wire:
            session = Session(wire, WORKSPACE)
            check_archive_unavailable(wire, expected)
            notes = session.call("capabilities", {"workspace": WORKSPACE})["data"]
            require(session.store == source["store_id"]
                    and sorted(notes["methods"]) == sorted(PUBLICATION_METHODS),
                    "Archive configuration changed notes discovery")
            require(session.call("note_get", source)["data"] == previous,
                    "Archive configuration changed the pinned task")
            caps = session.call("capabilities", {
                "workspace": WORKSPACE, "scope": "checkpoints", "store_id": session.store,
            })["data"]
            require(caps == checkpoint_caps, "Archive configuration changed checkpoint discovery")
    require(fixture.legacy_total(candidate) == before, "Archive calls changed the note count")


@contextmanager
def archive_peer(endpoint, token, replies):
    """Serve fixture-only archive frames and retain the inner requests without auth values."""
    stopped = Event()
    requests = []
    responses = iter(replies)

    def serve(listener):
        """Read one authenticated frame per connection and send the scripted transport reply."""
        while not stopped.is_set():
            try:
                stream, _ = listener.accept()
            except OSError:
                if stopped.is_set():
                    return
                raise
            with stream, stream.makefile("rb") as reader:
                stream.settimeout(2)
                line = reader.readline(65536)
                require(line.endswith(b"\n"), "Incomplete fixture archive frame")
                try:
                    frame = json.loads(line)
                except ValueError:
                    raise ProtocolError("Invalid fixture archive frame") from None
                require(isinstance(frame, dict) and set(frame) == {"workspace", "token", "request"}
                        and frame["workspace"] == WORKSPACE and frame["token"] == token,
                        "Unexpected fixture archive authentication frame")
                requests.append(frame["request"])
                stream.sendall((json.dumps(next(responses, {"ok": False})) + "\n").encode("utf-8"))

    with socket.socket(socket.AF_UNIX) as listener, ThreadPoolExecutor(max_workers=1) as pool:
        listener.bind(str(endpoint))
        listener.listen()
        server = pool.submit(serve, listener)
        try:
            yield requests
        finally:
            stopped.set()
            listener.shutdown(socket.SHUT_RDWR)
            server.result(timeout=3)


def check_archive_without_notes(fixture, candidate):
    """Check typed and malformed pages, filters and workspace binding with only a synthetic peer."""
    require(not fixture.socket.exists(), "Notes fixture socket must be absent")
    endpoint = fixture.base / "a"
    config = fixture.base / "archive.toml"
    token = uuid.uuid4().hex
    config.touch(mode=0o600, exist_ok=False)
    config.write_text(f"workspace = {json.dumps(WORKSPACE)}\nsocket = {json.dumps(str(endpoint))}\n"
                      f"server_uid = {os.geteuid()}\ntoken = {json.dumps(token)}\n", encoding="utf-8")
    page = {
        "items": [{"event_id": "synthetic-event", "session": ARCHIVE_SESSION, "source": "native",
                   "kind": "unknown", "event_time_ms": None, "author": None, "text": "Évidence",
                   "offset_bytes": 0, "more": False}],
        "next_cursor": "synthetic-cursor",
        "coverage": {
            "sources": [{"source": "native", "messages": "unknown", "tool_calls": "not_captured",
                         "tool_results": "not_captured"}],
            "known_gaps": None, "order": "ingest_or_reconstructed", "range": "authorized_scan",
        },
    }
    malformed = {key: value for key, value in page.items() if key != "next_cursor"}
    terminal = dict(page, items=[], next_cursor=None)
    unfinished_terminal = dict(terminal, items=[dict(page["items"][0], more=True)])
    nonzero_fresh_offset = dict(page, items=[dict(page["items"][0], offset_bytes=2)])
    nonzero_later_offset = dict(page, items=[
        page["items"][0], dict(page["items"][0], event_id="synthetic-event-2", offset_bytes=2),
    ])
    fragment = dict(page["items"][0], event_time_ms=0, more=True)
    filtered = dict(page, items=[fragment], next_cursor="filtered-cursor")
    last_fragment = dict(fragment, text=" continued", offset_bytes=len(fragment["text"].encode("utf-8")), more=False)
    filtered_end = dict(terminal, items=[last_fragment])
    point = {"workspace": WORKSPACE, "session": ARCHIVE_SESSION, "limit": 2}
    continuation = dict(point, cursor=page["next_cursor"])
    time_selection = dict(point, from_ms=0, until_ms=1)
    filtered_continuation = dict(time_selection, cursor=filtered["next_cursor"])

    def success(data, **extra):
        """Wrap a typed page in the archive transport's successful reply."""
        return {"ok": True, "result": {"ok": True, "data": data, **extra}}

    unavailable = "result_unavailable"
    steps = [
        ("capabilities", ARCHIVE_SCOPE, {"ok": False}, unavailable),
        ("transcript", point, success(page), page),
        ("transcript", continuation, {"ok": True, "result": "Legacy archive transcript"}, unavailable),
        ("transcript", continuation, success(malformed), unavailable),
        ("transcript", continuation, success(unfinished_terminal), unavailable),
        ("transcript", point, success(nonzero_fresh_offset), unavailable),
        ("transcript", continuation, success(nonzero_later_offset), unavailable),
        ("transcript", continuation, success(terminal, padding="x" * (1 << 20)), unavailable),
        ("transcript", continuation, success(terminal), terminal),
        ("transcript", time_selection, success(filtered), filtered),
        ("transcript", filtered_continuation, success(filtered_end), filtered_end),
    ]
    with archive_peer(endpoint, token, (response for _, _, response, _ in steps)) as requests:
        with fixture.mcp(candidate, conversations_config=config) as wire:
            initialize(wire)
            for step, (operation, args, _, expected) in enumerate(steps, start=1):
                if isinstance(expected, str):
                    try:
                        tool_refused(wire, operation, args, expected)
                    except ProtocolError as error:
                        raise ProtocolError(f"Standalone archive step {step}: {error}") from error
                else:
                    result = tool(wire, PREFIX + operation, args)
                    require(result.get("isError", False) is False
                            and result.get("structuredContent") == {"ok": True, "data": expected},
                            f"Standalone archive did not return the exact typed page at step {step}")
        with fixture.mcp(candidate, conversations_config=config, workspace=WORKSPACE + "-other") as wire:
            initialize(wire)
            tool_refused(wire, "capabilities", ARCHIVE_SCOPE, "forbidden")
    expected = [{"op": "read_v1", "tool": PREFIX + operation, "args": args}
                for operation, args, _, _ in steps]
    require(requests == expected, "Archive request changed shape or fell back to a legacy operation")


def check_old_bridge(fixture, old):
    """Show that an old bridge retains the legacy general-space path on the candidate."""
    before = fixture.legacy_total(old)
    with fixture.mcp(old, v1=False) as wire:
        initialize_legacy(wire)
        reply = tool(wire, "memory_note_add", {
            "category": "fact", "title": "Old bridge synthetic write", "body": "Synthetic.",
        })
        require(not reply.get("isError") and isinstance(reply.get("structuredContent"), dict),
                "Old bridge could not write through the candidate resident")
    require(fixture.legacy_total(old) == before + 1, "Old bridge write was not visible")


def check_migration(fixture, candidate, old):
    """Verify the migrated head, old CLI schema refusal and undo of a v5 journal batch."""
    title = "Synthetic pre-v1 migration note"
    original = "Original synthetic content."
    original_fields = {"source_hint": "Original synthetic evidence"}
    body = "Preserve the migrated revision."
    with fixture.resident(old):
        with fixture.mcp(old, v1=False) as wire:
            initialize_legacy(wire)
            added = tool(wire, "memory_note_add", {
                "category": "fact", "title": title, "body": original, "fields": original_fields,
            })
            added_data = added.get("structuredContent", {})
            require(not added.get("isError") and type(added_data.get("id")) is int,
                    "Old resident failed to seed migration note")
            note_id = f"note-{added_data['id']}"
            updated = tool(wire, "memory_note_update", {
                "id": note_id, "body": body, "fields": {"source_hint": "Updated synthetic evidence"},
            })
            updated_data = updated.get("structuredContent", {})
            revision, batch = updated_data.get("revision"), updated_data.get("batch")
            require(not updated.get("isError") and updated_data.get("action") == "updated"
                    and type(revision) is int and revision == 2
                    and isinstance(batch, str) and batch.startswith("b-"),
                    "Old resident failed to journal the second revision")

    with fixture.resident(candidate, register=False):
        with fixture.mcp(candidate) as wire:
            session = Session(wire, WORKSPACE, needed=SPACE_METHODS)
            selection = {"workspace": WORKSPACE, "store_id": session.store}
            point_args = dict(selection, space_id=session.space, note_id=note_id)
            point = session.call("note_get", point_args)["data"]
            require(point["note_id"] == note_id and point["revision"] == revision
                    and point["space_id"] == session.space and point["title"] == title
                    and point["body"] == body, "Migration did not preserve the old general note")
        with (fixture.base / "migration-intents.jsonl").open("x", encoding="utf-8") as journal:
            spaces_smoke(lambda: fixture.mcp(candidate), WORKSPACE, journal)
        with fixture.mcp(candidate, v1=False) as wire:
            initialize_legacy(wire)
            result = tool(wire, "memory_note_list", {"limit": 20})
            data = result.get("structuredContent", {})
            require(not result.get("isError") and data.get("total") == 1
                    and [item["id"] for item in data["items"]] == [note_id],
                    "Legacy list did not retain only the migrated general note")

    # Probe the normal local CLI paths on the disposable migrated store with
    # both residents stopped. The undo target is a real, still-pending batch.
    cli = [str(old), "--service-config", str(fixture.config), "--root", str(fixture.project),
           "--workspace", WORKSPACE, "notes"]
    for args, diagnostic in (
        (["list"], "notes store schema is unsupported (version 6)"),
        (["undo", batch], "database is not an agent-memory notes store with a supported version"),
    ):
        result = subprocess.run(
            [*cli, *args], cwd=fixture.base, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=10,
        )
        require(result.returncode == 1 and diagnostic in result.stderr,
                f"Released notes {args[0]} did not refuse the migrated schema: {result.stderr.strip()}")

    with fixture.resident(candidate, register=False):
        with fixture.mcp(candidate) as wire:
            session = Session(wire, WORKSPACE)
            require(session.call("note_get", point_args)["data"] == point,
                    "Released CLI probes changed the migrated head")
        with fixture.mcp(candidate, v1=False) as wire:
            require("memory_note_undo" in initialize_legacy(wire), "Candidate lacks legacy undo")
            result = tool(wire, "memory_note_undo", {"batch": batch})
            data = result.get("structuredContent", {})
            require(not result.get("isError") and data.get("restored") == [added_data["id"]]
                    and data.get("conflicts") == [], "Candidate did not undo the v5 journal batch")
        with fixture.mcp(candidate) as wire:
            session = Session(wire, WORKSPACE)
            restored = session.call("note_get", point_args)["data"]
            require(restored["note_id"] == note_id and restored["space_id"] == point_args["space_id"]
                    and restored["revision"] == 1 and restored["title"] == title
                    and restored["body"] == original and restored["fields"] == original_fields
                    and restored["current_state"] == "active",
                    "Undo did not restore the old before snapshot as an active note")
            retained = session.call("note_get", dict(point_args, revision=revision))["data"]
            require(retained == point, "Undo discarded or changed the migrated historical revision")
        require(fixture.legacy_total(candidate) == 1, "Undo changed the General note count")


def check_old_resident(fixture, candidate, old, session):
    """Require v1 discovery and writes to fail across a pre-v1 resident replacement."""
    before = fixture.legacy_total(old)
    require(before == 0, "Replacement must have a fresh note store")
    checkpoint_path = fixture.project / ".agent-memory" / "checkpoints.sqlite"
    require(not checkpoint_path.exists(), "Replacement must have no checkpoint store")
    try:
        session.call("capabilities", {
            "workspace": WORKSPACE, "scope": "checkpoints", "store_id": session.store,
        })
    except JsonRpcError as error:
        require(error.code == -32603, f"Unexpected replacement checkpoint discovery error: {error.code}")
    else:
        raise ProtocolError("Retained v1 session discovered checkpoints on the old resident")
    require(not checkpoint_path.exists() and fixture.legacy_total(old) == before,
            "Unsupported checkpoint discovery changed the replacement store")

    stale_add = {
        "workspace": WORKSPACE, "store_id": session.store, "space_id": session.space,
        "idempotency_key": str(uuid.uuid4()),
        "items": [{"key": "swap", "on_duplicate": "create", "note": {
            "category": "fact", "title": "Resident replacement probe", "body": "Synthetic.",
        }}],
    }
    try:
        session.call("note_add_batch", stale_add)
    except JsonRpcError as error:
        require(error.code == -32603, f"Unexpected replacement write error: {error.code}")
    else:
        raise ProtocolError("Retained v1 session did not report an unknown write outcome")
    require(fixture.legacy_total(old) == before, "Scoped write fell back after resident replacement")
    rejected = subprocess.run(
        fixture.mcp(old).command, cwd=fixture.base, stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
    )
    require(rejected.returncode == 2, "Old bridge did not reject --api-v1 at CLI parsing")
    with fixture.mcp(candidate) as wire:
        try:
            Session(wire, WORKSPACE)
        except JsonRpcError as error:
            require(error.code == -32603, f"Unexpected replacement discovery error: {error.code}")
        else:
            raise ProtocolError("Candidate bridge discovered v1 on the old resident")
    require(fixture.legacy_total(old) == before, "Mixed-version discovery changed legacy notes")


def main():
    """Run the selected matrix under a fresh environment and clean it up on exit."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--memory", required=True, type=Path, help="candidate agent-memory binary")
    parser.add_argument("--old-memory", type=Path, help="optional pre-v1 binary, such as 0.8.57")
    args = parser.parse_args()
    try:
        candidate = args.memory.resolve(strict=True)
        old = args.old_memory.resolve(strict=True) if args.old_memory else None
        require(candidate != old, "Candidate and old binary must be distinct")
        tmp = Path(os.environ["TMPDIR"]).resolve(strict=True)
        require(tmp.is_dir() and tmp.stat().st_uid == os.getuid()
                and tmp.stat().st_mode & 0o022 == 0, "TMPDIR must be an owned directory")
        with tempfile.TemporaryDirectory(prefix="mv1-", dir=tmp) as directory:
            root = Path(directory)
            home = root / "home"
            home.mkdir(mode=0o700)
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
                "XDG_STATE_HOME": str(home / "state"), "XDG_CACHE_HOME": str(home / "cache"),
                "XDG_DATA_HOME": str(home / "data"), "XDG_RUNTIME_DIR": str(home),
                "TMPDIR": directory, "TMP": directory, "TEMP": directory,
                "AGENT_MEMORY_HERMETIC": "1", "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": os.devnull, "GIT_TERMINAL_PROMPT": "0",
            }
            with patch.dict(os.environ, env, clear=True), ExitStack() as bridge:
                fixture = Fixture(root / "c")
                with fixture.resident(candidate):
                    check_candidate(fixture, candidate)
                    if old:
                        check_old_bridge(fixture, old)
                        session = Session(bridge.enter_context(fixture.mcp(candidate)), WORKSPACE)
                check_lost_replies(Fixture(root / "r"), candidate)
                spaces = Fixture(root / "s")
                with spaces.resident(candidate):
                    check_spaces(spaces, candidate)
                publication = Fixture(root / "p")
                with publication.resident(candidate):
                    check_publication(publication, candidate)
                handoff = Fixture(root / "h")
                check_archive_without_notes(handoff, candidate)
                with handoff.resident(candidate):
                    source = check_handoff(handoff, candidate)
                    checkpoint_caps = check_checkpoints_without_run(handoff, candidate)
                    check_archive_isolation(handoff, candidate, source, checkpoint_caps)
                if old:
                    replacement = Fixture(root / "o", endpoint=fixture.socket)
                    with replacement.resident(old):
                        check_old_resident(replacement, candidate, old, session)
                    check_migration(Fixture(root / "m"), candidate, old)
    except (ApplicationError, KeyError, OSError, ProtocolError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Memory v1 live fixture failed: {error}\n")
    print("Memory v1 candidate checks passed"
          + (" with the old/new binary matrix." if old else ". Old binary checks skipped."))


if __name__ == "__main__":
    main()
