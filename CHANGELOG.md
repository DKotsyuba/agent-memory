# Changelog

## Unreleased

## 0.7.2

- The resident periodically runs `git fetch` for each workspace member whose base is a remote-tracking branch, so memory no longer lags behind the remote. `service.fetch_seconds` sets the interval (default 300, `0` disables) and a workspace's `.agent-memory/config.toml` can override it with `fetch_seconds`. Only the base branch, and the remote's default branch when it differs, is fetched into its `refs/remotes/` ref; working trees, the index and local branches are never touched.
- Fetches are non-interactive (no terminal or askpass prompts, SSH `BatchMode`), time out after 60 s, disable hooks and maintenance, run one per repository at a time with bounded parallelism and jitter, and wake an ordinary refresh when a ref moved. A repository the service user cannot fetch records an error and does not fail the refresh.
- `status` and `memory_status` list each repository's last fetch result and age.

## 0.7.0

- `agent-memory init` registers a project under a configured `register_roots` prefix with the resident over its socket. The service validates the caller and the canonical root, creates and owns `.agent-memory/`, persists the registration in its own state directory, starts the first build in the background and serves the project without a restart. `agent-memory unregister [--delete-index]` stops serving it.
- Detect members on `init`: the root repository, or the Git repositories directly under the root, skipping hidden, scratch, dependency and build directories, symlinks and linked worktrees. Running `init` again adds new members.
- Pin each member to a configurable `base`: the `origin/HEAD` target, `origin/main`, `origin/master`, or the local `HEAD`. Refs display the member's base alias. Members without the key keep `origin/main`.
- `init --embeddings off` records a lexical-only workspace. `init` states which provider receives redacted text.
- `status` and `memory_status` report the running build's phase, chunk and embedding counts, and the last error. Reads before the first completed build return an index-building error.

## 0.6.0

- Retrieve up to three search facets in the same call and reserve a seed for each. Collapse overlapping spans and older revisions of one declaration into the current copy.
- Make the first search answer-ready: numbered lines for the best distinct refs and facets, the constants and guard callees they use, a bridging path with its call site, and a footer naming shown and missing evidence with the smallest follow-up.
- Keep show links compact in every mode, with full ranges as numbered pages and all links on request. Packs skip already-seen spans, separate substantive from lexical-only coverage, prefer declarations, guards and constants to comments, and start single-ref pages at 3 KiB.
- Evaluate the answer page's line coverage, size and fresh latency.

## 0.5.0

- Lead MCP search with numbered evidence and suggest one copyable multi-ref pack.
- Accept decorated and pack-heading refs, and keep focused show and navigation compact.
- Give explicit pack refs first-page evidence, flag uncovered refs, and return continuation arguments with the original options.

## 0.4.0

- Archive redacted Run briefs, orchestrator messages, agent prose and verified final answers. Resume from published transcript cursors.
- Discover Pool work from observer-confirmed workspace lineages and retain chat, votes, decisions and completions.
- Link commits and changed symbols to work conversations, with evidence from Git worktree reflogs and topical matches.
- Rank orchestrator decisions more prominently in rationale searches and report archive coverage in build and status output.
- Clamp oversized MCP pack budgets and continue large evidence windows. Combine full and query-focused show options, honor explicit ranges, and return actionable request errors.

## 0.3.0

- Expand typed walks from reachable evidence and support multiple trace starts.
- Link service-scoped socket frames to typed receivers and retain explicit Serde types, trait receivers, and calls inside Rust control-flow macros.
- Keep short declarations and bounded guard blocks intact in source evidence, with contract sites and referenced constants.
- Diagnose missing DEV hops by reachability and report evidence bytes.

## 0.2.1

- Reconcile candidate graph snapshots by stable reference, preserving unchanged live graph rows and chunk associations.
- Serve complete redacted source from the SQLite snapshot and fetch remaining pack files concurrently.
- Warm pooled HTTP/2 transport at startup, prepare exact graph neighborhoods during embedding requests, and expose the request latency in search JSON.
- Use supporting chunks within the same file and reachable contract anchors to rank evidence.

## 0.2.0

- Serve repeated evidence requests from a workspace cache tied to the published index generation.
- Reuse exact query embeddings and first-parent syntax projections across sessions. Overlap lexical retrieval with embedding requests and score large vector matrices in parallel.
- Improve project and intent-aware ranking, attach explicit Rust field, trait and macro evidence, and merge overlapping pack windows.
- Add a JSON evaluator for seed ranking, chain and trace coverage, evidence-line coverage, and latency.

## 0.1.1

- Add group-accessible resident sockets with an explicit caller UID allowlist for shared read tools.
- Keep workspace indexes private and reserve refresh for the service UID. Shared clients receive a clear error when the resident is unavailable.

## 0.1.0

- Index Git snapshots and durable Run and Pool records into isolated project workspaces.
- Search code, documentation, commits, and reports with hybrid ranking, typed graph paths, and evidence packs.
- Serve workspace indexes over an owner-authenticated Unix socket and expose read-only MCP tools over stdio.
- Refresh from local Git references and source APIs, and package a verified binary with service templates.
