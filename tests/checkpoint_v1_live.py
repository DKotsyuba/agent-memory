#!/usr/bin/env python3
"""Qualify checkpoint v1 over a disposable Linux MCP resident as an ordinary user.

Run python3 -B tests/checkpoint_v1_live.py --memory /path/to/candidate.
Use a short TMPDIR owned by the caller and protected from group and other writes.
A candidate built with source-run, Git, and Python 3.9+ are required. The
candidate runs with a fresh private home, Git project, state directory, and Unix
socket. The fixture disables fetching and embeddings and uses no broker.

The fixture exercises private owner access and shared access without a
checkpoint owner, using the same real local UID across resident restarts. Two
terminal read-side rows exercise owner saves and reconciliation. The fixture
supplies no Run process identity or verified answers. Live worker authority,
multi-UID behavior, failure injection, independent store restore, and the full
T10/T11 worker qualification require a separate designated environment.
"""

import argparse
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
from unittest.mock import patch
from uuid import uuid4

from memory_v1_live import (
    ApplicationError, Fixture, JsonRpcError, ProtocolError, PUBLICATION_METHODS,
    Session, WORKSPACE, initialize_legacy, receipt, require, tool,
)


CAPABILITIES = "memory_v1_capabilities"
GET = "memory_v1_checkpoint_get"
SAVE = "memory_v1_checkpoint_save"
LEGACY_GET = "memory_checkpoint_get"
LEGACY_SAVE = "memory_checkpoint_save"
CHECKPOINT_METHODS = {GET, SAVE}
TASK = "checkpoint-v1-synthetic-handoff"
RUN = "ag-20000101-000000-0000000001"
REVIEW_RUN = "ag-20000101-000000-0000000002"
UNKNOWN_RUN = "ag-20000101-000000-0000000003"
UNKNOWN_CP = "cp_" + "0" * 32


class DuplicateTask(dict):
    """Make the JSON encoder emit a repeated task key in a v1 request."""

    def items(self):
        """Repeat the legitimate task so ignoring duplicates could pass a valid request."""
        return [*super().items(), ("task", self["task"])]


def fixture_environment(root):
    """Keep installed configuration, credentials and worker attribution out of subprocesses."""
    home = root / "home"
    home.mkdir(mode=0o700)
    return {
        "PATH": os.environ.get("PATH", os.defpath),
        "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_STATE_HOME": str(home / "state"), "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_DATA_HOME": str(home / "data"), "XDG_RUNTIME_DIR": str(home),
        "TMPDIR": str(root), "TMP": str(root), "TEMP": str(root),
        "AGENT_MEMORY_HERMETIC": "1", "CARGO_BUILD_JOBS": "2",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
    }


def seed_terminal_runs(path, project):
    """Seed bounded terminal metadata only, without process or answer evidence."""
    path.parent.mkdir(mode=0o700)
    path.touch(mode=0o600, exist_ok=False)
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("""CREATE TABLE agents (
            id TEXT PRIMARY KEY, status TEXT NOT NULL, finished_at REAL NOT NULL,
            workdir TEXT NOT NULL, display_name TEXT, task TEXT NOT NULL,
            answer_path TEXT, answer_sha256 TEXT, answer_bytes INTEGER
        )""")
        db.executemany(
            "INSERT INTO agents(id,status,finished_at,workdir,task) VALUES (?,?,?,?,?)",
            [
                (RUN, "succeeded", 946684800, str(project), "Synthetic finished execution"),
                (REVIEW_RUN, "failed", 946684801, str(project), "Synthetic failed execution"),
            ],
        )


class CheckpointFixture(Fixture):
    """Add terminal-only Run data and checkpoint file observation to a private fixture."""

    def __init__(self, base):
        """Create a workspace pinned to disposable data and an absent Run binary."""
        super().__init__(base)
        self.private_config = self.config.read_text(encoding="utf-8")
        self.run_state = self.base / "run" / "state.db"
        seed_terminal_runs(self.run_state, self.project)
        self.data = self.project / ".agent-memory"
        self.data.mkdir(mode=0o700)
        config = self.data / "config.toml"
        config.touch(mode=0o600, exist_ok=False)
        config.write_text(
            f"name = {json.dumps(WORKSPACE)}\nembeddings = false\nfetch_seconds = 0\n"
            f"[run]\nenabled = true\nhome = {json.dumps(str(self.run_state.parent), ensure_ascii=False)}\n"
            f"binary = {json.dumps(str(self.base / 'no-run-binary'), ensure_ascii=False)}\n"
            "[pool]\nauto = false\n",
            encoding="utf-8",
        )

    def set_shared(self, shared):
        """Change socket policy only between resident lifetimes, keeping the outer directory private."""
        self.base.chmod(0o700)
        extra = (
            f"socket_mode = 0o660\nsocket_uid = {os.geteuid()}\n"
            f"socket_gid = {os.getegid()}\nallowed_uids = [{os.geteuid()}]\n"
            if shared else ""
        )
        self.config.write_text(self.private_config + extra, encoding="utf-8")

    def checkpoint_files(self):
        """Fingerprint the main file and any sidecars without opening or migrating SQLite."""
        snapshot = {}
        for path in sorted(self.data.glob("checkpoints.sqlite*")):
            require(path.is_file() and not path.is_symlink(),
                    "Unexpected checkpoint fixture file type")
            stat = path.stat()
            snapshot[path.name] = (stat.st_ino, stat.st_mtime_ns, sha256(path.read_bytes()).digest())
        return snapshot


def request(wire, method, arguments, *, error=None):
    """Check structured checkpoint success or the exact expected application refusal."""
    reply = tool(wire, method, arguments)
    body = reply.get("structuredContent")
    require(isinstance(body, dict), f"{method} returned no structured object")
    if error is not None:
        detail = body.get("error")
        require(reply.get("isError") is True and body.get("ok") is False
                and "data" not in body and "replayed" not in body
                and isinstance(detail, dict) and detail.get("code") == error
                and type(detail.get("retryable")) is bool
                and isinstance(detail.get("details"), dict),
                f"{method}: expected structured {error}, received {body}")
        if error == "forbidden":
            require(detail["details"] == {}, "Checkpoint refusal disclosed protected details")
    else:
        require(reply.get("isError", False) is False and body.get("ok") is True
                and isinstance(body.get("data"), dict), f"{method} failed: {body}")
    return body


def client(wire):
    """Check the 14 tools and confirm default and explicit notes discovery remain notes-only."""
    notes = Session(wire, WORKSPACE, needed=PUBLICATION_METHODS)
    names = [entry["name"] for entry in wire.rpc("tools/list", {})["tools"]]
    require(len(names) == 14 and set(names) == PUBLICATION_METHODS | CHECKPOINT_METHODS
            and notes.methods == PUBLICATION_METHODS, "Unexpected v1 checkpoint tool catalog")
    for args in ({"workspace": WORKSPACE}, {"workspace": WORKSPACE, "scope": "notes"}):
        data = request(wire, CAPABILITIES, args)["data"]
        require(len(data["methods"]) == 12 and set(data["methods"]) == PUBLICATION_METHODS
                and data.get("store_id") == notes.store
                and "checkpoint_store_id" not in data, "Notes discovery leaked checkpoint scope")
    return notes


def discovery(wire, store, *, owner):
    """Check an initialized checkpoint generation and its scoped method list."""
    data = request(wire, CAPABILITIES, {
        "workspace": WORKSPACE, "scope": "checkpoints", "store_id": store,
    })["data"]
    generation = data.get("checkpoint_store_id")
    require(data.get("api_version") == 1 and data.get("scope") == "checkpoints"
            and data.get("store_id") == store and data.get("can_manage_checkpoints") is owner
            and len(data["methods"]) == 2 and set(data["methods"]) == CHECKPOINT_METHODS
            and isinstance(generation, str) and re.fullmatch(r"cp_[0-9a-f]{32}", generation),
            "Malformed checkpoint discovery or incorrect owner role")
    return generation


def arguments(store, generation, **extra):
    """Build a canonical request for the fixture's single checkpoint task."""
    return dict(workspace=WORKSPACE, store_id=store, checkpoint_store_id=generation,
                task=TASK, **extra)


def draft(stage):
    """Author a checkpoint referring only to the fixture's two terminal executions."""
    return {
        "goal": "Reconcile a synthetic checkpoint handoff",
        "assignee": RUN,
        "stage": stage,
        "runs": [{"id": RUN}, {"id": REVIEW_RUN}],
        "remaining_checks": ["Confirm the receiving context"],
    }


def assert_saved(wire, args, revision, stage, *, run_available=True):
    """Check saved authored content separately from fresh reconciliation observations."""
    data = request(wire, GET, args)["data"]
    saved, current = data["saved"], data["current"]
    require(data["task"] == TASK and data["revision"] == revision
            and saved["stage"] == stage and saved["assignee"] == RUN
            and saved["goal"] == draft(stage)["goal"]
            and saved["remaining_checks"] == draft(stage)["remaining_checks"]
            and saved["experiments"] == [] and saved["links"] == []
            and "task" not in saved and "last_capture" not in data and "history" not in data,
            "Checkpoint GET changed the authored draft or included legacy capture data")
    statuses = {RUN: "completed", REVIEW_RUN: "review"} if run_available else {
        RUN: "unknown", REVIEW_RUN: "unknown",
    }
    require(type(current.get("checked_at_ms")) is int and current["checked_at_ms"] > 0
            and current["experiments"] == [] and current["links"] == []
            and len(current["runs"]) == 2
            and {run["id"]: run["status"] for run in current["runs"]} == statuses
            and all(run.get("report") is None for run in current["runs"]),
            "Unexpected checkpoint reconciliation or fabricated report evidence")


def saved_receipt(reply, revision, *, replayed, task=TASK):
    """Verify the minimal immutable save receipt, including replay semantics."""
    require(reply["data"] == {"task": task, "revision": revision}
            and reply.get("replayed") is replayed, "Unexpected checkpoint receipt")


def legacy(fixture, binary, *, seed=False, generation=None):
    """Write or check the legacy task with the same key as the v1 checkpoint."""
    with fixture.mcp(binary, v1=False) as wire:
        names = initialize_legacy(wire)
        require({LEGACY_GET, LEGACY_SAVE} <= names and not names & CHECKPOINT_METHODS,
                "Unexpected legacy checkpoint catalog")
        args = {"workspace": WORKSPACE, "task": TASK}
        legacy_draft = draft("Legacy-only checkpoint")
        if seed:
            result = tool(wire, LEGACY_SAVE, dict(args, expect_revision=0, checkpoint=legacy_draft))
            require(not result.get("isError"), f"Legacy checkpoint seed failed: {result}")
        else:
            checkpoint = dict(legacy_draft, stage="Legacy v1 key must be refused")
            snapshot = fixture.checkpoint_files()
            for name, payload in (
                (LEGACY_GET, dict(args, store_id="db_" + "0" * 32)),
                (LEGACY_SAVE, dict(args, expect_revision=1, checkpoint=checkpoint,
                                   checkpoint_store_id=generation, idempotency_key=str(uuid4()))),
            ):
                try:
                    tool(wire, name, payload)
                except JsonRpcError as error:
                    require(error.code == -32602, f"Unexpected legacy params error: {error.code}")
                else:
                    raise ProtocolError(f"{name} accepted v1 checkpoint keys")
            require(fixture.checkpoint_files() == snapshot, "Legacy v1-key refusals modified storage")
        result = tool(wire, LEGACY_GET, args)
        seen = result.get("structuredContent", {}).get("saved", {})
        require(not result.get("isError") and seen.get("revision") == 1
                and seen.get("checkpoint", {}).get("stage") == legacy_draft["stage"],
                "Legacy checkpoint did not retain its independent task")


def check_unconfigured(fixture, binary):
    """Reject discovery and GET under an unconfigured shared socket before any CP store exists."""
    fixture.set_shared(True)
    with fixture.resident(binary), fixture.mcp(binary) as wire:
        notes = client(wire)
        request(wire, CAPABILITIES, {
            "workspace": WORKSPACE, "scope": "checkpoints", "store_id": notes.store,
        }, error="forbidden")
        request(wire, GET, arguments(notes.store, UNKNOWN_CP), error="forbidden")
        require(not fixture.checkpoint_files(), "Unconfigured access initialized checkpoint storage")
        return notes.store


def check_owner(fixture, binary, store):
    """Provision via discovery, then create and advance a checkpoint under owner authority."""
    fixture.set_shared(False)
    with fixture.resident(binary, register=False), fixture.mcp(binary) as wire:
        notes = client(wire)
        require(notes.store == store, "Notes store changed on private restart")
        request(wire, GET, arguments(store, UNKNOWN_CP), error="result_unavailable")
        require(not fixture.checkpoint_files(), "Owner GET initialized checkpoint storage")
        legacy(fixture, binary, seed=True)
        snapshot = fixture.checkpoint_files()
        require("checkpoints.sqlite" in snapshot, "Legacy seed did not create its checkpoint file")
        request(wire, GET, arguments(store, UNKNOWN_CP), error="result_unavailable")
        require(fixture.checkpoint_files() == snapshot, "Owner GET upgraded legacy storage")

        generation = discovery(wire, store, owner=True)
        args = arguments(store, generation)
        request(wire, GET, args, error="not_found")
        request(wire, GET, dict(args, checkpoint_store_id=UNKNOWN_CP), error="store_mismatch")
        request(wire, GET, dict(args, store_id="db_" + "0" * 32), error="store_mismatch")
        request(wire, GET, dict(args, execution=None), error="invalid_arguments")
        request(wire, GET, dict(args, extra=True), error="invalid_arguments")
        request(wire, GET, list(args.values()), error="invalid_arguments")
        request(wire, GET, DuplicateTask(args), error="invalid_arguments")

        initial = dict(args, expect_revision=0, idempotency_key=str(uuid4()),
                       draft=draft("Initial checkpoint"))
        invalid = dict(initial, draft=dict(initial["draft"], task=TASK))
        request(wire, SAVE, invalid, error="invalid_arguments")
        invisible = dict(initial, draft=dict(initial["draft"], assignee=UNKNOWN_RUN))
        request(wire, SAVE, invisible, error="forbidden")
        saved_receipt(request(wire, SAVE, initial), 1, replayed=False)
        assert_saved(wire, args, 1, "Initial checkpoint")
        updated = dict(initial, expect_revision=1, idempotency_key=str(uuid4()),
                       draft=draft("Updated checkpoint"))
        saved_receipt(request(wire, SAVE, updated), 2, replayed=False)

        destination = notes.call("space_create", {
            "workspace": WORKSPACE, "store_id": store, "idempotency_key": str(uuid4()),
            "kind": "work", "client_key": "handoff-b", "name": "Successor work",
        })["data"]["space_id"]
        item = {"key": "original", "note": {
            "category": "task", "title": "Original synthetic assignment",
            "body": "Original context stays with its author.",
        }}
        original = receipt(notes.call("note_add_batch", {
            "workspace": WORKSPACE, "store_id": store, "space_id": notes.space,
            "idempotency_key": str(uuid4()), "items": [item],
        }), item, notes.space)
        return initial, destination, original


def check_restart(fixture, binary, initial):
    """Recover the original receipt and verify repeated owner reads leave storage intact."""
    store = initial["store_id"]
    generation = initial["checkpoint_store_id"]
    args = arguments(store, generation)
    snapshot = fixture.checkpoint_files()
    with fixture.resident(binary, register=False), fixture.mcp(binary) as wire:
        require(client(wire).store == store and discovery(wire, store, owner=True) == generation,
                "Store generation changed on restart")
        saved_receipt(request(wire, SAVE, initial), 1, replayed=True)
        defaults = dict(initial["draft"], experiments=[], links=[], runs=[
            {"id": run["id"], "review_required": False} for run in initial["draft"]["runs"]
        ])
        saved_receipt(request(wire, SAVE, dict(initial, draft=defaults)), 1, replayed=True)
        request(wire, SAVE, dict(initial, draft=draft("Different intent")), error="idempotency_mismatch")
        request(wire, SAVE, dict(initial, idempotency_key=str(uuid4())), error="revision_conflict")
        for claim in ("self", RUN, UNKNOWN_RUN):
            request(wire, GET, dict(args, execution=claim), error="forbidden")
            request(wire, SAVE, dict(initial, execution=claim), error="forbidden")
        for _ in range(3):
            assert_saved(wire, args, 2, "Updated checkpoint")
        legacy(fixture, binary, generation=generation)
        require(fixture.checkpoint_files() == snapshot, "Replay or checkpoint reads modified storage")

        unavailable = fixture.run_state.with_name("saved-fixture-state.db")
        fixture.run_state.rename(unavailable)
        try:
            assert_saved(wire, args, 2, "Updated checkpoint", run_available=False)
            request(wire, SAVE, initial, error="forbidden")
            require(fixture.checkpoint_files() == snapshot, "Missing Run evidence modified storage")
        finally:
            unavailable.rename(fixture.run_state)


def check_role_downgrade(fixture, binary, initial, destination, original):
    """Permit existing discovery and notes use while refusing owner access and receipt recovery."""
    fixture.set_shared(True)
    store, generation = initial["store_id"], initial["checkpoint_store_id"]
    snapshot = fixture.checkpoint_files()
    with fixture.resident(binary, register=False), fixture.mcp(binary) as wire:
        notes = client(wire)
        require(notes.store == store and discovery(wire, store, owner=False) == generation,
                "Role downgrade changed store identity")
        args = arguments(store, generation)
        request(wire, GET, args, error="forbidden")
        request(wire, GET, dict(args, task="unknown-checkpoint"), error="forbidden")
        request(wire, GET, dict(args, execution="self"), error="forbidden")
        request(wire, SAVE, initial, error="forbidden")

        source = {"workspace": WORKSPACE, "store_id": store, "space_id": original["space_id"],
                  "note_id": original["note_id"]}
        before = notes.call("note_get", source)["data"]
        require(before["revision"] == original["revision"], "Original task revision changed")
        item = {"key": "handoff", "note": {
            "category": "task", "title": "Notes-only synthetic handoff",
            "body": "Continue from the explicitly authored task note.",
        }}
        payload = {"workspace": WORKSPACE, "store_id": store, "space_id": destination,
                   "idempotency_key": initial["idempotency_key"], "items": [item]}
        added = notes.call("note_add_batch", payload)
        value = receipt(added, item, destination)
        require(added["replayed"] is False, "Checkpoint key interfered with a notes-only handoff")
        successor = dict(initial, task="successor-checkpoint", idempotency_key=str(uuid4()),
                         draft=draft("Optional successor checkpoint"))
        request(wire, SAVE, successor, error="forbidden")
        replay = notes.call("note_add_batch", payload)
        require(replay["replayed"] is True and receipt(replay, item, destination) == value,
                "Notes-only handoff did not recover its original receipt")
        data = notes.call("note_get", {
            "workspace": WORKSPACE, "store_id": store,
            "space_id": destination, "note_id": value["note_id"],
        })["data"]
        require(data.get("title") == item["note"]["title"], "Notes-only handoff did not survive")
        require(notes.call("note_get", source)["data"] == before, "Handoff changed the original note")
        require(fixture.checkpoint_files() == snapshot, "Non-owner operations modified checkpoints")


class DiscardedReply(ProtocolError):
    """Simulated client-side loss of one confirmed commit reply."""


def recover_discarded_reply(fixture, binary, method, payload):
    """Lose a real success before the caller sees it and retry unchanged on a new bridge."""
    with fixture.mcp(binary) as wire:
        require(client(wire).store == payload["store_id"], "Wrong store before handoff write")
        previous = wire.process
        rpc = wire.rpc
        committed = None

        def discard(rpc_method, params, *, notify=False):
            """Record the commit for the test oracle, then hide its reply from the client."""
            nonlocal committed
            result = rpc(rpc_method, params, notify=notify)
            if rpc_method == "tools/call" and params.get("name") == method:
                body = result.get("structuredContent")
                if isinstance(body, dict) and body.get("ok") is True:
                    require(result.get("isError", False) is False and body.get("replayed") is False,
                            "Expected a newly committed handoff write")
                    committed = body["data"]
                    raise DiscardedReply(f"Discarded committed {method} reply")
            return result

        with patch.object(wire, "rpc", discard):
            try:
                request(wire, method, payload)
            except DiscardedReply:
                pass
            else:
                raise ProtocolError(f"No successful {method} reply was discarded")

    snapshot = fixture.checkpoint_files()
    with fixture.mcp(binary) as wire:
        require(previous is not wire.process and previous.poll() is not None,
                "Reply recovery did not open a new MCP process")
        require(client(wire).store == payload["store_id"], "Notes generation changed before retry")
        if "checkpoint_store_id" in payload:
            require(discovery(wire, payload["store_id"], owner=True) == payload["checkpoint_store_id"],
                    "Checkpoint generation changed before retry")
        reply = request(wire, method, payload)
        require(reply.get("replayed") is True and reply["data"] == committed,
                f"{method} retry did not recover its original receipt")
    require(fixture.checkpoint_files() == snapshot, "A replay modified checkpoint storage")
    return reply


def check_owner_handoff(fixture, binary):
    """Recover both writes of an explicit A-to-B handoff in an independent owner fixture."""
    marker = "A-only-checkpoint-fixture-marker"
    source_task, target_task = "handoff-source", "handoff-successor"
    with fixture.resident(binary):
        with fixture.mcp(binary) as wire:
            notes = client(wire)
            identity = {"workspace": WORKSPACE, "store_id": notes.store}
            generation = discovery(wire, notes.store, owner=True)
            spaces = [
                notes.call("space_create", dict(
                    identity, kind="work", client_key=f"owner-handoff-{side}",
                    name=f"Handoff {side.upper()}", idempotency_key=str(uuid4()),
                ))["data"]["space_id"]
                for side in ("a", "b")
            ]
            source_space, target_space = spaces
            source_note = {"key": "original", "note": {
                "category": "task", "title": "Original assignment", "body": marker,
            }}
            added = notes.call("note_add_batch", dict(
                identity, space_id=source_space, idempotency_key=str(uuid4()), items=[source_note],
            ))
            source_ref = dict(identity, space_id=source_space,
                              note_id=receipt(added, source_note, source_space)["note_id"])
            source_cp = dict(identity, checkpoint_store_id=generation, task=source_task)
            saved_receipt(request(wire, SAVE, dict(
                source_cp, expect_revision=0, idempotency_key=str(uuid4()), draft=draft(marker),
            )), 1, replayed=False, task=source_task)
            before_note = notes.call("note_get", source_ref)["data"]
            before_cp = request(wire, GET, source_cp)["data"]
            require(marker in before_note["body"] and marker in before_cp["saved"]["stage"],
                    "Missing A-only marker in the source materials")
            empty = notes.call("note_list", dict(identity, spaces=[target_space]))["data"]
            require(empty["sections"][0]["items"] == [], "Successor space must start empty")
            target_cp = dict(identity, checkpoint_store_id=generation, task=target_task)
            request(wire, GET, target_cp, error="not_found")

        target_note = {"key": "successor", "note": {
            "category": "task", "title": "Successor assignment",
            "body": "Check the selected result and record a new conclusion.",
        }}
        payload = dict(identity, space_id=target_space, idempotency_key=str(uuid4()),
                       items=[target_note])
        added = recover_discarded_reply(fixture, binary, "memory_v1_note_add_batch", payload)
        target_ref = dict(identity, space_id=target_space,
                          note_id=receipt(added, target_note, target_space)["note_id"])
        target_draft = {
            "assignee": REVIEW_RUN, "goal": "Check the selected result",
            "stage": "Await successor review", "remaining_checks": ["Record a new conclusion"],
        }
        saved_receipt(recover_discarded_reply(fixture, binary, SAVE, dict(
            target_cp, expect_revision=0, idempotency_key=str(uuid4()), draft=target_draft,
        )), 1, replayed=True, task=target_task)

        with fixture.mcp(binary) as wire:
            notes = client(wire)
            target = notes.call("note_get", target_ref)["data"]
            checkpoint = request(wire, GET, target_cp)["data"]
            after_cp = request(wire, GET, source_cp)["data"]
            listing = notes.call("note_list", dict(identity, spaces=[target_space]))["data"]
            section = listing["sections"][0]
            require([item["note_id"] for item in section["items"]] == [target_ref["note_id"]]
                    and section["next_cursor"] is None and target["revision"] == 1
                    and target["body"] == target_note["note"]["body"],
                    "Handoff did not leave exactly one new successor note")
            require(checkpoint["task"] == target_task and checkpoint["revision"] == 1
                    and checkpoint["saved"] == dict(target_draft, runs=[], experiments=[], links=[]),
                    "Handoff changed the sanitized successor checkpoint")
            require(marker not in json.dumps([target, checkpoint]),
                    "Source-only marker leaked into the successor context")
            require(notes.call("note_get", source_ref)["data"] == before_note
                    and (after_cp["revision"], after_cp["saved"])
                    == (before_cp["revision"], before_cp["saved"]),
                    "Handoff modified the source note or checkpoint")


def main():
    """Run the isolated resident lifecycle and report unexercised worker scenarios explicitly."""
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--memory", required=True, type=Path, help="candidate agent-memory binary")
    opts = parser.parse_args()
    try:
        candidate = opts.memory.resolve(strict=True)
        require(candidate.is_file() and os.access(candidate, os.X_OK), "Candidate is not executable")
        tmp = Path(os.environ["TMPDIR"]).resolve(strict=True)
        require(tmp.is_dir() and tmp.stat().st_uid == os.geteuid()
                and tmp.stat().st_mode & 0o022 == 0,
                "TMPDIR must be owned by this user and protected from group and other writes")
        with tempfile.TemporaryDirectory(prefix="cpv1-", dir=tmp) as directory:
            root = Path(directory)
            with patch.dict(os.environ, fixture_environment(root), clear=True):
                fixture = CheckpointFixture(root / "c")
                store = check_unconfigured(fixture, candidate)
                initial, destination, original = check_owner(fixture, candidate, store)
                check_restart(fixture, candidate, initial)
                check_role_downgrade(fixture, candidate, initial, destination, original)
                check_owner_handoff(CheckpointFixture(root / "h"), candidate)
    except (ApplicationError, KeyError, OSError, ProtocolError, sqlite3.Error,
            subprocess.SubprocessError, TypeError, ValueError) as error:
        parser.exit(1, f"Checkpoint v1 fixture failed: {error}\n")
    print("Checkpoint v1 synthetic owner, restart, denial, and handoff checks passed.")
    print("Live worker and multi-UID qualification were outside this fixture.")


if __name__ == "__main__":
    main()
