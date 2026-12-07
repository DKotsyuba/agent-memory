# agent-memory

Local project memory for code, docs, commits, and verified Agent Run reports. The Skeleton milestone provides a CLI, FTS5 and vector search, and a SQLite schema for the future typed graph.

## Initialize and use

Run the following command on dobi. It generates an `agent-mcp` workspace with the nine family repositories.

```sh
agent-memory init --root /home/pluto/projects/agent-mcp
agent-memory build --root /home/pluto/projects/agent-mcp
cd /home/pluto/projects/agent-mcp/agent-run
agent-memory search "How does Agent Run verify a final answer?"
agent-memory show 'agent-run@origin/main:README.md'
agent-memory status
```

Discovery starts at the current directory or `--root` and uses the nearest ancestor with `.agent-memory/config.toml`. Use `--root` to select a workspace from a linked worktree outside that tree. `--workspace NAME` verifies the discovered name. With `init` it sets the new workspace's name. Each workspace owns its config, SQLite index, snapshot metadata, and future graph. A future resident process can open several workspaces independently. Graph links stay within one workspace and its database.

`init` creates the state directory and config with Unix modes 0700 and 0600. It adds `/.agent-memory/` to the root and member repositories' Git `info/exclude` files when they are checkouts. Run `init` again after adding members to apply the local exclusion to them. To try the CLI against an existing project without writing to that project or its Git metadata, supply both `--root PROJECT` and `--index-dir NEW_DIRECTORY` to `init` and subsequent commands. This puts the config and index in the specified directory while paths still resolve against the logical project root.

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
# worktrees = ["../worktrees/agent-run/storage-design"]

[files]
docs = ["**/*.md"]
# code, config, migrations, schemas, and skip can also be overridden here.

[run]
enabled = true
home = "/home/agent-mcp/.agent-run"
binary = "/home/agent-mcp/.local/bin/agent-run"
workdirs = ["../worktrees/agent-run"]
```

Member paths and optional `docs_roots` are relative to the project root. `build` reads tracked Git objects at each member's local `origin/main`, plus changed files and reachable commits from listed unmerged worktree HEADs. Docs follow the same committed snapshots. A nonempty `docs_roots` limits documentation to those directories.

The `[files]` glob lists independently select `docs`, `code`, `config`, `migrations`, `schemas`, and `skip`. They match case-insensitive repository-relative paths. A skip match wins, followed by schemas, migrations, docs, config, and code. Defaults include JavaScript and Go, SQL migrations, and TOML, JSON, and YAML. They skip generated trees, fixtures, vendor directories, and lockfiles. Credential paths and held-out material are filtered before classification.

Agent Run reports are scoped to member checkouts, listed worktrees, and additional `run.workdirs`. The indexer verifies the answer for each exact finished execution. The prototype's exclusion IDs and trial markers apply alongside the workspace list. An optional private exclusion file in `.agent-memory/` accepts one ID per line and `#` comments. The schema reserves per-record provenance for future Run and Pool additions. Bridge messages are outside the source set.

Search and show use stable `repo@sha:path:FIRST-LAST` source refs. `show` resolves the complete redacted Git file at the referenced commit. It also accepts `repo@origin/main:path` for current main, and displays indexed chunks for commit messages and Run reports. `search --stdin` keeps a single index snapshot, vectors, and a bounded query embedding cache in memory and emits one timed JSON result per input line.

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
- `agent-memory-source-git` reads Git objects and commit history. `agent-memory-source-run` collects verified Run reports.
- `agent-memory-embed-openai` implements the OpenAI-compatible provider.
- The `agent-memory` binary owns workspace discovery, CLI commands, and the explicit plug-in registry. Its Git, Run, and OpenAI plug-ins are default-on Cargo features.

Language crates (`agent-memory-lang-*`) will own their Tree-sitter grammars and embedded queries, extraction, name and import resolution, span selection, and test detection. The M1 registry is empty and uses line chunks. Future protocol crates (`agent-memory-proto-*`), the Pool source, and the `agent-memory-mcp` front end follow these boundaries.

## Development

Use the pinned Rust toolchain and the worktree's stable Cargo target directory. Run `cargo nextest run -p agent-memory-core --offline --locked` for core tests and `cargo xtask check` for formatting, Clippy, tests, and docs. The gate creates a private test directory under the inherited temporary directory.
