#!/usr/bin/env python3
"""Compare Memory v1 layouts using a reviewed candidate and synthetic data.

Run with Python 3.11+ as an ordinary Linux user with a short, private TMPDIR:
  TMPDIR=/short/private/path python3 -B tests/memory_v1_bench.py --memory /abs/candidate

Each layout stores the same notes in a new workspace. Updates preserve the note
count. Search and brief select up to eight spaces, with the same per-space
limit and total brief budget. Fan-out and returned item counts can therefore
differ. Latency spans one serial MCP call. Response bytes count the compact
UTF-8 structured envelope, excluding the JSON-RPC frame and display content.

Each cold sample is the first measured operation after a resident and MCP
restart and capability discovery. The OS page cache is left alone. By default
each cold percentile describes one sample. Warm samples
follow one unmeasured call per operation on a reused resident and connection.
RSS covers the resident only. Peak uses Linux VmHWM and idle uses VmRSS after
the warm probes and a short pause. The separate synchronous lexical rebuild
captures legacy index cost after seeding. Only General notes project there.
File sizes are logical main SQLite file lengths measured just after the rebuild.
RSS is null when the required procfs reading is unavailable.
Each disposable resident uses the same finite note rates, sized for seeding,
space creation, and cold, warm-up, and warm updates. Writes remain metered.
The benchmark runs with embeddings off and makes no release threshold decision.
"""

import argparse
from contextlib import chdir, contextmanager
import json
import math
import os
from pathlib import Path
import signal
import socket
from statistics import median
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
from unittest.mock import patch
from uuid import uuid4

from memory_v1_live import (
    ApplicationError, Fixture, PREFIX, ProtocolError, Session, WORKSPACE,
    receipt, require, space_receipt,
)


LAYOUTS = {"general_only": ("general", 1), "one_durable": ("durable", 1), "ten_work": ("work", 10)}
OPERATIONS = ("note_get", "note_update_batch", "search", "brief")
NEEDED = {PREFIX + name for name in (*OPERATIONS, "note_add_batch", "space_create")}
QUERY = "specimen"
LIMIT, BUDGET, MAX_SELECTION = 5, 16384, 8
IDLE_SECONDS = 0.1
BENCH_ERRORS = (ApplicationError, KeyError, OSError, ProtocolError, subprocess.SubprocessError)


def rate_limits(notes, warm_probes, cold_probes):
    """Cover every metered write in the largest layout, at least at product defaults."""
    space_creates = max(count for kind, count in LAYOUTS.values() if kind != "general")
    # Each note add, space create, and measured or warm-up update uses one mutation unit.
    return {
        "adds_per_hour": max(20, notes),
        "mutations_per_hour": max(60, notes + space_creates + cold_probes + 1 + warm_probes),
        "adds_per_day": max(300, notes),
    }


def notes_config(limits):
    """Render the supported rate settings for a fresh fixture service config."""
    return "\n[notes]\n" + "".join(f"{name} = {value}\n" for name, value in limits.items())


@contextmanager
def stage(name):
    """Attach the fixture phase to bounded setup and MCP failures."""
    try:
        yield
    except BENCH_ERRORS as error:
        raise ProtocolError(f"{name}: {error}") from error


def describe(values):
    """Keep ordered raw samples and summarize with median and nearest-rank p95."""
    ordered = sorted(values)
    return {"samples": values, "p50": median(values), "p95": ordered[math.ceil(0.95 * len(values)) - 1]}


def selection(spaces, index):
    """Rotate a legal selection through the full space layout."""
    return [spaces[(index + offset) % len(spaces)] for offset in range(min(MAX_SELECTION, len(spaces)))]


def note_body(index, revision):
    """Generate fixed-width content with a stable common lexical token."""
    filler = " ".join(["Reviewed offline sample."] * 12)
    return f"Synthetic {QUERY} {index:04d} revision {revision:04d}. {filler}"


def common(store):
    """Constrain every tool request to this synthetic workspace generation."""
    return {"workspace": WORKSPACE, "store_id": store}


def seed(session, kind, count, note_count):
    """Build a balanced layout using the same ordered corpus in each store."""
    args = common(session.store)
    spaces = [session.space]
    if kind != "general":
        require(session.can_manage_spaces, "Synthetic resident lacks space management")
        spaces = []
        for index in range(count):
            expected = {"client_key": f"bench-{index}", "kind": kind, "name": f"Specimens {index}"}
            with stage(f"space_create {index + 1}/{count}"):
                result = session.call("space_create", dict(args, **expected, idempotency_key=str(uuid4())))
                space = space_receipt(result, expected=dict(expected, state="open"))
            spaces.append(space["space_id"])
    require(len(set(spaces)) == count, "Synthetic spaces were not distinct")
    notes = []
    for index in range(note_count):
        space = spaces[index % count]
        item = {"key": "bench", "on_duplicate": "create", "note": {
            "category": "fact", "title": f"Synthetic {QUERY} {index:04d}", "body": note_body(index, 1),
        }}
        with stage(f"note_add_batch {index + 1}/{note_count}"):
            reply = session.call("note_add_batch", dict(args, space_id=space,
                                                        idempotency_key=str(uuid4()), items=[item]))
            note = receipt(reply, item, space)
            require(note["revision"] == 1 and not reply["replayed"], "Synthetic add did not create a fresh note")
        notes.append(note)
    require(len({note["note_id"] for note in notes}) == note_count, "Synthetic corpus has duplicate IDs")
    return spaces, notes


def probe(session, spaces, notes, operation, index):
    """Measure one call, then verify its result and record payload size."""
    index %= len(notes)
    note = notes[index]
    space = note["space_id"]
    args = common(session.store)
    if operation == "note_get":
        args.update(space_id=space, note_id=note["note_id"])
    elif operation == "note_update_batch":
        item = {"key": "bench", "note_id": note["note_id"], "expect_revision": note["revision"],
                "body": note_body(index, note["revision"] + 1)}
        args.update(space_id=space, idempotency_key=str(uuid4()), items=[item])
    else:
        args.update(spaces=selection(spaces, index), limit_per_space=LIMIT)
        args.update({"query": QUERY, "mode": "lexical"} if operation == "search" else {"budget_bytes": BUDGET})
    started = time.perf_counter_ns()
    reply = session.call(operation, args)
    latency_ms = (time.perf_counter_ns() - started) / 1e6
    data = reply["data"]
    item_count = 1
    if operation == "note_get":
        require(all(data[key] == note[key] for key in ("space_id", "note_id", "revision"))
                and data["body"] == note_body(index, note["revision"]), "Point read returned a different note")
    elif operation == "note_update_batch":
        updated = receipt(reply, item, space)
        require(updated["revision"] == note["revision"] + 1 and not reply["replayed"],
                "Update did not advance the revision")
        notes[index] = updated
    else:
        sections = data["sections"]
        require([section["space_id"] for section in sections] == args["spaces"]
                and all(0 < len(section["items"]) <= LIMIT
                        and all(item["space_id"] == section["space_id"] for item in section["items"])
                        for section in sections), f"{operation} returned invalid scoped sections")
        if operation == "search":
            require(all(section["mode"] == "lexical" and section["lag"] == "current" for section in sections),
                    "Search did not return current lexical results")
        item_count = sum(len(section["items"]) for section in sections)
    size = len(json.dumps(reply, ensure_ascii=False, separators=(",", ":")).encode())
    return latency_ms, size, item_count


def resident_pid(endpoint):
    """Identify the resident through the kernel peer credentials on the private socket."""
    credentials = struct.Struct("iII")
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(1)
        connection.connect(str(endpoint))
        peer = connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, credentials.size)
    pid, uid, _ = credentials.unpack(peer)
    require(pid > 0 and uid == os.getuid(), "Unexpected private resident peer")
    return pid


def resident_rss(pid):
    """Read resident-only current and high-water KiB where procfs reports them."""
    rss = {"VmRSS": None, "VmHWM": None}
    try:
        status = Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return rss
    for line in status.splitlines():
        key, _, value = line.partition(":")
        if key in rss and value.endswith(" kB"):
            rss[key] = int(value.split()[0])
    return rss


def rebuild(fixture, binary):
    """Measure a synchronous lexical rebuild while the fixture resident is stopped."""
    state = fixture.project / ".agent-memory"
    started = time.perf_counter_ns()
    subprocess.run([str(binary), "--service-config", str(fixture.config), "--root", str(fixture.project),
                    "--workspace", WORKSPACE, "--index-dir", str(state), "build", "--bm25"],
                   cwd=fixture.base, stdin=subprocess.DEVNULL, check=True, timeout=60)
    elapsed_ms = (time.perf_counter_ns() - started) / 1e6
    return {"rebuild_ms": elapsed_ms, "legacy_index_bytes": (state / "index.sqlite").stat().st_size,
            "notes_store_bytes": (state / "notes.sqlite").stat().st_size}


def summarize(samples):
    """Group each operation's measurements by unit."""
    metrics = ("latency_ms", "structured_response_bytes", "returned_items")
    return {
        operation: {metric: describe(list(values)) for metric, values in zip(metrics, zip(*series))}
        for operation, series in samples.items()
    }


def measure(fixture, options, kind, count):
    """Seed, rebuild, and measure one independently configured resident layout."""
    binary = options.memory
    with stage("initial registration and seed"), fixture.resident(binary), fixture.mcp(binary) as wire:
        session = Session(wire, WORKSPACE, needed=NEEDED)
        store = session.store
        spaces, notes = seed(session, kind, count, options.notes)
        seed_peak = resident_rss(resident_pid(fixture.socket))["VmHWM"]
    with stage("post-seed lexical rebuild"):
        index = rebuild(fixture, binary)
    peaks = [seed_peak]
    cold = {operation: [] for operation in OPERATIONS}
    for index_in_walk in range(options.cold_probes):
        for operation in OPERATIONS:
            label = f"cold {operation} {index_in_walk + 1}/{options.cold_probes}"
            with stage(label), fixture.resident(binary, register=False), fixture.mcp(binary) as wire:
                session = Session(wire, WORKSPACE, needed=NEEDED)
                require(session.store == store, "Fixture store generation changed after restart")
                cold[operation].append(probe(session, spaces, notes, operation, index_in_walk))
                peaks.append(resident_rss(resident_pid(fixture.socket))["VmHWM"])
    warm = {operation: [] for operation in OPERATIONS}
    with stage("warm resident"), fixture.resident(binary, register=False), fixture.mcp(binary) as wire:
        session = Session(wire, WORKSPACE, needed=NEEDED)
        require(session.store == store, "Fixture store generation changed after restart")
        for operation in OPERATIONS:
            with stage(f"warm-up {operation}"):
                probe(session, spaces, notes, operation, options.cold_probes)
        for sample in range(options.probes):
            index_in_walk = options.cold_probes + 1 + sample
            for operation in OPERATIONS:
                with stage(f"{operation} {sample + 1}/{options.probes}"):
                    warm[operation].append(probe(session, spaces, notes, operation, index_in_walk))
        time.sleep(IDLE_SECONDS)
        idle = resident_rss(resident_pid(fixture.socket))
        peaks.append(idle["VmHWM"])
    return {
        "notes": len(notes), "notes_per_space": [sum(note["space_id"] == space for note in notes)
                                                 for space in spaces],
        "search_brief_spaces_per_request": min(len(spaces), MAX_SELECTION),
        "index": index,
        "rss_kib": {"resident_idle": idle["VmRSS"], "resident_peak": max(peaks) if None not in peaks else None},
        "cold": summarize(cold), "warm": summarize(warm),
    }


@contextmanager
def reports_only():
    """Route subprocess diagnostics to stderr and let SIGTERM unwind fixture contexts."""
    def terminate(signum, _frame):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise SystemExit(128 + signum)

    original = signal.signal(signal.SIGTERM, terminate)
    saved = os.dup(1)
    try:
        os.dup2(2, 1)
        yield
    finally:
        os.dup2(saved, 1)
        os.close(saved)
        signal.signal(signal.SIGTERM, original)


def run(options):
    """Use only the candidate and explicitly disposable environment and workspaces."""
    require(sys.platform == "linux" and os.geteuid() != 0, "Use an ordinary Linux user")
    require(options.memory.is_absolute(), "--memory must be an absolute path")
    options.memory = options.memory.resolve(strict=True)
    require(options.memory.is_file() and os.access(options.memory, os.X_OK), "Candidate is not executable")
    tmp = Path(os.environ["TMPDIR"]).resolve(strict=True)
    require(tmp.is_dir() and tmp.stat().st_uid == os.getuid() and tmp.stat().st_mode & 0o077 == 0,
            "TMPDIR must be a short directory private to the current user")
    limits = rate_limits(options.notes, options.probes, options.cold_probes)
    layouts = {}
    with reports_only(), tempfile.TemporaryDirectory(prefix="mb-", dir=tmp) as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir(mode=0o700)
        env = {
            "PATH": os.defpath, "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_STATE_HOME": str(home / "state"), "XDG_CACHE_HOME": str(home / "cache"),
            "XDG_DATA_HOME": str(home / "data"), "XDG_RUNTIME_DIR": str(home),
            "TMPDIR": directory, "TMP": directory, "TEMP": directory,
            "AGENT_MEMORY_HERMETIC": "1", "CARGO_BUILD_JOBS": "2",
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_ALLOW_PROTOCOL": "file", "GIT_TERMINAL_PROMPT": "0",
        }
        with patch.dict(os.environ, env, clear=True), chdir(root):
            for number, (name, (kind, count)) in enumerate(LAYOUTS.items()):
                with stage(name):
                    fixture = Fixture(root / str(number))
                    with fixture.config.open("a", encoding="utf-8") as config:
                        config.write(notes_config(limits))
                    layouts[name] = measure(fixture, options, kind, count)
    return {
        "candidate": str(options.memory),
        "workload": {"notes": options.notes, "warm_probes_per_operation": options.probes,
                     "cold_probes_per_operation": options.cold_probes, "search_query": QUERY,
                     "limit_per_space": LIMIT, "brief_budget_bytes": BUDGET, "idle_seconds": IDLE_SECONDS,
                     "fixture_note_rates": limits},
        "embeddings": {"enabled": False, "comparison_unavailable": "No supported offline synthetic provider"},
        "layouts": layouts,
    }


def self_test():
    """Check workload arithmetic, quotas, diagnostics, and summaries without spawning services."""
    values = describe(list(range(20, 0, -1)))
    require(values["p50"] == 10.5 and values["p95"] == 19 and values["samples"][0] == 20,
            "Incorrect latency distribution")
    single = summarize({"get": [(2.5, 160, 1)]})["get"]
    require(single["latency_ms"]["p95"] == 2.5 and single["structured_response_bytes"]["p50"] == 160
            and single["returned_items"]["samples"] == [1], "Incorrect single-probe summary")
    spaces = list(range(10))
    require(selection(spaces, 8) == [8, 9, 0, 1, 2, 3, 4, 5] and selection(["general"], 9) == ["general"],
            "Incorrect space selection")
    require(note_body(9, 1) != note_body(9, 2) and len(note_body(9, 1)) == len(note_body(10, 2))
            and QUERY in note_body(10, 2), "Synthetic note workload is unstable")
    for (notes, warm, cold), rates in (
        ((10, 1, 1), (20, 60, 300)),
        ((100, 20, 1), (100, 132, 300)),
        ((100, 30, 3), (100, 144, 300)),
        ((1000, 100, 5), (1000, 1116, 1000)),
    ):
        limits = rate_limits(notes, warm, cold)
        document = tomllib.loads("[service]\nbm25 = true\n" + notes_config(limits))
        require(document == {"service": {"bm25": True}, "notes": {
            "adds_per_hour": rates[0], "mutations_per_hour": rates[1], "adds_per_day": rates[2],
        }}, "Incorrect synthetic quota budget")
    class RefusedSession:
        store, space = "synthetic-store", "synthetic-general"

        def call(self, _operation, _arguments):
            raise ApplicationError({"code": "quota_exceeded"})

    try:
        with stage("general_only"), stage("initial registration and seed"):
            seed(RefusedSession(), "general", 1, 100)
    except ProtocolError as error:
        require(str(error) == "general_only: initial registration and seed: note_add_batch 1/100: quota_exceeded",
                "Failure omitted its benchmark stage")
    else:
        raise ProtocolError("Benchmark stage suppressed a quota refusal")
    return {"offline_self_test": "passed"}


def main():
    """Keep candidate execution opt-in and emit a single JSON summary on success."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument("--memory", type=Path, help="reviewed candidate binary (absolute path)")
    modes.add_argument("--self-test", action="store_true", help="check the workload helpers offline")
    parser.add_argument("--notes", type=int, default=100, help="notes per layout, 10–1000 (default 100)")
    parser.add_argument("--probes", type=int, default=20, help="warm samples per operation, 1–100 (default 20)")
    parser.add_argument("--cold-probes", type=int, default=1,
                        help="restart samples per operation, 1–5 (default 1)")
    options = parser.parse_args()
    if not (10 <= options.notes <= 1000 and 1 <= options.probes <= 100 and 1 <= options.cold_probes <= 5):
        parser.error("Use --notes 10–1000, --probes 1–100 and --cold-probes 1–5")
    try:
        result = self_test() if options.self_test else run(options)
    except BENCH_ERRORS as error:
        parser.exit(1, f"Memory v1 benchmark failed: {error}\n")
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
