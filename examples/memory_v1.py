#!/usr/bin/env python3
"""Exercise Memory v1 over a private synthetic resident's MCP stdio bridge."""

import argparse
import json
import os
from pathlib import Path
import re
import selectors
import stat
import subprocess
import time
import uuid


PREFIX = "memory_v1_"
METHODS = {PREFIX + name for name in (
    "capabilities", "note_get", "note_add_batch", "note_update_batch",
)}
PROTOCOL = "2025-11-25"
MAX_FRAME = 1 << 20
LIMIT_KEYS = (
    "max_items", "max_bytes", "title_max_chars", "body_max_bytes",
    "document_body_max_bytes", "field_max_bytes", "max_note_bytes",
)


class ProtocolError(RuntimeError):
    """The transport or peer failed to provide a usable reply."""


class JsonRpcError(ProtocolError):
    """The peer returned a JSON-RPC error correlated to the outstanding request."""

    def __init__(self, code):
        """Keep the integer code and omit the peer's message from diagnostics."""
        super().__init__(f"MCP JSON-RPC error {code}")
        self.code = code


class ApplicationError(RuntimeError):
    """Memory returned a structured refusal."""

    def __init__(self, error):
        """Keep structured error fields and expose only the code as diagnostics."""
        super().__init__(error["code"])
        self.error = error


def require(condition, message):
    """Fail closed on an unexpected response or unsafe configuration."""
    if not condition:
        raise ProtocolError(message)


class Stdio:
    """One outstanding JSON-RPC request at a time over bounded subprocess pipes."""

    def __init__(self, command, timeout):
        """Record the child command and the per-message deadline in seconds."""
        self.command = command
        self.timeout = timeout
        self.request_id = 0
        self.pending = bytearray()

    def __enter__(self):
        """Launch a child with explicit fixture-only service discovery."""
        env = dict(os.environ, AGENT_MEMORY_HERMETIC="1")
        env.pop("AGENT_MEMORY_CONFIG", None)
        self.process = subprocess.Popen(
            self.command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, env=env, bufsize=0,
        )
        os.set_blocking(self.process.stdin.fileno(), False)
        os.set_blocking(self.process.stdout.fileno(), False)
        return self

    def __exit__(self, *_):
        """Close the pipes and reap the MCP child, even on a failed request."""
        self.process.kill()
        self.process.stdin.close()
        self.process.stdout.close()
        self.process.wait(timeout=2)

    def transfer(self, fd, event, deadline, operation):
        """Wait for a nonblocking pipe operation within an absolute deadline."""
        with selectors.DefaultSelector() as selector:
            selector.register(fd, event)
            while True:
                remaining = deadline - time.monotonic()
                require(remaining > 0 and selector.select(remaining),
                        "MCP message timed out")
                try:
                    return operation()
                except BlockingIOError:
                    continue

    def rpc(self, method, params, *, notify=False):
        """Send a single newline-delimited message and validate its matched reply."""
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.request_id += 1
            request["id"] = self.request_id
        frame = memoryview(
            (json.dumps(request, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
        )
        require(len(frame) <= MAX_FRAME, "MCP request exceeds frame limit")
        deadline = time.monotonic() + self.timeout
        writer = self.process.stdin.fileno()
        reader = self.process.stdout.fileno()
        try:
            while frame:
                written = self.transfer(
                    writer, selectors.EVENT_WRITE, deadline, lambda: os.write(writer, frame),
                )
                frame = frame[written:]
            if notify:
                return None
            while b"\n" not in self.pending:
                remaining = MAX_FRAME - len(self.pending)
                require(remaining > 0, "MCP reply exceeds frame limit")
                chunk = self.transfer(
                    reader, selectors.EVENT_READ, deadline,
                    lambda: os.read(reader, min(65536, remaining)),
                )
                require(chunk, "MCP child closed stdout")
                self.pending.extend(chunk)
            line, _, self.pending = self.pending.partition(b"\n")
            reply = json.loads(line.decode("utf-8"), object_pairs_hook=unique_object)
        except (OSError, ValueError, RecursionError) as error:
            raise ProtocolError("MCP pipe or JSON decoding failed") from error
        require(isinstance(reply, dict) and reply.get("jsonrpc") == "2.0"
                and type(reply.get("id")) is int and reply["id"] == self.request_id,
                "MCP reply has an unexpected envelope or request ID")
        if "error" in reply:
            error = reply["error"]
            require("result" not in reply and isinstance(error, dict)
                    and type(error.get("code")) is int and isinstance(error.get("message"), str),
                    "Malformed MCP JSON-RPC error")
            raise JsonRpcError(error["code"])
        require(isinstance(reply.get("result"), dict), "MCP reply has no result object")
        return reply["result"]


def unique_object(pairs):
    """Reject duplicate keys at every level of a JSON reply."""
    result = dict(pairs)
    require(len(result) == len(pairs), "MCP reply contains duplicate keys")
    return result


class Session:
    """Discover the Step 1 catalog and use structured replies exclusively."""

    def __init__(self, wire, workspace):
        """Validate both protocol versions and capture the store and general space IDs."""
        self.wire = wire
        initialized = wire.rpc("initialize", {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "memory-v1-example", "version": "1"},
        })
        require(initialized.get("protocolVersion") == PROTOCOL, "Unsupported MCP version")
        wire.rpc("notifications/initialized", {}, notify=True)
        catalog = wire.rpc("tools/list", {})
        tools = catalog.get("tools")
        require(isinstance(tools, list) and len(tools) == len(METHODS)
                and all(isinstance(tool, dict) and isinstance(tool.get("name"), str)
                        for tool in tools)
                and {tool["name"] for tool in tools} == METHODS
                and not catalog.get("nextCursor"), "Unexpected Step 1 tool catalog")
        data = self.call("capabilities", {"workspace": workspace})["data"]
        require(type(data.get("api_version")) is int and data["api_version"] == 1
                and data.get("can_manage_spaces") is False
                and isinstance(data.get("methods"), list)
                and len(data["methods"]) == len(METHODS)
                and all(isinstance(name, str) for name in data["methods"])
                and set(data["methods"]) == METHODS, "Unsupported Memory capabilities")
        for field in ("store_id", "general_space_id"):
            require(isinstance(data.get(field), str) and data[field], f"Missing {field}")
        limits = data.get("limits")
        require(isinstance(limits, dict) and all(
            type(limits.get(key)) is int and limits[key] >= 0 for key in LIMIT_KEYS
        ), "Malformed Memory capabilities limits")
        self.store = data["store_id"]
        self.space = data["general_space_id"]

    def call(self, operation, arguments, validate=None):
        """Return the ok envelope or raise a typed application or protocol error."""
        result = self.wire.rpc("tools/call", {
            "name": PREFIX + operation, "arguments": arguments,
        })
        reply = result.get("structuredContent")
        require(isinstance(reply, dict), "MCP reply has no structuredContent")
        if reply.get("ok") is False:
            error = reply.get("error")
            require(result.get("isError") is True and isinstance(error, dict)
                    and isinstance(error.get("code"), str)
                    and type(error.get("retryable")) is bool
                    and isinstance(error.get("details"), dict), "Malformed Memory refusal")
            raise ApplicationError(error)
        require(reply.get("ok") is True and result.get("isError", False) is False
                and isinstance(reply.get("data"), dict), "Malformed Memory success")
        if operation == "note_get":
            require(isinstance(reply["data"].get("current_state"), str),
                    "Point read has no current lifecycle state")
        if validate is not None:
            validate(reply)
        return reply


def receipt(reply, item, space):
    """Return one matching write result or reject an unusable acknowledgement."""
    items = reply["data"].get("items")
    require(type(reply.get("replayed")) is bool and isinstance(items, list)
            and len(items) == 1 and isinstance(items[0], dict), "Malformed write receipt")
    value = items[0]
    note_id = value.get("note_id")
    require(value.get("key") == item["key"] and value.get("space_id") == space
            and isinstance(note_id, str) and re.fullmatch(r"note-[1-9][0-9]{0,17}", note_id)
            and type(value.get("revision")) is int and value["revision"] > 0
            and value.get("deduplicated") is False, "Unexpected write receipt item")
    if "note_id" in item:
        require(note_id == item["note_id"] and value["revision"] >= item["expect_revision"],
                "Unexpected update acknowledgement")
    return value


def mutate(connect, workspace, store, space, operation, item, journal):
    """Persist one intent before sending and retry it once after an uncertain reply."""
    arguments = {
        "workspace": workspace, "store_id": store, "space_id": space,
        "idempotency_key": str(uuid.uuid4()), "items": [item],
    }
    method = PREFIX + operation
    journal.write(json.dumps({"method": method, "arguments": arguments}) + "\n")
    journal.flush()
    os.fsync(journal.fileno())
    attempted = False
    for attempt in range(2):
        try:
            with connect() as wire:
                session = Session(wire, workspace)
                require((session.store, session.space) == (store, space),
                        "Store generation or general space changed")
                attempted = True
                reply = session.call(operation, arguments, lambda value: receipt(value, item, space))
                return receipt(reply, item, space), reply["replayed"]
        except (ProtocolError, OSError, subprocess.SubprocessError, ApplicationError) as error:
            if not attempted or (attempt == 0 and isinstance(error, ApplicationError)):
                raise
            if attempt == 1:
                key = arguments["idempotency_key"]
                raise ProtocolError(
                    f"Write outcome unresolved for {method}, key {key}. See {journal.name}."
                ) from error


def smoke(connect, workspace, journal):
    """Check add, read, update and stale-revision refusal in a synthetic workspace."""
    require(is_synthetic(workspace), "An explicit memory-v1-synthetic workspace is required")
    with connect() as wire:
        initial = Session(wire, workspace)
    store, space = initial.store, initial.space
    title = "Synthetic source check"
    body = "Compare synthetic inputs with the journal."
    add = {"key": "t1", "on_duplicate": "create", "note": {
        "category": "task", "title": title, "body": body,
        "fields": {"status": "open", "priority": "p1"},
    }}
    original, replayed = mutate(connect, workspace, store, space, "note_add_batch", add, journal)
    note_id = original["note_id"]
    update = {"key": "t1", "note_id": note_id, "expect_revision": original["revision"],
              "fields": {"status": "in_progress"}}
    updated, update_replayed = mutate(
        connect, workspace, store, space, "note_update_batch", update, journal,
    )
    try:
        mutate(connect, workspace, store, space, "note_update_batch", update, journal)
    except ApplicationError as error:
        details = error.error["details"]
        require(error.error["code"] == "revision_conflict"
                and error.error["retryable"] is False
                and details.get("item_key") == "t1"
                and details.get("current_revision") == updated["revision"],
                "Unexpected conflict response")
    else:
        raise ProtocolError("Stale revision was accepted")
    with connect() as wire:
        session = Session(wire, workspace)
        require((session.store, session.space) == (store, space), "Store changed before readback")
        data = session.call("note_get", {
            "workspace": workspace, "store_id": store, "space_id": space, "note_id": note_id,
        })["data"]
    expected = {"space_id": space, "note_id": note_id, "revision": updated["revision"],
                "category": "task", "title": title, "body": body, "current_state": "active"}
    require(all(data.get(key) == value for key, value in expected.items())
            and isinstance(data.get("fields"), dict)
            and data["fields"].get("status") == "in_progress"
            and data["fields"].get("priority") == "p1", "Unexpected final note")
    return note_id, replayed, update_replayed


def is_synthetic(workspace):
    """Recognize the explicit workspace names reserved for the smoke example."""
    return re.fullmatch(r"memory-v1-synthetic(?:-[a-z0-9-]+)?", workspace) is not None


def main():
    """Connect only to an explicitly provisioned private fixture."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--memory", required=True, type=Path)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--synthetic-workspace", required=True)
    args = parser.parse_args()
    try:
        require(is_synthetic(args.synthetic_workspace), "Use a memory-v1-synthetic workspace")
        fixture = args.fixture.resolve(strict=True)
        require(fixture.is_dir() and fixture.stat().st_uid == os.getuid()
                and fixture.stat().st_mode & 0o077 == 0, "Fixture must be a private owned directory")
        config = (fixture / "memory.toml").resolve(strict=True)
        socket = (fixture / "socket" / "m").resolve(strict=True)
        require(config.is_relative_to(fixture) and config.is_file()
                and socket.is_relative_to(fixture) and stat.S_ISSOCK(socket.stat().st_mode)
                and socket.stat().st_uid == os.getuid(), "Fixture needs its own config and socket")
        command = [str(args.memory.resolve(strict=True)), "--service-config", str(config),
                   "mcp", "--socket", str(socket), "--structured", "--api-v1"]
        journal_path = fixture / f"memory-v1-intents-{uuid.uuid4()}.jsonl"
        with journal_path.open("x", encoding="utf-8") as journal:
            note_id, add_replayed, update_replayed = smoke(
                lambda: Stdio(command, 5), args.synthetic_workspace, journal,
            )
    except (ProtocolError, ApplicationError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Memory v1 smoke failed: {error}\n")
    print(f"Memory v1 smoke passed for {note_id} "
          f"(add replayed={add_replayed}, update replayed={update_replayed})")


if __name__ == "__main__":
    main()
