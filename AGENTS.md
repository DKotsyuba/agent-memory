# Agent Memory contributor guide

Agent Memory owns project indexing, source evidence, notes, and archive
retrieval. Agent Run owns execution and Agent Pool owns shared coordination.
Memory takes authorized projections from these services.

## Start here

- Use `memory_search` first for project questions when the tool is available.
  Follow result references with `memory_show` or `memory_pack`. Inspect the
  checkout directly for uncommitted changes. After compaction, use
  `memory_brief` to recover workspace context.
- Read the [documentation map](docs/index.md) and check the matching code and
  tests. Design history records earlier contracts. Current code and tests
  establish current behavior.
- Follow the checkout's managed project and host instructions. Leave managed
  files to their owning workflow. Where present, `.family/family.toml` records
  repository metadata for family tooling.

## Code map

| Area | Entry points |
| --- | --- |
| CLI routing, workspace discovery and provider settings | [src/main.rs](src/main.rs), [src/config.rs](src/config.rs), [src/config/](src/config/), [src/registry.rs](src/registry.rs) |
| Registration, initial build, refresh and socket dispatch | [src/registration.rs](src/registration.rs), [src/build.rs](src/build.rs), [src/resident.rs](src/resident.rs) and [src/resident/](src/resident/) |
| Persistence, retrieval, graph, notes and redaction | [agent-memory-core](crates/agent-memory-core/) |
| MCP stdio tools and versioned resident API | [agent-memory-mcp](crates/agent-memory-mcp/), [src/reply.rs](src/reply.rs) |
| Git, Run and Pool readers | [source-git](crates/agent-memory-source-git/), [source-run](crates/agent-memory-source-run/), [source-pool](crates/agent-memory-source-pool/) |
| Language and protocol extraction | `crates/agent-memory-lang-*` and `crates/agent-memory-proto-*` |
| Embedding integration | [agent-memory-embed-openai](crates/agent-memory-embed-openai/) |
| Notes, worker checkpoints and legacy Markdown search coverage | [src/notes.rs](src/notes.rs), [src/checkpoint/](src/checkpoint/), [src/legacy_coverage.rs](src/legacy_coverage.rs) |
| Conversation archive, consolidation and recovery | [src/consolidation/](src/consolidation/), [archive runbook](docs/conversations.md) |
| Packaging and operator configuration | [xtask/](xtask/), [packaging/](packaging/), [resident guide](docs/resident.md) |

Keep source integrations read-scoped and workspace isolation intact. Preserve
redaction before indexing and provider calls, pinned Git evidence, and atomic
publication of the live index. For socket changes, preserve the version-one
response envelope and check older client behavior. For schema changes, check
existing stores and recovery paths alongside fresh workspace setup.

## Checks and runbooks

Use the [pinned Rust toolchain](rust-toolchain.toml), the worktree's stable
Cargo target directory, and your assigned writable temporary directory.
Keep `TMPDIR`, `TMP`, and `TEMP` aligned. Socket fixtures may need
`AGENT_RUN_TEST_SOCKET_TMP` pointing to a short private path.

```sh
cargo nextest run -p agent-memory-core --offline --locked
cargo xtask check
```

For other touched crates, substitute their package name for
`agent-memory-core`. [The CI workflow](.github/workflows/check.yml) runs the
workspace gate on Linux. It checks formatting, Clippy, nextest, doctests and
documentation. `cargo xtask check` also runs `xtask/check-bridge-only.sh`,
which refuses tracked code that writes text into an agent session without Agent
Bridge; reviewed exceptions live in `bridge-only.allow`.
Integration fixtures live in [tests/it/](tests/it/).
[tests/checkpoint_live.py](tests/checkpoint_live.py) documents the two-worker
qualification in its `--help` output. Run it against a designated environment.

Use [index upgrade and migration](docs/migration.md) for existing state and
[archive lifecycle and recovery](docs/conversations.md#lifecycle-and-recovery)
for conversation stores. The [release bundle procedure](docs/resident.md#release-bundle)
builds a candidate for the release owner. Keep routine fixture runs isolated
from the installed resident with `AGENT_MEMORY_HERMETIC=1`.
