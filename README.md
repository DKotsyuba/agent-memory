# Agent Memory

Agent Memory helps coding agents recover how a project works and why decisions
were made. It indexes committed source, docs, and history across a project's
repositories, then returns exact references an agent can inspect. Teams can
also retain verified Agent Run and Agent Pool records and leave notes for
future sessions.

## What you can do

- Search several repositories at once and open the exact committed lines behind a result.
- Follow calls and protocol contracts across repository boundaries, then collect related evidence in one response.
- Save decisions, conventions, and handoffs with source anchors. Refresh can flag notes whose evidence has changed.
- Search verified Run reports and authorized Pool records alongside the code they concern.
- Use local BM25 and graph search by default, or opt in to hybrid search with a configured embedding provider.

## Quick start

### Install on Linux x86_64

Install the [v0.8.50 release](https://github.com/DKotsyuba/agent-memory/releases/tag/v0.8.50)
into your own `~/.local/bin` using `curl`, `tar`, `sha256sum`, and the usual Linux command-line tools.

```sh
(
  set -eu
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  cd "$work"
  archive=agent-memory-0.8.50-linux-x86_64.tar.gz
  member=agent-memory-0.8.50-linux-x86_64/release/agent-memory-x86_64-unknown-linux-gnu
  curl -fsSL "https://github.com/DKotsyuba/agent-memory/releases/download/v0.8.50/$archive" -o "$archive"
  printf '%s  %s\n' 8393538d98b28d157fd6b6fdb6788d813e8c43967c550bf05228685de9981b48 "$archive" | sha256sum -c -
  tar -xzf "$archive" -- "$member"
  install -D -m 0755 "$member" "$HOME/.local/bin/agent-memory"
)
export PATH="$HOME/.local/bin:$PATH"
agent-memory --version
```

Expect `agent-memory 0.8.50`. See [installation details](docs/resident.md#platforms-and-installation)
for PATH setup across sessions, source builds, and macOS limits.

### Index and search a project

Install Git and use a project with at least one repository with a commit.

From a Git repository, run:

```sh
agent-memory init --local
agent-memory build
agent-memory search 'name of a function you know'
```

The build summary reports indexed files and chunks. Search returns ranked
references such as `atlas@HEAD:src/export.rs:20-45`. Pass a returned reference
to `agent-memory show` to read the evidence. The index lives in
`.agent-memory/` by default. Local setup needs no resident or embedding key.

If a resident already serves your project area, `agent-memory init` registers
the project and follows its first build.

## How it fits

Suppose an API client starts rejecting exports. Search for the error across
the client and server repositories, follow the HTTP contract to the handler,
then open the committed validation code. With Run history configured, search
for the earlier investigation in the same workspace. Save the verified cause
as an anchored note for the next incident.

Use the CLI from a terminal or connect a coding agent through MCP. Agent Hub
provides workspace review workflows for resident-backed projects.

## Documentation

- [Documentation map](docs/index.md)
- [Workspace setup and indexing](docs/workspaces.md)
- [Resident setup and MCP](docs/resident.md)
- [Index upgrades and Markdown migration](docs/migration.md)
- [Agent contributor guide](AGENTS.md)
