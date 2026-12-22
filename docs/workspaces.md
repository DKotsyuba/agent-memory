# Workspace setup and indexing

## Add a project

For a running resident with registration enabled, run this in a project under an allowed register root. For a standalone workspace, use the local setup below.

```sh
cd /path/to/projects/atlas
agent-memory init
```

`init` registers the project and then follows its first build until it finishes. On a terminal it redraws one progress line:

```text
[#########......] 63%  embed  2 711/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s
```

When the build ends the line is replaced by a summary (`Done: 97 324 chunks from 4 214 files in 4m12s (full build); 97 324 embedded, ~38 112 044 tokens, ~$0.76`), or by the failure and its cause, with exit status 1. Ctrl-C stops following only; the build keeps running in the resident, and the message says how to resume: `agent-memory status --follow`. `init --no-follow` returns as soon as the project is registered. Without a terminal (pipes, CI) `init` prints a plain line at each phase change and every 15 seconds, then the same summary. `agent-memory status --follow` (`-f`) does the same for a build that is already running, and prints the normal status when none is.

The percent is weighted by phase and never goes down. With embeddings: check 0-2, scan 2-10, parse (files parsed of total) 10-25, graph (files declared of total) 25-35, embed (inputs done of total) 35-90, link 90-95, publish 95-100. Lexical-only builds use check 0-3, scan 3-15, parse 15-45, graph 45-65, link 65-95, publish 95-100. A running build never shows more than 99%. The ETA appears while embedding, from the measured input rate. The summary shows embedding tokens and an approximate dollar cost when the provider prices its tokens.

`init` detects the members. The root is the only member when it is a Git repository. Otherwise each Git repository directly under the root is a member. It skips hidden directories, symlinks, linked worktrees, `worktrees/`, `tmp/` and dependency or build directories, and it prints what it found and skipped. Each member gets a snapshot base: the target of `origin/HEAD`, else `origin/main`, else `origin/master`, else the local `HEAD` of a repository without those remote refs.

When the root lies under a `register_roots` prefix of the service config, `init` asks the resident service over its socket to register the project. The service validates the request, creates `.agent-memory/` as the service user, records the registration in its own state directory, and starts the first build in the background. Agents whose working directory is inside the project get it through the MCP tools right away. `agent-memory status` and `memory_status` report the build phase, chunk and embedding counts, and the last error. The socket status page also carries one `Progress {json}` line with phase, weighted percent, file and chunk counts, embedding inputs, ETA, outcome counter and failure flag. The protocol allows additive fields. The caller's `init` adds `/.agent-memory/` to the root and member repositories' Git `info/exclude` files.

New workspaces start with BM25 and graph search. Use `init --embeddings on` to opt in to sending redacted indexing inputs to the configured provider, or `init --embeddings off` to turn it off. Re-running `init` without the flag preserves the existing workspace choice. A lexical-only service (`bm25 = true`) takes precedence.

Run `init` again after adding repositories. It adds the new members and never removes existing ones. `agent-memory unregister` stops serving the project and keeps its index for a later `init`. `agent-memory unregister --delete-index` also deletes `.agent-memory/` once its workers stop, except the agent notes in `notes.sqlite`; add `--include-notes` to delete them too. If `.agent-memory/` already exists and belongs to another user, the service refuses to use it and asks you to remove it. It never changes the permissions of another user's files.

Outside a register root, or with `init --local`, `init` creates caller-owned state. Run `agent-memory build` and then the read commands. This example uses a workspace containing an Agent Run checkout.

```sh
agent-memory init --root /path/to/project --local
agent-memory build --root /path/to/project
cd /path/to/project/agent-run
agent-memory search "How does Agent Run verify a final answer?"
agent-memory show 'agent-run@origin/main:README.md' --full
agent-memory graph-stats
agent-memory status
```

## CLI output and workspace selection

Every command prints text for people by default: aligned key/value blocks and small tables with sizes in KB/MB/GB, durations, local times, thousands separators and money as `$0.34`. `status` shows the workspace, its state (ready, building with the live progress line, or failed), the last build time and age, contents, index size, the embedding model with approximate cost, members with their bases and snapshot revisions, and the last refresh result. `build`, `graph-stats` and `eval` print summaries and tables too.

`--json` (a global flag, for example `agent-memory --json status`) prints the machine-readable JSON for `build`, `status`, `graph-stats` and `eval`. Scripts should pass it; the text may change between versions. `search --stdin` keeps printing one JSON object per line. MCP tool responses are unchanged.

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
home = "/path/to/run-state"
binary = "/path/to/bin/agent-run"
workdirs = ["../worktrees/agent-run"]

[branches]                 # active work branches; these are the defaults
# enabled = true
# roots = ["worktrees", "../worktrees"]
# max_overlays = 8
# max_files = 400
# idle_days = 14
```

Member paths and optional `docs_roots` are relative to the project root. `build` reads tracked Git objects at each member's local base. It adds an overlay for every active work branch: the files the branch changed since it forked from the base, and its reachable commits, at the branch's committed HEAD. A member's `base` is `HEAD` or a remote-tracking branch such as `origin/master`. Without the key it is `origin/main`. Docs follow the same committed snapshots. A nonempty `docs_roots` limits documentation to those directories. `embeddings = false` makes the workspace lexical-only.

Active work branches are found without configuration. These are the linked worktrees of a member (`git worktree list`) under one of `[branches].roots`, relative to the project root. The member's own checkout is never one. Worktrees listed in `worktrees = [...]` are always indexed. A discovered worktree is left out when its HEAD commit is older than `idle_days`, is merged into the base, is an ancestor of another active branch (it was merged into an integration branch), or adds nothing to the base: no indexed file differs, or merging it into the base yields the base's tree (it was squash-merged or reverted, even if the base edited those files since). The merge is computed in a temporary repository that borrows the member's objects and none of its configuration. Such branches take no place under `max_overlays`. It is also left out when its directory is gone. Worktrees at one commit share one overlay. Only committed work is indexed: uncommitted and staged edits are neither indexed nor a reason to refresh. A refresh indexes at most `max_overlays` overlays and `max_files` overlay files, most recently committed first. Configured worktrees come first. What does not fit is a build warning. `status` lists the indexed branches under `Branches`. `enabled = false` turns discovery off.

### What an answer may not reflect

Search, show and pack compare the files they show with the caller's checkout and say when they differ:

```text
Differs in your checkout, check the local file: atlas@origin/main:src/lib.rs (missing), atlas@origin/main:README.md
HEAD 3c67f4409371 of your checkout is not indexed (over the limit of 8 overlays); results show the base and other branches.
```

The checkout is the one that contains the working directory, linked worktrees included. When the working directory is a project directory, the member checkouts directly under it are compared instead, and no HEAD line is given. A file differs when its local content is not the indexed content of the shown revision: uncommitted or staged edits, deletion, rename, or a checkout on another commit. Only the marker is added; local content is never indexed or sent. MCP answers carry the lines first; the CLI writes them to stderr, so its stdout stays the indexed evidence.

The CLI or MCP process does the comparison, as the caller. It reads Git objects and hashes files with filters, hooks, fsmonitor, signature verification and every transport disabled, and each phase gives up after 1.5 seconds. A check that fails or times out says `Local changes were not checked`, also when a checkout exists but Git refuses it, for example because another user owns it; the refusal is not worked around. The absence of a line is not proof that a file is unchanged: at most 200 path readings of an answer are compared, and a page does not delimit every path. With a resident, the index facts come from one extra status request.

The reason for an unindexed HEAD is taken from the build warnings (over a limit, unreadable), else from the checkout: already contained in the base, the main checkout (never indexed as a branch), covered by another indexed branch, an older commit of the branch indexed until the next refresh, or idle. A main checkout that is only behind its base gets no line.

When the working directory is in a linked worktree with an indexed branch, search ranks that branch like the base and shows its copy of evidence that both hold.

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
