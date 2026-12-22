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
SPACE_METHODS = METHODS | {PREFIX + name for name in (
    "space_create", "space_list", "space_close", "note_list", "search", "brief",
)}
PUBLICATION_METHODS = SPACE_METHODS | {PREFIX + name for name in (
    "note_publish", "note_withdraw",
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

    def __init__(self, wire, workspace, *, needed=METHODS):
        """Require the requested full tool names in both discovery responses."""
        needed = set(needed) | {PREFIX + "capabilities"}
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
        require(isinstance(tools, list)
                and all(isinstance(tool, dict) and isinstance(tool.get("name"), str)
                        for tool in tools)
                and needed <= {tool["name"] for tool in tools},
                "Required Memory tools missing from catalog")
        self.methods = {tool["name"] for tool in tools}
        data = self.call("capabilities", {"workspace": workspace})["data"]
        require(type(data.get("api_version")) is int and data["api_version"] == 1
                and type(data.get("can_manage_spaces")) is bool
                and isinstance(data.get("methods"), list)
                and all(isinstance(name, str) for name in data["methods"])
                and needed <= set(data["methods"]), "Unsupported Memory capabilities")
        for field in ("store_id", "general_space_id"):
            require(isinstance(data.get(field), str) and data[field], f"Missing {field}")
        limits = data.get("limits")
        require(isinstance(limits, dict) and all(
            type(limits.get(key)) is int and limits[key] >= 0 for key in LIMIT_KEYS
        ), "Malformed Memory capabilities limits")
        self.methods.intersection_update(data["methods"])
        self.can_manage_spaces = data["can_manage_spaces"]
        self.limits = limits
        self.open_spaces_remaining = data.get("open_spaces_remaining")
        self.store = data["store_id"]
        self.space = data["general_space_id"]

    def call(self, operation, arguments, validate=None):
        """Return the ok envelope or raise a typed application or protocol error."""
        require(PREFIX + operation in self.methods, f"Memory operation unavailable: {operation}")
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
            require(isinstance(reply["data"].get("published_from"), list),
                    "Point read has no publication provenance array")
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
    """Commit a single note item and return its validated receipt and replay flag."""
    reply = write_intent(
        connect, workspace, store, operation, {"space_id": space, "items": [item]}, journal,
        validate=lambda value: receipt(value, item, space),
    )
    return receipt(reply, item, space), reply["replayed"]


def write_intent(connect, workspace, store, operation, payload, journal, *, validate):
    """Persist one intent before sending and retry it once against the same store."""
    arguments = dict(payload, workspace=workspace, store_id=store, idempotency_key=str(uuid.uuid4()))
    method = PREFIX + operation
    journal.write(json.dumps({"method": method, "arguments": arguments}) + "\n")
    journal.flush()
    os.fsync(journal.fileno())
    attempted = False
    for attempt in range(2):
        try:
            with connect() as wire:
                session = Session(wire, workspace, needed={method})
                require(session.store == store, "Store generation changed")
                if operation in {"space_create", "space_close"}:
                    require(session.can_manage_spaces, "Space management is unavailable")
                attempted = True
                return session.call(operation, arguments, validate)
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


def space_receipt(reply, *, expected):
    """Validate a space mutation receipt against the supplied identity and state."""
    data = reply["data"]
    require(type(reply.get("replayed")) is bool and type(data.get("revision")) is int
            and data["revision"] > 0 and isinstance(data.get("space_id"), str)
            and data["space_id"] and all(data.get(key) == value for key, value in expected.items()),
            "Unexpected space receipt")
    return data


def spaces_smoke(connect, workspace, journal):
    """Create two synthetic work areas and verify a successor can resume a scoped task read."""
    require(is_synthetic(workspace), "An explicit memory-v1-synthetic workspace is required")
    needed = {PREFIX + name for name in ("space_create", "note_add_batch", "note_list", "note_get")}
    with connect() as wire:
        initial = Session(wire, workspace, needed=needed)
    limit = initial.limits.get("max_open_spaces")
    require(initial.can_manage_spaces and type(limit) is int and type(initial.open_spaces_remaining) is int
            and 2 <= initial.open_spaces_remaining <= limit,
            "The synthetic workspace needs management access and two open-space slots")
    suffix = uuid.uuid4().hex
    areas = []
    notes = []
    for label in ("source", "successor"):
        specification = {"client_key": f"{label}-{suffix}", "name": f"Synthetic {label}",
                         "kind": "work"}
        expected = dict(specification, state="open")
        created = write_intent(connect, workspace, initial.store, "space_create", specification,
                               journal, validate=lambda value: space_receipt(value, expected=expected))
        area = space_receipt(created, expected=expected)
        item = {"key": "task", "note": {
            "category": "task", "title": f"Scoped {label} {suffix}",
            "body": "Review the synthetic evidence.", "fields": {"status": "open"},
        }}
        note, _ = mutate(connect, workspace, initial.store, area["space_id"], "note_add_batch",
                         item, journal)
        areas.append(area)
        notes.append(note)
    source, successor = [area["space_id"] for area in areas]
    require(len({source, successor, initial.space}) == 3, "Work areas are not distinct")
    selection = {"workspace": workspace, "store_id": initial.store}
    handoff = dict(selection, spaces=[successor], note_id=notes[1]["note_id"])
    with connect() as wire:
        session = Session(wire, workspace, needed={PREFIX + "note_list", PREFIX + "note_get"})
        require(session.store == handoff["store_id"], "Store changed during handoff")
        sections = session.call("note_list", dict(selection, spaces=handoff["spaces"]))["data"]["sections"]
        require([section["space_id"] for section in sections] == [successor]
                and [item["note_id"] for item in sections[0]["items"]] == [handoff["note_id"]],
                "Handoff listed unexpected notes")
        point = session.call("note_get", dict(selection, space_id=successor,
                                               note_id=handoff["note_id"]))["data"]
        require(point["space_id"] == successor and point["note_id"] == handoff["note_id"]
                and point["current_state"] == "active", "Handoff task is unavailable")
    return areas, notes, handoff


def publication_receipt(reply, payload):
    """Check target identity, a nondecreasing revision, and the sole immediate source."""
    data = reply["data"]
    source = payload["source"]
    immediate = {key: source[key] for key in ("space_id", "note_id")}
    immediate["revision"] = source["expect_revision"]
    existing = payload.get("on_duplicate") == "return_existing"
    require(type(reply.get("replayed")) is bool and data.get("deduplicated") is existing
            and data.get("space_id") == payload["target_space_id"]
            and isinstance(data.get("note_id"), str)
            and re.fullmatch(r"note-[1-9][0-9]{0,17}", data["note_id"])
            and type(data.get("revision")) is int and data["revision"] > 0
            and data.get("published_from") == [immediate], "Unexpected publication receipt")
    if existing:
        expected = payload["expect_target_revision"]
        require(data["note_id"] == payload["target_note_id"]
                and data["revision"] >= expected, "Unexpected publication target")
    else:
        require(data["note_id"] != source["note_id"] and data["revision"] == 1,
                "Unexpected new publication target")


def withdrawal_receipt(reply, payload):
    """Check the target identity and withdrawn state in a write acknowledgement."""
    data = reply["data"]
    require(type(reply.get("replayed")) is bool and data.get("current_state") == "withdrawn"
            and data.get("space_id") == payload["space_id"]
            and data.get("note_id") == payload["note_id"]
            and type(data.get("revision")) is int and data["revision"] > payload["expect_revision"],
            "Unexpected withdrawal receipt")


def check_publication_point(data, read, content, attachments):
    """Check the exact target and its two fresh, directly attached source revisions."""
    require(type(data.get("revision")) is int
            and all(data.get(key) == read[key] for key in ("space_id", "note_id", "revision"))
            and data.get("current_state") == "unverified"
            and all(data.get(key) == value for key, value in content.items())
            and data.get("fields") == {}, "Unexpected content or identity on the conclusion")
    edges = data.get("published_from")
    require(isinstance(edges, list) and len(edges) == 2, "Expected two direct publication edges")
    pins = set()
    for edge in edges:
        require(isinstance(edge, dict) and isinstance(edge.get("space_id"), str)
                and isinstance(edge.get("note_id"), str)
                and type(edge.get("revision")) is int and type(edge.get("target_revision")) is int
                and edge.get("needs_recheck") is False, "Invalid or stale publication edge")
        pins.add((edge["space_id"], edge["note_id"], edge["revision"], edge["target_revision"]))
    expected = {(source["space_id"], source["note_id"], source["expect_revision"], revision)
                for source, revision in attachments}
    require(len(pins) == 2 and pins == expected, "Unexpected publication pins or attachment revisions")


def publication_smoke(connect, workspace, journal):
    """Publish an explicit synthetic conclusion and attach a second pinned source."""
    require(is_synthetic(workspace), "An explicit memory-v1-synthetic workspace is required")
    with connect() as wire:
        initial = Session(wire, workspace, needed={PREFIX + "note_publish"})
    areas, notes, handoff = spaces_smoke(connect, workspace, journal)
    require(initial.store == handoff["store_id"], "Store changed before publication")
    content = {"category": "fact", "title": f"Synthetic conclusion {uuid.uuid4().hex}",
               "body": "The synthetic checks agreed."}
    first, second = [
        {"space_id": note["space_id"], "note_id": note["note_id"],
         "expect_revision": note["revision"]} for note in notes
    ]
    payload = {"source": first, "target_space_id": initial.space, "content": content,
               "on_duplicate": "create"}
    published = write_intent(
        connect, workspace, initial.store, "note_publish", payload, journal,
        validate=lambda reply: publication_receipt(reply, payload),
    )
    target = published["data"]
    payload = dict(payload, source=second, on_duplicate="return_existing",
                   target_note_id=target["note_id"], expect_target_revision=target["revision"])
    attached = write_intent(
        connect, workspace, initial.store, "note_publish", payload, journal,
        validate=lambda reply: publication_receipt(reply, payload),
    )["data"]
    require(attached["revision"] == target["revision"] + 1 and attached["deduplicated"] is True,
            "Attaching a second source did not advance the target revision")
    payload = dict(payload, expect_target_revision=attached["revision"])
    no_op = write_intent(
        connect, workspace, initial.store, "note_publish", payload, journal,
        validate=lambda reply: publication_receipt(reply, payload),
    )
    require(no_op["replayed"] is False and no_op["data"] == attached,
            "Attaching the same pinned source changed the target")
    read = {"workspace": workspace, "store_id": initial.store, "space_id": initial.space,
            "note_id": target["note_id"], "revision": attached["revision"],
            "source_spaces": [area["space_id"] for area in areas]}
    with connect() as wire:
        session = Session(wire, workspace, needed={PREFIX + "note_get"})
        data = session.call("note_get", read)["data"]
        check_publication_point(data, read, content, (
            (first, target["revision"]), (second, attached["revision"]),
        ))
    return read, published["replayed"]


def is_synthetic(workspace):
    """Recognize the explicit workspace names reserved for the smoke example."""
    return re.fullmatch(r"memory-v1-synthetic(?:-[a-z0-9-]+)?", workspace) is not None


def main():
    """Connect only to an explicitly provisioned private fixture."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--memory", required=True, type=Path)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--synthetic-workspace", required=True)
    scenario = parser.add_mutually_exclusive_group()
    scenario.add_argument("--publication-smoke", action="store_true",
                          help="publish a synthetic conclusion with two pinned sources")
    scenario.add_argument("--spaces-smoke", action="store_true",
                        help="exercise two work areas in an owner-managed synthetic fixture")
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
            if args.publication_smoke:
                read, _ = publication_smoke(lambda: Stdio(command, 5), args.synthetic_workspace, journal)
                print(json.dumps(read))
                return
            if args.spaces_smoke:
                _, _, handoff = spaces_smoke(lambda: Stdio(command, 5), args.synthetic_workspace, journal)
                print(json.dumps(handoff))
                return
            note_id, add_replayed, update_replayed = smoke(
                lambda: Stdio(command, 5), args.synthetic_workspace, journal,
            )
    except (ProtocolError, ApplicationError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Memory v1 smoke failed: {error}\n")
    print(f"Memory v1 smoke passed for {note_id} "
          f"(add replayed={add_replayed}, update replayed={update_replayed})")


if __name__ == "__main__":
    main()
