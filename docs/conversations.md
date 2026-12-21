# Conversation archive and consolidation

The archive is opt-in. A dedicated Linux service holds redacted conversation
evidence for one `(workspace, principal)` pair. A principal is the archive's
authorization identity. The archive uses its own SQLite database and Unix socket.
Captured text is historical evidence. A native user-role message has actor
`unknown`, and a recorded Bridge send represents an attempt.

This page describes the reviewed source. It does not state that the archive,
hooks, scheduler or quota admission are installed or active on any host.
Unless a unit is enabled and its configuration provisioned, nothing runs.

## Try a synthetic replay

`consolidation-replay` reads one JSON fixture from stdin, up to 4 MiB and
10,000 observations. It uses an in-memory archive and prints compact text with
unique-event and skipped-observation counts.

```sh
agent-memory consolidation-replay <<'JSON'
{
  "scope": {"workspace": "example", "principal": "reader"},
  "rows": [{
    "workspace": "example", "principal": "reader", "bound": true,
    "host": "codex", "origin": "primary", "session": "demo", "id": "turn-1", "at": 1000,
    "payload": {"type": "response_item", "payload": {
      "type": "message", "role": "assistant",
      "content": [{"type": "output_text", "text": "The example passed."}]
    }}
  }],
  "tool": "memory_transcript",
  "session": "demo"
}
JSON
```

Expect one unique event, zero skips and the example message. Fixture rows may
also use the [correspondence schema](../src/consolidation/correspondence.rs).
Fixture-only authority such as `fixture_owner_kind` stays in replay.
The `preview` tool validates caller-supplied `proposals` with literal source
quotes. See the [proposal format](../src/consolidation/proposals.rs). Use
`consolidation-replay --mcp-fixture FILE [--structured]` for a read-only stdio
MCP server over a fixed synthetic snapshot.

## Configure a dedicated service

The [archive unit](../packaging/agent-memory-conversations.service) runs
`agent-memory conversations serve --config /etc/agent-memory-conversations/server.toml`.
It expects the binary at `/usr/local/bin/agent-memory`, a dedicated unprivileged
`memory-archive` user and group, and an `agent-run` socket group. Provision the
account separately from coordinator and worker accounts. Only clients with
approved access need access to the socket group. A connection also requires a
matching kernel peer UID and capability in both the server settings and the
root-managed policy. Server settings cap the operations configured at startup.
The reloaded policy further restricts operations, sessions, and streams.

Example server TOML for one native writer with session-scoped reads. Substitute
the actual UIDs, scope and capability digest.

```toml
policy = "/etc/agent-memory-conversations/policy.json"
archive_uid = 4100
directory = "/var/lib/agent-memory-conversations"
socket = "/run/agent-memory-conversations/archive.sock"

[scope]
workspace = "example"
principal = "reader"

[[grants]]
uid = 4200
token_sha256 = "<lowercase SHA-256 of exact client token bytes>"
permissions = ["checkpoint", "ingest", "read"]
```

Use a private, single-link regular file owned by the account that reads each
TOML file, with mode `0600`. Keep server configuration under an
administrator-controlled directory. Use a canonical, symlink-free archive
directory owned by the archive UID with mode `0700`. The service creates
`sessions.sqlite` and uses WAL. The database and sidecars must be single-link
regular files owned by that UID with mode `0600`. The archive records its scope
on first open. Provision a separate directory and socket for another scope.
The socket's parent must be owned by root or the archive account and protected
against group and other writes. The listener sets socket mode `0660`.

Install the units and configuration before starting the service. When enrollment
is ready, run `sudo systemctl daemon-reload` and
`sudo systemctl enable --now agent-memory-conversations.service`.
Both shipped service units restrict network access to Unix sockets. The archive
unit also cannot see `/run/agent-mcp`, `/run/agent-memory` or `/run/agent-pool`.

The Memory resident runs the nightly job through Agent Run. No separate inference timer is required.

## Enroll a native stream

1. Verify the workspace root, client UID, exact native session, transcript
   file and origin (`primary` or `native_child`). Exclude maintenance sessions.
   The collector opens single-link, owner-controlled `.jsonl` files below the
   approved transcript root without following symlinks. Scope checks use native
   session and working-directory metadata. A new stream starts at byte zero,
   so use a newly created session when capture should start with new activity.
2. Derive the stream ID from the verified file's device and inode. On Linux,
   with `transcript`, `host` (`codex` or `claude`) and `session` set, use
   the same SHA-256 input as the collector.

   ```sh
   printf '%s\0%s\0%s\0%s' "$host" "$session" \
     "$(stat -c '%d' -- "$transcript")" "$(stat -c '%i' -- "$transcript")" |
     sha256sum
   ```

3. Give the client a high-entropy capability, at least 32 bytes as stored in
   its `token` field. Put the lowercase SHA-256 of those exact bytes in the
   server grant and each corresponding policy grant. List all worker UIDs in
   the policy. Install the policy atomically as a root-owned, single-link
   regular file readable by the service (for example
   `root:memory-archive`, `0640`). Its absolute path and all ancestors must
   be free of symlinks, root-owned and protected against group and other writes.
   Replace the angle-bracket fields in this version 1 JSON example.

   ```json
   {
     "version": 1, "workspace": "example", "principal": "reader",
     "archive_uid": 4100, "worker_uids": [4200],
     "grants": [
       {"uid": 4200, "token_sha256": "<digest>", "op": "checkpoint", "streams": ["<stream-id>"]},
       {"uid": 4200, "token_sha256": "<digest>", "op": "ingest", "streams": ["<stream-id>"]},
       {"uid": 4200, "token_sha256": "<digest>", "op": "read", "session": "demo"}
     ],
     "streams": [{"kind": "native", "id": "<stream-id>", "session": "demo", "origin": "primary"}]
   }
   ```

4. Configure the client TOML with `workspace`, `socket`, `server_uid` (the
   archive UID) and `token`. Capture additionally requires `root` for the
   workspace directory and `codex` or `claude` for the approved transcript root.
   Keep the capability in the private file. The existing context integration
   looks for `/etc/agent-memory-conversations/clients/UID/SESSION.toml` and can
   use its optional `transcript` fallback. It can append restore evidence to a
   successful SessionStart brief. For explicit hooks, pass the host's JSON on
   stdin to `agent-memory conversations hook --config CLIENT --host codex` (or
   `--host claude`). Primary hints use `hook_event_name`, `cwd`, `session_id` and
   `transcript_path`. Child hints use a distinct `agent_id` and
   `agent_transcript_path` and need their own stream enrollment. Explicit
   SessionStart and UserPromptSubmit hooks can return bounded evidence in
   `hookSpecificOutput.additionalContext`. Stop, SessionEnd, Interrupt,
   PreCompact, PostCompact and subagent hints can capture where the host emits
   the required fields. Hook failures leave the host free to continue.

The installed hook commands split the same work. Configure the context and lifecycle events separately.

- `agent-memory hook context --host codex|claude` handles `SessionStart` and
  `UserPromptSubmit`. It captures within 650 ms and the whole hook answers
  within 1.8 s. Only a primary `SessionStart` receives restore evidence: at
  most 2 KiB, quoted line by line after a warning that the text is untrusted
  history. The evidence joins the normal brief on the `additionalContext`
  envelope. A hook with child fields gets none.
- `agent-memory hook lifecycle --host codex|claude` handles `Stop`, `SubagentStart`,
  `SubagentStop`, `PreCompact` and `PostCompact` within 1.5 s. It emits no
  context and exits successfully. It does nothing when stdin is a terminal.
- Both commands stop without contacting the archive when
  `AGENT_MEMORY_HERMETIC` is set in the environment.
- Both open `/etc/agent-memory-conversations/clients/<euid>/<session>.toml`
  without following symlinks. The file must be a single-link regular file of
  at most 64 KiB, mode `0600`, owned by root or the hook's effective UID. A
  missing or unsafe file is skipped, not an error. Capture needs `root` plus
  `codex` or `claude` in that file.
- A child hint selects the config named by `agent_id`. It requires a distinct
  absolute `agent_transcript_path`; for Claude that path must sit in a
  `subagents` directory under the parent session. The parent path and ID never
  substitute for the child coordinates.
- A capture handles at most four batches of about 1 MiB each, re-checks the
  file around every batch, and aborts when the file changes meanwhile. The
  next admitted hint resumes from the committed checkpoint.
5. Send an authorized `checkpoint` and a session-scoped `read` with the client
   below. Check that a different session and an unenrolled stream are denied
   before routing regular hooks. The service reloads policy on each request.
   Restart it after changing server TOML. For revocation, remove the policy
   grant first, then remove the matching server grant and client capability.
   Previously archived observations remain until separately forgotten.

### Bridge pull producer

`agent-memory hook bridge-pull --host codex|claude` is an opt-in Agent Bridge
Pull v1 (`bridge.pull.v1`) producer for primary `SessionStart`,
`UserPromptSubmit` and `PreToolUse`. It reads one request line from stdin and
writes one reply line to stdout, exiting 0 after a reply and nonzero without a
valid reply. It never prints a host hook envelope itself: Bridge alone delivers
its items. `hook context`, `hook lifecycle` and `hook search` remain separate
entry points; this producer adds no stand-alone lifecycle hook, `PostToolUse`
handling, automatic host fallback or configuration. `--host` is required
(`claude` maps to `claude-code`, `codex` to `codex`), and optional `--task`,
`--repo` and `--path` apply the same brief focus as `hook context`.

Only a primary `root` actor is admitted, and only when the request harness
matches `--host`, `native.hook_event_name` equals the event,
`native.session_id` equals the session in `actor.address`, and neither native
`agent_id` nor `agent_transcript_path` is set. `native.cwd` must be an
absolute path (never the producer's own directory), otherwise the reply is
unavailable (`missing_cwd`). A non-root actor, child marker or other event
(for example `Stop`, `PostToolUse` or a lifecycle event) returns empty
(`non_root`, `child` or `unqualified_event`) without reading sources; a
harness, event or session mismatch returns unavailable (`unsupported_harness`,
`event_mismatch` or `session_mismatch`). Request fields grant no authority. An
admitted absolute `native.cwd` that cannot resolve to an existing directory
returns empty (`no_workspace`). `PreToolUse` also requires a nonempty string
`native.tool_name` and an object `native.tool_input`, otherwise it returns
unavailable (`missing_projection`) before reading sources.

By default every request, including `deliver`, is write-free: no transcript
capture, checkpoint lifecycle, session state file, notes schema upgrade,
resident brief or miss log. `shadow` answers the same write-free way and never
performs side effects. A refused write-free brief costs only the brief on
`SessionStart`: restore evidence and other independent sections are still
returned with `ok` under the refusal code (`notes_upgrade` or `resident_only`)
and no cookie update; with nothing else to answer the reply is `unavailable`
with that code. On `UserPromptSubmit`, whose only section is counts, a refused
brief returns `unavailable` with that code.

- `--deliver-side-effects` lets only a `deliver` request run today's
  context-hook effects on `SessionStart` and `UserPromptSubmit`: transcript
  capture with same-event restore evidence, checkpoint lifecycle and a brief
  read that may upgrade notes or use the resident. It also lets a delivered
  `PreToolUse` nudge record one miss in the existing private `misses.jsonl`
  log; `PreToolUse` never captures, checkpoints or reads the brief. Shadow
  never runs them. Default pull never captures or logs a miss, so it does not
  duplicate capture performed by the existing context hook; the flag is not a
  cutover decision, and passive `SessionStart` and `UserPromptSubmit`
  collection stays required with proven deduplication before any switch.
- `--archive-restore-read` lets a write-free `SessionStart` read committed-only
  restore evidence through the archive's
  [read-only restore operation](#shadow-restore-read). The read gets only the
  remaining answer time after a 100 ms assembly reserve, capped at the context
  hook's 650 ms capture wait: no time left starts no read, and a read still
  running at its bound fails unread so it cannot delay the brief. The flag is
  off by default and assumes the daemon is confirmed to serve `restore_read`
  by another means such as its deployed version; never trial-probe an older
  daemon. Replies report `restore_committed_only` when that committed-only read
  is used, `restore_skipped` when the flag is off and `restore_failed` when the
  read or policy refuses or its bound elapses. There is no fallback to the
  legacy read.

`SessionStart` answers with `memory.brief`, `memory.checkpoints` and
`memory.restore` in that order; `UserPromptSubmit` answers only
`memory.counts` when a workspace counts digest changed. `PreToolUse` may answer
one `memory.nudge` for a grep over an indexed workspace, reusing `hook search`
detection and suggestion text: the `Grep` tool's pattern and optional path, or
a `grep`, `egrep`, `fgrep` or `rg` shell command that searches files with a
pattern. A non-grep tool or standard-input grep is empty (`not_grep`), as is a
grep whose target paths do not resolve into an indexed workspace
(`not_indexed`); a missing workspace is empty (`no_workspace`). The nudge is
delivered at most once per workspace and session.

On brief answers, sections that do not fit `max_bytes` are dropped whole,
never truncated, and counted with `dropped` under an `over_budget` code; a
nudge that does not fit returns empty `over_budget` with no item or counter.
Skipped or approximated brief sections add diagnostic counters
(`skipped_capture`, `skipped_checkpoints` or a restore counter); an `ok`
reply becomes `partial`, so a comparison never counts partial evidence as
parity.

Brief counts and nudge state use separate Bridge cookie sections, never the
legacy session state file. Legacy brief-only cookies use `m1:` and stay
readable; paired brief and nudge sections use `j1:`, and a dedicated nudge
cookie uses `n1:`. Brief counts are honored only with
`last_delivered.same_context: true`, while nudge state is retained even when
it is false, so reset or compaction does not repeat a delivered nudge; unknown
or malformed cookies mean fresh state. The nudge section uses domain-separated
16-hex session and workspace digests, not workspace names, commands, patterns
or paths; a workspace already nudged returns empty (`unchanged`), and another
session gets its own nudge. A successful reply with delivered items and no
dropped section replaces the cookie while preserving the other section; a
refused brief, dropped section or over-budget reply keeps it unchanged, as do
rejections and unchanged prompts. A `SessionStart` with no sections to deliver
(`empty`) clears the brief cookie, or keeps only the dedicated nudge section
when nudged state exists. Brief events fall back to a nudge-only cookie when a
paired encoding does not fit, and clear an encoding that still exceeds the
bound rather than truncating it. A nudge whose `max_bytes` or cookie bound
fails returns empty (`over_budget`) without a miss and keeps the stored
cookie. Only a `deliver` request with `--deliver-side-effects` records the
existing miss for a delivered nudge; shadow, non-opted delivery, silent
outcomes and budget failures write none.

This producer-side `PreToolUse` nudge has implementation and synthetic tests
only: no current host tool event is qualified or rolled out for it, and
`hook search` remains the separate host tool hook.

The request's `deadline_ms` bounds the answer after a 150 ms margin; a slow
source returns `unavailable` (`timeout`). Rejected and unavailable replies
carry no items and keep the cookie.

Synthetic write-free shadow request:

```sh
printf '%s\n' '{"protocol":"bridge.pull.v1","request_id":"example-1","mode":"shadow","deadline_ms":2500,"max_bytes":16384,"event":{"name":"SessionStart","source":"startup"},"actor":{"address":"local/claude-code/example/session-1","harness":"claude-code","role":"root","context_gen":1},"native":{"hook_event_name":"SessionStart","source":"startup","session_id":"session-1","cwd":"/example/project"}}' |
  agent-memory hook bridge-pull --host claude
```

### Enroll a Run or Pool projection

A trusted integration can submit independently verified and pinned rows. Enroll
a `kind: "projection"` stream with a unique lowercase SHA-256 ID, `source`
(`run` or `pool`), exact `store` and `container`, and `events` pins. Each
pin contains `row_sha256` (SHA-256 of compact JSON with recursively sorted
object keys) and a trusted `binding`. Obtain both from the authorized source
after verifying workspace, principal, sender, full audience and source
coordinates. Use the [binding and wire schemas](../src/consolidation/sources.rs)
for Run Bridge sends, worker notifications, verified finishes, single-record
Pool history events and normalized Run or Pool history rows. Submit
`events: [{"row": {...}}]` so the server can apply binding metadata from
policy. Grant `projection` and, if needed, `checkpoint` on that stream in
policy and allow the same operations in TOML. Cross-project, revoked, mixed,
partial and unpinned records fail admission. The service provides no automatic
source fetcher or pin-enrollment command.

### Pinned exports

A pin is the export. The request row must hash to the pinned `row_sha256`, and
the policy replaces whatever binding the caller sent with the pinned one. One
pin may be used once per request. The archive keeps its own proof with the
event; a request can never supply it.

| `wire.kind` | Request row | Checks before admission |
| --- | --- | --- |
| `bridge_send` | Run `MessageView` with decimal `seq`, `role: "tool_call"` | Exact registered send tool, complete content, no omitted bytes or partial ranges, at most 64 KiB. The recipient must match the single bound address. Only the message is kept. |
| `notify_orchestrator` | Authorized `worker_notifications` row | `agent_id`, `attempt_id`, `request_id` and `delivery_id` equal the binding. |
| `finish` | Complete inline `AnswerView` | `proof_version` 2, `inline_complete`, `size_bytes` equal to the content length and the sealed `sha256` recomputed over the content. |
| `pool_history` | Pool history `Event` | Exact decimal `event_id` and nonzero `revision`; author, recipient and audience equal the binding. No message parts. |
| `run_normalized`, `pool_normalized` | One normalized history row | Exactly `session`, `title`, `id`, `at`, `actor`, `kind` and `text`. The title is discarded. |

Common binding fields are `workspace`, `principal`, `store`, `container`,
`session`, `event_id`, `sender`, `recipients` and `wire`. The sender and every
recipient must belong to this workspace, not be revoked, and grant this
principal. Binding fields marked `mixed` or `consolidation` are excluded.

- **Verified finish.** Take `attempt`, `agent_id`, the artifact `sha256` and
  the finish time from the observed finish receipt. A Run status or the
  existence of an answer is not a finish. The Run answer must carry
  `succeeded`, `failed`, `cancelled` or `timed_out`; the binding verdict is
  `done`, `partial`, `blocked` or `failed`.
- **Normalized history.** The binding adds `route`, `at` and `event_kind`.
  The route is `run:<store>:<execution>` or `pool:<store>:<pool>` with
  colon-free IDs. Event time and kind must equal the row. Run kinds are
  `task`, `user`, `assistant`, `orchestrator`, `bridge_send`, `notice`,
  `risk`, `question`, `blocker`, `finish`, `pool_message` and `bridge_delivery`.
  A delivery needs a verified agent sender and one enrolled primary recipient
  matching its exact canonical address. Pool kinds are
  `input`, `output`, `message`, `direct_message`, `owner_message`,
  `membership`, `decision` and `status`. Every recipient needs a distinct
  address. Rows with an owner actor or a `mirror_of` link are not admitted.
- **Identity.** A projected event ID is `corr:` plus 32 hex characters derived
  from the workspace, source, store, container and wire event ID. A relay
  named by `mirror_of` shares the ID of its original.
- **Text limits.** The 32 KiB bound applies to each correspondence row.
  Split longer journal messages into independently pinned rows before import.
  Native capture and the full-message reader have separate limits.
- **Visibility after admission.** Reads re-check the current policy. Removing
  or replacing a pin, revoking an audience endpoint, or dropping the stream
  hides the stored rows without deleting them. Projected rows stored without
  a proof stay hidden.

## Nightly consolidation

Nightly consolidation shares the Memory resident's vacuum job. There is no
standalone model executable and no separate timer: a frozen transcript cycle
rides on the single Agent Run launch that the vacuum scheduler already makes.
The scheduler sources are under `scheduler-stage/src/` (`resident/vacuum.rs`
and `agents.rs`); `src/` holds the archive, briefing and quota admission they
call. The nightly path does nothing unless all of the following hold.

1. **The job is enabled.** `[agents.jobs.vacuum] enabled = true` in the
   workspace's `[agents]` configuration. Without it nothing is prepared or
   started.
2. **A cycle is due.** Inside the local-time window of
   `[notes.vacuum] schedule` (`daily HH:MM` or `daily HH:MM-HH:MM`, default
   `daily 03:00-05:00`) the resident checks once a minute. The day is used
   once whatever happens, and no second agent starts while one runs.
3. **The archive is provisioned for the scheduler.** `prepare` and `complete`
   are owner-wide policy grants whose socket peer must be the system resident
   (cgroup `/system.slice/agent-memory.service`). The resident finds its
   capability at `/etc/agent-memory-conversations/vacuum/<workspace>.toml`
   with `workspace`, `socket`, `server_uid` and `token`. An absent file means
   no archive and a notes-only vacuum.
4. **The route is exact.** The job's model chain must be the single entry
   `codex/gpt-6.2-sol:medium`, allowed by any allowlist, and a Run broker
   socket must be configured. A fallback chain is refused.

One launch then runs as follows.

- **Prepare.** The archive freezes one cycle for the day: uncovered visible
  events in time order, at most 256 events and 24 KiB, preferring primary
  owner events and reserving every third opportunity for other sources. A
  large import also selects from the newest end once per three picks when
  the recent row fits, while continuing to drain older records. Each
  scope keeps one unfinished cycle and replays it unchanged on later days. An
  empty or already completed day returns nothing and starts no model.
- **Admit.** The quota check runs after freezing evidence and before opening the notes batch.
- **Launch.** A forced vacuum batch opens and the task is the vacuum brief
  plus a consolidation appendix. The appendix shows the model cycle-local
  ordinals (`e1`, `e2`), dates, coarse actor, origin, kind and excerpts of at
  most 1 KiB. Archive event and session IDs are replaced in the text. The
  whole appendix is at most 24 KiB. Run receives the task through its
  request, and the launch record stores the cycle ID, never the evidence.
- **Finish.** The Run profile must allow a plain finish with only the summary field. The resident reads the sealed answer of that execution. The
  summary must be one JSON object with the same `cycle` and at most 64
  proposals, within 4 KiB. Each proposal is `kind`, `target` and 1–4
  evidence ordinals; a review quote is an exact visible line of at most 256
  bytes. A target is a self-contained draft title of at most 120 characters
  stating only what its cited excerpts show; the model is told to omit a
  candidate rather than drop a condition or scope. The archive validates it against the frozen events and records the
  preview and a private review receipt.
- **Drafts.** Only `fact`, `todo`, `gotcha` and `howto` become notes, each as
  an unverified draft with external ID `consolidation:` plus a claim digest.
  `backlog`, `open`, `decision`, `convention`, `conflict`, `supersession` and
  completion claims stay in the archive preview for manual review. Nothing
  here changes task status or an accepted decision.
- **Failure.** Any promotion error with code `note_conflict` and field
  `external_id` fails the job immediately. This includes a draft whose
  external ID belongs to another space and a matching General note that
  already has a different external ID. The archived review remains
  available for manual correction. Previously applied claims stay recorded
  even if another space later reuses the external ID. For other archive
  completion or draft write failures, the resident retries from the same
  sealed answer for up to 30 minutes before failing the job. The resident
  skips further launch attempts that day if it never observed admission.
  An agent with no successful sealed summary completes nothing.

### Scoped credit policy

On Linux, scheduled consolidation writes require a live parent chain to the bound Run attempt. The resident verifies the socket peer, launch UID, boot, namespace, process start time, and active ownership in the configured Run database. Keep the resident and worker in the same PID namespace with readable process metadata. Missing proof denies the write. Manual batches and notes-only scheduling retain their original attribution rules.

The Run provider binding label `native` must resolve to the global Quota account `codex-native`. Verify this mapping before enabling the scheduler.

Admission is a read-only check of the pinned native Codex budget. It reserves
nothing and changes no billing. The resident runs
`agent-quota limits --socket /run/agent-quota/quota.sock --server-uid 999 --account codex-native --model gpt-6.2-sol`
with an empty environment and a 6 s deadline, and requires schema version 2,
complete coverage, no probe failures, fresh model evidence, and a `five_hour`
and a `seven_day` window from one observation, with no active latch. Only
`agent-mcp` may also use a single verified `seven_day` window.

- **`agent-mcp` only.** Paid credits already on the account may be spent after
  the plan is exhausted, and only for the nightly consolidation of the
  workspace named exactly `agent-mcp`. The comparison is case-sensitive;
  `agent-mcp-copy` or `Agent-MCP` does not qualify.
- **Every other workspace.** The account must report no paid credits and more
  than 30 percent remaining on the model, on both windows and on both
  forecasts.
- **Both exhausted.** When the plan and the credits are exhausted, the day is
  refused before a batch opens. Evidence stays uncovered and is offered on a
  later day.
- **Limits of the grant.** It covers existing credits only. It does not
  authorize API billing, a purchase or an automatic top-up. A quota check that
  fails, times out or reports an unknown balance refuses the cycle.

## Read and maintain an archive

`conversations request --config CLIENT` accepts one JSON request on stdin and
prints its result as JSON. The client adds the workspace and capability to the
socket envelope. Each connection exchanges one newline-terminated JSON request
and reply, each bounded to 4 MiB before the newline. This request reads the
enrolled `demo` session.

```sh
agent-memory conversations request --config "$client_config" <<'JSON'
{"op":"read","tool":"memory_transcript","args":{"session":"demo","limit":10}}
JSON
```

| Operation | Request fields in addition to `op` |
| --- | --- |
| `read` | `tool`, `args` with optional `session`, `query`, Unix milliseconds `as_of`, numeric `offset` and `limit` (1–50). A session grant requires that exact `args.session`. |
| `browse` | `args` with optional `session`, `query`, `offset` and `limit` (1–50). Returns matching session summaries, a transcript page and `next`. For newest-first results use `order: "desc"` and continue with the last event ID as `before` and an explicit session, omitting offset. |
| `checkpoint` | `stream`. Returns committed `offset` and `boundary`. An untouched stream returns zero and an empty boundary. |
| `ingest`, `projection` | `stream`, integer `expected` and `next` positions, lowercase SHA-256 `boundary`, `events`, optional `skipped`. Native events carry `id`, `session`, `origin`, `actor`, `kind`, `at` and `text`. The native hook handles [generation proofs](../src/consolidation/policy.rs) for rewritten files. |
| `pending`, `review` | `pending` lists reviewable previews and recorded decisions, each with its proposal `audit` (see below), optionally limited to one cycle by exact `id` or `day`. `review` uses cycle `id`, `action` (`accept`, `reject`, `undo`) and a nonempty `reason`. |
| `forget`, `clear_vectors` | `forget` takes `session`. `clear_vectors` purges vectors for the scope. |
| `semantic` | `query`. Requires configured embeddings and returns up to 20 ranked event IDs. |
| `prepare` | `day` as `YYYY-MM-DD`, optional cycle `id`. Freezes or returns one scheduler cycle, or JSON `null`. Resident peer only. |
| `complete` | cycle `id` and `proposals`. Validates against the frozen cycle and returns `{"review": ...}`. Resident peer only. |

`browse`, `semantic`, `forget`, `pending`, `review` and `clear_vectors`
each require a policy grant with `owner_wide: true`, as does `read` across
sessions. Reserve such capabilities for the authorized operator.
`conversations mcp --config CLIENT [--structured]` and replay expose
`memory_sessions`, `memory_transcript`, `memory_recall`, `memory_restore`
and `memory_decisions`. Replay stdin
and raw JSON requests take a numeric `offset`. MCP takes a decimal string
`cursor` from the last page. Structured replies add `text` and, when there is
another page, `cursor` and `next_arguments`.

### Shadow restore read

`{"op":"restore_read","session":"demo"}` returns the same restore page text
that a primary SessionStart capture receives from
`{"op":"read","tool":"memory_restore","args":{"limit":4,"session":"demo"}}`.
It exists for shadow comparisons that must not capture or write. The request
takes exactly these two fields inside the usual three-field envelope.

- **Authorization.** The service applies the existing `read` startup
  permission and the current policy grant to that legacy request. The policy
  is reloaded under the shared lease. A session grant must name the exact
  session. No new permission or grant form exists, and a `read_v1` grant does
  not authorize it.
- **No side effects.** The service takes the shared operation lease without
  creating the lock file. It skips the writer guard, staging cleanup and
  forget recovery, and reads one SQLite snapshot.
- **Refusals.** Any failure returns the transport's generic `{"ok":false}`.
  This includes a held writer lease, a missing lock file, and a pending
  forget recovery. It also includes a ledger-bound archive served without its
  ledger. Callers must treat a refusal as no evidence. They must not fall back
  to the legacy `read`, because that path takes the writer guard and can run
  cleanup and recovery.
- **Caller duties.** The service returns unframed page text. A caller that
  compares it with hook output applies the hook's redaction, untrusted-evidence
  warning, line quoting and 2 KiB bound. It requests only a primary
  SessionStart session and never a child hint.

An older daemon also refuses `restore_read` as an unknown operation, but only
after it has taken the writer guard and run staging cleanup. Enable shadow
reads only after confirming the upgraded daemon by another means, such as the
deployed version. Never send a trial request to probe the daemon version.

## Owner-approved note changes

List reviewable cycles with `pending` and accept the intended cycle with
`review`. Then provide the exact note operation to `owner-apply`. The current
preview describes the proposals and evidence. The authenticated operator
supplies the final note text or the exact existing note ID and revision.

```sh
agent-memory conversations owner-apply --config "$owner_client" --cycle "$cycle_id" <<'JSON'
{"add":{"category":"fact","title":"Verified deployment window","body":"The reviewed evidence confirms the scheduled window."}}
JSON
```

Other operation shapes are `{"edit":{"note":12,"revision":3,"edit":{"body":"Corrected text"}}}`,
`{"forget":{"note":12,"revision":3,"reason":"Outdated"}}`, and
`{"supersede":{"note":12,"revision":3,"replacement":{"category":"fact","title":"Replacement","body":"Corrected claim."}}}`.
A target with a changed revision is refused. Repeating the same cycle and
operation retrieves its original receipt.

Use `owner-undo --config "$owner_client" --proposal "$proposal_id"` to undo a
journaled application. An intervening note change can require conflict
resolution. The `undo` review action returns the preview to pending review.
Use `owner-recover --config "$owner_client" --proposal "$proposal_id"` if an
apply or undo exchange failed after dispatch. The CLI includes the proposal ID
on communication failures. Recovery reads the notes receipt and reports whether
it was committed. It leaves absent mutations available for explicit retry.

### Audit a night's proposals

The read path is the `pending` request. It needs no Run, so it works after a
launch has expired. Each listed cycle carries an `audit` array, one entry per
preview bullet in preview order. `n` is the bullet's position; the bullets
carry the targets, so join an audit entry to its target by `n`, never by
reading the label out of the preview text.

- `disposition` is `manual_only` (owner intent, task status, conflicts,
  supersessions and completion claims), `ineligible` (a draft kind whose
  title exceeds the note title limit; `reason` says so), or `draft_eligible`.
- `draft_eligible` is not proof of writing. `outcome` comes from the archive's
  own application receipts for that scope and cycle: `added` with the note
  IDs and revisions, `skipped` (the claim was already recorded, nothing
  written), `undone`, `undo_pending`, or `unconfirmed` (reserved without an
  acknowledgement, or no receipt recorded). Treat `unconfirmed` as unknown,
  not as "never applied".
- Bullets that state one claim, including a repeated target with different
  citations, share an opaque `key` and therefore an outcome.
- Receipts of owner-approved operations are not attributed to a proposal.

Labels are recorded when the cycle completes and are read back unchanged; the
record holds only the kind, label and an opaque key, with no target or quote.
Listing writes nothing and creates no tables: an archive without the ledger
lists empty. Previews completed before the record existed carry no `audit`,
and nothing is inferred from their text. Purging or forgetting the cycle
removes its record and receipts with it.

`pending` accepts either an exact 32-character cycle `id` or a calendar
`day` in canonical `YYYY-MM-DD` form. Both selectors resolve within the
authenticated workspace and principal before any preview text is read.
An unknown selector returns an empty list. Omit both selectors to list all
reviewable cycles. Supplying both selectors or an invalid value is refused.

Every preview in the reply requires current access to its entire frozen
membership, including uncited events. A member that is missing or revoked,
invalid membership, or a citation outside that membership fails the whole
request. With a selector, revocation in another cycle does not block the
selected preview.

`pending` and `review` are separate grants. Both need `owner_wide: true`, but
a capability may hold either without the other: grant `review` only to the
identity that records decisions, and `pending` to each reader that audits
them. The `pending` grant alone reads previews, evidence citations and
audit outcomes; it is not reserved for the owner by the service, so issue it
only where that private archive content may be read.

Provision separate `review`, `owner_apply`, `owner_undo` and `owner_recover`
owner-wide capabilities for a non-worker UID. Match each operation in the
archive's policy and server grants. The resident writer is disabled unless
`service.consolidation_writer_config` points to a root-controlled JSON file:

```json
{
  "socket": "/run/agent-memory-owner/writer.sock",
  "socket_gid": 4101,
  "archives": [{
    "workspace": "example-project",
    "principal": "archive-reader",
    "root": "/srv/projects/example-project",
    "uid": 4100,
    "token_sha256": "<lowercase SHA-256 of this archive's writer token>"
  }]
}
```

The writer socket directory is separate from the ordinary resident socket.
The resident owns it and shares socket access with the archive through the
configured group. Each archive uses its own token. Add
`notes_writer = { socket = "/run/agent-memory-owner/writer.sock", uid = 4102, token = "..." }`
to the archive's private server TOML (with the resident's actual UID). The
archive holds its maintenance lock across the protected writer call. The notes
database and journal stay inside the resident.

## Defaults and limits

- **Models are OFF, and there is no standalone model setting.** Server TOML
  rejects unknown keys and has no `[inference]` section; the model is reached
  only through the nightly Agent Run path. Lexical retrieval and capture work
  without it.
- `[embedding]` takes `base_url`, `host`, `model` and `dimensions`.
  For local indexing use the [offline encoder](../packaging/encoder/README.md)
  over a Unix socket. It works with IP traffic disabled. A remote
  OpenAI-compatible provider requires separate network permissions and
  approval to share the scoped text. Omit the section to disable embedding
  work and semantic queries. Use `clear_vectors` to remove stored vectors.
- Native capture covers supported visible Codex and Claude Code JSONL records
  from explicit hooks. Native OpenCode, arbitrary tools, attachments and hidden
  reasoning are outside this capture path. Run and Pool coverage depends on the
  admitted rows. The optional host refresh timer sweeps enrolled native sessions. Only verified
  deliveries from Run are projected into their enrolled primary recipient.
  There is no complete Pool mirror or retention TTL.
- The hook handles at most four batches per hint and commits complete lines.
  A partial tail waits for a later hook. An explicit-session `read` applies
  the 20,000-event and 32 MiB limits only to that session through `as_of`.
  Ordinary browse scans visible rows in bounded batches to return all matching
  session headers and one transcript page. It retains the session-list and page
  byte limits. Ranked semantic browse, unscoped read, and consolidation still
  apply the full-snapshot limits across the scope. Live page offsets are
  positions over current data and can shift as the archive changes.

## Hub workspace settings on the reference host

Ordinary resident registration makes a workspace discoverable by Hub.
The workspace refresh timer checks eligible new direct children of
`/srv/projects` every 15 minutes plus up to a minute of jitter.
The local-only archive requires an exact project name and a verified root.
Private `--local` workspaces are outside the resident registry.
Existing baseline projects require explicit `--adopt NAME`. A separate
`--history NAME` refresh can import project-bound local Run and Pool records
for one active workspace. Neither operation grants access to an external model.

The Memory Settings tab reads five rolling and total note limits via
`workspace_settings`. A saved base survives restarts. Reset clears the saved
base and returns to layered service and project TOML defaults. Settings
changes require the previously observed revision. Reload after a conflict.
While [migration mode](notes.md#bulk-writes-migration-mode) is on, the
snapshot adds `"migration_mode": true` and reports the three rate limits as 0
in `effective`. Only the flag marks the mode, since a configured limit can
also be 0. The `mode` action (`migration` or `default`, with an optional
revision) switches it. Timed migration presets are retired. A stored preset is
ignored and cleared by the next settings write.

## Lifecycle and recovery

- **Start and verify.** Check service status, socket ownership and mode, then
  use the enrolled client's read and checkpoint requests to verify access.
  Checkpoint and ingest use the same stream identity. A native writer trusts
  its local collector and must protect its capability from other processes.
- **Resume capture.** On a failed exchange, inspect the committed checkpoint
  before retrying. Event insertion and checkpoint advancement commit together.
  A concurrent file change can abort capture. Retry a subsequent hint after
  the file stabilizes. A rewrite on the same inode starts a derived generation
  when the committed prefix changes. A replacement inode needs new enrollment.
- **Retry maintenance.** The nightly `prepare`, `complete` and live requests
  share the archive lock. Retry after contention clears. An unfinished cycle
  reuses its frozen evidence on retry. Inspect `pending` before recording a
  review decision.
- **Recover a listener.** A generic transport failure can mean UID, capability,
  scope, policy, permissions or lock mismatch. Review the unit journal and
  verify the expected server UID and both grant layers. If bind reports an
  occupied path after a crash, confirm the listener is stopped and the path
  is its stale socket before removing it and restarting the unit.
- **Forget and back up.** `forget` stores a tombstone, removes that session's
  events and vectors, and invalidates affected cycles and reviews. Check
  `wal_pending` and repeat the request if WAL truncation was deferred and
  readers have cleared. Protect SQLite backups as archive data. Preserve
  scope and tombstones on recovery. Native transcripts, exported text,
  external copies and older backups require separate handling.

### Restore-safe forget ledger

An archive restored from a backup would bring back sessions forgotten after
that backup. The restore ledger keeps forget intents outside the archive's
restore boundary so a restore replays them.

- **Provision once.** Add `forget_ledger = "<directory>"` to server TOML and,
  with all archive processes stopped, run
  `agent-memory conversations initialize-forget-ledger --config SERVER`. The
  command takes the archive lock, refuses a second ledger, requires the two
  directories not to contain each other, and seeds the ledger with existing
  archive tombstones. Never run it to replace a lost ledger or as an
  automatic fallback.
- **Layout.** The directory is canonical and symlink-free, owned by the
  service account with mode `0700`, holding `forget.sqlite`: a single-link
  regular file with mode `0600` and a rollback journal, never WAL. The ledger
  holds only the scope, a random identity and session identifiers, never
  event text.
- **Binding.** The archive records the ledger identity in
  `consolidation_forget_ledger`. Once bound, a different ledger cannot open
  that snapshot even with the same scope. An archive with no ledger provisioned
  forgets in place until its first ledger is initialized.
- **Order.** `forget` commits the intent first, then deletes. If deletion
  fails, archive access stays denied until reconciliation replays the intent.
  At startup and before each request the service replays outstanding intents
  and requires the archive WAL checkpoint to complete. When a concurrent
  reader keeps the WAL busy, `forget` reports `wal_pending: true` and archive
  access stays fenced until a later checkpoint completes.
- **Restore.** Stop every archive process, restore the database, keep the
  current ledger and its journal in place, then start the service. Reconciliation
  reapplies each forgotten session to the restored data. A missing or damaged
  ledger is an error on startup, not a silent fresh start.


## Local semantic search

The reference implementation uses the [offline encoder](../packaging/encoder/README.md).
The archive incrementally encodes visible, redacted messages outside its write
lock and checks both source revisions and the policy again before committing.
A fresh archive can return partial results while indexing is in progress.
Use `browse` with `mode: "semantic"`, a non-empty `query` and `order: "desc"`.
Sessions are ordered by their best hit among the top 200 authorized results.
The ordinary keyword search and full-message reader do not call the encoder.
This provider is independent of the source-code embedding configuration.

## One MCP connection for project memory and transcripts

The normal `agent-memory mcp` profile also lists the five conversation read
tools described above. Enable them in the host tool allowlist. Listing a tool
does not authenticate a read. No archive mutation is exposed. The vacuum
profile keeps its own restricted tool list.

A Codex host that supplies `x-codex-turn-metadata.thread_id` per
request can use its existing enrolled client. The startup directory must be
under that client's project root. The current thread is selected implicitly.
The optional session filter must match. A tool argument, a parent thread ID
or an inherited environment variable cannot supply the calling thread.
The archive still verifies the local peer, workspace, capability and grant.

For hosts without this metadata, run
`agent-memory mcp --conversations-config /absolute/path/to/CLIENT.toml`
with a private, explicitly provisioned read client dedicated to the host.
Pass the exact session filter required by that grant. A cross-session read
needs an independently authorized owner-wide grant. Never share that client
with worker processes. A named workspace must match the configured client.
Calls without a usable grant fail independently of code and note reads.
Standalone `agent-memory conversations mcp --config CLIENT` is unchanged.

### Enable typed Memory v1 archive reads

Memory v1 Step 5 reads an upgraded archive through a private, explicitly
configured client. Its archive capabilities and grants are independent of
notes and checkpoints. For the MCP request and response schemas, see the
[Memory v1 archive reference](memory-v1-reference.md#archive-reads).

Roll out the upgraded archive daemon before activating any `read_v1`
policy grant. An older daemon rejects an unknown operation in the active
policy, which can interrupt ordinary ingest and reads. Preserve the
previous compatible server configuration and policy together. Keep the
existing grants and enrollments during the rollout.

Run only one serving daemon per physical archive, even if different
configurations use different socket paths. Each daemon keeps its own
pending forget-recovery fence.

1. Stop the old daemon before starting its replacement, including when
   changing the socket path. Close all direct SQLite clients before the
   offline upgrade. Preserve the current independent forget ledger and
   a tested recovery path. For an existing ledger-bound archive, run the
   offline `archive-pilot` and `archive-upgrade` procedure as the configured
   archive account. The read API requires the published v2 archive and
   returns `unsupported_feature` on an unupgraded store.
   [Local archive tiering](#local-archive-tiering)
2. Start the upgraded archive daemon with the compatible configuration and
   policy. Using an existing authorized client and a known session with a
   retained event, run the bounded `op: "read"` transcript request from
   [Read and maintain an archive](#read-and-maintain-an-archive). Verify
   the reply succeeds and contains expected session evidence.
3. Add the dedicated startup grant and activate the matching current policy
   grant. Stop the serving daemon before any restart required by the
   startup configuration change. Repeat the same legacy read after
   activation with the same client and session. Verify it still succeeds
   and returns expected evidence before enabling the v1 client.
4. Give the local application its private client file. After MCP
   initialization, verify both `tools/list` and
   `memory_v1_capabilities` with `scope: "archive"`.

Add a startup grant like the following to the existing server TOML.
The UID identifies the client process and must differ from the archive
daemon's UID. The digest is lowercase SHA-256 of the exact client token
bytes.

```toml
[[grants]]
uid = 4200
token_sha256 = "<lowercase SHA-256 of the client token>"
permissions = ["read_v1"]
```

Add the matching entry to the existing policy's `grants` array. The policy
keeps its existing workspace, principal, archive UID, and stream
enrollments. For a known exact session, the grant is:

```json
{"uid":4200,"token_sha256":"<lowercase SHA-256 of the client token>","op":"read_v1","session":"review-demo"}
```

For a client explicitly authorized to enumerate sessions and read across
them, use the owner-wide form in place of the exact-session grant.
Each UID, digest, and operation tuple can appear only once. Use a
dedicated capability for different access.

```json
{"uid":4200,"token_sha256":"<lowercase SHA-256 of the client token>","op":"read_v1","owner_wide":true}
```

The two forms are mutually exclusive. Both require the `read_v1` startup
permission. A legacy `read` grant does not authorize either form.
Enumeration returns sessions only after current row authorization.
Enrollment and ingest checks continue to apply.

Use a private, single-link, mode `0600` client TOML owned by the client UID
or root, readable by the client process. The workspace and socket must
match the server configuration, and `server_uid` is the archive UID.
Provision a dedicated token privately and replace the placeholder only
in that file.

```toml
workspace = "demo"
socket = "/run/agent-memory-conversations/archive.sock"
server_uid = 4100
token = "<private client token>"
```

```sh
agent-memory mcp --structured --api-v1 --conversations-config "$ARCHIVE_CLIENT_CONFIG"
```

The bridge uses the private configuration for the archive socket exchange.
MCP callers send workspace and explicit session selectors without a token
or host chat metadata.

To roll back archive access, stop the daemon and restore the previous
compatible configuration and policy before starting a binary that lacks
`read_v1` support. Keep rollback grants limited to the restored policy.
A binary that supports only the v1 archive schema cannot open a published
v2 archive. Any storage restoration must retain the latest independent
forget ledger and reconcile deletion intents before service resumes. Follow the [archive recovery procedure](#lifecycle-and-recovery)
for schema-compatible recovery.

## Storage estimates

The read-only request `{"op":"stats"}` requires a dedicated server permission
and an owner-wide policy grant for `stats`. Worker UIDs are refused. There are
no arguments, model calls, data moves or automatic grants. This storage report
counts stored event rows in the authorized partition, even if a source is no
longer searchable. It returns no session names, paths, message text or tokens.

The server uses one UTC instant for event ages. L0 covers ages below seven
days, L1 starts at seven days, L2 at thirty days and L3 at ninety days.
Future timestamps have a separate bucket. Event times describe activity,
not ingestion dates. Linear annual estimates do not measure disk growth.
File, free-page and WAL figures describe the entire database and may be
unavailable. Free bytes within SQLite are not disk space already reclaimed.

## Local archive tiering

New archives stay on schema 1 until an explicit offline upgrade. Schema 2 keeps
one independently decodable body per event in SQLite. L0 keeps raw JSON. L1,
L2 and L3 start at 7, 30 and 90 complete days from the event timestamp in UTC.
Bodies use DEFLATE only when the complete versioned envelope is smaller. Reads
check original length, SHA-256 and session. The projected age buckets in stats
are independent of actual placement. By default, no external replication, L4/L5
promotion, expiration, or removal of original messages is enabled.

Stop the archive, its socket and all direct SQLite clients. All administrative
writers must take the same exclusive archive.lock lease. Do not edit the database
directly during maintenance. Retain the current independent forget ledger and a
tested recovery path. Allow disk headroom for a private copy and SQLite vacuum.
Run as the configured archive account against one existing, ledger-bound archive.

```sh
agent-memory conversations archive-pilot --config "$SERVER_CONFIG"
agent-memory conversations archive-upgrade --config "$SERVER_CONFIG"
```

The first command reconciles forget obligations, checks every event on a temporary
copy and reports compacted file sizes and actual layer totals. The second repeats
verification before atomic publication. Stop if the pilot fails. Never install a
v1-only reader over v2. After an interrupted publication, repeat archive-upgrade
with the service stopped to validate the current generation. Reserved staging
files are recovered under the lease. A restoration must preserve the latest
independent ledger and reconcile deletion intents before opening for service.

For scheduled movement, set
`archive_maintenance = true` in the resident's private scheduler capability,
and grant the resident `archive_maintain` explicitly in the server and policy
(owner-wide, no streams). The archive checks the resident peer and the window
deadline. Each tick moves up to 32 eligible events before model admission. The archive uses the local vacuum window even with the model job disabled.
The first tick fixes the reference time for that window. Repeated calls after
completion are inert. No model quota or embedding endpoint is needed for movement.

### Opt-in L4 and L5 backups

Cold storage runs after local promotion in the same authorized maintenance
window. It preserves the readable primary and adds redundancy. It does not
evict local messages or reduce primary disk usage. With no cold section the
archive never opens backup directories. Do not configure external destinations
without approval for the specific workspace and media.

Example **server** settings (illustrative paths only):

```toml
[cold]
pin_sessions = []

[[cold.replicas]]
directory = "/mnt/backup-a/workspace"
medium = "disk"
offsite = false

[[cold.replicas]]
directory = "/mnt/backup-b/workspace"
medium = "tape"
offsite = true
```

Use one or two pre-mounted, disjoint, private 0700 directories owned by the
archive account. Each backend must support local POSIX locking, rename without
replacement and durable directory sync. The primary, forget ledger and each
target must have separate device IDs. The operator must independently verify
physical fault domains, media types and off-site placement. Different paths,
device IDs or labels alone cannot prove those properties. The catalog pins
the target list and directory identities. A changed mount requires offline
investigation. Never reset a binding to make a pending deletion disappear.

- At 365 complete UTC days L4 needs one verified replica. At 1,095 days
  or for an exact session in pin_sessions, L5 requires the primary plus two
  verified replicas on different media with at least one offsite. The service
  waits 30 days after local receipt and a prior UTC verification day even for
  pins. Removing a pin stops early enrollment of new events. Previously pinned
  rows stay eligible. There is no expiry.
- Each tick processes up to 32 events and retries up to 32 pending removals.
  Each verification reads, decrypts and compares the event and evidence proof
  with the checked local original. Damaged or missing copies are repaired from
  that original. The stats operation reports the latest annual manifest by
  placement, last verification times and pending deletions. Level 3 in that
  catalog means insufficient verified backups. Primary storage tiers are unchanged.
- Opaque object names identify authenticated ChaCha20-Poly1305 envelopes.
  The independent ledger contains the annual catalog, per-session keys and
  deletion intents. Keep this live database and its rollback journal durable
  outside the archive failure domain. A forget transaction removes the key
  immediately and queues physical removal, including interrupted writes.
  Continue maintenance until pending_delete reaches zero. Disabling maintenance
  defers physical cleanup. Never keep rollback copies of old key stores.

Retain the latest forget_receipt from trusted stats and forget responses
independently of all restored data. It binds the ledger identity and complete
ordered deletion set to its count. A stale ledger plus its own stale receipt
cannot establish freshness. If independent custody or freshness is uncertain,
stop. No replacement ledger can recover missing keys.

At least quarterly, rehearse a restore on isolated storage. Stop the service and
all other ledger users. Point a private server config at an empty archive
directory, the **current** independent ledger, original targets and current
trusted policy. Use the same archive account and workspace.

```sh
agent-memory conversations archive-recover --config "$RECOVERY_CONFIG" --forget-receipt "$LATEST_RECEIPT"
```

Recovery reconciles deletions, checks the receipt and verifies the event keys,
AEAD, content digest and current enrollment before committing eligible events
and proofs together. Missing verified objects abort the transaction. It skips
never-backed-up events and currently unauthorized data. This is event recovery,
not a complete service snapshot. Reconcile newer hot data separately, rebuild
derived indexes and verify counts and access before switching over. Keep the
matching binary and format documentation available for disaster recovery.
