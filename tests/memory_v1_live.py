#!/usr/bin/env python3
"""Qualify candidate Memory binaries against disposable synthetic MCP residents."""

import argparse
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from memory_v1 import (
    ApplicationError, METHODS, PROTOCOL, ProtocolError, Session, Stdio, require, smoke,
)


WORKSPACE = "memory-v1-synthetic"


def run(command, cwd):
    """Run a bounded fixture setup command with diagnostics on stderr."""
    subprocess.run(command, cwd=cwd, stdin=subprocess.DEVNULL, check=True, timeout=60)


def initialize_legacy(wire):
    """Negotiate ordinary MCP and return the legacy tool names."""
    reply = wire.rpc("initialize", {
        "protocolVersion": PROTOCOL, "capabilities": {},
        "clientInfo": {"name": "memory-v1-live", "version": "1"},
    })
    require(reply.get("protocolVersion") == PROTOCOL, "Unsupported legacy MCP protocol")
    wire.rpc("notifications/initialized", {}, notify=True)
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

    def mcp(self, binary, *, v1=True):
        """Return a bounded MCP client pinned to the synthetic workspace."""
        flags = ["--structured", "--api-v1"] if v1 else ["--structured"]
        return Stdio(self.command(binary, "--root", str(self.project),
                                  "--workspace", WORKSPACE, "mcp", *flags), 5)

    @contextmanager
    def resident(self, binary):
        """Start and register against a private resident, then reap its process group."""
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
            require("memory_note_list" in catalog and METHODS.isdisjoint(catalog),
                    "Unexpected legacy tool catalog")
            reply = tool(wire, "memory_note_list", {"limit": 1})
            data = reply.get("structuredContent")
            require(not reply.get("isError") and isinstance(data, dict)
                    and type(data.get("total")) is int, "Legacy note list failed")
            return data["total"]


def refused(session, operation, args, *expected):
    """Require a structured application refusal with an allowed code."""
    try:
        session.call(operation, args)
    except ApplicationError as error:
        require(error.error["code"] in expected,
                f"Expected {expected}, received {error.error['code']}")
    else:
        raise ProtocolError(f"{operation} unexpectedly succeeded, expected {expected}")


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
        for operation, args in (("note_add_batch", add), ("note_update_batch", update)):
            replay = session.call(operation, args)
            item, = replay["data"]["items"]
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
        refused(session, "note_get", {
            "workspace": WORKSPACE, "space_id": wrong_space, "note_id": note_id,
        }, "not_found")
        current = session.call("note_get", {
            "workspace": WORKSPACE, "space_id": session.space, "note_id": note_id,
        })["data"]
        require(current["revision"] == update["items"][0]["expect_revision"] + 1,
                "Replay advanced the note revision")

    require(fixture.legacy_total(candidate) == before + 1, "Rejected or replayed request wrote a note")
    check_legacy_selection(fixture, candidate, wrong_space)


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
            reply = tool(wire, name, dict(payload, space_id=wrong_space))
        except ProtocolError as error:
            # Stdio reports JSON-RPC argument errors as an unexpected envelope.
            require(str(error) == "MCP reply has an unexpected envelope or request ID",
                    "Legacy selection check failed at transport level")
        else:
            require(reply.get("isError") is True, "Legacy mutation accepted a v1 selection")
        require(fixture.legacy_total(candidate) == before, "Illegal legacy selection wrote a note")
        reply = tool(wire, name, payload)
        receipt = reply.get("structuredContent")
        require(not reply.get("isError") and isinstance(receipt, dict)
                and receipt.get("replayed") is False, "Unscoped legacy batch did not commit")
    require(fixture.legacy_total(candidate) == before + 1, "Legacy control did not add one note")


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


def check_old_resident(fixture, candidate, old, session):
    """Require stale discovery and fresh discovery to fail without writing legacy notes."""
    stale_add = {
        "workspace": WORKSPACE, "store_id": session.store, "space_id": session.space,
        "idempotency_key": str(uuid.uuid4()),
        "items": [{"key": "swap", "on_duplicate": "create", "note": {
            "category": "fact", "title": "Resident replacement probe", "body": "Synthetic.",
        }}],
    }
    before = fixture.legacy_total(old)
    require(before == 0, "Replacement must have a fresh note store")
    refused(session, "note_add_batch", stale_add, "unsupported_feature")
    require(fixture.legacy_total(old) == before, "Scoped write fell back after resident replacement")
    with fixture.mcp(old) as wire:
        try:
            Session(wire, WORKSPACE)
        except ProtocolError as error:
            require(str(error) in {"MCP child closed stdout", "MCP pipe or JSON decoding failed"},
                    "Old bridge failed unexpectedly during v1 startup")
        else:
            raise ProtocolError("Old bridge exposed the v1 contract")
    with fixture.mcp(candidate) as wire:
        try:
            Session(wire, WORKSPACE)
        except ApplicationError as error:
            require(error.error["code"] == "unsupported_feature",
                    f"Unexpected old resident capabilities refusal: {error.error['code']}")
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
                if old:
                    replacement = Fixture(root / "o", endpoint=fixture.socket)
                    with replacement.resident(old):
                        check_old_resident(replacement, candidate, old, session)
    except (ApplicationError, KeyError, OSError, ProtocolError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Memory v1 live fixture failed: {error}\n")
    print("Memory v1 candidate checks passed"
          + (" with the old/new binary matrix." if old else ". Old binary checks skipped."))


if __name__ == "__main__":
    main()
