# agent-memory

Local project memory for code, docs, commits, and verified Run and Pool records. Hybrid FTS5 and vector search connects evidence across the repositories in a project. Search locally or use the resident service through MCP.

## Add a project

Run one command in the project root. No config edits or service restart are needed.

```sh
cd /srv/projects/sampledb
agent-memory init                    # or: agent-memory init --embeddings off
```

`init` registers the project and then follows its first build until it finishes. On a terminal it redraws one progress line:

```text
[#########......] 63%  embed  2 711/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s
```

When the build ends the line is replaced by a summary (`Done: 97 324 chunks from 4 214 files in 4m12s (full build); 97 324 embedded, ~38 112 044 tokens, ~$0.76`), or by the failure and its cause, with exit status 1. Ctrl-C stops following only; the build keeps running in the resident, and the message says how to resume: `agent-memory status --follow`. `init --no-follow` returns as soon as the project is registered. Without a terminal (pipes, CI) `init` prints a plain line at each phase change and every 15 seconds, then the same summary. `agent-memory status --follow` (`-f`) does the same for a build that is already running, and prints the normal status when none is.

The percent is weighted by phase and never goes down. With embeddings: check 0-2, scan 2-10, parse (files parsed of total) 10-25, graph (files declared of total) 25-35, embed (inputs done of total) 35-90, link 90-95, publish 95-100. Lexical-only builds use check 0-3, scan 3-15, parse 15-45, graph 45-65, link 65-95, publish 95-100. A running build never shows more than 99%. The ETA appears while embedding, from the measured input rate. The summary shows embedding tokens and an approximate dollar cost when the provider prices its tokens.

`init` detects the members. The root is the only member when it is a Git repository. Otherwise each Git repository directly under the root is a member. It skips hidden directories, symlinks, linked worktrees, `worktrees/`, `tmp/` and dependency or build directories, and it prints what it found and skipped. Each member gets a snapshot base: the target of `origin/HEAD`, else `origin/main`, else `origin/master`, else the local `HEAD` of a repository without those remote refs.

When the root lies under a `register_roots` prefix of the service config, `init` asks the resident service over its socket to register the project. The service validates the request, creates `.agent-memory/` as the service user, records the registration in its own state directory, and starts the first build in the background. Agents whose working directory is inside the project get it through the MCP tools right away. `agent-memory status` and `memory_status` report the build phase, chunk and embedding counts, and the last error. The socket status page also carries one `Progress {json}` line (phase, weighted percent, files, chunks, embedding inputs, ETA, outcome counter and failure flag); fields are only ever added. The caller's `init` adds `/.agent-memory/` to the root and member repositories' Git `info/exclude` files.

The first build sends redacted code, documentation and commit text to the configured embedding provider, and `init` says so. `init --embeddings off` records `embeddings = false` in the workspace config, which keeps the project local with BM25 and graph search only. Without the flag the workspace follows the service config, and a lexical-only service (`bm25 = true`) always wins.

Run `init` again after adding repositories. It adds the new members and never removes existing ones. `agent-memory unregister` stops serving the project and keeps its index for a later `init`. `agent-memory unregister --delete-index` also deletes `.agent-memory/` once its workers stop, except the agent notes in `notes.sqlite`; add `--include-notes` to delete them too. If `.agent-memory/` already exists and belongs to another user, the service refuses to use it and asks you to remove it. It never changes the permissions of another user's files.

Outside a register root, or with `init --local`, `init` creates caller-owned local state as before. Run `agent-memory build` and then the read commands. On dobi the curated `agent-mcp` root gets the nine family repositories:

```sh
agent-memory init --root /path/to/project --local
agent-memory build --root /path/to/project
cd /path/to/project/agent-run
agent-memory search "How does Agent Run verify a final answer?"
agent-memory show 'agent-run@origin/main:README.md' --full
agent-memory graph-stats
agent-memory status
```

## CLI output

Every command prints text for people by default: aligned key/value blocks and small tables with sizes in KB/MB/GB, durations, local times, thousands separators and money as `$0.34`. `status` shows the workspace, its state (ready, building with the live progress line, or failed), the last build time and age, contents, index size, the embedding model with approximate cost, members with their bases and snapshot revisions, and the last refresh result. `build`, `graph-stats` and `eval` print summaries and tables too.

`--json` (a global flag, for example `agent-memory --json status`) prints the machine-readable JSON that 0.7.0 printed by default for `build`, `status`, `graph-stats` and `eval`. Scripts should pass it; the text may change between versions. `search --stdin` keeps printing one JSON object per line. MCP tool responses are unchanged.

`search`, `show`, `trace` and `pack` read the index in process. When `.agent-memory` belongs to another user (the memory service), they ask the running resident over its socket instead, like the MCP tools, and print its evidence pages (a continuation prints `Next cursor`; `pack --cursor` resumes it). `search --stdin`, `build`, `eval` and `graph-stats` need the index itself and report that.

`AGENT_MEMORY_HERMETIC=1` isolates a process from the installed service: it does not read `/etc/agent-memory/config.toml` and its default socket is unreachable, so only an explicit `--service-config`, `AGENT_MEMORY_CONFIG` or `--socket` can reach a resident. The test suite sets it for every command it runs; use it for demos too.

Discovery starts at the current directory or `--root` and uses the nearest ancestor with `.agent-memory/config.toml`. Use `--root` to select a workspace from a linked worktree outside that tree. `--workspace NAME` verifies the discovered name. With `init` it sets the new workspace's name. Without `--root`, `init` revisits the nearest ancestor that already has `.agent-memory/`. Each workspace owns its config, SQLite index, snapshot metadata, and graph. Graph links stay within one workspace and its database.

Local `init` creates the state directory and config with Unix modes 0700 and 0600. To try the CLI against an existing project without writing to that project or its Git metadata, supply both `--root PROJECT` and `--index-dir NEW_DIRECTORY` to `init` and subsequent commands. This puts the config and index in the specified directory while paths still resolve against the logical project root.

## Workspace sources

`init` generates the project's `.agent-memory/config.toml`. For example:

```toml
name = "agent-mcp"
commit_days = 60
excluded_run_ids = []
# excluded_runs_file = "excluded-runs.txt"
# docs_roots = ["agent-run/docs"]

[[repos]]
name = "agent-run"
path = "agent-run"
# base = "origin/master"   # or "HEAD"; omitted means origin/main
# worktrees = ["../worktrees/agent-run/storage-design"]

[files]
docs = ["**/*.md"]
# code, config, migrations, schemas, and skip can also be overridden here.

[run]
enabled = true
home = "/home/agent-mcp/.agent-run"
binary = "/home/agent-mcp/.local/bin/agent-run"
workdirs = ["../worktrees/agent-run"]

[branches]                 # active work branches; these are the defaults
# enabled = true
# roots = ["worktrees", "../worktrees"]
# max_overlays = 8
# max_files = 400
# idle_days = 14
```

Member paths and optional `docs_roots` are relative to the project root. `build` reads tracked Git objects at each member's local base. It adds an overlay for every active work branch: the files the branch changed since it forked from the base, and its reachable commits, at the branch's committed HEAD. A member's `base` is `HEAD` or a remote-tracking branch such as `origin/master`. Without the key it is `origin/main`. Docs follow the same committed snapshots. A nonempty `docs_roots` limits documentation to those directories. `embeddings = false` makes the workspace lexical-only.

Active work branches are found without configuration. These are the linked worktrees of a member (`git worktree list`) under one of `[branches].roots`, relative to the project root. The member's own checkout is never one. Worktrees listed in `worktrees = [...]` are always indexed. A discovered worktree is left out when its HEAD commit is older than `idle_days`, is merged into the base, or is an ancestor of another active branch (it was merged into an integration branch). It is also left out when its directory is gone. Worktrees at one commit share one overlay. Only committed work is indexed: uncommitted and staged edits are neither indexed nor a reason to refresh. A refresh indexes at most `max_overlays` overlays and `max_files` overlay files, most recently committed first. Configured worktrees come first. What does not fit is a build warning. `status` lists the indexed branches under `Branches`. `enabled = false` turns discovery off.

The `[files]` glob lists independently select `docs`, `code`, `config`, `migrations`, `schemas`, and `skip`. They match case-insensitive repository-relative paths. A skip match wins, followed by schemas, migrations, docs, config, and code. Defaults include JavaScript and Go, SQL migrations, and TOML, JSON, and YAML. They skip generated trees, fixtures, vendor directories, and lockfiles. Credential paths and held-out material are filtered before classification.

### Graph search and source evidence

`search` keeps hybrid seeds in their flat ranking and adds a bounded **Related** block with edge direction, confidence, and source evidence. `--graph` explicitly enables expansion and `--no-graph` returns the same seeds alone. Implementation queries favor production declarations and deduplicate paired code and doc-comment hits. Syntax spans retain their parent reference. `--facet TEXT` adds up to three facets, and `--evidence` prints the answer page that MCP search returns.

Use `show REF --query QUESTION` for line-numbered evidence windows, `show REF FIRST-LAST` for an explicit range, and `show REF --full` for full committed source or an archived report. Code refs use `repo@sha:path:FIRST-LAST`. Full file refs also accept the member's base alias, such as `repo@origin/main:path`, `repo@origin/master:path` or `repo@HEAD:path`. The `origin/main` alias opens any member's pinned base snapshot. Show includes incoming and outgoing links and unresolved observations. `graph-stats` reports node, edge and role counts and cross-repository coverage. `search --stdin` keeps a pinned snapshot and emits one timed JSON result per line.

### Durable reports

Agent Run reports are scoped to the workspace root, member checkouts, listed worktrees, and additional `run.workdirs`. The source verifies the exact finished execution and archives the complete redacted task and final answer, original answer digest, and completion time inside SQLite. A rebuild preserves reports missing from Run and marks them `retired`. Exclusion IDs remove matching reports. `agent-memory forget ID` removes the payload and its graph and search representations and records a tombstone to suppress recollection. Pool records use the same retention contract. Bridge messages are outside the source set.

Run this once to import previously indexed reports. The exclusion list also applies here.

```sh
agent-memory import-prototype /path/to/memory-text-embedding-3-small.sqlite
agent-memory show ag-YYYYMMDD-HHMMSS-ID --full
```

Prototype records have state `imported-prototype` and use the surviving redacted chunks. The old index only stores a date and chunk text, so these rows retain date precision and use a reconstruction digest. A later successful live verification supplies the exact finish time and original digest. Imported text is searchable immediately with BM25. Run `build` to embed it and link it alongside the full workspace graph. An optional private exclusion file in `.agent-memory/` accepts one ID per line and `#` comments.

## Embedding configuration

The service config defaults to `/etc/agent-memory/config.toml`. `$AGENT_MEMORY_CONFIG` selects another file and `--service-config PATH` takes precedence over that environment variable. The workspace's `[embedding]` overrides individual provider settings from the selected service file. The built-in defaults are the OpenAI API, `text-embedding-3-small`, and 1,536 dimensions.

```toml
[embedding]
base_url = "https://api.openai.com/v1"
model = "text-embedding-3-small"
dimensions = 1536
api_key_env = "OPENAI_API_KEY"
# Alternatively set api_key_file to the path of a credential outside .agent-memory/.
```

Each layer accepts one credential reference. Relative key paths resolve against the config file that declares them. A workspace credential reference replaces the service reference. A workspace that changes the provider URL must supply its own reference to use vectors. The client sends redacted inputs to the configured provider and accepts HTTPS and literal loopback HTTP. Both config layers reject inline keys.

A build records the provider URL and host, model, dimensions, and the vector for a fixed probe text. Embedding rows carry a model ID derived from that identity and probe. Search checks the identity against the index, re-embeds the probe for the process's search session, and requires cosine similarity of at least 0.999 before using vectors. Provider changes or drift disable vector search with a rebuild diagnostic. Missing credentials and provider failures fall back to FTS5 BM25. Use `build --bm25` or `search --bm25` to explicitly skip provider requests.

## Crates

- `agent-memory-core` owns the SQLite schema, data model, retrieval, evidence coordinates, and source, embedding, and language contracts.
- `agent-memory-source-git` reads Git objects and commit history. `agent-memory-source-run` collects verified Run reports. `agent-memory-source-pool` reads authorized Pool observer projections.
- `agent-memory-mcp` defines the resident socket protocol and hosts the MCP stdio tools.
- `agent-memory-embed-openai` implements the OpenAI-compatible provider.
- The `agent-memory` binary owns workspace discovery, CLI commands, and the explicit plug-in registry. Its Git, Run, Pool, and OpenAI plug-ins are default-on Cargo features.

The Rust, TypeScript (TS/TSX/JS), Python, CSS/SCSS, HTML and Go language crates own their pinned Tree-sitter grammars and embedded queries. They extract declarations and doc comments, resolve language-specific imports and calls, detect tests, and identify evidence spans. The frontend graph carries stylesheet imports, JSX and HTML selector use, DOM lookups, custom property references and literal translation entries. Other tracked languages retain line-window search. Future protocol crates (`agent-memory-proto-*`), the Pool source, and the `agent-memory-mcp` front end follow these boundaries.

## Development

Use the pinned Rust toolchain and the worktree's stable Cargo target directory. Run `cargo nextest run -p agent-memory-core --offline --locked` for core tests and `cargo xtask check` for formatting, Clippy, tests, and docs. The gate creates a private test directory under the inherited temporary directory.

## Protocols, paths, and refresh

The default-on HTTP, RPC/socket, MCP, SQL, and configuration plug-ins attach provider and consumer evidence to source. HTTP contracts preserve method, path template, operation, and section. Hub observer contracts preserve the resource, adapter, and native call evidence. Dynamic or ambiguous endpoints appear with their reason in graph-stats and source links.

Search keeps seed order stable while adding related contracts and up to two typed chain lines. A contract match is one traversal hop. If a symbol has no direct contract, search can use an explicitly labeled same-file match.

Example commands:

    agent-memory trace 'agent-hub@origin/main:server/src/observations.ts:65-66' --depth 4 --query 'Quota snapshot adapter'
    agent-memory pack 'agent-hub@origin/main:server/src/observations.ts:64-99' --query 'Quota snapshot' --budget 1600
    agent-memory show 'agent-hub@origin/main:server/src/observations.ts:64-99' --query 'Quota snapshot'

Pack also accepts an entire quoted chain line. Windows are ordered by relevance across refs, include complete indexed guards when applicable, and share a byte budget. Pass the printed --cursor with the same refs and query to continue. Give a larger budget when a complete window cannot fit.

Build checks Git revisions, Run report metadata, configuration, and the embedding fingerprint before refreshing an unchanged index. Changed snapshots retain matching chunk rows and vectors, including chunks readdressed under a new Git revision. The graph is rebuilt against the new snapshot and only new or changed embedding inputs are sent to the provider.

Search consolidates identical excerpts across indexed snapshots and labels matching worktrees. A hit in a branch overlay has the ref `repo@<12-character head>:path:lines`, a `branch` field and `(branch NAME)` on its list line, where NAME is the branch, or the directory of a detached checkout. Its score is multiplied by 0.9, so the base wins a near tie. When the base and a branch hold the same span or declaration, the base copy is kept and marked `(also changed in NAME)`. It gives each symbol one seed slot shared with its doc comments and evidence spans. Displayed refs use the member's base alias for the index's pinned base revision, or a 12-character commit prefix. Existing full refs still work.

Run build once on an older index to migrate its stored search vectors to normalized int8. The provider fingerprint probe remains f32 and is checked against a fresh f32 embedding. Migration keeps the original chunk and model identities and compacts the SQLite file when there are enough free pages to reclaim. An unmigrated read-only index continues to use its original f32 vectors.

Chain expansion follows indexed calls, references, and contracts. A file-only endpoint fallback is limited to an isolated seed with a small endpoint neighborhood, and its evidence is labeled. Endpoint keys and handler evidence rank paths against the query. A weak first contract cannot be promoted just because it crosses a repository boundary.

## Resident service and MCP

The resident serves the project roots listed in the service TOML together with
the projects registered by `init`. Each project keeps its own config, SQLite
index, and archive in its private `.agent-memory/` directory. The resident
keeps vector data warm for concurrent reads and serializes refreshes within
each workspace.

```toml
[service]
workspaces = ["/srv/projects/agent-mcp"]
register_roots = ["/srv/projects"]
refresh_seconds = 30
fetch_seconds = 300
# socket = "/run/agent-memory/memory.sock"
# state_dir = "/var/lib/agent-memory"
```

`register_roots` enables registration. It is empty by default, which disables
registration. A registered root must be an existing directory strictly inside
one of these prefixes, both canonicalized, and the request must name its
canonical path, so a symlink cannot lead outside. The caller's UID must be on
`allowed_uids` or be the service UID, and the caller must own the root or be
able to write it through its group or other permission bits. Registered and
listed roots must not contain each other. The resident persists registrations
in `registrations.json` (mode 0600) in its state directory. That is
`state_dir`, then `$STATE_DIRECTORY` from systemd, then
`$XDG_STATE_HOME/agent-memory`. It loads them at startup with the static
`workspaces`. A registration outside the current `register_roots` is kept but
not served. The socket methods `register` and `unregister` take a `root` and
are not exposed through MCP.

Each refresh reads only refs that are already fetched. `fetch_seconds` (default
300, `0` disables) makes the resident run `git fetch` for every member whose
`base` is a remote-tracking branch such as `origin/main`; a member on `HEAD` is
never fetched. A workspace can override the interval with `fetch_seconds` in its
`.agent-memory/config.toml`. A fetch updates only that member's
`refs/remotes/<remote>/<base>` ref, plus the remote's default branch when it
differs, and never touches a working tree, the index or a local branch. It runs
as the service user, so that user needs read access to the remote (for SSH, an
unencrypted key or agent in its environment; for HTTPS, a credential helper) and
write access to the repository's Git directory. Fetches never prompt: terminal
and askpass prompts are off and SSH runs with `BatchMode=yes`. Hooks and
maintenance are disabled, the repository's own `core.sshCommand` is ignored, a
fetch times out after 60 s, and only the `file`, `git`, `http`, `https` and `ssh`
protocols are allowed. At most four fetches run at once across workspaces, one
per repository, with a random delay of up to a tenth of the interval. A fetch
that moves a ref wakes an ordinary refresh. A repository the service user cannot
fetch (owned by another user, no usable key, unreachable remote) shows its error
in `status` and `memory_status` while refreshes continue from the refs it has:

```text
Fetch every 300s
  agent-run origin/main: updated 2m ago
  agent-mcp origin/main: failed 2m ago: fetch origin/main: exit status: 128: ...
```

```sh
agent-memory --service-config /path/to/service.toml serve
agent-memory --service-config /path/to/service.toml mcp
agent-memory --service-config /path/to/service.toml --workspace agent-mcp refresh
```

Configure `agent-memory mcp` as a stdio MCP server. The five read tools are
`memory_search`, `memory_show`, `memory_pack`, `memory_trace`, and
`memory_status`. Each accepts an optional `workspace`, `cwd`, or continuation
`cursor`. Workspace selection uses an explicit name first, then an unambiguous
MCP root or the caller's working directory. Supply the returned cursor with the
same arguments to continue (a reply with more pages ends in its own last line
`Next cursor: <value>`; pass the value as the
tool's `cursor`). A changed result can invalidate a cursor.
Every reply is compact templated text, errors included (`note_invalid: category: …`).
No `structuredContent` is sent: Claude Code shows it to the model instead of the text.
`agent-memory mcp --structured` adds it (the same data as before) for tools and tests
that parse it. A note write answers with one headline such as
`Added note-72 · decision · active · rev 1` and then only what the author must
act on (labels, anchors, warnings, similar notes). `memory_note_list` answers with
numbered lines like `1. note-63 task · in_progress · p1 · Title (updated 2026-12-10)`
and the continuation line. `memory_status` summarizes the state, last build,
contents, members, warnings and note counts.
Text replies stay within 8 KB.

`memory_search`, `memory_pack`, and `memory_trace` accept an optional
`scope` object, for example `{"repo":"agent-memory","path":"crates/**/*.rs"}`.
Use an exact workspace repository name, a case-sensitive path prefix or glob
relative to the repository root, or both. With both fields, the preference
applies where both match. A path prefix such as `src` also matches `src/api.rs`,
and `src/*.rs` matches only one level of files. Use `**` to match across
directories. Repository names are limited to 128 UTF-8 bytes and paths to 256.
Invalid scopes return an error. Relevant evidence and graph hops elsewhere
remain eligible. Repeat the same scope when using a continuation cursor.

`memory_show` defaults to focused evidence. Supply `query` to select relevant
lines. `full: true` shows the complete requested range as numbered lines page
by page, or searches all of it when `query` is present. An explicit reference
range always limits a full MCP show. Every mode lists at most three navigable
links, and `links: true` lists all links grouped by edge.
`memory_pack` defaults to 6 KiB, or 3 KiB for a single ref, and clamps larger
requests to the 8 KiB MCP ceiling. Explicit refs get first-page slots before
the remaining windows fill the page. `seen` takes refs with line ranges that
were already displayed and skips those lines. Coverage separates substantive
evidence (code, guards, declarations and constants) from a comment- or
import-only lexical match, and names refs already shown or lacking query
evidence. A short ref without evidence gets an exact read as the next step.
Window ranking prefers declarations, guards and constants to nearby comments.
Default packs excerpt unusually long lines. A budget above 6 KiB can continue
the full lines, and every window carries a ref for an exact read.
Copy decorated or bare refs from any tool. Pack headings include the exact
line range and work in show and trace.

MCP search answers in one page of about 3–4.5 KiB. Pass the whole question
and up to three `facets`, each a short subquery string or a
`{query, repo, symbol}` object. Facets are retrieved lexically in the same
snapshot while the question's embedding is in flight, and each reserves one
seed. Overlapping spans of one declaration and its older revisions collapse
into the current copy. The page reuses the pack window selector to show
numbered source lines for the best three distinct refs, or each facet's seed
and one more ref, within about 2.4 KiB of windows. It attaches the constants
and guard callees those lines verifiably use, and shows a typed path with its
call site only when the path connects two relevant facets. Otherwise a verified
cross-layer boundary remains as navigation. Related lines name a declaration
target. The footer lists the evidence already shown, names a facet that no
shown block covers with a targeted search, and suggests one pack of
outstanding refs with the shown spans as `seen`. When an excerpt was cut short, one line points at the nearby lines as
`memory_show <ref> full=true`. A facet `repo` that names no member repository
of the workspace gets one line `<repo> is not indexed in workspace <name>`
before the results.

The socket defaults to `$XDG_RUNTIME_DIR/agent-memory/memory.sock`. With no
runtime directory it uses the user's state directory. By default, the socket
and its directory are private. The version-one API uses a single
newline-delimited JSON request and reply per connection. For example,
`{"version":1,"selection":{"workspace":"agent-mcp"},"method":"status"}`
returns a result page or a safe error code.

For shared access on dobi, add these settings to the existing `[service]` section
and keep `workspaces` and `register_roots` set.

```toml
socket_gid = 986
socket_mode = 0o660
socket_uid = 1003
allowed_uids = [1000, 1001, 1002, 1003]
```

The system unit uses `RuntimeDirectoryMode=0750` and
`SupplementaryGroups=agent-run`. The resident sets the runtime directory
and socket group from `socket_gid`. Group membership permits a connection.
The kernel peer UID must also be on the allowlist. The service UID always has
access and retains exclusive access to refresh. Starting the semantic duplicate
check (`duplicate_check_start`) is reserved to the service UID and, optionally,
exactly one delegated UID, normally the Hub's operator:
`[service] duplicate_check_uid = 1000`. It must also be listed in `allowed_uids`;
unset (the default), no other peer may start a check. Any other allowed peer gets
`unauthorized` before the request touches any state, and still reads
`duplicate_check`. The service config must be
readable by clients. Keep the embedding key and all workspace state private.
MCP authenticates the resident using `socket_uid` when supplied or the owner
of a protected shared runtime directory. Shared callers select only listed or
registered workspaces and receive an unavailable error when the resident is down. The
service UID can fall back to in-process read-only access; every fallback reply starts with
`Read-only fallback: no agent-memory resident listens at <socket>; …`, and a note write
fails with the same reason instead of a bare refusal.

The MCP front end and the resident exchange their package versions (0.8.11 and later).
When they differ, every MCP reply, errors included, starts with one line naming the
outdated side, for example `agent-memory MCP is outdated (client 0.8.11, service 0.8.12):
restart the MCP server or the session`. A long-lived MCP process started before an
upgrade therefore says so instead of failing quietly. An MCP older than 0.8.11 cannot
compare versions; the resident adds the line to its note write replies. Within socket
protocol version 1, fields are only added where the receiver ignores unknown fields
(requests, method arguments and result pages); the response envelope never changes.

Periodic refresh reads each member's local base and its active branch HEADs (configured and discovered worktrees). It
reads already-fetched refs and relies on the operator or stack to update them. The
`refresh` command queues an immediate check, and `memory_status` reports its
latest result. A failed refresh preserves the earlier committed index. An
existing hybrid index requires the configured embedding credential to refresh.

### Research and long-running tasks

Use `agent-memory notes dependencies --help` on the owner host to link a note revision
to a specific input, register a known issue or record a review. A warning does
not edit the original result. List affected revisions with
`memory_note_list {"state":"needs_recheck"}`. Ordinary mentions are not proof
of dependency. An unregistered error cannot trigger a warning.

Record independent runs as `experiment` notes with versioned inputs, parameters,
metrics, evidence, limitations and a verdict. For example, use
`memory_note_list {"experiment":{"market_regime":"sideways","metric":{"name":"return","unit":"R","min_exclusive":0,"after_costs":true}}}`.
Active experiment queries exclude stale and flagged results. Add
`"compare_to":"note-42"` inside the filter to compare with a known run.
Comparison does not supersede either result.

In the default MCP profile, use `memory_show_batch` with ordered `refs` and
an optional byte `budget`. Continue with the same inputs and returned cursor.
For `memory_note_add_batch` and `memory_note_update_batch`, supply an
`idempotency_key` and `items` of the form `{"key":"a","note":{...}}`.
Use `dry_run:true` to validate before committing an atomic batch. Updates need
expected revisions. Retry an uncertain commit with the same key and payload.
Normal write permissions and limits apply.

Focus `memory_brief` with optional `task`, `repo` and `path` fields.
Use `memory_checkpoint_save` with a task, expected revision and checkpoint,
then `memory_checkpoint_get` to reconcile saved work against available evidence.
The service owner controls assignment. Workers need a verified execution matching
the assignment. Restoring a checkpoint does not restart any execution.

Schema 5 upgrades the notes store on first open. Preserve the private
`notes.sqlite.v4.bak` when upgrading from v4. A rollback to that snapshot
does not include subsequent writes. Preserve the newer store before recovery.

### Agent notes

Agents record durable findings with the MCP note tools: `memory_note_add`,
`memory_note_update`, `memory_note_supersede`, `memory_note_list` and
`memory_note_forget`. A note has a category, a one-line title, a body, labels,
category fields and links to code, files, symbols, commits, Run reports, Pool records
or other notes (`note-N`). A decision can name the repository document it was decided in
(`decided_in` an ADR or report file, `repo@rev:path` or a span `repo@rev:path:A-B`), and
`see` on every category but howto accepts files and spans besides notes; these anchors
are tracked for staleness like code links. The categories are:

| Category | Use | Fields |
| --- | --- | --- |
| `fact` | a verified statement about the system | `source_hint` |
| `decision` | a choice and its rationale | `status` (accepted, rejected, proposed), `decided_by`, `rationale`, `alternatives` |
| `convention` | a rule code should follow | `strength` (must, should) |
| `gotcha` | a trap and its workaround | `symptom`, `trigger`, `workaround`, `severity` |
| `howto` | a verified procedure | `command`, `prereqs`, `verified_at` |
| `todo` | tech debt or a follow-up noticed while working (wishes and ideas are `task`/`backlog`) | `status` (open, done) |
| `task` | an actionable work item | `status` (backlog, open, in_progress, blocked, done, cancelled), `priority` (p0–p3), `assignee`, `parent` |
| `document` | a long-form Markdown plan, research, analysis, review or spec (see [Documents](#documents)) | `doc_kind` (plan, research, analysis, review, spec; required), `status` (draft, current, superseded; default draft), `summary` (required, ≤300 chars) |

Any note can carry an `external_id`: the tracker id of the issue or merge request it
records, such as `AB-225` or `!386` (at most 64 bytes, no spaces). At most one live note of
a workspace holds an id, compared without ASCII case: a second `memory_note_add` with the
same id is refused with `note_conflict: external_id: live note-N already has this
external_id (…)`. `memory_note_list` filters on it exactly (`external_id`), a
`memory_search` query that is exactly an id starts with `External id AB-225: note-N …`,
supersede keeps the id unless the replacement names another, and `memory_note_update`
with an empty `external_id` clears it.

`backlog` is a recorded idea or owner wish that is not decided yet; `open` is decided and waiting in the queue. File wishes as `backlog`, move them to `open` when the work is accepted. Backlog tasks are not listed in the brief and do not count as open work.


Notes are private to the memory service: they live in `.agent-memory/notes.sqlite`
and are never exported to Git. Every write goes through the resident, which
redacts credentials, merges exact duplicates, reports near duplicates and applies
quotas. A write returns before the note is projected into the index; search finds
it at once through a fresh lane and through the index after the next projection.
Unverified notes rank below code and documentation. `memory_show note-N` shows the
full note, and `memory_status` reports note counts. `memory_note_update` edits a
note as a new revision: `body` replaces the text, while `append` adds a paragraph
after a blank line without rewriting the existing body (use one or the other).
The joined body keeps the 4000-byte limit, notes being atomic.

```toml
# Service or workspace config; workspace keys override service keys.
[notes]
# enabled = true
# adds_per_hour = 20        # per author
# mutations_per_hour = 60
# max_live = 5000           # live notes per workspace
# max_unverified = 300
# body_max_bytes = 4000
# document_body_max_bytes = 65536
# max_note_seeds = 2        # note seeds per search page
# howto_reverify_days = 90  # older howto verifications are flagged
```

#### Documents

A `document` is a note with a Markdown body of up to 64 KB (`document_body_max_bytes`).
It has the same id sequence (`note-N`), revisions, supersede, labels, author, journal,
undo and quotas as any note (one document counts as one note), plus the fields
`doc_kind`, `status` and `summary`. Superseding a document sets the old one's `status`
to `superseded`. A note cannot be moved into or out of the category; supersede instead.

Sections are the ATX headings (`#` … `######`) outside fenced code. Each has a slug: the
heading text lowercased, Unicode letters and digits kept, whitespace turned into `-`,
`-` and `_` kept, every other character dropped (`Risks & Mitigations` → `risks--mitigations`,
`Этап 2: Миграция` → `этап-2-миграция`); a heading without letters reads `section`, and a
repeated slug gets `-1`, `-2`, … in document order.

Links are standard Markdown links. A `mem:` target names memory and is checked on every
save: `[text](mem:note-142)`, a section `mem:note-150#risks` (the section must exist in
that document), code `mem:repo@rev:path:A-B` or a file `mem:repo@rev:path`, a commit
`mem:repo@sha`, a Run report `mem:ag-…` or a Pool record `mem:pool-…`. An unknown note,
a missing section or a malformed ref refuses the write and names the link, for example
`note_unresolved_ref: body: link [plan](mem:note-999) on line 4: note-999 does not exist`.
Checked links are stored as `mentions` links: they are graph edges, code and file anchors
are fingerprinted and go stale like note links (the document shows `STALE` and names
the link; rewrite it to the current ref to clear the flag), and `memory_show` of any note
lists the notes linking to it (`Linked from: note-150 document "…" #risks`). A link that
stays as written keeps its anchor when another part of the body is edited. Plain
`http(s)://` links are kept as `source` links (URL and link text) without a check. Links
inside code spans and fences are ignored; at most 256 body links per document. Explicit
`links` take `about` and `see` as for other notes.

Search indexes each section as a chunk of its own, `note-N#slug` (a long section continues
as `note-N#slug/2`), titled with the document title and the heading path, and the note
chunk `note-N` with the summary, the text before the first heading and the outline. A hit
reads `[note:document] note-150#risks Plan — Goals › Risks`. `memory_show note-N#slug`
returns that section with its subsections, the heading path and the nearby headings;
`memory_show note-N` returns the facts, summary, backlinks and outline first and then the
body, paged with a cursor. `memory_note_update` with `section` (a slug) and `body`
replaces the text under that heading, subsections included; with `append` it adds a
paragraph at the end of the section.

Hub read API (socket methods of the version-one protocol, not MCP tools; same access rules
as `note_list`). Each reply is a result page whose `data` holds the structured result and
whose `text` is a short summary; refusals come as `data.error` like the note tools.

- `document_list` `{kind?, status?, label?, state?, limit?}` with the request `cursor`:
  `data = {items, total, cursor?}`, most recently changed first; each item is
  `{id, title, kind, status, summary, labels, state, revision, updated_at, author, bytes, stale?}`.
  `state` is `active` (default), `unverified`, `superseded`, `forgotten`, `live` or `all`;
  `limit` 1–100 (default 50); pass `data.cursor` (also the page cursor) as the next
  request's `cursor`.
- `document_get` `{id}`: `data = {id, title, kind, status, summary, labels, state, revision,
  created_at, updated_at, author, model?, external_id?, stale?, markdown, outline, backlinks,
  links, revisions, superseded_by?, supersedes?}`. `outline` is `[{level, title, slug, line}]`;
  `backlinks` is `[{id, category, title, kind, section?}]`; `links` are the stored links
  (`mentions` with `label` = the `mem:` target as written and the anchor `status`, `source`
  with `label` = the link text, explicit `about`/`see`); `revisions` is
  `[{revision, at, actor, title}]`, newest first. Times are unix milliseconds.
- `document_revision` `{id, revision}`: `data = {id, revision, at, actor, title, markdown,
  fields, labels}` as stored for that revision.

For example `{"version":1,"selection":{"workspace":"agent-mcp"},"method":"document_get","arguments":{"id":"note-150"}}`.
Requests and the `document_get`/`document_revision` replies may be up to 256 KiB
(`MAX_DOCUMENT_FRAME`); other replies stay within 64 KiB. A resident older than this
release reads at most 64 KiB per request, so it refuses a large document write.

Storage: `notes.sqlite` schema version 4 adds the `note_document` table, a `label` column
on `note_links` and `url` link targets. Older stores upgrade in place on the first open;
the store is first copied to `notes.sqlite.v<N>.bak` (mode 0600, kept when present). An
older binary may reject an upgraded store. See the schema 5 rollback guidance above.

Links to code, files and symbols are anchored to the indexed revision with a
fingerprint of the linked lines. Every refresh that rebuilds the index checks them
against the new snapshot:

| Change | Result |
| --- | --- |
| same text at the same lines | fresh; the anchor advances to the new revision |
| same text elsewhere in the file (once), or the same declaration elsewhere | `moved`; lines (and path) are re-pointed |
| the anchored declaration changed | stale, `symbol-changed` |
| the text is gone or appears more than once | stale, `lines-changed` |
| the file is gone from the base | gone, `path-removed` |
| a worktree anchor whose text reached the base | promoted to the base |
| a worktree anchor whose branch left the index, text found in another indexed branch | re-anchored to that branch |
| a worktree anchor whose branch left the index, text not in the base or a branch | gone, `branch-gone` |
| a linked commit no longer reachable from an indexed revision | gone, `commit-unreachable` |
| a path glob that matches no file | stale, `scope-empty` |
| a `todo` whose touched code changed | stale, `code-changed-maybe-done` |
| a `howto` verified longer ago than `howto_reverify_days` | `unverified-age` (lists only) |

A stale note keeps its state. Search ranks it lower and labels it `STALE <reason>`;
`memory_note_list` marks it and `state: "stale"` lists only stale notes;
`memory_show note-N` names the reason and the status of each link. Flag changes and
re-pointed anchors are journaled in a `refresh` batch. To re-anchor, pass the current
ref in `memory_note_update` `add_links`: it replaces the broken link of the same kind
on that file or symbol and clears the flag when no link is broken.

Every mutation is journaled. The service owner can review and revert changes on the
store directly:

```sh
agent-memory notes list --category task --status open
agent-memory notes journal --note note-12
agent-memory notes undo b-1a2b3c4d5e6f7a8b   # a whole batch; j-42 reverts one entry
```

When `[run]` is enabled, the resident verifies an agent's `AGENT_RUN_LAUNCH_ID`
read-only against Run's `state.db` and records the agent lineage and model.

#### Review, undo and the vacuum

`memory_note_review` records the owner's decision on a note, usually one from the
unverified queue (`memory_note_list {"state":"unverified"}`): `confirm` makes it active
and protects it from vacuum changes, `fix` edits and confirms it, `reject` keeps it
unverified with the reason (the vacuum may then forget it) and `delete` forgets it. The
calls of one review session (30 minutes idle) share one batch. `memory_note_undo
{"batch":"b-…"}` or `{"journal_id":N}` reverts a batch or one entry; entries changed later
are skipped and reported. Only the owner, without a Run launch, may undo an owner review
batch.

The vacuum is an agent that tidies notes: it merges near duplicates, rewrites verbose
notes, re-anchors or unflags stale notes and moves doubtful notes to the unverified queue.
Memory decides whether a vacuum is due and what it may touch; Agent Run launches the
agent. The launcher calls

```sh
agent-memory --json notes vacuum plan            # due?, reason, work list; changes nothing
agent-memory --json notes vacuum apply           # opens a batch when due: brief, model, mcp_args
agent-memory --json notes vacuum close b-… --execution <run id>
agent-memory --json notes review-digest          # unverified queue and whether to notify
agent-memory --json notes review-digest --ack sha256:…
```

and starts the agent with the brief, model and effort from `apply`, and with the memory
MCP server run as `agent-memory <mcp_args>` (`mcp --notes-profile vacuum --batch b-…`).
That profile offers only the read tools, `memory_note_list`, `memory_note_update`,
`memory_note_supersede`, `memory_note_merge` and `memory_note_triage`
(`move_unverified`, `reanchor`, `unstale`, `forget`). The resident enforces the batch:
every change needs a reason and counts against `max_actions`, the batch refuses changes
after `max_minutes`, confirmed notes may only be re-anchored, merges stay within one
category, and `forget` is allowed only for an exact duplicate, a note superseded or a
`todo` done more than `forget_after_days` ago, or a note rejected by a review. One
`agent-memory notes undo b-…` reverts the whole run. The Run executions bound to vacuum
batches are excluded from the Run source.

```toml
[notes.vacuum]
# enabled = true
# min_work = 10              # skip when fewer notes need a look
# model = "claude-haiku-5-5" # only for an external launcher of `notes vacuum apply`
# effort = "low"
# max_actions = 60           # per batch, enforced by the resident
# max_minutes = 20
# forget_after_days = 30
# schedule = "daily 03:00-05:00"  # the resident's daily window, local time
# run_profile = "memory-vacuum"   # Agent Run profile of the scheduled agent
```

##### Daily vacuum in the resident

The resident can launch the vacuum itself, once a day per workspace. It is **off unless
the workspace config opts in** (see [Agent jobs](#agent-jobs-and-model-choice)):

```toml
[agents.jobs.vacuum]
enabled = true
```

Every minute the resident checks the window (`[notes.vacuum] schedule`, `daily HH:MM` for
one hour or `daily HH:MM-HH:MM`, default `daily 03:00-05:00`, local time, may cross
midnight). On the first check inside a window it runs `vacuum apply`; when a batch opens it
starts the agent with `agent-run start --profile <run_profile> --provider … --model …
--effort … --workdir <workspace root> --request-id memory-vacuum-…` (read-only, through
`[run] broker_socket` when set) using the `vacuum` chain of `[agents]`. When Run refuses a
start (quota exhausted, model unavailable, cooldown) the next model is tried with the same
batch; a start whose outcome is unknown (timeout, crash, an unstructured error) is never
retried. The started agent is bound to the batch, watched with `agent-run agents --active`,
and its batch is closed with the per-action summary once Run no longer lists it.

A window day is used once whatever happens (started, refused, not due, failed), and no
start happens while the previous agent is still active, even on a later day. The whole
state is the durable record `.agent-memory/job-vacuum.json` (day, batch, agent id, model,
every attempt and the result), written before Run is asked and after each attempt, so a
restarted resident neither repeats a day nor retries a start it never saw answered.
`agent-memory status` shows it:

```text
Vacuum daily 03:00-05:00, models claude/claude-sonnet-5-5:high → glm/glm-5.4:low
  last run 2026-12-11 running ag-20261211-030012-1a2b3c4d5e on glm/glm-5.4:low; refused: claude/claude-sonnet-5-5:high (quota_exhausted)
  next due 2026-12-12 03:00 (after the running agent finishes)
```

The first page of the resident's `status` reply also carries the scheduler as structured
data, `result.data.vacuum` (absent from older residents, from in-process reads, and until
the scheduler's first check or after a failed one):

```json
{"enabled": true, "models": ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"],
 "window": "daily 03:00-05:00", "next_at_ms": 1797044400000,
 "last_run": {"state": "running", "model": "glm/glm-5.4:low", "started_at_ms": 1796958012000,
              "finished_at_ms": null, "actions": 4, "max_actions": 60,
              "by_action": {"merge": 2, "move_unverified": 1}},
 "last_completed": {"state": "finished", "model": null, "started_at_ms": 1796871600000,
                    "finished_at_ms": 1796872500000, "actions": 9, "max_actions": 60,
                    "by_action": {"merge": 3, "reanchor": 5, "update": 1}}}
```

`models`, `window` and `next_at_ms` are empty or `null` while the job is off. `last_run` is
the launch record's latest attempt; its `state` is the record's (`starting`, `running`,
`refused`, `failed`, `skipped`, `finished`), and `finished` means Run no longer lists the
agent, not that it succeeded. `last_completed` is the latest closed, not undone vacuum batch
an agent worked in (bound to a Run execution or holding journal entries); its `state` is
`finished`, `deadline` or `closed`. `actions` counts the tool calls the resident admitted in
the batch and `by_action` its journal entries per recorded operation name; both count
operations, not notes. `model` is the model Run admitted, known for `last_completed` only
while the launch record still names that batch. Whatever the store cannot answer is `null`.
No agent ids, batch ids, paths or error text appear.

Agent Run needs a profile that gives the agent the vacuum MCP server. A Run MCP catalog
entry has fixed arguments, so it names no batch: `--batch open` joins the workspace's open
vacuum batch, and once the scheduler has bound that batch to the agent it started, only
that Run execution may join it.

```toml
# Agent Run config: catalog entry
[mcp.memory-vacuum]
transport = "stdio"
command = "/home/agent-mcp/.local/bin/agent-memory"
args = ["mcp", "--notes-profile", "vacuum", "--batch", "open"]
```

and a `memory-vacuum` profile whose front matter selects it
(`mcp = ["memory-vacuum"]`) with a read-only workdir policy.

#### Agent jobs and model choice

Every Run job the resident starts (the daily `vacuum`; `semantic_check` and later jobs
the same way) takes its models from one place, the workspace `[agents]` section:

```toml
[agents]
models = ["opencode-go/deepseek-v4.1-flash:max", "glm/glm-5.4:low"]  # primary, then fallbacks
allowed = []          # optional allowlist: "provider/model" or "provider/*"

[agents.jobs.vacuum]
enabled = true        # scheduled vacuum requires explicit opt-in
models = ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"]  # optional per-job chain

[agents.jobs.semantic_check]
enabled = false
```

- Scheduled jobs and semantic checks still require explicit opt-in. Markdown migration is
  available to authorized administrators by default, only on an explicit scan request.
  Set `enabled = false` under `[agents.jobs.markdown_migration]` to disable it.
- **Chain**, `provider/model[:effort]`: the job's `models`, else `[agents].models`, else
  the job's built-in chain (`vacuum`: `claude/claude-sonnet-5-5:high`, then
  `glm/glm-5.4:low`, because the vacuum rewrites notes), else the built-in default
  (`opencode-go/deepseek-v4.1-flash:max`, then `glm/glm-5.4:low`).
- **Allowlist.** When `allowed` is non-empty, every model of the chain (job overrides
  and fallbacks included) that matches no pattern is dropped; a chain left empty refuses
  the job with the reason, before Run is asked and before any batch opens.
- Malformed models, patterns and job names make the workspace config fail to load.

#### Memory brief for sessions

Agents lose project rules after a context compaction or in a fresh session.
`agent-memory brief` prints a compact, deterministic digest of the notes worth keeping in
context. It reads `notes.sqlite` only (no embedding calls, well under 50 ms) and prints
nothing, exit 0, when there is no workspace, no notes, or `[notes] enabled = false`, so a
hook can run it blindly. A private index is read through the resident, like `search`.

```bash
agent-memory brief [--cwd DIR] [--workspace NAME] [--budget BYTES] [--json]
agent-memory brief --counts          # one line for orchestrator sessions
```

```text
Project memory brief — atlas (all repos) · 11 notes · digest 4ccdace0c1a9e9ac
Conventions:
- Run cargo xtask check before every commit [note-1]
- Prefer small modules over long files [note-2]
Gotchas:
- The notes store is WAL: never copy notes.sqlite alone [note-3] → copy the -wal and -shm files too, or stop the resident first
Tasks in progress:
- note-4 Wire the brief into the Crew session hook (in_progress, ag-crew)
Urgent open tasks:
- note-5 Fix the stalled outbox on restart (open)
Recent decisions:
- Brief text is capped by bytes, not tokens [note-8]
Facts:
- The resident answers brief without embeddings [note-9]
Review: 1 unverified
More: memory_note_list(category=…) / memory_search.
```

Sections appear in this order and are omitted when empty, and each has a cap so a long
list cannot starve the others. Conventions (up to 6): `must` first, then the working
directory's repository (or a label of its name), then newest; rules scoped to another
repository come last. Gotchas (3): that repository's and workspace-wide ones, high severity
first, with their workaround. Tasks in progress (4) and open `p0`/`p1` tasks (3), most urgent
first. Decisions accepted in the last seven days (3). Facts (3): owner-confirmed ones or ones
anchored in the working directory's repository. `Review:` counts unverified and stale notes.
`(+K more)` follows the shown items and counts every note a section does not show. The
default budget is 1,800 bytes. Over budget, titles are first cut from about 100 to 80
characters, then the review line goes, then the bottom sections shrink toward their top two
items (and only below that, further). The `digest` is a hash of the included note ids and
revisions, so a deliverer can skip a brief it already showed. `--json` adds `workspace`,
`repo`, `digest`, `bytes` and the included notes per section next to `text`.

The same text is the socket method `brief` and the MCP tool `memory_brief` (`cwd`,
`workspace`, `budget`, `counts`). `--counts` prints
`Memory · <workspace>: tasks <open> open / <in progress> in progress / <blocked> blocked / <n> backlog · todo <n> open · unverified <n> · stale <n> · digest <16 hex>`
with zero segments omitted except tasks (the `/ <n> backlog` segment appears only when there is a backlog); its digest covers the counts only, so a hook can
print the line when it changes.

An orchestrator whose working directory lies above the served workspaces (for example
`~/projects` over `~/projects/agent-mcp` and `~/projects/sampledb`) gets an overview
instead of nothing: `brief` (and `--counts`, and `memory_brief` without a workspace) prints
one counts line per workspace that has notes, then `More: memory_brief(workspace=<name>)`.
The hook shows it at `SessionStart` and again at a prompt only for the lines whose
digest changed. The resident supplies the list of served workspaces; without a running
resident the command prints nothing.

### Duplicates

`agent-memory duplicates` reports identical pieces of code in different places, without
changing anything. It compares the files of the indexed snapshot (not tests, vendor or
generated files) after removing comments and whitespace, so copies that differ only in
layout are found; renamed identifiers are not. Blocks shorter than `--min-lines` (default
6) are ignored, `--cross-repo` keeps only blocks that appear in two or more repositories.
A private index is read through the resident, like `search`.

```bash
agent-memory duplicates [--cwd DIR] [--workspace NAME] [--min-lines N] [--cross-repo] [--json]
```

```text
Duplicates of workspace atlas: 2 groups, 1 across repositories; blocks of 6+ lines; 6 files compared.
1. 2 copies, 25 lines duplicated in total, cross-repo
   12 lines  alpha@a1b2c3d:src/calc.rs:1-12
   13 lines  beta@9f8e7d6:src/title.rs:3-15
   Hint: ...
```

Groups are ranked by total duplicated lines. The same text is the socket method
`duplicates` that the CLI uses; it is a CLI-only tool, not offered as an MCP tool. A long
report ends in a cursor for the next page (pages end between two groups, and the structured
result of a page lists its groups), and `--json` prints every group with all refs.

`--mode renamed` also finds blocks that differ only in identifier names and literals.
`--mode near` finds pairs of whole functions and methods (the index's symbol chunks of code
files; SQL, schemas, markup, styles and data files have none) that differ in a few lines:
at least `--similarity` percent alike (default 85) after renaming, of at least
`--min-lines` normalized lines (default 8 in this mode), each group with its similarity and
the lines that differ. A pair is left out when the exact or renamed report already holds
it: when one run of equal renamed lines covers at least 80% of both functions.

```
Duplicates of workspace atlas: 1 groups, 0 across repositories; functions of 8+ lines (near mode: names and literals ignored); 6 files compared.
1. 2 copies, 48 lines duplicated in total, in repo alpha, 91% similar, 2 lines differ
   24 lines  alpha@a1b2c3d:src/weight.rs:1-24
   24 lines  alpha@a1b2c3d:src/mass.rs:1-24
   Hint: near mode: same code up to a few lines; compare the two and extract one function, or accept the copy.
```

The mode is the `mode` argument of that socket method
(`exact`, `renamed`, `near`; `similarity` in percent). Near mode compares whole functions,
so a short function where one of eight lines differs is less alike than a long one; raise
`min_lines` to see only larger functions, or lower `--similarity` to 50. On the agent-mcp
workspace (1,047 files) the near report fell from 11,802 groups (0.8.16: brace blocks and
line windows of every file, exact groups included) to 286.

#### Duplicate views for the Hub

The Hub's Memory → Duplicates view reads four more socket methods. They are not MCP tools;
agents keep only the CLI. Each answers one page (text plus `data`) under the 64 KiB frame;
lists continue with the returned `cursor`. A refusal is a page whose `data.error` names it.
State is kept in `duplicates.sqlite` next to the index.

- `duplicate_summary {history?}`: the exact, renamed and near counts the resident computes
  after each index refresh, off the refresh worker, and stores with the time. They are
  recomputed only when the indexed code changed (a digest of the code chunks); otherwise
  only `checked_at` moves. `data.summary` holds `total`, `cross_repo` and `repos` (per
  repository: groups with a copy in it), each `{exact, renamed, near}`, plus `computed_at`,
  `checked_at` (Unix seconds), `seconds`, `files`, `min_lines` (6), `near_min_lines` (8)
  and `similarity` (85). `renamed` counts the renamed groups whose copies are not all
  identical; identical ones are `exact`. `data.history` lists up to `history` entries
  (default 30, at most 100; 200 are kept), newest first: `{computed_at, exact, renamed,
  near, cross_repo}`. `summary` is `null` before the first computation. All three counts
  come from one load of the files: 1.6 to 1.9 s on agent-mcp.
- `duplicate_candidates {corpus?, limit?}`: semantic candidate pairs from the stored
  embeddings, most similar first. `corpus` `code` (default) compares whole functions and
  methods of production code of 8+ lines; `docs` compares documentation sections, agent
  notes and the sections of note documents (`note-N#slug`) of 300+ bytes (changelogs
  excluded; the note chunk and the sections of one document count as one file). Exact cosine brute force over all units; a pair
  is kept when it is among the 5 nearest units of one end and has a cosine of at least 0.85.
  Pairs within one file, pairs whose texts are equal after whitespace (the exact report's),
  tests, vendored code and template machinery (`xtask/`, `scaffold/`, `components/ui/`,
  repositories named `*-template`) are left out. The prototype measured precision flat at
  about 31% over 0.91-0.95, so the threshold only bounds the set. `data`: `model`,
  `threshold`, `top_k`, `units`, `found`, `total` (at most `limit`, default 300, 1 to 1000),
  `offset`, `pairs` (`rank`, `similarity`, `cross_repo`, `a`/`b`: `reference`, `repo`,
  `path`, `name`, `lines`) and `more`. Computed once per index generation and cached:
  3.5 s for 6,599 functions and 0.75 s for 1,664 documentation chunks on agent-mcp.
- `duplicate_check_start {corpus?, limit?}`: starts the semantic check. The default is code.
  Set `corpus` to `docs` for documents or `all` for one resumable check of both
  sets on one index snapshot. The limit applies independently to each set.
  Code and document pairs have distinct rubrics and are never compared across
  sets. Either set may be empty. Only two empty sets refuse a combined start.
  For each selected set the service takes the top
  `limit` candidates (default 300, at most 600), splits them into batches of at most 75 pairs
  (fewer when the texts are long; each side is cut to 60 lines and 3,000 bytes) and admits
  one Agent Run job per batch through `agent-run start-batch` of the workspace's `[run]`
  configuration (`binary`, `home`, `broker_socket`). Each job runs with the read-only
  `review` profile in the workspace root. The task carries the rubric and asks for one JSON
  object in the finish summary; no `output_schema` is sent, because Agent Run accepts it
  only for the claude-code harness and the default chain starts with `opencode-go`. The
  resident reads the labels from the answer text (bare, fenced or after other text) and
  drops unknown labels and pair numbers. It returns
  at once with `data.check`; the resident polls the agents (every 20 s, for at most 3 h) and
  resumes an unfinished check after a restart. At most one check per workspace is active:
  a second start returns `error: "busy"` with the active check. The model comes from
  `[agents]` (below). When Run refuses a start with a typed error (quota exhausted, model
  unavailable, cooldown, invalid request), the next model of the chain is tried; an
  admission with an unknown outcome (`BatchOutcomeUnknown`, `RuntimeError`, `IOError`,
  `StorageError`, an unreadable reply or a call over 120 s) stops the check rather than
  start the work twice. Each `agent-run` call is bounded to 120 s.
  Refusals: `disabled` (no `[agents]` section, the job is not enabled, or no model is
  allowed), `unavailable` (no Run support), `no_candidates`, `busy`. Only the service UID
  and `[service] duplicate_check_uid` may call it; other peers get the error
  `unauthorized`. Nothing starts a check but this method. Before each admission the
  model is checked against the workspace's current `[agents]` chain and allowlist: a check
  recorded under an older configuration and resumed after a restart records a refusal for
  every model no longer allowed (and fails when none is) instead of starting it.
- `duplicate_check {label?}`: the latest check and one page of its labelled pairs.
  `data.check`: `id`, `corpus`, `status` (`starting`, `running`, `done`, `failed`),
  `started_at`, `finished_at`, `models` (the chain), `pairs`, `batches`, `labelled`,
  `counts` per label, `precision` ((`same_logic_rewrite` + `near_copy`) / labelled),
  `agents` (`agent_id`, `batch`, `pairs`, `model`, `status`, `error`), `refusals` and
  `error`. `data.results`: `rank`, `similarity`, `cross_repo`, `a`, `b`, `label`,
  `confidence` (1 to 3) and `reason`; `label` filters them. `check` is `null` before the
  first check. `data.supports_combined` advertises the combined start.
  `data.completed_by_corpus` reports the latest successful summaries keyed by
  `code` and `docs`, including legacy jobs. A missing result is null. A check
  that returned labels for only one nonempty set preserves the previous result
  for the other. Each result pair reports its corpus. A combined check reports
  aggregate totals and the same job timestamps on both summaries.
  `data.last_completed` is the newest check that finished `done`, in the same
  shape as `check` (the same check when the latest is done; `null` before one): it stays
  while a later check runs or fails or a start is refused. Checks are never deleted.
  `data.can_start` is `true` only when the caller may start a check (see
  `duplicate_check_start`), the job is enabled and leaves an allowed model, Run support is
  built in and no check is active. Reading never starts or records a check.

The review labels are:
`same_logic_rewrite` and `near_copy` are real unification candidates, `template_fork`,
`wrapper_or_stub` and `same_topic_only` are not. The documentation corpus uses the same
labels with wording for text.

The semantic check is the Run job `semantic_check` of the workspace `[agents]` section (see
"Agent jobs and model choice"): it runs only with `[agents.jobs.semantic_check] enabled =
true`, and its built-in chain is the default one (`opencode-go/deepseek-v4.1-flash:max`,
then `glm/glm-5.4:low`). A workspace that may only use some providers lists them in
`allowed`. The exact, renamed and near summary needs no model and is always computed.

`agent-memory hook context --host claude|codex` wires this into a host without shell glue.
It reads the hook JSON from stdin (`cwd`, `session_id`, `hook_event_name`) and prints the
`hookSpecificOutput.additionalContext` envelope that `agent-quota hook context` uses:
`SessionStart` (startup, resume, compact or clear) delivers the full brief, and
`UserPromptSubmit` a workspace's counts line only when its digest differs from the last
line this hook printed for that workspace in the session. Moving between an overview and
one of its workspaces therefore does not repeat an unchanged line, and an overview prints
only its changed lines and the `More:` pointer. The record is a private JSON file (mode
0600) at `$XDG_STATE_HOME` or `~/.local/state`, `/agent-memory/hooks/<session_id>`, pruned
after seven days. The hook never fails: any error prints nothing and exits 0, within two
seconds.

```json
{"hooks":{
  "SessionStart":[{"hooks":[{"type":"command","command":"agent-memory hook context --host claude"}]}],
  "UserPromptSubmit":[{"hooks":[{"type":"command","command":"agent-memory hook context --host claude"}]}]
}}
```

`agent-memory hook search --host claude|codex` handles tool events. When a
`PreToolUse` or `PostToolUse` event shows a grep (the `Grep` tool, or a `grep`/`rg`
command of a shell tool) over files inside an indexed repository, it prints one line
suggesting `memory_search` (and `memory_show` for nearby lines): at most once per
session and workspace, as context only, never blocking the tool. Paths outside every
indexed repository, a workspace without an index, a plain `grep` of standard input and
a session without an id stay silent. When `.agent-memory` belongs to the memory service
and the hook's user cannot read it, the resident decides over its socket, as for `hook
context`: without a reachable resident the hook stays silent. The same greps feed a local
miss log,
`agent-memory/hooks/misses.jsonl` under `$XDG_STATE_HOME` (default `~/.local/state`):
the hook's own per-user state directory, writable where the workspace's `.agent-memory`
belongs to the memory service user. One JSON record per nudge, and per grep that
follows a `memory_search`, `memory_show` or `memory_pack` call of the same session
(`kind` `nudge` or `fallback`, timestamp, workspace, repository, `indexed`, tool,
pattern, paths and the preceding memory call; patterns and queries are redacted and
cut to 200 characters). It is recorded on `PreToolUse` only, so a host that registers
both events logs one grep once; `PostToolUse` may still carry the hint. The file is
mode 0600, at most 256 KiB with the oldest half dropped, in a mode 0700 directory.
Nothing leaves the machine. The per-session state is a private file next to the miss
log, pruned after 7 days; the log itself is never pruned by age.

```json
{"hooks":{
  "PreToolUse":[{"hooks":[{"type":"command","command":"agent-memory hook search --host claude"}]}],
  "PostToolUse":[{"hooks":[{"type":"command","command":"agent-memory hook search --host claude"}]}]
}}
```

### Run and Pool archives

Set `broker_socket` under `[run]` to enable conversation ingestion through
Run's read-only operator transcript API. The service account needs read access
to Run metadata and large verified answer artifacts. Memory archives the start brief,
orchestrator messages, agent prose, and digest-verified final answers.
It excludes tool traffic, runtime receipt wrappers, and benchmark runs.
Messages pass through credential redaction before SQLite or embedding.
Previously archived text remains available after Run retention expires.
Run's observer can return incomplete historical transcript rows. Memory
labels those excerpts as retained fragments and reports the coverage gap.

Agent Pool ingestion discovers pools when the observer can prove a seat
belongs to a Run lineage in the workspace. It uses public Run IDs, frozen
managed completion facts, previously verified seat bindings, and Run admission
metadata for the same Pool store. Opaque seats without any of that evidence
remain unlinked. The observer exposes a seat's Run agent only for pools that
are still open, and Run prunes old agent rows, so a pool that closed before
memory first saw its Run lineage cannot be linked automatically; list its ID
under `ids` to archive its records without lineage links. `status` shows the
Pool source line (reachable, pools seen, in scope, linked, and Run seat
admissions that did not match) so an empty link set is explained. The service
account needs a read grant on the observer socket. Set `peer_uid` when the
observer runs under a different UID.

```toml
[pool]
auto = true
socket = "/run/agent-pool/observer.sock"
excluded_ids = []
# peer_uid = 1003
```

With a Run broker configured, automatic Pool discovery is on by default.
Existing `ids` entries still allow explicit Pool selection. Memory archives
leader and member posts, proposals, votes, decisions and frozen completions.
Bridge messages are outside the source set. Run and Pool records and committed
read positions share the index transaction. `forget ID` and
`forget --pool ID` remove excluded archival text and prevent subsequent
collection. A source may retire conversation text without removing it.

Commits recorded in an indexed member's worktree reflog get `produced_by`
links when a unique Run work window matches the reflog time, including
commits made within 45 minutes after a worker finishes. The evidence includes
the observed worktree and branch, exact execution, commit author and time.
Topic and path matches can attach `discussed_in` edges to decision excerpts
from the same conversation. Attribution omits ambiguous windows and missing
reflogs. Use `search "Why was the shared memory socket opened to allowlisted UIDs?"`
to find a decision, then `show` its reference for linked commits and code.
Add `agent-memory` as a member repository and its historical worktree
prefix to `run.workdirs` in older family configs to cover this product's work.

### Release bundle

`cargo xtask package --out NEW_DIRECTORY` builds version 0.7.5 and verifies the
family bundle under `NEW_DIRECTORY/release/`. The outer directory contains the
user and system unit templates, service configuration, README, and changelog.
A package from a modified worktree carries a `LOCAL-BUILD.txt` marker. Its
manifest identifies the base commit. The user unit runs from `~/.local/bin`
with `~/.config/agent-memory/config.toml`. Omit `service.socket`, `socket_gid`, `socket_mode`, `socket_uid`, and
`allowed_uids` in the user configuration for private access in the user runtime directory. The system template uses
`/usr/local/bin`, `/etc/agent-memory/config.toml`, and the dobi service account
`agent-mcp`. The embedding key stays in an external private file.


## Profiling and evaluation

The resident overlaps lexical retrieval with a fresh embedding request. It
caches completed evidence pages by index generation and request. Its
`query-cache.sqlite` stores a bounded set of exact embedding vectors keyed by
model fingerprint and a digest of the redacted input. The embedding probe
remains mandatory before using a cached vector. New questions still depend on
provider latency. Build retains redacted first-parent syntax projections in
`history-projections.sqlite` and reads Git patches only for missing commits.
Both caches live alongside the workspace index. Refresh computes a candidate graph
and reconciles the live rows by stable identity. This preserves existing rows for
unchanged observations and keeps publication atomic. The candidate's nodes and
spans are staged beside the live graph; its roles, edges and unresolved
observations stay in memory and are compared key-ordered with the live rows, which a
separate read-only connection loads while files parse, so publication writes only
the changed rows. Protocol detection and the closing source stamp run beside the
single SQLite writer. `build --json` reports each phase in `timings`; the phases
`history_read`, `protocol_extract`, `protocol_bind` and `embedding_worker` overlap
the others. Complete redacted file
bodies are deduplicated in the index so show and pack can skip Git reads for
pinned snapshots. Missing bodies still resolve through Git.

The OpenAI transport shares pooled connections across readers and negotiates
HTTP/2 on supporting HTTPS endpoints. The resident warms the connection with
the configured probe independently of socket request admission. A fresh query
can prepare bounded graph neighborhoods while awaiting the vector. The
newline-delimited search JSON reports the embedding request and decode time
as `embedding_ms` when it calls the provider.

Run the evaluator against an existing index with a development dataset.

```sh
agent-memory eval dev-set.json > results.json
```

A dataset is a JSON array with `id`, `type`, `question`, and `gold` for each
case. Gold contains `repo`, `path`, inclusive `start_line` and `end_line`,
and an optional `role`. Repository commits can use `repo` and `commit`.
An optional `hops` list names `from` and `to` as zero-based positions in
`gold` plus an optional edge `kind`. For chain and impact questions without
typed hops, the report uses adjacent gold spans in dataset order as a proxy.

The JSON report includes file and span hit rates and MRR up to ten seeds.
`answer` covers the MCP first-search page, measured with a fresh query
embedding for each question, and reports its lines, bytes and latency.
Chain measures the compact paths available in search output. Show uses the first seed, pack
uses the visible chains and the first five seeds, and trace starts from the first
seed. A direct trace call can take comma-separated refs or a copied chain.
Packs give explicitly supplied refs precedence over copied chains and can add
a directly referenced constant or a topical contract's other endpoint. Recall counts distinct gold evidence covered and precision counts the
matching lines or hops among all lines or hops shown. Latencies exclude
process startup and socket transport. Diagnostics identify unindexed gold,
ranked-out evidence, absent graph hops, and missed windows.

## Agent skill

[`skills/agent-memory/SKILL.md`](skills/agent-memory/SKILL.md) tells a coding agent what this service is, what it enables and where its boundary lies.

### Experiment conflicts and handoff

Experiment lists discover related structured results locally. The nightly
summary examines up to 16 recent runs and cites up to three disagreements.
Differences in inputs or measurement basis are reported for review. Results
never supersede an earlier note automatically. Free-text notes are outside
this comparison.

An assigned worker may supply `execution: "self"` on checkpoint reads and
saves. The resident resolves it from a live, verified execution in one workspace.
Assignment and revision checks still apply. See `tests/checkpoint_live.py --help`
for the two-worker qualification and [local archive tiering](docs/conversations.md#local-archive-tiering)
for explicit rehearsal and upgrade. See [encrypted cold backups](docs/conversations.md#opt-in-l4-and-l5-backups) for placement and recovery.

On a shared resident with allowed peers, set `service.checkpoint_owner_uid`
to one already allowed UID distinct from the service and its workers. Only
this UID may omit the execution selector to create, reassign or inspect tasks.
Without that setting, shared residents accept verified worker operations only.
A private resident without allowed peers retains local service ownership.
This setting does not grant registration or note-management privileges.
When configured, unregistering with `--include-notes` also requires this
checkpoint owner's UID because the purge deletes saved handoffs.

## Reviewed Markdown migration

After `agent-memory init` registers a project, use **Start migration** in Hub → Memory → Documents or run `agent-memory migrate` in the project as an authorized administrator. Both use the same resident and plan. Registration and viewing status do not start models. The resident needs Run access and note writes enabled. The workspace model chain and provider allowlist still apply.

Use `agent-memory --root /path/to/project migrate --check` with local workspace access to count Markdown files, sections and planned model jobs. This reads the checkout and local configuration directly and leaves the saved plan untouched. It does not check provider availability or consume quota. The last scan status can describe an older checkout or a previous version.

Use `agent-memory migrate --status` to review the plan. Eligible tracked Markdown sections are sent to the configured models in bounded batches and consume provider quota. Status reports durable progress by section and model job, with a remaining-time estimate once enough work settles. Follow the next review offset to see every page of the exact plan, including categories, states, protected paths, and duplicate targets.

Confirm eligible rows in Hub or use `agent-memory migrate --apply TOKEN`. The preview counts the new note writes separately from duplicate pins and manual review. The ordinary note writer uses count limits scoped to the exact approved additions for that transaction. The configured limits remain in force for subsequent ordinary writes, and the preview shows when these additions would reach live-note capacity. Approval, source version, existing note revisions, and all content limits are verified before the atomic commit. Review rows and source files stay untouched. Changed evidence requires a fresh scan.

If the resident stops during classification, rerun `agent-memory migrate` on the same workspace and source snapshot. It continues from saved classifier admissions in the original Run store. A source, model, or Run store change during an incomplete scan stops recovery. If application is interrupted, retry `agent-memory migrate --apply TOKEN` with the same approval. Keep the workspace's private migration state together with its original notes database for recovery, and preserve the matching binary version once it has written new checkpoints or receipts.

For `legacy_interrupted`, review the previous classifier jobs in Run. From the resident service account, run `agent-memory migrate --workspace NAME --reconcile-interrupted` once the jobs have settled. The command records the reconciliation, checks the active Run listing, and returns the workspace to idle. It starts no jobs and writes no notes. Start a new scan separately when authorized.

Application writes eligible notes and verifies their revisions. After refresh, an exact file version can disappear from text search only when current searchable notes cover every section and the sections together match all file bytes. Git evidence remains available by reference. Inbound reference checks, build dependencies and external links protect files from cleanup and still allow exact search coverage. Required documentation, ambiguous sources and incomplete migrations remain searchable. A changed file or note invalidates coverage on refresh. Successful nightly consolidation may flag overlap but never runs a migration.

After application, copy the plan token from Hub. From the owning account run
`agent-memory --root ROOT markdown-cleanup --repo NAME --plan TOKEN` to preview cleanup.
Check external backlinks independently. Add `--apply` only after review to create a local deletion commit in a clean standalone checkout. No push is performed. Use Git revert to restore files. A new scan replaces the current plan.
