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

Run these phases in order, from the indicated processes:

    seed       checkpoint owner, with both workers live
    a-write    worker A, then notify the owner and stay live
    b-denied   worker B, then notify the owner and stay live
    handoff    checkpoint owner, with both workers still live
    a-denied   worker A, then finish the Run successfully
    b-write    worker B, after Run marks A succeeded, then finish successfully
    verify     checkpoint owner

Run worker phases inside the corresponding real worker's process tree. Never
proxy the socket. Run b-owner-denied after b-denied under the worker UID.
Use separate private client configs for each UID. On hosts that isolate shell PIDs,
perform worker phases through the native MCP child attached to the worker.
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
import signal
import stat
import subprocess


WORKSPACE = "checkpoint-live"
TASK = "checkpoint-live-handoff"
INITIAL = "Owner assigned worker A"
A_SAVED = "Worker A captured the result"
B_SAVED = "Worker B verified the handoff"
DENIED = "Agent Memory resident denied access."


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


def timeout(_signum, _frame):
    raise TimeoutError("Timed out waiting for the Memory MCP server")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--memory", type=Path, required=True, help="path to the candidate binary")
    parser.add_argument("--fixture", type=Path, required=True, help="isolated fixture directory")
    parser.add_argument("phase", choices=(
        "seed", "a-write", "b-denied", "b-owner-denied", "handoff", "a-denied", "b-write", "verify",
    ))
    parser.add_argument("worker_a")
    parser.add_argument("worker_b")
    args = parser.parse_args()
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
    env = dict(os.environ, AGENT_MEMORY_HERMETIC="1")
    env.pop("AGENT_MEMORY_CONFIG", None)
    signal.signal(signal.SIGALRM, timeout)
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env,
    ) as process:
        signal.alarm(30)
        try:
            phase(Checkpoint(process), args.phase, args.worker_a, args.worker_b)
        finally:
            signal.alarm(0)
            process.kill()
    print(f"{args.phase}: checkpoint MCP checks passed")


if __name__ == "__main__":
    main()
