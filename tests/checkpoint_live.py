#!/usr/bin/env python3
r"""Drive an isolated Memory checkpoint handoff through its real stdio MCP server.

The fixture directory must have a private Memory service config at memory.toml and
its Unix socket at socket/m. Serve one workspace named checkpoint-live backed by
the fixture's real Agent Run state. Supply the two exact Run execution IDs.

Initialize the workspace as the Memory owner with
    AGENT_MEMORY_HERMETIC=1 agent-memory --service-config "$FIX/memory.toml" \
        --root "$FIX/project" --workspace checkpoint-live init --local --embeddings off

Set [run] enabled, home and binary in project/.agent-memory/config.toml. Use
only the isolated Run home and launch both workers with workdirs in project/.
If Run materializes workdirs elsewhere, configure those exact isolated paths
under [run].workdirs. Do not copy the installed Run database or claim a launch.
In memory.toml, set [service] workspaces, state_dir and socket to the absolute
fixture paths and fetch_seconds to 0. Set socket_uid to the service UID, set
socket_gid to the shared group, socket_mode to 0o660 and allowed_uids to the
worker and orchestrator UIDs. Set checkpoint_owner_uid to the orchestrator UID,
distinct from both workers and the service. Keep the fixture owner-controlled, allow worker traversal
to the socket, and allow workers to read memory.toml. Give Memory read access
to the authoritative Run state, including SQLite sidecars as required.
Start the candidate resident with
    AGENT_MEMORY_HERMETIC=1 agent-memory --service-config "$FIX/memory.toml" serve

Legacy mode (the default) runs these phases in order:

    seed       checkpoint owner, with both workers live
    a-write    worker A, then notify the owner and stay live
    b-denied   worker B, then notify the owner and stay live
    handoff    checkpoint owner, with both workers still live
    a-denied   worker A, then finish the Run successfully
    b-write    worker B, after Run marks A succeeded, then finish successfully
    verify     checkpoint owner

V1 mode uses separate, immutable task assignments. Invoke each phase as
    python3 -B tests/checkpoint_live.py --memory "$MEMORY" --fixture "$FIX" \
        --v1 --task-prefix "$PREFIX" PHASE "$WORKER_A" "$WORKER_B"
Use the same fresh prefix for every phase:

    seed       checkpoint owner, with both workers live
    a-write    worker A, then stay live
    b-write    worker B, then stay live
    a-resume   worker A, read-only after discovery
    b-resume   worker B, read-only after discovery
    verify     checkpoint owner, after both Runs finish successfully

For v1, launch both workers with the exact same workdir, $FIX/project, and
invoke their phases from that directory. Each invocation starts a new MCP
child. The write phases save only test checkpoint data. The resume phases
compare persisted content and revisions without running saved actions.

Run worker phases inside the corresponding real worker's process tree. Never
proxy the socket. For legacy mode, run b-owner-denied after b-denied under the
worker UID. Use separate private client configs for each UID. The driver's MCP
child must share the recorded worker PID namespace. If only a native MCP child
can share that namespace, run the legacy phases manually through that child.
The Memory resident needs its existing host /proc access to each worker's
process chain, including ns/pid. The launch and MCP child must share the recorded
PID namespace. If the fixture cannot satisfy those checks, leave the live test
unverified.
The driver starts only the MCP child and uses no installed service defaults.
"""

import argparse
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
from uuid import uuid4


WORKSPACE = "checkpoint-live"
TASK = "checkpoint-live-handoff"
INITIAL = "Owner assigned worker A"
A_SAVED = "Worker A captured the result"
B_SAVED = "Worker B verified the handoff"
DENIED = "Agent Memory resident denied access."
V1_GET = "memory_v1_checkpoint_get"
V1_SAVE = "memory_v1_checkpoint_save"
V1_PHASES = ("seed", "a-write", "b-write", "a-resume", "b-resume", "verify")
LEGACY_PHASES = (
    "seed", "a-write", "b-denied", "b-owner-denied", "handoff", "a-denied", "b-write", "verify",
)


def expect(condition, message):
    if not condition:
        raise RuntimeError(message)


class Checkpoint:
    def __init__(self, process):
        self.process = process
        self.request_id = 0
        self.rpc(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "checkpoint-live-test", "version": "1"},
            },
        )
        self.rpc("notifications/initialized", {}, notify=True)

    def rpc(self, method, params, *, notify=False):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.request_id += 1
            request["id"] = self.request_id
        print(json.dumps(request), file=self.process.stdin, flush=True)
        if notify:
            return
        line = self.process.stdout.readline()
        expect(line, "Memory MCP server closed its output")
        reply = json.loads(line)
        expect(reply.get("id") == self.request_id, f"Unexpected MCP reply: {reply}")
        expect("result" in reply, f"MCP request failed: {reply}")
        return reply["result"]

    def call(self, operation, arguments, execution, error):
        arguments = dict(arguments, workspace=WORKSPACE, task=TASK)
        if execution is not None:
            arguments["execution"] = execution
        reply = self.rpc(
            "tools/call",
            {"name": f"memory_checkpoint_{operation}", "arguments": arguments},
        )
        data = reply.get("structuredContent", {})
        if error is None:
            expect(not reply.get("isError") and "saved" in data, f"Tool failed: {reply}")
            return data
        text = reply["content"][0]["text"]
        matches = error in text if error == DENIED else data.get("error") == error
        expect(reply.get("isError") and matches, f"Expected {error}: {reply}")

    def get(self, execution=None, *, error=None):
        return self.call("get", {}, execution, error)

    def save(self, revision, draft, execution=None, *, error=None):
        args = {"expect_revision": revision, "checkpoint": draft}
        return self.call("save", args, execution, error)

    def v1_call(self, method, args, *, error=None):
        """Check a structured v1 result or the precise expected refusal."""
        reply = self.rpc("tools/call", {"name": method, "arguments": args})
        data = reply.get("structuredContent")
        expect(isinstance(data, dict), f"{method}: missing structured result")
        if error is not None:
            detail = data.get("error")
            expect(reply.get("isError") is True and data.get("ok") is False
                   and isinstance(detail, dict) and detail.get("code") == error
                   and type(detail.get("retryable")) is bool
                   and isinstance(detail.get("details"), dict)
                   and "data" not in data and "replayed" not in data,
                   f"{method}: expected {error}, received {data}")
            if error == "forbidden":
                expect(detail["details"] == {}, "Checkpoint refusal disclosed protected details")
        else:
            expect(reply.get("isError", False) is False and data.get("ok") is True
                   and isinstance(data.get("data"), dict), f"{method} failed: {data}")
        return data


def saved(data, revision, assignee, stage):
    record = data["saved"]
    draft = record["checkpoint"]
    expect(
        (record["revision"], draft["assignee"], draft["stage"])
        == (revision, assignee, stage),
        f"Unexpected revision, assignment or stage: {record}",
    )
    return draft


def run_statuses(data, worker_a, worker_b):
    observed = {run["id"]: run["status"] for run in data["current"]["runs"]}
    return observed[worker_a], observed[worker_b]


def phase(client, name, worker_a, worker_b):
    if name == "seed":
        client.get("self", error=DENIED)
        draft = {
            "assignee": worker_a,
            "goal": "Verify a checkpoint handoff between two Agent Run workers",
            "stage": INITIAL,
            "runs": [{"id": worker_a}, {"id": worker_b}],
            "remaining_checks": ["Confirm worker A completed before worker B restores"],
        }
        data = client.save(0, draft)
        saved(data, 1, worker_a, INITIAL)
        expect(
            run_statuses(data, worker_a, worker_b) == ("active", "active"),
            "Both exact Run launches must be live before the test",
        )
    elif name == "a-write":
        draft = saved(client.get("self"), 1, worker_a, INITIAL)
        client.get(worker_b, error=DENIED)
        client.save(1, dict(draft, assignee=worker_b), "self", error=DENIED)
        update = dict(draft, stage=A_SAVED)
        saved(client.save(1, update, "self"), 2, worker_a, A_SAVED)
        client.save(1, update, "self", error="checkpoint_revision_conflict")
    elif name == "b-denied":
        client.get("self", error="checkpoint_unavailable")
        client.get(worker_a, error=DENIED)
        draft = {"assignee": worker_b, "goal": "Probe assignment", "stage": "Denied"}
        client.save(2, draft, "self", error=DENIED)
    elif name == "b-owner-denied":
        client.get(error=DENIED)
    elif name == "handoff":
        draft = saved(client.get(), 2, worker_a, A_SAVED)
        data = client.save(2, dict(draft, assignee=worker_b))
        saved(data, 3, worker_b, A_SAVED)
        expect(
            run_statuses(data, worker_a, worker_b) == ("active", "active"),
            "Both workers must still be live at reassignment",
        )
    elif name == "a-denied":
        client.get("self", error="checkpoint_unavailable")
        draft = {"assignee": worker_a, "goal": "Probe revocation", "stage": "Denied"}
        client.save(3, draft, "self", error=DENIED)
    elif name == "b-write":
        data = client.get("self")
        draft = saved(data, 3, worker_b, A_SAVED)
        expect(
            run_statuses(data, worker_a, worker_b) == ("completed", "active"),
            "The second worker must see A's current terminal state and its own live state",
        )
        data = client.save(3, dict(draft, stage=B_SAVED, remaining_checks=[]), "self")
        saved(data, 4, worker_b, B_SAVED)
    elif name == "verify":
        saved(client.get(), 4, worker_b, B_SAVED)


def v1_phase(client, name, prefix, worker_a, worker_b):
    """Qualify two immutable assignments using only the authenticated v1 profile."""
    catalog = {tool["name"] for tool in client.rpc("tools/list", {})["tools"]}
    expect({V1_GET, V1_SAVE, "memory_v1_capabilities"} <= catalog
           and all(tool.startswith("memory_v1_") for tool in catalog),
           "Checkpoint v1 catalog unavailable")
    owner = name in ("seed", "verify")
    notes = client.v1_call("memory_v1_capabilities", {
        "workspace": WORKSPACE, "scope": "notes",
    })["data"]
    store = notes.get("store_id")
    expect(notes.get("api_version") == 1 and isinstance(store, str) and store
           and not {V1_GET, V1_SAVE}.intersection(notes["methods"]),
           "Missing notes generation or invalid notes scope")
    checkpoints = client.v1_call("memory_v1_capabilities", {
        "workspace": WORKSPACE, "store_id": store, "scope": "checkpoints",
    })["data"]
    generation = checkpoints.get("checkpoint_store_id")
    expect(checkpoints.get("api_version") == 1 and checkpoints.get("scope") == "checkpoints"
           and checkpoints.get("store_id") == store
           and checkpoints.get("can_manage_checkpoints") is owner
           and isinstance(generation, str) and re.fullmatch(r"cp_[0-9a-f]{32}", generation)
           and set(checkpoints["methods"]) == {V1_GET, V1_SAVE},
           "Unexpected checkpoint discovery or caller role")

    tasks = (f"{prefix}-a", f"{prefix}-b")
    workers = (worker_a, worker_b)
    initial_stage = "Owner assigned the test checkpoint"
    phases = ("Worker A saved test checkpoint", "Worker B saved test checkpoint")

    def call(method, task, execution=None, *, error=None, **extra):
        """Bind one task request to the two discovered store generations."""
        args = dict(extra, workspace=WORKSPACE, store_id=store,
                    checkpoint_store_id=generation, task=task)
        if execution is not None:
            args["execution"] = execution
        return client.v1_call(method, args, error=error)

    def read(index, revision, stage, execution=None):
        """Verify assignment, revision and fresh Run observations."""
        data = call(V1_GET, tasks[index], execution)["data"]
        draft = data["saved"]
        expect(data["task"] == tasks[index] and data["revision"] == revision
               and draft["assignee"] == workers[index] and draft["stage"] == stage,
               f"Unexpected checkpoint head for {tasks[index]}")
        status = "completed" if name == "verify" else "active"
        expect(run_statuses(data, worker_a, worker_b) == (status, status),
               f"Both fixture Runs must be {status} during {name}")
        return draft

    def save(task, revision, draft, execution=None, *, key=None, replayed=False, error=None):
        """Save or replay one intent and require the expected minimal acknowledgement."""
        result = call(V1_SAVE, task, execution, expect_revision=revision, draft=draft,
                      idempotency_key=key or str(uuid4()), error=error)
        if error is None:
            expect(result["data"] == {"task": task, "revision": revision + 1}
                   and result.get("replayed") is replayed, f"Unexpected receipt for {task}")

    if name == "seed":
        for task in tasks:
            call(V1_GET, task, error="not_found")
        for index, (task, worker) in enumerate(zip(tasks, workers)):
            draft = {
                "assignee": worker, "goal": "Verify live checkpoint task ownership",
                "stage": initial_stage, "runs": [{"id": run} for run in workers],
                "remaining_checks": ["Confirm the saved test checkpoint can be read"],
            }
            save(task, 0, draft)
            read(index, 1, initial_stage)
            save(task, 1, dict(draft, assignee=workers[1 - index]), error="forbidden")
        return
    if name == "verify":
        for index, stage in enumerate(phases):
            read(index, 2, stage)
        return

    index = 0 if name.startswith("a-") else 1
    task, worker, stage = tasks[index], workers[index], phases[index]
    sibling_task, sibling = tasks[1 - index], workers[1 - index]
    if name.endswith("-resume"):
        first = read(index, 2, stage, "self")
        expect(read(index, 2, stage, worker) == first, "Resume changed the saved checkpoint")
        return

    own = read(index, 1, initial_stage, "self")
    expect(read(index, 1, initial_stage, worker) == own,
           "Exact execution read returned a different head")
    call(V1_GET, task, error="forbidden")
    call(V1_GET, sibling_task, "self", error="forbidden")
    call(V1_GET, sibling_task, sibling, error="forbidden")
    save(task, 1, own, error="forbidden")
    save(sibling_task, 1, dict(own, assignee=sibling), "self", error="forbidden")
    save(task, 1, dict(own, assignee=sibling), "self", error="forbidden")
    save(f"{prefix}-unassigned", 0, own, "self", error="forbidden")
    updated = dict(own, stage=stage)
    key = str(uuid4())
    save(task, 1, updated, "self", key=key)
    save(task, 1, updated, "self", key=key, replayed=True)
    save(task, 1, dict(updated, stage="Changed replay payload"), "self",
         key=key, error="idempotency_mismatch")
    save(task, 1, updated, worker, error="revision_conflict")
    read(index, 2, stage, worker)


def timeout(_signum, _frame):
    raise TimeoutError("Timed out waiting for the Memory MCP server")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--memory", type=Path, required=True, help="path to the candidate binary")
    parser.add_argument("--fixture", type=Path, required=True, help="isolated fixture directory")
    parser.add_argument("--v1", action="store_true", help="use the checkpoint v1 API")
    parser.add_argument("--task-prefix", help="fresh task-key prefix, required with --v1")
    parser.add_argument("phase", choices=tuple(dict.fromkeys(LEGACY_PHASES + V1_PHASES)))
    parser.add_argument("worker_a")
    parser.add_argument("worker_b")
    args = parser.parse_args()
    if args.v1:
        if args.phase not in V1_PHASES:
            parser.error("phase is unavailable with --v1")
        if not args.task_prefix or not re.fullmatch(r"[A-Za-z0-9_-]{1,68}", args.task_prefix):
            parser.error("--v1 requires a fresh ASCII --task-prefix of 1–68 letters, digits, _ or -")
        if not all(re.fullmatch(r"ag-[0-9]{8}-[0-9]{6}-[a-f0-9]{10}", run)
                   for run in (args.worker_a, args.worker_b)):
            parser.error("--v1 requires two exact Agent Run execution IDs")
    elif args.phase not in LEGACY_PHASES or args.task_prefix is not None:
        parser.error("use --v1 for v1-only phases and task prefixes")
    expect(
        args.worker_a != args.worker_b
        and all(run.startswith("ag-") for run in (args.worker_a, args.worker_b)),
        "Specify two distinct exact Agent Run execution IDs",
    )
    fixture = args.fixture.resolve(strict=True)
    config = fixture / "memory.toml"
    socket = fixture / "socket" / "m"
    expect(
        config.is_file() and config.resolve().is_relative_to(fixture),
        "The fixture must contain its Memory service config",
    )
    expect(
        stat.S_ISSOCK(socket.stat().st_mode) and socket.resolve().is_relative_to(fixture),
        "The fixture must contain its resident socket",
    )
    command = [
        str(args.memory.resolve(strict=True)), "--service-config", str(config),
        "mcp", "--socket", str(socket), "--structured",
    ]
    if args.v1:
        command.append("--api-v1")
        if args.phase.startswith(("a-", "b-")):
            project = (fixture / "project").resolve(strict=True)
            expect(project.is_relative_to(fixture) and Path.cwd().resolve() == project,
                   "Run both v1 worker phases from the same fixture project directory")
    env = dict(os.environ, AGENT_MEMORY_HERMETIC="1")
    env.pop("AGENT_MEMORY_CONFIG", None)
    signal.signal(signal.SIGALRM, timeout)
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env,
    ) as process:
        signal.alarm(30)
        try:
            client = Checkpoint(process)
            if args.v1:
                v1_phase(client, args.phase, args.task_prefix, args.worker_a, args.worker_b)
            else:
                phase(client, args.phase, args.worker_a, args.worker_b)
        finally:
            signal.alarm(0)
            process.kill()
    print(f"{args.phase}: checkpoint MCP checks passed")


if __name__ == "__main__":
    main()
