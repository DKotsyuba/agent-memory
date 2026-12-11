# Semantic duplicate prototype — summary (2026-12-11)

Prototype report only; no product code was changed. Input: `index-copy.sqlite` (read-only snapshot,
105,951 chunks). Outputs: `out/candidates.jsonl`, `out/similarity-histogram.txt`, this file.
Scripts: `scripts/` (`extract.py`, `assemble.py`, `brute/` — dependency-free Rust, built `--offline`).

## What was measured

Embeddings are stored as a 4-byte f32 scale + 1536 int8 values (L2-normalised; verified norm = 1.0 ± 1e-7 on a
sample), so cosine similarity is a plain dot product; int8 quantisation adds roughly 0.1–0.5% relative error.
Chunks are line ranges of a file, not necessarily whole functions, and `chunk_nodes` only links a chunk to its file
node. Alignment to functions therefore used the symbol spans: a candidate is a chunk whose title is
`<repo> <path> <symbol> (function|method)` AND whose `[first_line,last_line]` equals the span of that symbol in
`spans` at the same repo/rev/path.

| Step | Count |
| --- | --- |
| Production code chunks (`source=code role=production file_kind=code`) | 66,756 |
| … with ≥ 8 lines | 21,589 |
| … dropped: test-path files (`tests.rs`, `*_tests.rs`, `test_*.py`, `.spec.ts`, …) | 489 |
| … dropped: title is not a whole function/method (structs, impls, constants, partial chunks, free code) | 13,869 |
| **Candidates (whole functions/methods)** | **7,231** (4,866 functions, 2,365 methods) |

By language: rs 6,388, ts 435, tsx 211, py 91, cjs 61, mjs 41, js 4. By repo: agent-run 2,714, agent-bridge 1,175,
agent-memory 780, agent-hub 774, agent-pool 785, agent-quota 365, agent-worktree 252, agent-stats 206,
agent-mcp-template 121, agent-mcp-libs 61. No vendor or generated path matched among chunks of 8+ lines (0 skipped);
test files were already `role=test` in the index, the 489 above are test-only files indexed as production.

Neighbours: exact brute force over all 26,047,472 cross-file pairs (no language restriction was needed).
"Other file" = different `(repo, path)`; another revision of the same path counts as the same file.
Top-5 per candidate, kept as unordered pairs that are in the top-5 of at least one endpoint.

| Metric | Value |
| --- | --- |
| Runtime, neighbour search (12 threads, 2 passes) | 2.81 s |
| Runtime, total incl. histogram pass and writing 22,733 pairs ≥ 0.70 | 10.6 s wall, 37 s CPU |
| Peak memory (brute force) | 24.4 MB RSS |
| Runtime, extraction (Python, read-only) | ~2 s |
| Exact normalised-text duplicate pairs dropped (sim ≥ 0.70) | 123 |

## Counts at thresholds (after dropping exact duplicates)

| Threshold | All cross-file pairs | Pairs in top-5 of an endpoint |
| --- | --- | --- |
| 0.85 | 903 | 882 |
| 0.90 | 212 | 212 |
| 0.93 | 68 | 68 |
| 0.95 | 13 | 13 |

Chosen threshold: **0.85** (the curve falls steeply there: 2,768 pairs at 0.80 → 903 at 0.85 → 212 at 0.90).
`candidates.jsonl` holds the top 300 by similarity: 0.984 down to 0.891, 207 same-repo and 93 cross-repo.
Above 0.90 nearly every pair is a top-5 edge, so the cap is what limits the file, not the top-5 rule.

## 10 most convincing pairs (rank in `candidates.jsonl`)

1. #4 `agent-run` `native_tree_cache.rs:754 prune_backup_parents` ↔ `runtime_storage.rs:1055 prune_empty_backup_parents` (0.931) — identical loop removing empty parent directories up to a base, only the name differs.
2. #3 `agent-run` `storage_admin.rs:91 walk` ↔ `supervisor.rs:1474 walk` (0.933) — same budgeted, inode-deduplicating directory walk; one returns the total, the other threads it through an out-parameter. The clearest "same logic, different words" hit.
3. #41 `agent-run` `core/lifecycle/reconcile.rs same_ownership` ↔ `store/reconcile.rs same_ownership` (0.939) — same ownership comparison field by field, different input types.
4. #40 `agent-run` `persist.rs journal_with_error` ↔ `core/lib.rs journal_with_error` (0.939) — same 16 KiB UTF-8-safe chunking loop, async vs sync store.
5. #18 `agent-run` `store/delivery.rs redact_tail` ↔ `core/delivery/mod.rs redact_tail` (0.947) — same secret-marker redaction and tail truncation, constant renamed.
6. #1–5 `agent-run` `agent-run-adapters/src/codex.rs` ↔ `agent-run-core/src/codex.rs` (`managed_roots`, `render_permissions`, `caches`, `system_projects`, `projects_profile`, 0.967–0.984) — a file copied between two crates and then slightly diverged.
7. #19 `agent-bridge` `os/attempt.rs incarnation_at` ↔ `bridge-sdk/attempt_peer.rs incarnation` (0.908) — same boot-id / pid-namespace / Uid-line process identity check written twice (helper names and error text differ).
8. #8, #10 `agent-bridge` `bounded` in `os/attempt.rs`, `bridge-sdk/attempt_peer.rs`, `bridge-protocol/peer_proof.rs` (0.927–0.953) — the same limit+1 file reader in three crates.
9. #6 `agent-bridge` `server/attempt.rs serve` ↔ `server/owner_v2.rs serve` (0.962) — identical strict-decode/fallback/"producer unavailable" request handling for two operation families.
10. #23 `agent-bridge` `claude.rs send_owner` ↔ `owner_only.rs send` (0.905) — same route/epoch/lifecycle check followed by `owner::deliver`; call-id construction differs.

Also noteworthy: the `xtask` code (`standard`, `package`, `add_tool`, `release.rs prepare/wait/publish`,
`upgrade.rs execute`) is forked from `agent-mcp-template/scaffold` into agent-pool, agent-quota, agent-worktree and
agent-stats; these are real duplicates but they are template copies, not independent rewrites.

## Honest precision note — 30 random pairs from the top 300 (seed 20261211, similarity 0.891–0.944)

**17 of 30 look like the SAME LOGIC; 13 of 30 are the same topic only (57%).**

Of the 17, only 5 are genuinely "same logic in different words" (S3, S7, S19, S23, S25); the other 12 are copied
code with small divergences (template forks, or a file split between an adapters crate and a core crate).

The 13 misses have two shapes: (a) a forwarding wrapper next to its implementation (S9, S15, S18), and (b) a trait
stub or signature next to the real implementation, or two sides of one protocol call (S13, S16, S17, S26, S27, S29,
S30). Short functions (8–15 lines) with the same signature dominate this group. The remaining misses are same-shaped
validators for different data (S24, S28).

| # | Rank | Sim | Pair | Verdict |
| --- | --- | --- | --- | --- |
| S1 | 25 | 0.944 | agent-pool `xtask/main.rs add_tool` ↔ agent-stats `xtask/main.rs add_tool` | SAME LOGIC (template copy, `catalog(owner)` diverged) |
| S2 | 39 | 0.939 | agent-pool `xtask standard` ↔ agent-quota `xtask standard` | SAME LOGIC (two extra required files) |
| S3 | 54 | 0.933 | agent-run `storage_admin.rs walk` ↔ `supervisor.rs walk` | SAME LOGIC, different words |
| S4 | 65 | 0.931 | agent-run `prune_backup_parents` ↔ `prune_empty_backup_parents` | SAME LOGIC (identical body) |
| S5 | 73 | 0.928 | agent-memory `curate.rs parse` ↔ `notes/mod.rs parse` | SAME LOGIC shape, different enums (borderline) |
| S6 | 74 | 0.928 | agent-bridge `server.rs record_outcome` ↔ `system_worker.rs record_outcome` | TOPIC (local custody store vs late-outcome event) |
| S7 | 76 | 0.924 | agent-run `core/attempt_binding.rs validate` ↔ `domain/attempt_binding.rs validate` | SAME LOGIC (route validation + worker_uid equality) |
| S8 | 83 | 0.926 | agent-bridge `os/attempt.rs bounded` ↔ `attempt_peer.rs bounded` | SAME LOGIC |
| S9 | 90 | 0.924 | agent-run `release_history_pin_offline` ↔ `release_history_pin` | TOPIC (wrapper that calls the other) |
| S10 | 106 | 0.921 | agent-mcp-libs `scratch.rs owner_writable` ↔ agent-mcp-template `main.rs owner_writable` | SAME LOGIC |
| S11 | 109 | 0.920 | agent-worktree `xtask upgrade.rs execute` ↔ agent-mcp-template `scaffold upgrade.rs execute` | SAME LOGIC (template copy) |
| S12 | 111 | 0.920 | agent-stats `xtask release.rs prepare` ↔ agent-mcp-template scaffold `release.rs prepare` | SAME LOGIC (template copy) |
| S13 | 134 | 0.915 | agent-run `system_launch.rs observe_process` ↔ `system/broker.rs observe_process` | TOPIC (Unsupported stub vs client call) |
| S14 | 136 | 0.913 | agent-run-config `config.rs load_if_changed` ↔ `provider_config.rs load_if_changed` | SAME LOGIC (same digest-gated load) |
| S15 | 149 | 0.911 | agent-pool `consume_original` ↔ `runtime.rs consume` | TOPIC (forwarding wrapper) |
| S16 | 150 | 0.911 | agent-pool `managed_bridge.rs consume` ↔ `runtime.rs consume` | TOPIC (impl vs trait method declaration) |
| S17 | 151 | 0.911 | agent-run `attempt_binding.rs actor` ↔ `attempt_transport.rs actor` | TOPIC (Unsupported stub vs impl) |
| S18 | 156 | 0.911 | agent-pool `rebind_authenticated` ↔ `store.rs managed_rebind` | TOPIC (forwarding wrapper) |
| S19 | 173 | 0.908 | agent-bridge `incarnation_at` ↔ `incarnation` | SAME LOGIC, different words |
| S20 | 179 | 0.907 | agent-run `validated_store` ↔ `validated_root` | SAME LOGIC (identical body) |
| S21 | 182 | 0.906 | agent-quota `xtask package` ↔ agent-stats `xtask package` | SAME LOGIC (template copy) |
| S22 | 183 | 0.906 | agent-pool `xtask standard` ↔ agent-mcp-template scaffold `standard` | SAME LOGIC (template copy) |
| S23 | 188 | 0.905 | agent-bridge `claude.rs send_owner` ↔ `owner_only.rs send` | SAME LOGIC, different words |
| S24 | 206 | 0.902 | agent-bridge `validate.rs validate` ↔ `wire.rs validate` | TOPIC (different fields validated) |
| S25 | 211 | 0.901 | agent-run `xtask/gate.rs cargo` ↔ agent-worktree `xtask/main.rs cargo` | SAME LOGIC, different words |
| S26 | 221 | 0.899 | agent-bridge `server/attempt.rs busy` ↔ `server/producer.rs busy_v1` | TOPIC (one calls the other; hand-built vs typed response) |
| S27 | 244 | 0.896 | agent-hub `client/priority.ts write` ↔ `server/priority.ts write` | TOPIC (HTTP client vs server handler) |
| S28 | 250 | 0.896 | agent-run `catalog.rs from_str` ↔ `types.rs from_str` | TOPIC (account-id vs sha256 validator) |
| S29 | 250 | 0.896 | agent-run `dispatch.rs register_catalog` ↔ `worker_mcp.rs register_catalog` | TOPIC (broker side vs worker side) |
| S30 | 254 | 0.895 | agent-pool `chat.rs owner_call` ↔ `store/chat.rs owner_call` | TOPIC (tool dispatch vs store-level dispatch) |

## Caveats

- One sample of 30; the 57% has a wide margin (roughly ±18 points at 95% confidence).
- The judgement "same logic" includes template-forked code. If the goal is only independent rewrites, precision in
  this sample is 5/30; the rewrites also sit at 0.90–0.93, below the copied code (0.93–0.98).
- A cheap precision gain is visible in the misses: skip pairs where one side only forwards to the other or returns
  `Unsupported`, and raise the minimum length for short signature-heavy functions.
- 8-line functions are small for a 1536-dim text embedding; longer functions would be a cleaner test.
- 7,231 of 66,756 production chunks are candidates. Most functions in this index are split across several chunks and
  have no single whole-function vector, so this measures only what the index already stores.
- The read-only SQLite connection created `index-copy.sqlite-shm` / `-wal` sidecars next to the database; they were
  removed at the end. The database file itself kept its size (1,174,155,264 bytes) and modification time (01:43).
