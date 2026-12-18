#!/usr/bin/env python3
r"""Qualify typed archive reads using a disposable native capture and no notes resident.

Offline checks with a writable TMPDIR: python3 -B tests/archive_v1_live.py --self-test

On a reviewed, isolated Linux test host only, an authorized root operator runs:
  python3 -B tests/archive_v1_live.py --isolated-host --memory /abs/candidate \
      --archive-user EXISTING_ARCHIVE_TEST_USER --client-user EXISTING_CLIENT_TEST_USER

Use an approved candidate and a short TMPDIR with root-owned, non-symlink
ancestors protected from group and other writes. Both existing test accounts
need search permission through TMPDIR. They must be distinct and non-root.
The driver keeps the private policy under this directory and runs every Memory
command as one of the two test users. It creates no accounts and touches no
installed services, real transcripts, or chat identity. Native capture and the
documented offline archive upgrade provision the fixture.

Run in a dedicated process group, for example with setsid on Linux. For normal
shutdown, send SIGTERM to the driver and let it reap the children. If forced
termination is necessary, stop the entire dedicated process group and verify
it is empty. Then remove only the exact disposable directory printed on stderr.
"""

import argparse
from contextlib import ExitStack, contextmanager
from hashlib import sha256
import json
import os
from pathlib import Path
import pwd
import secrets
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from memory_v1 import PROTOCOL, ProtocolError, Stdio, require


WORKSPACE = "archive-v1-synthetic"
PRINCIPAL = "t15-fixture"
ALPHA, BETA, EMPTY = "t15-alpha", "t15-beta", "t15-empty"
CAPABILITIES = "memory_v1_capabilities"
SESSIONS = "memory_v1_sessions"
TRANSCRIPT = "memory_v1_transcript"
RECALL = "memory_v1_recall"
RESTORE = "memory_v1_restore"
SCOPED_METHODS = {TRANSCRIPT, RECALL, RESTORE}
LIMITS = {"max_items": 50, "max_query_bytes": 512, "cursor_ttl_seconds": 3600,
          "max_page_bytes": 98304}
TIMESTAMP = "2026-01-02T03:04:05Z"
EARLIER = "2026-01-02T03:04:04Z"
FIRST, SECOND = "Needle first synthetic observation", "needle second synthetic observation"
LONG = "Long synthetic observation " + "é🧭" * 19000
LATE = "Needle late arrival with an earlier event time"
BETA_TEXT = "Synthetic message from the other session"
TOOL_DATA = "synthetic-native-tool-data"


def json_bytes(value):
    """Encode compact UTF-8 JSON with the same byte accounting as the wire."""
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def message(text, *, at=TIMESTAMP):
    """Make one synthetic Codex response row accepted by the native collector."""
    return {"type": "response_item", "timestamp": at, "payload": {
        "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}],
    }}


def credentials(account):
    """Pass explicit non-root credentials to subprocess without supplementary groups."""
    require(account.pw_uid != 0 and account.pw_gid != 0, "Test accounts must be non-root")
    return {"user": account.pw_uid, "group": account.pw_gid, "extra_groups": (), "umask": 0o077}


def trusted_tmp(path, accounts):
    """Check that the policy path can satisfy the listener's real root trust boundary."""
    require(path.is_absolute() and path.resolve(strict=True) == path,
            "TMPDIR must be a canonical absolute path")
    for ancestor in (path, *path.parents):
        info = ancestor.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
                "TMPDIR and its ancestors must be protected root-owned directories")
        for account in accounts:
            mask = 0o010 if info.st_gid == account.pw_gid else 0o001
            require(info.st_mode & mask, "Both test accounts need search access through TMPDIR")


def environment(home, temp):
    """Isolate subprocesses from installed configuration and inherited capabilities."""
    return {
        "PATH": os.defpath, "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_RUNTIME_DIR": str(home), "XDG_DATA_HOME": str(home / "data"),
        "XDG_CACHE_HOME": str(home / "cache"), "XDG_STATE_HOME": str(home / "state"),
        "TMPDIR": str(temp), "TMP": str(temp), "TEMP": str(temp),
        "AGENT_MEMORY_HERMETIC": "1", "CARGO_BUILD_JOBS": "2",
    }


@contextmanager
def opened_private_file(path, contents, account=None):
    """Create a new private file and retain its original append descriptor."""
    def exclusive(name, flags):
        return os.open(name, flags | os.O_EXCL | os.O_NOFOLLOW, 0o600)

    with open(path, "ab", opener=exclusive) as file:
        os.fchmod(file.fileno(), 0o600)
        file.write(contents)
        file.flush()
        if account is not None:
            os.fchown(file.fileno(), account.pw_uid, account.pw_gid)
        yield file


def private_file(path, contents, account):
    """Create a configuration file without reopening or changing ownership by path."""
    with opened_private_file(path, contents, account):
        pass


def verify_registered_file(path, file):
    """Check that the original single-link inode is still present at its enrolled path."""
    pinned = os.fstat(file.fileno())
    try:
        current = path.lstat()
    except (FileNotFoundError, NotADirectoryError) as error:
        raise ProtocolError("Enrolled fixture transcript disappeared") from error
    require(stat.S_ISREG(current.st_mode) and current.st_nlink == pinned.st_nlink == 1
            and (current.st_dev, current.st_ino) == (pinned.st_dev, pinned.st_ino),
            "Enrolled fixture transcript changed identity")


def append_registered_file(path, file, contents):
    """Append through the pinned descriptor, checking for rotation on both sides."""
    verify_registered_file(path, file)
    file.write(contents)
    file.flush()
    verify_registered_file(path, file)


@contextmanager
def fixture_signals():
    """Make SIGTERM unwind fixture resources and preserve the original handler on exit."""
    def terminate(signum, _frame):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise SystemExit(128 + signum)

    original = signal.signal(signal.SIGTERM, terminate)
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, original)


@contextmanager
def running_child(command, **kwargs):
    """Reap a child on normal exit or interruption, escalating after a bounded wait."""
    process = None
    try:
        process = subprocess.Popen(command, **kwargs)
        yield process
    finally:
        if process is not None:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)


def scoped_policy(archive_uid, client_uid, digests, streams, *, revoked=False):
    """Build the real policy from explicitly enrolled native streams and independent read grants."""
    writer = {"uid": client_uid, "token_sha256": digests["writer"]}
    reader = {"uid": client_uid, "op": "read_v1"}
    grants = [dict(writer, op=op, streams=list(streams.values())) for op in ("checkpoint", "ingest")]
    grants.append(dict(reader, token_sha256=digests["listing"], owner_wide=True))
    if not revoked:
        grants.append(dict(reader, token_sha256=digests["scoped"], session=ALPHA))
    return {
        "version": 1, "workspace": WORKSPACE, "principal": PRINCIPAL,
        "archive_uid": archive_uid, "worker_uids": [], "grants": grants,
        "streams": [{"kind": "native", "id": stream, "session": session, "origin": "primary"}
                    for session, stream in streams.items()],
    }


class FixtureStdio(Stdio):
    """Use the existing bounded MCP exchange under real non-root client credentials."""

    def __init__(self, command, account, env):
        """Bind the subprocess to the disposable account and isolated environment."""
        super().__init__(command, timeout=15)
        self.account = account
        self.env = env

    def __enter__(self):
        """Start the candidate after dropping privileges and make its pipes nonblocking."""
        self.process = None
        try:
            self.process = subprocess.Popen(
                self.command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env=self.env, bufsize=0, **credentials(self.account),
            )
            os.set_blocking(self.process.stdin.fileno(), False)
            os.set_blocking(self.process.stdout.fileno(), False)
        except BaseException:
            if self.process is not None:
                self.__exit__()
            raise
        return self


class Fixture:
    """Own three isolated capabilities, one archive, and disposable non-root processes."""

    def __init__(self, base, candidate, archive, client, opened_files):
        """Enroll synthetic transcript inodes and install owner-controlled fixture files."""
        self.base, self.archive, self.client = base, archive, client
        self.socket = base / "s" / "a"
        require(len(os.fsencode(self.socket)) < 108, "Use a shorter trusted TMPDIR")
        base.chmod(0o711)
        self.binary = base / "candidate"
        shutil.copyfile(candidate, self.binary)
        self.binary.chmod(0o755)
        storage = self.directory("archive", archive)
        ledger = self.directory("ledger", archive)
        socket_dir = self.directory("s", archive)
        os.chown(socket_dir, archive.pw_uid, client.pw_gid)
        socket_dir.chmod(0o2750)
        self.project = self.directory("project", client)
        transcripts = self.directory("native", client)
        self.archive_env = environment(self.directory("archive-home", archive), storage)
        self.client_env = environment(self.directory("client-home", client), self.project)

        self.transcripts = {}
        self.streams = {}
        for session, rows in (
            (ALPHA, [message(FIRST), message(SECOND), message(LONG), {
                "type": "response_item", "timestamp": TIMESTAMP, "payload": {
                    "type": "function_call", "name": "fixture-only", "arguments": TOOL_DATA,
                },
            }]),
            (BETA, [message(BETA_TEXT)]),
            (EMPTY, []),
        ):
            transcript = transcripts / f"{session}.jsonl"
            header = {"type": "session_meta", "payload": {"id": session, "cwd": str(self.project)}}
            contents = b"".join(json_bytes(row) + b"\n" for row in [header, *rows])
            file = opened_files.enter_context(opened_private_file(transcript, contents, client))
            info = os.fstat(file.fileno())
            self.transcripts[session] = (transcript, file)
            self.streams[session] = sha256(f"codex\0{session}\0{info.st_dev}\0{info.st_ino}".encode()).hexdigest()

        self.policy = base / "policy.json"
        self.digests = {}
        self.configs = {}
        for label in ("writer", "scoped", "listing"):
            token = secrets.token_hex(32)
            self.digests[label] = sha256(token.encode()).hexdigest()
            path = base / f"{label}.toml"
            private_file(path, (
                f"workspace = {json.dumps(WORKSPACE)}\nsocket = {json.dumps(str(self.socket))}\n"
                f"server_uid = {archive.pw_uid}\ntoken = {json.dumps(token)}\n"
                f"root = {json.dumps(str(self.project))}\ncodex = {json.dumps(str(transcripts))}\n"
            ).encode(), client)
            self.configs[label] = path
        self.write_policy()
        self.server = base / "server.toml"
        server = (
            f"policy = {json.dumps(str(self.policy))}\narchive_uid = {archive.pw_uid}\n"
            f"directory = {json.dumps(str(storage))}\nsocket = {json.dumps(str(self.socket))}\n"
            f"forget_ledger = {json.dumps(str(ledger))}\n"
            f"[scope]\nworkspace = {json.dumps(WORKSPACE)}\nprincipal = {json.dumps(PRINCIPAL)}\n"
        )
        for label in ("writer", "scoped", "listing"):
            permissions = ["checkpoint", "ingest"] if label == "writer" else ["read_v1"]
            server += (
                f"[[grants]]\nuid = {client.pw_uid}\n"
                f"token_sha256 = {json.dumps(self.digests[label])}\n"
                f"permissions = {json.dumps(permissions)}\n"
            )
        private_file(self.server, server.encode(), archive)
        self.notes_config = base / "no-notes.toml"
        self.notes_socket = base / "absent"
        private_file(self.notes_config, (
            f"[service]\nstate_dir = {json.dumps(str(base / 'no-notes'))}\n"
            f"socket = {json.dumps(str(self.notes_socket))}\nbm25 = true\nfetch_seconds = 0\n"
        ).encode(), client)

    def directory(self, name, account):
        """Create a private child owned by its designated test account."""
        path = self.base / name
        path.mkdir(mode=0o700)
        os.chown(path, account.pw_uid, account.pw_gid)
        return path

    def write_policy(self, *, revoked=False):
        """Atomically publish or revoke the scoped grant through the protected policy file."""
        document = scoped_policy(self.archive.pw_uid, self.client.pw_uid,
                                 self.digests, self.streams, revoked=revoked)
        temp = self.base / "policy.new"
        with temp.open("xb") as file:
            file.write(json_bytes(document))
            os.fchmod(file.fileno(), 0o644)
        temp.replace(self.policy)

    def administer(self, operation):
        """Run supported offline archive maintenance as the archive account."""
        require(not self.socket.exists(), "Stop the fixture archive before maintenance")
        reply = subprocess.run(
            [str(self.binary), "conversations", operation, "--config", str(self.server)],
            cwd=self.base, env=self.archive_env, stdin=subprocess.DEVNULL,
            capture_output=True, timeout=60, **credentials(self.archive),
        )
        require(reply.returncode == 0, f"Synthetic archive {operation} failed")

    @contextmanager
    def serve(self):
        """Start the disposable listener, then reap it and remove only its stopped socket."""
        try:
            with running_child(
                [str(self.binary), "conversations", "serve", "--config", str(self.server)],
                cwd=self.base, env=self.archive_env, stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **credentials(self.archive),
            ) as process:
                deadline = time.monotonic() + 15
                while True:
                    require(process.poll() is None, "Disposable archive exited before readiness")
                    if self.socket.exists() and stat.S_ISSOCK(self.socket.stat().st_mode):
                        if stat.S_IMODE(self.socket.stat().st_mode) == 0o660:
                            break
                    require(time.monotonic() < deadline, "Disposable archive readiness timed out")
                    time.sleep(0.05)
                yield
        finally:
            if self.socket.exists():
                info = self.socket.lstat()
                require(stat.S_ISSOCK(info.st_mode) and info.st_uid == self.archive.pw_uid,
                        "Unexpected disposable socket ownership")
                self.socket.unlink()

    def append(self, session, row):
        """Append a native row to the same inode from which its stream was derived."""
        path, file = self.transcripts[session]
        append_registered_file(path, file, json_bytes(row) + b"\n")

    def capture(self, session):
        """Run the explicit native hook as the enrolled transcript owner."""
        path, file = self.transcripts[session]
        verify_registered_file(path, file)
        result = subprocess.run(
            [str(self.binary), "conversations", "hook", "--config", str(self.configs["writer"]),
             "--host", "codex"],
            cwd=self.project, env=self.client_env, capture_output=True, timeout=15,
            input=json_bytes({"hook_event_name": "Stop", "cwd": str(self.project),
                              "session_id": session, "transcript_path": str(path)}),
            **credentials(self.client),
        )
        require(result.returncode == 0 and not result.stderr,
                "Enrolled synthetic native capture failed")

    @contextmanager
    def mcp(self, label):
        """Negotiate the ordinary structured v1 profile without chat or a notes socket."""
        command = [
            str(self.binary), "--service-config", str(self.notes_config), "mcp",
            "--socket", str(self.notes_socket), "--structured", "--api-v1",
            "--conversations-config", str(self.configs[label]),
        ]
        with FixtureStdio(command, self.client, self.client_env) as wire:
            negotiated = wire.rpc("initialize", {
                "protocolVersion": PROTOCOL, "capabilities": {},
                "clientInfo": {"name": "archive-v1-live", "version": "1"},
            })
            require(negotiated.get("protocolVersion") == PROTOCOL, "Unexpected MCP protocol")
            wire.rpc("notifications/initialized", {}, notify=True)
            yield wire


def call(wire, method, *, error=None, **args):
    """Validate successful and typed failed archive envelopes without a text fallback."""
    reply = wire.rpc("tools/call", {
        "name": method, "arguments": dict(args, workspace=WORKSPACE),
    })
    body = reply.get("structuredContent")
    require(isinstance(body, dict), f"{method} returned no typed response")
    if error is not None:
        detail = body.get("error")
        require(reply.get("isError") is True and body.get("ok") is False
                and "data" not in body and isinstance(detail, dict)
                and detail.get("code") == error and type(detail.get("retryable")) is bool
                and isinstance(detail.get("details"), dict),
                f"{method}: expected {error}, received {detail.get('code') if isinstance(detail, dict) else 'success or malformed reply'}")
        return None
    require(reply.get("isError", False) is False and body.get("ok") is True
            and isinstance(body.get("data"), dict), f"{method} failed or returned an invalid success")
    return body["data"]


def coverage(sources):
    """Check capability rows without relying on unsupported completeness claims."""
    require(isinstance(sources, list) and all(
        isinstance(row, dict) and row.get("source") in {"native", "run", "pool", "bridge"}
        and all(row.get(field) in ("unknown", "partial", "not_captured")
                for field in ("messages", "tool_calls", "tool_results"))
        for row in sources
    ), "Invalid or overstated coverage")
    names = [row["source"] for row in sources]
    require("native" in names and len(names) == len(set(names)), "Missing or duplicate native coverage")
    native = next(row for row in sources if row["source"] == "native")
    require(native["tool_calls"] == native["tool_results"] == "not_captured",
            "Native tool telemetry must not be reported as captured")


def capabilities(wire, *, listing):
    """Discover only the archive capabilities granted to this client."""
    tools = wire.rpc("tools/list", {})["tools"]
    names = {tool["name"] for tool in tools}
    require(len(tools) == len(names) == 18 and all(name.startswith("memory_v1_") for name in names)
            and SCOPED_METHODS | {SESSIONS, CAPABILITIES} <= names, "Unexpected v1 archive catalog")
    data = call(wire, CAPABILITIES, scope="archive")
    expected = SCOPED_METHODS | ({SESSIONS} if listing else set())
    require(type(data.get("api_version")) is int and data["api_version"] == 1
            and data.get("scope") == "archive" and data.get("workspace") == WORKSPACE
            and len(data["methods"]) == len(expected) and set(data["methods"]) == expected
            and data.get("limits") == LIMITS, "Archive discovery granted a wrong scope or limit")
    coverage(data["sources"])


def page(wire, method, **args):
    """Check one page's typed items, byte bounds, coverage, and explicit continuation."""
    data = call(wire, method, **args)
    items = data.get("items")
    cursor = data["next_cursor"]
    require(isinstance(items, list) and len(items) <= args.get("limit", 20)
            and len(json_bytes(data)) <= LIMITS["max_page_bytes"],
            "Archive page exceeded its declared item or byte limit")
    require(cursor is None or isinstance(cursor, str) and 1 <= len(cursor) <= 256
            and cursor.isascii(), "Archive page returned an invalid continuation")
    view = data["coverage"]
    require(view.get("order") == "ingest_or_reconstructed" and view.get("range") == "authorized_scan"
            and "known_gaps" in view and view["known_gaps"] is None, "Unexpected archive coverage span")
    coverage(view["sources"])
    for item in items:
        if method == SESSIONS:
            require(set(item) == {"session"} and isinstance(item["session"], str) and item["session"],
                    "Session listing exposed more than the authorized ID")
        else:
            require(item.get("session") == args["session"] and item.get("source") == "native"
                    and item.get("kind") == "message" and isinstance(item.get("event_id"), str)
                    and item["event_id"] and isinstance(item.get("text"), str)
                    and type(item.get("offset_bytes")) is int and item["offset_bytes"] >= 0
                    and type(item.get("more")) is bool and type(item.get("event_time_ms")) is int
                    and "author" in item and (item["author"] is None or isinstance(item["author"], str))
                    and TOOL_DATA not in item["text"],
                    "Native page exposed another session, tool content, or invalid event fields")
    return data


def remaining(wire, method, cursor, **args):
    """Follow cursors through empty pages and bound the walk to detect stalls."""
    items = []
    seen = set()
    while cursor is not None:
        require(cursor not in seen and len(seen) < 20, "Archive continuation repeated or failed to end")
        seen.add(cursor)
        data = page(wire, method, cursor=cursor, **args)
        items.extend(data["items"])
        cursor = data["next_cursor"]
    return items


def records(items):
    """Reassemble contiguous UTF-8 parts and reject gaps, repeats, and unfinished events."""
    completed = {}
    active = None
    text = ""
    for item in items:
        identity = (item["event_id"], item["event_time_ms"])
        if active is None:
            require(item["event_id"] not in completed, "An event appeared twice")
            active = identity
        require(active == identity and item["offset_bytes"] == len(text.encode("utf-8")),
                "Event parts changed identity or skipped UTF-8 bytes")
        text += item["text"]
        if not item["more"]:
            completed[item["event_id"]] = (item["event_time_ms"], text)
            active, text = None, ""
    require(active is None, "Final page cut an event short")
    return completed


def check_listing(fixture):
    """Prove that only the independent listing grant enumerates sessions with captured rows."""
    with fixture.mcp("listing") as wire:
        capabilities(wire, listing=True)
        first = page(wire, SESSIONS, limit=1)
        require(first["next_cursor"] is not None, "Session listing skipped a visible session")
        all_items = first["items"] + remaining(wire, SESSIONS, first["next_cursor"], limit=1)
        require(len(all_items) == 2 and {item["session"] for item in all_items} == {ALPHA, BETA},
                "Listing omitted a visible row or exposed an empty enrolled stream")
        cursor = page(wire, TRANSCRIPT, session=ALPHA, limit=1)["next_cursor"]
        require(cursor is not None, "Expected a typed transcript continuation")
        call(wire, TRANSCRIPT, session=BETA, limit=1, cursor=cursor, error="stale_cursor")
        call(wire, TRANSCRIPT, session=ALPHA, limit=2, cursor=cursor, error="stale_cursor")
        tampered = ("b" if cursor[0] == "a" else "a") + cursor[1:]
        call(wire, TRANSCRIPT, session=ALPHA, limit=1, cursor=tampered, error="stale_cursor")
        call(wire, TRANSCRIPT, session=ALPHA, limit=1, cursor=7, error="invalid_arguments")


class LostReadReply(ProtocolError):
    """A synthetic disconnection after the service produced a successful page."""


def check_walk(fixture):
    """Discard page two, retry in a new MCP process, and compare old and new walks."""
    args = {"session": ALPHA, "limit": 1}
    delivered = None
    with fixture.mcp("scoped") as wire:
        capabilities(wire, listing=False)
        call(wire, SESSIONS, error="forbidden")
        for name in (TRANSCRIPT, RECALL, RESTORE):
            extra = {"query": "message"} if name == RECALL else {}
            call(wire, name, session=BETA, error="forbidden", **extra)
        call(wire, TRANSCRIPT, session=ALPHA + " ", error="forbidden")
        for invalid in (" ", "é" * 257):
            call(wire, RECALL, session=ALPHA, query=invalid, error="invalid_arguments")
        require(page(wire, RESTORE, **args)["items"], "Known-session restore had no typed events")
        first = page(wire, TRANSCRIPT, **args)
        cursor = first["next_cursor"]
        require(cursor is not None, "First page omitted its continuation")
        previous = wire.process
        exchange = wire.rpc

        def drop_second(method, params, *, notify=False):
            """Record the successful second page as evidence, then hide it from the caller."""
            nonlocal delivered
            result = exchange(method, params, notify=notify)
            data = result.get("structuredContent", {})
            if method == "tools/call" and params.get("name") == TRANSCRIPT and data.get("ok") is True:
                delivered = data["data"]
                raise LostReadReply("Discarded page two")
            return result

        # Only the test oracle sees the first response to the continuation.
        wire.rpc = drop_second
        try:
            page(wire, TRANSCRIPT, cursor=cursor, **args)
        except LostReadReply:
            pass
        require(delivered is not None and delivered.get("next_cursor") is not None,
                "No successful nonterminal second page was discarded")

    fixture.append(ALPHA, message(LATE, at=EARLIER))
    fixture.capture(ALPHA)
    with fixture.mcp("scoped") as wire:
        require(previous is not wire.process and previous.poll() is not None,
                "Continuation recovery did not open a new MCP process")
        capabilities(wire, listing=False)
        second = page(wire, TRANSCRIPT, cursor=cursor, **args)
        require(second["items"] == delivered["items"] and second["next_cursor"] is not None,
                "Retry did not recover the same nonterminal page")
        old = first["items"] + second["items"] + remaining(
            wire, TRANSCRIPT, second["next_cursor"], **args,
        )
        old_records = records(old)
        original = {text: at for at, text in old_records.values()}
        require(len(old_records) == 3 and set(original) == {FIRST, SECOND, LONG}
                and original[FIRST] == original[SECOND],
                "Equal timestamps, UTF-8 parts, or the original walk boundary changed")
        parts = [item for item in old if old_records[item["event_id"]][1] == LONG]
        require(len(parts) > 1, "Oversized text did not exercise a UTF-8 continuation")
        fresh = page(wire, TRANSCRIPT, **args)
        latest = records(fresh["items"] + remaining(wire, TRANSCRIPT, fresh["next_cursor"], **args))
        ordered = list(latest.items())
        require(len(ordered) == len(old_records) + 1 and ordered[:-1] == list(old_records.items()),
                "A new walk changed the original reconstructed prefix")
        late_time, late_text = ordered[-1][1]
        require(late_text == LATE and late_time < original[FIRST],
                "A new walk did not append the earlier-timestamp arrival last")

        window = dict(args, from_ms=late_time, until_ms=original[FIRST])
        bounded = page(wire, TRANSCRIPT, **window)
        bounded_items = bounded["items"] + remaining(wire, TRANSCRIPT, bounded["next_cursor"], **window)
        require(list(records(bounded_items).items()) == ordered[-1:],
                "Time window excluded its inclusive start or included its exclusive end")

        match = page(wire, RECALL, query="Needle", **args)
        require(match["next_cursor"] is not None, "Expected two literal uppercase matches")
        call(wire, RECALL, query="needle", cursor=match["next_cursor"], **args, error="stale_cursor")
        upper = match["items"] + remaining(wire, RECALL, match["next_cursor"], query="Needle", **args)
        lower_first = page(wire, RECALL, query="needle", **args)
        lower = lower_first["items"] + remaining(
            wire, RECALL, lower_first["next_cursor"], query="needle", **args,
        )
        require({item["text"] for item in upper} == {FIRST, LATE}
                and [item["text"] for item in lower] == [SECOND],
                "Recall is not a case-sensitive literal match")
        no_match = dict(args, query="no such fixture string")
        empty = page(wire, RECALL, **no_match)
        require(not (empty["items"] + remaining(wire, RECALL, empty["next_cursor"], **no_match)),
                "Expected a successful walk without matches")

        fixture.write_policy(revoked=True)
        call(wire, TRANSCRIPT, cursor=fresh["next_cursor"], **args, error="forbidden")
    with fixture.mcp("listing") as wire:
        require(page(wire, TRANSCRIPT, **args)["items"], "Revocation affected a separate capability")


def check_registered_append(temp):
    """Prove rotation and disappearance cannot redirect writes or recreate a path."""
    with tempfile.TemporaryDirectory(prefix="av1-inode-", dir=temp) as directory:
        root = Path(directory)
        path, old, rotated = (root / name for name in ("live.jsonl", "old.jsonl", "replacement.jsonl"))
        with opened_private_file(path, b"initial\n") as file:
            append_registered_file(path, file, b"late\n")
            require(path.read_bytes() == b"initial\nlate\n", "Registered append failed")
            path.rename(old)
            path.write_bytes(b"replacement\n")
            try:
                append_registered_file(path, file, b"must not be written\n")
            except ProtocolError:
                pass
            else:
                raise ProtocolError("Rotated transcript was accepted")
            require(path.read_bytes() == b"replacement\n", "Replacement transcript was modified")
            path.rename(rotated)
            try:
                append_registered_file(path, file, b"must not be written\n")
            except ProtocolError:
                pass
            else:
                raise ProtocolError("Missing transcript was accepted")
            require(not os.path.lexists(path), "Missing transcript was recreated")
            require(old.read_bytes() == b"initial\nlate\n", "Moved transcript was modified")
        require(file.closed, "Registered transcript descriptor was not closed")


def check_sigterm_unwind(temp):
    """Exercise normal SIGTERM cleanup with an ordinary disposable Python child."""
    original = signal.getsignal(signal.SIGTERM)
    try:
        with fixture_signals(), tempfile.TemporaryDirectory(prefix="av1-term-", dir=temp) as directory:
            path = Path(directory) / "registered.jsonl"
            with opened_private_file(path, b"fixture\n") as file, running_child(
                [sys.executable, "-c", "import time; time.sleep(60)"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            ) as child:
                signal.raise_signal(signal.SIGTERM)
    except SystemExit as error:
        require(error.code == 128 + signal.SIGTERM, "SIGTERM returned an unexpected status")
    else:
        raise ProtocolError("SIGTERM did not unwind fixture resources")
    require(file.closed and child.poll() is not None and not Path(directory).exists()
            and signal.getsignal(signal.SIGTERM) == original,
            "SIGTERM did not close the descriptor, reap the child, clean up, and restore the handler")


def check_empty_continuation():
    """Exercise empty scan pages and ensure continuations preserve all filters."""
    filters = {"session": ALPHA, "limit": 1, "query": "needle", "from_ms": 4, "until_ms": 5}
    match = {"event_id": "synthetic-1", "session": ALPHA, "source": "native", "kind": "message",
             "event_time_ms": 4, "author": None, "text": SECOND, "offset_bytes": 0, "more": False}
    view = {"order": "ingest_or_reconstructed", "range": "authorized_scan", "known_gaps": None,
            "sources": [{"source": "native", "messages": "unknown", "tool_calls": "not_captured",
                         "tool_results": "not_captured"}]}
    pages = {"start": ([], "matching"), "matching": ([match], "end"), "end": ([], None)}

    class ScriptedWire:
        def rpc(self, method, params):
            cursor = params["arguments"].get("cursor")
            require(method == "tools/call" and params["name"] == RECALL and cursor in pages
                    and params["arguments"] == dict(filters, cursor=cursor, workspace=WORKSPACE),
                    "Walk changed its filters or requested an unexpected page")
            items, next_cursor = pages.pop(cursor)
            return {"structuredContent": {"ok": True, "data": {
                "items": items, "next_cursor": next_cursor, "coverage": view,
            }}}

    require(remaining(ScriptedWire(), RECALL, "start", **filters) == [match] and not pages,
            "Walk failed to collect matches across empty pages")


def self_test():
    """Exercise offline policy and pagination logic without a candidate or privileges."""
    digests = {name: sha256(name.encode()).hexdigest() for name in ("writer", "listing", "scoped")}
    streams = {name: sha256(name.encode()).hexdigest() for name in (ALPHA, BETA, EMPTY)}
    before = scoped_policy(1001, 1002, digests, streams)
    after = scoped_policy(1001, 1002, digests, streams, revoked=True)
    require(len(before["grants"]) == len(after["grants"]) + 1
            and before["streams"] == after["streams"]
            and [grant for grant in before["grants"] if grant.get("session") != ALPHA] == after["grants"],
            "Policy revocation changed unrelated grants")
    require(message(FIRST)["payload"]["content"][0]["text"] == FIRST, "Malformed native fixture")
    prefix = {"event_id": "synthetic-1", "event_time_ms": 4}
    items = [dict(prefix, offset_bytes=0, more=True, text="é"),
             dict(prefix, offset_bytes=2, more=False, text="🧭")]
    require(records(items) == {"synthetic-1": (4, "é🧭")}, "UTF-8 part reconstruction failed")
    for malformed in (items[:1], [items[0], dict(items[1], offset_bytes=1)], items * 2):
        try:
            records(malformed)
        except ProtocolError:
            continue
        raise ProtocolError("Invalid archive part sequence was accepted")
    check_empty_continuation()
    temp = os.environ.get("TMPDIR")
    require(temp, "Set TMPDIR to a writable fixture directory for --self-test")
    check_registered_append(temp)
    check_sigterm_unwind(temp)
    print("Archive policy, UTF-8 and empty-page pagination, pinned append, and SIGTERM cleanup checks passed offline.")


def main():
    """Keep live qualification explicitly isolated and execute no candidate command as root."""
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--self-test", action="store_true", help="run offline fixture logic checks")
    parser.add_argument("--memory", type=Path, help="reviewed candidate binary (absolute path)")
    parser.add_argument("--archive-user", help="existing dedicated non-root archive test account")
    parser.add_argument("--client-user", help="existing distinct non-root MCP test account")
    parser.add_argument("--isolated-host", action="store_true",
                        help="opt in to privileged fixture setup on an approved isolated host")
    opts = parser.parse_args()
    if opts.self_test:
        if opts.isolated_host or any((opts.memory, opts.archive_user, opts.client_user)):
            parser.error("--self-test cannot be combined with live fixture options")
        self_test()
        return
    if not opts.isolated_host or not all((opts.memory, opts.archive_user, opts.client_user)):
        parser.error("live qualification requires --isolated-host, --memory and both test accounts")
    try:
        require(sys.platform == "linux" and os.geteuid() == 0,
                "Live qualification needs an authorized Linux root operator")
        candidate = opts.memory.resolve(strict=True)
        require(opts.memory.is_absolute() and candidate.is_file() and os.access(candidate, os.X_OK),
                "--memory must identify an absolute executable candidate")
        archive, client = (pwd.getpwnam(name) for name in (opts.archive_user, opts.client_user))
        require(archive.pw_uid != client.pw_uid, "Archive and client accounts must be distinct")
        for account in (archive, client):
            credentials(account)
        tmp = Path(os.environ["TMPDIR"])
        trusted_tmp(tmp, (archive, client))
        with fixture_signals(), tempfile.TemporaryDirectory(prefix="av1-", dir=tmp) as directory, \
                ExitStack() as opened_files:
            print(f"Disposable archive fixture directory: {directory}", file=sys.stderr, flush=True)
            fixture = Fixture(Path(directory), candidate, archive, client, opened_files)
            fixture.administer("initialize-forget-ledger")
            with fixture.serve():
                fixture.capture(ALPHA)
                fixture.capture(BETA)
                with fixture.mcp("scoped") as wire:
                    call(wire, TRANSCRIPT, session=ALPHA, error="unsupported_feature")
            fixture.administer("archive-pilot")
            fixture.administer("archive-upgrade")
            with fixture.serve():
                check_listing(fixture)
                check_walk(fixture)
    except (ProtocolError, OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Archive v1 fixture failed: {error}\n")
    print("Typed archive v1 synthetic listing, exact scope, pagination, and revocation checks passed.")


if __name__ == "__main__":
    main()
