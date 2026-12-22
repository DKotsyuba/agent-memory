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
- Unreleased: serve project briefs, changed task counts and indexed-grep nudges to Agent Bridge through the opt-in [`hook bridge-pull` producer](docs/conversations.md#bridge-pull-producer). Shadow requests write nothing; delivered ones may do ordinary writes.

## Quick start

### Install on Linux x86_64

Install the [v0.8.58 release](https://github.com/DKotsyuba/agent-memory/releases/tag/v0.8.58)
CLI into `~/.local/bin/agent-memory` without `sudo` or shell-profile edits:

```sh
curl -fsSL https://raw.githubusercontent.com/DKotsyuba/agent-memory/main/install.sh | bash
```

The installer verifies the release archive's pinned SHA-256 before extraction,
refuses to overwrite an existing different binary or symlink, and installs only
the CLI.

Then check the installed binary:

```sh
export PATH="$HOME/.local/bin:$PATH"
agent-memory --version
```

Expect `agent-memory 0.8.58`. See [installation details](docs/resident.md#platforms-and-installation)
for manual download and SHA-256 verification, PATH setup across sessions,
source builds, and macOS limits.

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
- [Memory v1 integration guide](docs/memory-v1.md)
- [Memory v1 wire reference](docs/memory-v1-reference.md)
- [Memory v1 with TypeScript](docs/memory-v1-typescript.md)
- [Workspace setup and indexing](docs/workspaces.md)
- [Resident setup and MCP](docs/resident.md)
- [Index upgrades and moving Markdown into notes](docs/migration.md)
- [Conversation archive and Bridge pull](docs/conversations.md)
- [Agent contributor guide](AGENTS.md)
