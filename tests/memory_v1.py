#!/usr/bin/env python3
"""Offline stdlib tests with a deterministic synthetic MCP subprocess."""

import json
import os
import re
from pathlib import Path
import socket
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from memory_v1 import (
    LIMIT_KEYS, MAX_FRAME, METHODS, PROTOCOL, PUBLICATION_METHODS, JsonRpcError, ProtocolError,
    Session, Stdio,
    check_publication_point, publication_receipt, receipt, smoke, withdrawal_receipt,
)
from memory_v1_live import (
    ARCHIVE_LIMITS, ARCHIVE_MAX_TIME_MS, ARCHIVE_METHODS, ARCHIVE_SCOPE, ARCHIVE_SOURCES,
    ARCHIVE_TIME_FIELDS, CHECKPOINT_METHODS, archive_peer, check_archive_page_schema,
    check_archive_unavailable, check_capability_schema, check_handoff, resume_task, tool, tool_refused,
    withdraw_publication,
)


WORKSPACE = "memory-v1-synthetic"
STORE = "db_" + "1" * 32
SPACE = "sp_" + "2" * 32
CHECKPOINT_STORE = "cp_" + "3" * 32


def fake(state_file, mode):
    """Serve the smoke transcript and persist receipts across process boundaries."""
    state = json.loads(state_file.read_text()) if state_file.exists() else {
        "calls": [], "receipts": {}, "notes": {}, "writes": 0, "store": STORE,
    }
    archive_error = {"archive-disabled": "archive_disabled", "archive-broken": "result_unavailable"}.get(mode)
    methods = PUBLICATION_METHODS if mode == "handoff" or archive_error is not None else METHODS
    if mode == "withdrawal-journal":
        methods = methods | {"memory_v1_note_withdraw"}
    has_checkpoints = mode == "checkpoint" or archive_error is not None
    extras = CHECKPOINT_METHODS if has_checkpoints else set()
    if archive_error is not None:
        extras = extras | ARCHIVE_METHODS
    for line in sys.stdin.buffer:
        request = json.loads(line)
        if mode == "utf8-frame":
            assert line == (json.dumps(
                request, ensure_ascii=False, separators=(",", ":"),
            ) + "\n").encode("utf-8")
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                              "result": {"bytes": len(line)}}), flush=True)
            continue
        method = request["method"]
        if method == "notifications/initialized":
            continue
        if method == "initialize":
            if mode == "timeout":
                time.sleep(10)
            if mode == "oversize":
                print(" " * MAX_FRAME, flush=True)
                return
            if mode.startswith("rpc-"):
                reply = {
                    "jsonrpc": "2.0", "id": request["id"],
                    "error": {"code": -32603, "message": "Synthetic peer error"},
                }
                if mode == "rpc-mismatched":
                    reply["id"] += 1
                elif mode == "rpc-bool-code":
                    reply["error"]["code"] = False
                elif mode == "rpc-mixed":
                    reply["result"] = {}
                print(json.dumps(reply), flush=True)
                return
            result = {"protocolVersion": "1900-01-01" if mode == "version" else PROTOCOL}
        elif method == "tools/list":
            names = ["note_add_batch"] if mode == "legacy" else sorted(methods)
            names.extend(sorted(extras))
            if mode == "future-catalog":
                names.append("memory_v1_future_operation")
            result = {"tools": [{"name": name} for name in names]}
        else:
            assert method == "tools/call"
            name = request["params"]["name"]
            args = request["params"]["arguments"]
            assert name in methods | extras
            assert args["workspace"] == WORKSPACE
            state["calls"].append([name, args])
            error = False
            if name in ARCHIVE_METHODS or name == "memory_v1_capabilities" and args.get("scope") == "archive":
                assert archive_error is not None
                error = True
                code = archive_error if valid_fake_archive_request(name, args) else "invalid_arguments"
                reply = {"ok": False, "error": {"code": code, "retryable": False, "details": {}}}
            elif name == "memory_v1_capabilities" and args.get("scope") == "checkpoints":
                assert has_checkpoints and args["store_id"] == STORE
                state["checkpoint_store_id"] = CHECKPOINT_STORE
                reply = {"ok": True, "data": {
                    "api_version": 1, "scope": "checkpoints", "store_id": STORE,
                    "checkpoint_store_id": CHECKPOINT_STORE,
                    "methods": sorted(CHECKPOINT_METHODS), "can_manage_checkpoints": True,
                }}
            elif name == "memory_v1_checkpoint_get":
                assert args["store_id"] == STORE and args["checkpoint_store_id"] == CHECKPOINT_STORE
                if "checkpoint_store_id" not in state:
                    error = True
                    reply = {"ok": False, "error": {
                        "code": "result_unavailable", "retryable": False, "details": {},
                    }}
                else:
                    reply = {"ok": True, "data": {
                        "task": args["task"], "revision": 1,
                        "saved": {"goal": "Review approved text", "stage": "Verify",
                                  "assignee": "ag-synthetic", "runs": [], "experiments": [],
                                  "links": [], "remaining_checks": []},
                        "current": {"checked_at_ms": 1, "runs": [], "experiments": [], "links": []},
                    }}
            elif name == "memory_v1_capabilities":
                data = {"api_version": 1, "store_id": state["store"], "general_space_id": SPACE,
                        "methods": sorted(methods), "can_manage_spaces": mode in {"future-catalog", "handoff"}}
                if mode == "future-catalog":
                    data["methods"].append("memory_v1_future_operation")
                if mode == "missing-capability":
                    data["methods"].remove("memory_v1_note_add_batch")
                limits = {"max_items": 20, "max_bytes": 196608, "title_max_chars": 256,
                          "body_max_bytes": 4000, "document_body_max_bytes": 65536,
                          "field_max_bytes": 1024, "max_note_bytes": 245760}
                if mode != "missing-limits":
                    data["limits"] = limits
                if mode == "invalid-limits":
                    limits["max_items"] = True
                reply = {"ok": True, "data": data}
            elif name == "memory_v1_space_create":
                assert args["store_id"] == state["store"] and args["kind"] == "work"
                spaces = state.setdefault("spaces", {})
                space_id = f"sp_{len(spaces) + 4:032x}"
                data = {key: args[key] for key in ("client_key", "name", "kind")}
                data.update(space_id=space_id, revision=1, state="open")
                spaces[space_id] = data
                reply = {"ok": True, "data": data, "replayed": False}
            elif name == "memory_v1_note_list":
                space_id, = args["spaces"]
                assert args["store_id"] == state["store"] and space_id in state["spaces"]
                items = []
                for note in state["notes"].values():
                    if note["space_id"] == space_id:
                        item = dict(note, current_state="active", published_from=[],
                                    truncated=False, published_from_truncated=False)
                        item["excerpt"] = item.pop("body")
                        items.append(item)
                reply = {"ok": True, "data": {"sections": [
                    {"space_id": space_id, "items": items, "truncated": False, "next_cursor": None},
                ]}}
            elif name == "memory_v1_note_get":
                note = state["notes"][args["note_id"]]
                assert args["store_id"] == state["store"] and args["space_id"] == note["space_id"]
                assert args.get("revision", note["revision"]) == note["revision"]
                data = dict(note, published_from=[])
                if mode == "missing-provenance":
                    del data["published_from"]
                if mode != "missing-state":
                    data["current_state"] = "forgotten" if mode == "withdrawn" else "active"
                reply = {"ok": True, "data": data}
            elif name == "memory_v1_note_withdraw":
                assert args["store_id"] == state["store"] and args["space_id"] == SPACE
                reply = {"ok": True, "replayed": False, "data": {
                    "space_id": SPACE, "note_id": args["note_id"],
                    "revision": args["expect_revision"] + 1, "current_state": "withdrawn",
                }}
            else:
                assert name in {"memory_v1_note_add_batch", "memory_v1_note_update_batch"}
                space_id = args["space_id"]
                assert args["store_id"] == state["store"]
                assert space_id == SPACE or space_id in state.get("spaces", {})
                key = args["idempotency_key"]
                item, = args["items"]
                if key in state["receipts"]:
                    intent, reply = state["receipts"][key]
                    assert [name, args] == intent
                    reply = dict(reply, replayed=True)
                else:
                    if name == "memory_v1_note_update_batch":
                        note = state["notes"][item["note_id"]]
                        if item["expect_revision"] != note["revision"]:
                            error = True
                            reply = {"ok": False, "error": {
                                "code": "revision_conflict", "retryable": False,
                                "details": {"item_key": item["key"],
                                            "current_revision": note["revision"]},
                            }}
                        else:
                            note["revision"] += 1
                            note["fields"].update(item["fields"])
                    else:
                        if mode != "handoff":
                            assert item["on_duplicate"] == "create"
                        note_id = f"note-{len(state['notes']) + 1}"
                        note = dict(item["note"], space_id=space_id, note_id=note_id, revision=1)
                        if mode == "handoff":
                            note["fields"] = {"status": "open", **note.get("fields", {})}
                        state["notes"][note_id] = note
                    if not error:
                        state["writes"] += 1
                        receipt = {field: note[field] for field in ("space_id", "note_id", "revision")}
                        receipt.update(key=item["key"], deduplicated=False)
                        reply = {"ok": True, "data": {"items": [receipt]}, "replayed": False}
                        state["receipts"][key] = [[name, args], reply]
                        lose_add = (mode in {"lost", "changed", "malformed", "write-error"}
                                    and state["writes"] == 1)
                        lose_update = mode == "lost-update" and state["writes"] == 2
                        if lose_add or lose_update:
                            if mode == "changed":
                                state["store"] = "db_" + "3" * 32
                            state_file.write_text(json.dumps(state))
                            if mode == "malformed":
                                print(json.dumps({
                                    "jsonrpc": "2.0", "id": request["id"], "result": {},
                                }), flush=True)
                            elif mode == "write-error":
                                print(json.dumps({
                                    "jsonrpc": "2.0", "id": request["id"],
                                    "error": {"code": -32603, "message": "Synthetic write error"},
                                }), flush=True)
                            return
            state_file.write_text(json.dumps(state))
            result = {"structuredContent": reply, "isError": error}
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)


def valid_fake_archive_request(name, args):
    """Model the unavailable archive's accepted request shapes for offline wire checks."""
    if name == "memory_v1_capabilities":
        return args == ARCHIVE_SCOPE
    required = {"workspace"}
    optional = {"cursor", "limit"}
    if name != "memory_v1_sessions":
        required.add("session")
        optional.update(ARCHIVE_TIME_FIELDS)
    if name == "memory_v1_recall":
        required.add("query")
    if not required <= args.keys() <= required | optional:
        return False
    time_fields = ARCHIVE_TIME_FIELDS & args.keys()
    if any(type(args[key]) is not int or abs(args[key]) > ARCHIVE_MAX_TIME_MS for key in time_fields):
        return False
    if time_fields == ARCHIVE_TIME_FIELDS and args["from_ms"] >= args["until_ms"]:
        return False
    limit = args.get("limit", 20)
    cursor = args.get("cursor", "synthetic-cursor")
    session = args.get("session", "synthetic-session")
    query = args.get("query", "synthetic")
    return (type(limit) is int and 1 <= limit <= 50
            and isinstance(cursor, str) and cursor.isascii() and 1 <= len(cursor) <= 256
            and isinstance(session, str) and session.strip() and len(session.encode("utf-8")) <= 512
            and not any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in session)
            and isinstance(query, str) and query.strip() and len(query.encode("utf-8")) <= 512)


def schema_object(fields):
    """Build an offline fixture for an object with all supplied fields required."""
    return {"type": "object", "properties": fields, "required": list(fields)}


def sources_schema():
    """Describe the public source coverage fields used in the offline schema controls."""
    statuses = ["unknown", "partial", "not_captured"]
    fields = {key: {"enum": list(statuses)} for key in ("messages", "tool_calls", "tool_results")}
    item = schema_object(dict(fields, source={"enum": sorted(ARCHIVE_SOURCES)}))
    item["if"] = {"properties": {"source": {"const": "native"}}}
    item["then"] = {"properties": {key: {"const": "not_captured"} for key in ("tool_calls", "tool_results")}}
    return {"type": "array", "items": item}


class SmokeTests(unittest.TestCase):
    """Verify client behavior through real pipes, including interrupted writes."""

    def setUp(self):
        """Allocate disposable state and intent files under the assigned temp directory."""
        fixture = tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"])
        self.addCleanup(fixture.cleanup)
        self.root = Path(fixture.name)
        self.state = self.root / "state.json"

    def run_smoke(self, mode, workspace=WORKSPACE, timeout=3):
        """Drive the production client against a selected fake behavior."""
        command = [sys.executable, __file__, "--fake", str(self.state), mode]
        with (self.root / "intents.jsonl").open("x", encoding="utf-8") as journal:
            return smoke(lambda: Stdio(command, timeout), workspace, journal)

    def test_resume_twice_is_read_only(self):
        """Resume a fixed revision twice over fresh MCP processes without sending writes."""
        self.run_smoke("normal")
        before = json.loads(self.state.read_text())
        cmd = [sys.executable, __file__, "--fake", str(self.state), "normal"]
        pin = {"workspace": WORKSPACE, "store_id": STORE, "space_id": SPACE,
               "note_id": "note-1", "revision": 2}
        first = resume_task(lambda: Stdio(cmd, 3), pin)
        second = resume_task(lambda: Stdio(cmd, 3), pin)
        after = json.loads(self.state.read_text())
        self.assertEqual(first, second)
        self.assertEqual(before["notes"], after["notes"])
        self.assertEqual(before["receipts"], after["receipts"])
        self.assertEqual([name for name, _ in after["calls"][len(before["calls"]):]],
                         ["memory_v1_capabilities", "memory_v1_note_get"] * 2)

    def test_handoff_replays_lost_reply_without_changing_source(self):
        """Run the live handoff fixture over pipes and check the exact persisted notes and intents."""
        command = [sys.executable, __file__, "--fake", str(self.state), "handoff"]
        fixture = SimpleNamespace(base=self.root, mcp=lambda _: Stdio(command, 3))
        check_handoff(fixture, None)

        state = json.loads(self.state.read_text())
        source_space, target_space = state["spaces"]
        self.assertEqual(state["notes"], {
            "note-1": {
                "space_id": source_space, "note_id": "note-1", "revision": 1, "category": "task",
                "title": "A-only synthetic context", "body": "A-only synthetic context",
                "fields": {"status": "open", "priority": "p1"},
            },
            "note-2": {
                "space_id": target_space, "note_id": "note-2", "revision": 1, "category": "task",
                "title": "Confirm the synthetic outcome", "body": "Review the approved checklist.",
                "fields": {"status": "open"},
            },
        })
        source = {"workspace": WORKSPACE, "store_id": STORE, "space_id": source_space, "note_id": "note-1"}
        source_pin = dict(source, revision=1)
        target_pin = dict(source, space_id=target_space, note_id="note-2", revision=1)
        reads = [args for name, args in state["calls"] if name == "memory_v1_note_get"]
        self.assertEqual(reads, [source_pin, source_pin, target_pin, source_pin, source])
        self.assertEqual(state["writes"], 2)
        journal_path = self.root / "handoff-intents.jsonl"
        journal = [json.loads(line) for line in journal_path.read_text(encoding="utf-8").splitlines()]
        creates = [args for name, args in state["calls"] if name == "memory_v1_space_create"]
        adds = [args for name, args in state["calls"] if name == "memory_v1_note_add_batch"]
        self.assertEqual(journal, [
            {"method": "memory_v1_space_create", "arguments": args} for args in creates
        ] + [{"method": "memory_v1_note_add_batch", "arguments": args} for args in adds[:2]])
        self.assertEqual(len(state["receipts"]), 2)
        self.assertEqual(set(state["receipts"]), {args["idempotency_key"] for args in adds})

    def test_capability_catalog_checks_required_keys_on_each_scope(self):
        """The capability data union has no top-level required list."""
        selector = {
            "properties": {"scope": {"enum": ["notes", "checkpoints", "archive"]}},
            "if": {"required": ["scope"], "properties": {"scope": {"const": "checkpoints"}}},
            "then": {"required": ["store_id"]}, "else": {"not": {"required": ["store_id"]}},
            "required": ["workspace"],
        }
        keys = [*LIMIT_KEYS, "max_open_spaces"]
        limits = {"required": keys, "properties": {key: {"type": "integer"} for key in keys}}
        limits["properties"]["max_open_spaces"]["const"] = 1024
        notes = {
            "api_version": {"const": 1}, "scope": {"const": "notes"},
            "store_id": {"type": "string"}, "general_space_id": {"type": "string"},
            "can_manage_spaces": {"type": "boolean"}, "open_spaces_remaining": {"type": "integer"},
            "limits": limits, "methods": {"items": {"enum": sorted(PUBLICATION_METHODS)}},
        }
        note_required = [key for key in notes if key != "scope"]
        checkpoint = {
            "api_version": {"const": 1}, "scope": {"const": "checkpoints"},
            "store_id": {"type": "string"}, "checkpoint_store_id": {"type": "string"},
            "can_manage_checkpoints": {"type": "boolean"},
            "methods": {"items": {"enum": sorted(CHECKPOINT_METHODS)}},
        }
        archive = schema_object({
            "api_version": {"const": 1}, "scope": {"const": "archive"}, "workspace": {"type": "string"},
            "methods": {"type": "array", "items": {"enum": sorted(ARCHIVE_METHODS)}},
            "sources": sources_schema(),
            "limits": schema_object({key: {"const": value} for key, value in ARCHIVE_LIMITS.items()}),
        })
        data = {"oneOf": [
            {"properties": notes, "required": note_required},
            {"properties": checkpoint, "required": list(checkpoint)},
            archive,
        ]}
        check_capability_schema(selector, data)
        note_required.remove("open_spaces_remaining")
        with self.assertRaisesRegex(ProtocolError, "Notes capability schema"):
            check_capability_schema(selector, data)
        note_required.append("open_spaces_remaining")
        archive["required"].remove("sources")
        with self.assertRaisesRegex(ProtocolError, "Archive capability schema"):
            check_capability_schema(selector, data)

    def test_archive_page_schema_requires_terminal_cursor(self):
        """Check archive selectors and page items, including optional time bounds and a mandatory cursor."""
        cursor = {"type": "string", "minLength": 1, "maxLength": 256, "pattern": r"^[\x00-\x7f]+$"}
        time_bound = {"type": "integer", "minimum": -9007199254740991, "maximum": 9007199254740991}
        for name in sorted(ARCHIVE_METHODS):
            with self.subTest(name=name):
                required = {"workspace": {"type": "string"}}
                item = {"session": {"type": "string"}}
                if name != "memory_v1_sessions":
                    required.update(session={"type": "string"})
                    item.update({key: {"type": "string"} for key in ("event_id", "kind", "text")})
                    item["source"] = {"enum": sorted(ARCHIVE_SOURCES)}
                    item.update(event_time_ms={"type": ["integer", "null"]}, author={"type": ["string", "null"]},
                                offset_bytes={"type": "integer"}, more={"type": "boolean"})
                if name == "memory_v1_recall":
                    required.update(query={"type": "string"})
                selector = schema_object(required)
                selector["properties"] = dict(required, cursor=cursor, limit={
                    "type": "integer", "minimum": 1, "maximum": 50, "default": 20,
                })
                if name != "memory_v1_sessions":
                    selector["properties"].update(from_ms=time_bound, until_ms=time_bound)
                data = schema_object({
                    "items": {"type": "array", "items": schema_object(item)},
                    "next_cursor": {"oneOf": [cursor, {"type": "null"}]},
                    "coverage": schema_object({
                        "sources": sources_schema(), "known_gaps": {"type": "null"},
                        "order": {"const": "ingest_or_reconstructed"}, "range": {"const": "authorized_scan"},
                    }),
                })
                check_archive_page_schema(name, selector, data)
                data["required"].remove("next_cursor")
                with self.assertRaisesRegex(ProtocolError, "Invalid archive page schema"):
                    check_archive_page_schema(name, selector, data)
                data["required"].append("next_cursor")
                if name == "memory_v1_sessions":
                    selector["properties"]["from_ms"] = time_bound
                    with self.assertRaisesRegex(ProtocolError, "Invalid archive selector schema"):
                        check_archive_page_schema(name, selector, data)
                else:
                    selector["properties"]["until_ms"] = dict(time_bound, maximum=1 << 53)
                    with self.assertRaisesRegex(ProtocolError, "Invalid archive time bound schema"):
                        check_archive_page_schema(name, selector, data)

    def test_guide_checkpoint_examples_use_wire_draft_shapes(self):
        """Keep the saved and save examples aligned with nested Run flags and distinct keys."""
        guide = Path(__file__).resolve().parents[1] / "docs" / "memory-v1.md"
        examples = [json.loads(block) for block in re.findall(
            r"```json\n(.*?)\n```", guide.read_text(encoding="utf-8"), flags=re.S,
        )]
        calls = [example["params"] for example in examples if example.get("method") == "tools/call"]
        keys = [uuid.UUID(call["arguments"]["idempotency_key"]) for call in calls
                if "idempotency_key" in call["arguments"]]
        self.assertEqual(len(keys), len(set(keys)))
        self.assertTrue(all(key.version == 4 for key in keys))
        request, = [call["arguments"] for call in calls if call["name"] == "memory_v1_checkpoint_save"]
        response, = [example["data"] for example in examples if "saved" in example.get("data", {})]
        saved, draft = response["saved"], request["draft"]
        self.assertEqual(request["task"], response["task"])
        self.assertEqual(set(saved), {
            "goal", "stage", "assignee", "runs", "experiments", "links", "remaining_checks",
        })
        self.assertEqual(set(draft), {"goal", "stage", "assignee", "runs"})
        self.assertEqual(draft["runs"], [{"id": saved["assignee"]}])
        self.assertEqual(saved["runs"], [{"id": saved["assignee"], "review_required": False}])
        self.assertEqual(response["current"]["runs"],
                         [{"id": saved["assignee"], "status": "unknown", "report": None}])
        for key in ("experiments", "links", "remaining_checks"):
            self.assertEqual(saved[key], [])

    def test_checkpoint_scope_is_explicit(self):
        """Exercise fake read-only refusal, opt-in discovery and split checkpoint data."""
        cmd = [sys.executable, __file__, "--fake", str(self.state), "checkpoint"]
        args = {"workspace": WORKSPACE, "store_id": STORE,
                "checkpoint_store_id": CHECKPOINT_STORE, "task": "synthetic-handoff"}
        with Stdio(cmd, 3) as wire:
            session = Session(wire, WORKSPACE)
            self.assertTrue(session.methods.isdisjoint(CHECKPOINT_METHODS))
            tool_refused(wire, "checkpoint_get", args, "result_unavailable")
            self.assertNotIn("checkpoint_store_id", json.loads(self.state.read_text()))
            caps = session.call("capabilities", {
                "workspace": WORKSPACE, "store_id": STORE, "scope": "checkpoints",
            })["data"]
            self.assertEqual(set(caps["methods"]), CHECKPOINT_METHODS)
            data = tool(wire, "memory_v1_checkpoint_get", args)["structuredContent"]["data"]
            self.assertEqual(data["task"], args["task"])
            self.assertEqual(data["saved"]["goal"], "Review approved text")
            self.assertEqual(data["current"]["runs"], [])

    def test_unavailable_archive_keeps_notes_and_checkpoints_available(self):
        """Exercise disabled and broken archive refusals over stdio between successful scope calls."""
        for mode, code in (("archive-disabled", "archive_disabled"), ("archive-broken", "result_unavailable")):
            with self.subTest(mode=mode):
                state_file = self.root / (mode + ".json")
                command = [sys.executable, __file__, "--fake", str(state_file), mode]
                with Stdio(command, 3) as wire:
                    session = Session(wire, WORKSPACE)
                    self.assertTrue(session.methods.isdisjoint(ARCHIVE_METHODS | CHECKPOINT_METHODS))
                    check_archive_unavailable(wire, code)
                    notes = session.call("capabilities", {"workspace": WORKSPACE})["data"]
                    self.assertEqual(set(notes["methods"]), PUBLICATION_METHODS)
                    caps = session.call("capabilities", {
                        "workspace": WORKSPACE, "scope": "checkpoints", "store_id": session.store,
                    })["data"]
                    self.assertEqual(set(caps["methods"]), CHECKPOINT_METHODS)
                self.assertEqual(json.loads(state_file.read_text())["writes"], 0)

    def test_archive_peer_records_only_inner_wire_request(self):
        """Exercise the isolated peer's bounded framing and confirm its record omits auth values."""
        endpoint = self.root / "a"
        token = uuid.uuid4().hex
        packet = {"op": "read_v1", "tool": "memory_v1_capabilities", "args": ARCHIVE_SCOPE}
        with archive_peer(endpoint, token, [{"ok": False}]) as requests:
            with socket.socket(socket.AF_UNIX) as caller:
                caller.settimeout(2)
                caller.connect(str(endpoint))
                envelope = {"workspace": WORKSPACE, "token": token, "request": packet}
                caller.sendall((json.dumps(envelope) + "\n").encode("utf-8"))
                with caller.makefile("rb") as reader:
                    self.assertEqual(json.loads(reader.readline()), {"ok": False})
        self.assertEqual(requests, [packet])

    def test_success_and_stale_conflict(self):
        """One add and one update persist despite a fresh stale-revision request."""
        self.assertEqual(self.run_smoke("normal"), ("note-1", False, False))
        state = json.loads(self.state.read_text())
        self.assertEqual(state["writes"], 2)
        self.assertEqual(len(state["notes"]), 1)
        self.assertEqual(len(state["receipts"]), 2)

    def check_replay(self, mode):
        """Assert the interrupted add used identical arguments and one stored write."""
        self.assertEqual(self.run_smoke(mode), ("note-1", True, False))
        state = json.loads(self.state.read_text())
        adds = [args for name, args in state["calls"] if name == "memory_v1_note_add_batch"]
        self.assertEqual(len(adds), 2)
        self.assertEqual(adds[0], adds[1])
        intent = json.loads((self.root / "intents.jsonl").read_text().splitlines()[0])
        self.assertEqual(intent["arguments"], adds[0])
        self.assertEqual(state["writes"], 2)

    def test_lost_reply(self):
        """Recover from EOF after the add was recorded."""
        self.check_replay("lost")

    def test_lost_update_reply(self):
        """Replay the committed update before its original revision is checked again."""
        self.assertEqual(self.run_smoke("lost-update"), ("note-1", False, True))
        state = json.loads(self.state.read_text())
        updates = [args for name, args in state["calls"] if name == "memory_v1_note_update_batch"]
        self.assertEqual(len(updates), 3)
        self.assertEqual(updates[0], updates[1])
        self.assertNotEqual(updates[1]["idempotency_key"], updates[2]["idempotency_key"])
        self.assertEqual(state["writes"], 2)

    def test_malformed_reply(self):
        """Recover when the peer sends a reply with no structured payload."""
        self.check_replay("malformed")

    def test_correlated_rpc_error(self):
        """Keep the integer code of a matching JSON-RPC error."""
        with self.assertRaises(JsonRpcError) as caught:
            self.run_smoke("rpc-correlated")
        self.assertEqual(caught.exception.code, -32603)

    def test_invalid_rpc_errors(self):
        """Reject errors with mismatched IDs or malformed envelopes."""
        for mode in ("rpc-mismatched", "rpc-bool-code", "rpc-mixed"):
            with self.subTest(mode=mode):
                command = [sys.executable, __file__, "--fake", str(self.state), mode]
                with Stdio(command, 3) as wire, self.assertRaises(ProtocolError) as caught:
                    wire.rpc("initialize", {})
                self.assertIs(type(caught.exception), ProtocolError)

    def test_rpc_error_after_commit(self):
        """Recover a committed write after a correlated internal error using the same key."""
        self.check_replay("write-error")

    def test_store_change(self):
        """Stop after renewed discovery finds a different store generation."""
        with self.assertRaisesRegex(ProtocolError, "Write outcome unresolved"):
            self.run_smoke("changed")
        state = json.loads(self.state.read_text())
        self.assertEqual(state["writes"], 1)
        self.assertEqual(sum(name == "memory_v1_note_add_batch" for name, _ in state["calls"]), 1)

    def test_legacy_catalog(self):
        """Refuse a legacy catalog before any tool call."""
        with self.assertRaisesRegex(ProtocolError, "Required Memory tools missing from catalog"):
            self.run_smoke("legacy")
        self.assertFalse(self.state.exists())

    def test_future_catalog(self):
        """Discover the needed subset with an additional v1 name and management enabled."""
        self.assertEqual(self.run_smoke("future-catalog"), ("note-1", False, False))

    def test_missing_capability(self):
        """Reject a required method missing from capabilities even if listed by MCP."""
        with self.assertRaisesRegex(ProtocolError, "Unsupported Memory capabilities"):
            self.run_smoke("missing-capability")
        self.assertEqual(json.loads(self.state.read_text())["writes"], 0)

    def test_protocol_version(self):
        """Refuse an unsupported negotiated protocol before discovery."""
        with self.assertRaisesRegex(ProtocolError, "Unsupported MCP version"):
            self.run_smoke("version")
        self.assertFalse(self.state.exists())

    def test_timeout(self):
        """Bound a silent peer and reap its child."""
        with self.assertRaisesRegex(ProtocolError, "MCP message timed out"):
            self.run_smoke("timeout", timeout=0.25)

    def test_oversized_frame(self):
        """Reject an oversized line before buffering its complete contents."""
        with self.assertRaisesRegex(ProtocolError, "MCP reply exceeds frame limit"):
            self.run_smoke("oversize")

    def test_utf8_request_limit(self):
        """Use compact UTF-8 bytes and count the final LF in the raw limit."""
        command = [sys.executable, __file__, "--fake", str(self.state), "utf8-frame"]
        empty = b'{"jsonrpc":"2.0","method":"probe","params":{"text":""},"id":1}\n'
        count, padding = divmod(MAX_FRAME - len(empty), 4)
        text = "💡" * count + "x" * padding
        with Stdio(command, 3) as wire:
            self.assertEqual(wire.rpc("probe", {"text": text}), {"bytes": MAX_FRAME})
            with self.assertRaisesRegex(ProtocolError, "MCP request exceeds frame limit"):
                wire.rpc("probe", {"text": text + "x"})

    def test_no_op_update_receipt(self):
        """Accept unchanged or higher revisions, and reject an older revision."""
        item = {"key": "task", "note_id": "note-1", "expect_revision": 2}
        entry = {"key": "task", "note_id": "note-1", "space_id": SPACE,
                 "revision": 2, "deduplicated": False}
        reply = {"data": {"items": [entry]}, "replayed": False}
        self.assertEqual(receipt(reply, item, SPACE)["revision"], 2)
        entry["revision"] = 4
        self.assertEqual(receipt(reply, item, SPACE)["revision"], 4)
        entry["revision"] = 1
        with self.assertRaisesRegex(ProtocolError, "Unexpected update acknowledgement"):
            receipt(reply, item, SPACE)

    def test_missing_current_state(self):
        """Require current lifecycle state on the point read."""
        with self.assertRaisesRegex(ProtocolError, "no current lifecycle state"):
            self.run_smoke("missing-state")

    def test_publication_receipt_contains_only_supplied_source(self):
        """Require one exact immediate source in a publication acknowledgement."""
        source = {"space_id": SPACE, "note_id": "note-1", "expect_revision": 1}
        payload = {"source": source, "target_space_id": "sp_" + "3" * 32,
                   "on_duplicate": "return_existing", "target_note_id": "note-2",
                   "expect_target_revision": 2}
        edge = {"space_id": SPACE, "note_id": "note-1", "revision": 1}
        reply = {"replayed": True, "data": {
            "space_id": payload["target_space_id"], "note_id": "note-2",
            "revision": 2, "deduplicated": True, "published_from": [edge],
        }}
        publication_receipt(reply, payload)
        reply["data"]["published_from"].append(dict(edge, revision=2))
        with self.assertRaisesRegex(ProtocolError, "Unexpected publication receipt"):
            publication_receipt(reply, payload)

    def test_publication_receipt_distinguishes_new_and_existing_targets(self):
        """Check new identity, duplicate flag, and equal revision only for an existing target."""
        source = {"space_id": SPACE, "note_id": "note-1", "expect_revision": 1}
        target = "sp_" + "3" * 32
        payload = {"source": source, "target_space_id": target, "on_duplicate": "create"}
        data = {"space_id": target, "note_id": "note-2", "revision": 1, "deduplicated": False,
                "published_from": [{"space_id": SPACE, "note_id": "note-1", "revision": 1}]}
        publication_receipt({"data": data, "replayed": False}, payload)
        for override in ({"deduplicated": True}, {"revision": 2}, {"note_id": "note-1"}):
            with self.subTest(override=override), self.assertRaises(ProtocolError):
                publication_receipt({"data": dict(data, **override), "replayed": False}, payload)
        existing = dict(payload, on_duplicate="return_existing", target_note_id="note-2",
                        expect_target_revision=1)
        # Undo restored revision 1 while revision 2 is still reserved in history.
        for revision in (1, 2, 3):
            publication_receipt(
                {"data": dict(data, revision=revision, deduplicated=True), "replayed": False},
                existing,
            )
        with self.assertRaisesRegex(ProtocolError, "Unexpected publication target"):
            publication_receipt(
                {"data": dict(data, revision=1, deduplicated=True), "replayed": False},
                dict(existing, expect_target_revision=2),
            )
        with self.assertRaisesRegex(ProtocolError, "Unexpected publication receipt"):
            publication_receipt({"data": dict(data, revision=3), "replayed": False}, existing)

    def test_publication_point_rejects_mismatched_target_and_edges(self):
        """Check exact target identity and two distinct, current source attachments."""
        read = {"space_id": "sp_" + "3" * 32, "note_id": "note-3", "revision": 2}
        content = {"category": "fact", "title": "Synthetic", "body": "Summary."}
        sources = (
            ({"space_id": SPACE, "note_id": "note-1", "expect_revision": 1}, 1),
            ({"space_id": "sp_" + "4" * 32, "note_id": "note-2", "expect_revision": 1}, 2),
        )
        first, second = [
            {"space_id": source["space_id"], "note_id": source["note_id"],
             "revision": source["expect_revision"], "target_revision": target, "needs_recheck": False}
            for source, target in sources
        ]
        data = dict(read, **content, fields={}, current_state="unverified",
                    published_from=[first, second])
        check_publication_point(data, read, content, sources)
        for override in (
            {"space_id": SPACE}, {"note_id": "note-4"}, {"revision": 3},
            {"published_from": [dict(first, target_revision=2), second]},
            {"published_from": [dict(first, needs_recheck=True), second]},
            {"published_from": [first, first]},
            {"published_from": [first, second, first]},
        ):
            with self.subTest(override=override), self.assertRaises(ProtocolError):
                check_publication_point(dict(data, **override), read, content, sources)

    def test_withdrawal_journal_recovery(self):
        """Recover exactly the dispatched withdrawal from the fixture's write-only journal."""
        payload = {"space_id": SPACE, "note_id": "note-1", "expect_revision": 2}
        command = [sys.executable, __file__, "--fake", str(self.state), "withdrawal-journal"]
        with (self.root / "publish-intents.jsonl").open("x", encoding="utf-8") as journal:
            result, arguments = withdraw_publication(lambda: Stdio(command, 3), WORKSPACE,
                                                     STORE, payload, journal)
        dispatched, = [args for name, args in json.loads(self.state.read_text())["calls"]
                       if name == "memory_v1_note_withdraw"]
        self.assertEqual(arguments, dispatched)
        self.assertEqual(result["data"]["revision"], 3)
        result["data"]["revision"] = payload["expect_revision"]
        with self.assertRaisesRegex(ProtocolError, "Unexpected withdrawal receipt"):
            withdrawal_receipt(result, payload)

    def test_missing_provenance(self):
        """Refuse a point read that omits its direct provenance array."""
        with self.assertRaisesRegex(ProtocolError, "no publication provenance array"):
            self.run_smoke("missing-provenance")

    def test_withdrawn_note_is_not_active(self):
        """A withdrawn note fails the synthetic smoke even if its fields match."""
        with self.assertRaisesRegex(ProtocolError, "Unexpected final note"):
            self.run_smoke("withdrawn")

    def test_missing_limits(self):
        """Refuse discovery without limits before sending a write."""
        with self.assertRaisesRegex(ProtocolError, "Malformed Memory capabilities limits"):
            self.run_smoke("missing-limits")
        self.assertEqual(json.loads(self.state.read_text())["writes"], 0)

    def test_invalid_limits(self):
        """Refuse a boolean limit even though bool is a subclass of int."""
        with self.assertRaisesRegex(ProtocolError, "Malformed Memory capabilities limits"):
            self.run_smoke("invalid-limits")
        self.assertEqual(json.loads(self.state.read_text())["writes"], 0)

    def test_synthetic_workspace_required(self):
        """Reject a workspace outside the reserved synthetic namespace."""
        with self.assertRaisesRegex(ProtocolError, "explicit memory-v1-synthetic"):
            self.run_smoke("normal", workspace="production")
        self.assertFalse(self.state.exists())


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake":
        fake(Path(sys.argv[2]), sys.argv[3])
    else:
        unittest.main()
