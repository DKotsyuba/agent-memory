# Judged semantic-duplicate pairs — 300/300

Input: `out/candidates.jsonl` — top 300 by embedding similarity out of 7,231 whole-function candidates
(cross-file, cross-repo). Output: `out/judged.jsonl` — one line per pair with `rank`, `label`,
`confidence` (1–3), `reason`, `similarity`, and the full `a` / `b` refs (`repo`, `rev`, `path`,
`start_line`, `end_line`, `symbol`, `kind`, `ref`).

Every pair was judged from the two code texts only. Conventions were held constant across the set:
xtask/release/packaging code and agent-mcp-template or shadcn UI boilerplate → `template_fork`; thin
core→store delegation, trait declaration vs implementation, stub vs real implementation, and the two
ends of one protocol call → `wrapper_or_stub`; cross-language `Language` trait impls and same-named
methods on different types → `same_topic_only`; parallel-struct validation/encoding algorithms and
identity-guarded cleanup → `same_logic_rewrite`; sibling-crate copies with small edits and vendored
library copies → `near_copy`.

Confidence: 180 pairs at 3, 120 at 2, none at 1.

## Counts per label

| label | count | share |
|---|---:|---:|
| `same_topic_only` | 88 | 29.3% |
| `template_fork` | 85 | 28.3% |
| `near_copy` | 53 | 17.7% |
| `wrapper_or_stub` | 51 | 17.0% |
| `same_logic_rewrite` | 23 | 7.7% |
| **total** | **300** | |

**Precision = (same_logic_rewrite + near_copy) / all = (23 + 53) / 300 = 0.253** (76 real unification
candidates, ~1,617 duplicated LOC in the smaller side of those pairs).

## Counts per similarity band

SLR = same_logic_rewrite, NC = near_copy, TF = template_fork, W = wrapper_or_stub, ST = same_topic_only.

| band | SLR | NC | TF | W | ST | total | precision |
|---|---:|---:|---:|---:|---:|---:|---:|
| ≥ 0.95 | 0 | 8 | 3 | 1 | 1 | 13 | 61.5% |
| 0.93–0.95 | 3 | 14 | 23 | 5 | 10 | 55 | 30.9% |
| 0.91–0.93 | 11 | 19 | 27 | 20 | 18 | 95 | 31.6% |
| < 0.91 | 9 | 12 | 32 | 25 | 59 | 137 | 15.3% |
| **all** | **23** | **53** | **85** | **51** | **88** | **300** | **25.3%** |

Only 13 of the 300 pairs score ≥ 0.95; 137 are below 0.91. Precision is flat at ~31% across
0.91–0.95 and collapses below 0.91 (15.3%), where `same_topic_only` alone is 43% of pairs (59/137).
Similarity rank is a weak relevance signal in this tail.

## 15 best unification candidates

Value = duplicated LOC (smaller side; estimated shared portion for multi-site clusters) × copies in
this sample × cross factor (2.0 cross-repo, 1.5 cross-crate same repo, 1.0 same crate).
Rank values are `#rank` in `judged.jsonl`.

| # | value | candidate (pairs) | where the shared code could live |
|---:|---:|---|---|
| 1 | 368 | Product MCP frontend helpers `list_tools` (#50, #93, #120), `call_tool` (#116, #161, #284), `delivery_options` (#55): 46 LOC × 4 products — agent-pool / quota / stats / worktree `src/main.rs` | A shared MCP server scaffold in `agent-mcp-libs` (or agent-mcp-delivery): version/skew prelude, tools list, call dispatch. |
| 2 | 348 | agent-run codex config helpers: `managed_roots` #1 (46), `render_permissions` #2 (33), `system_projects` #4 (17), `caches` #3 (12), `projects_profile` #5 (8) — agent-run-adapters vs agent-run-core `codex.rs` | Keep one codex module in agent-run-adapters and import it from core (or move it to agent-run-platform). |
| 3 | 261 | `recover_finish` — agent-run-core `lifecycle/reconcile.rs` vs agent-run-store `reconcile.rs` (#99, 87/123 lines) | One finish-recovery state machine in agent-run-store; core passes observed process evidence in. |
| 4 | 244 | `forbidden_interpreter` blocklist — bridge-protocol vs agent-pool `peer_proof.rs` (#282, 61/61, ratio 0.995) | bridge-protocol owns the interpreter blocklist; agent-pool imports it. |
| 5 | 210 | `native_owner::prepare` v1 vs v2 — agent-run-adapters (#16, 105/199 lines) | Extract the socket-setup scaffold (private dir, 0600, dev/ino guard, mpsc) and retire v1. |
| 6 | 198 | server `serve` preamble (strict decode / producer-unavailable dispatch) — bridge-adapters `attempt.rs` vs `owner_v2.rs` (#6, 99/273) | Shared dispatch preamble helper in bridge-adapters. |
| 7 | 195 | bridge value helpers: `decode_component` #146 (20), `sha256_reader` #145 (14), `NativeAddress::parse` #165 (14), `validate` #132 (8), canonical string #260 (9) — bridge-core `types.rs` vs bridge-protocol `values.rs` | bridge-protocol as the single value codec; bridge-core imports it (or a small bridge-values crate). |
| 8 | 132 | Ownership-safe fs helpers: `remove_owned_tree` #69 (15), `prune_backup_parents` #65 (15), validated store/root #179 (14) — agent-run-core / platform | One fs-ownership module in agent-run-platform. |
| 9 | 117 | Pace projection `paceForecast` #63 (21) and `reserveLine` #95 (18) — agent-hub `src/web` vs `terminal` | Shared pace-view module consumed by both frontends. |
| 10 | 108 | Owner-send handoff (call-id, epoch/lifecycle gate, `owner::deliver`) — bridge-adapters `codex.rs` / `claude.rs` / `owner_only.rs` (#87, #188; ~36 shared lines, 3 sites) | Shared owner-deliver helper in bridge-adapters. |
| 11 | 108 | `Manifest::validate` — vendored copy agent-worktree `family-delivery` vs agent-mcp-libs `agent-mcp-delivery` (#218, 27/27) | Path-depend on agent-mcp-delivery instead of vendoring the file. |
| 12 | 105 | Budgeted inode-dedup directory `walk` — agent-run `storage_admin.rs` vs agent-run-core `supervisor.rs` (#54, 35/38) | One budgeted walker in agent-run-platform. |
| 13 | 93 | `redact_tail` — agent-run-store `delivery.rs` vs agent-run-core `delivery/mod.rs` (#18, 31/31) | Shared redaction helper in agent-run-domain. |
| 14 | 90 | attempt-binding route/uid `validate` family — core vs domain `attempt_binding.rs` (#62, #76, #117, #128, #176, #180; ~10 shared check lines, 6 validators) | One `validate_routes` / worker-uid-equality helper in agent-run-domain. |
| 15 | 84 | `journal` / `journal_with_error` — agent-run-core `persist.rs` vs `lib.rs` (#40, #58; 23+19) | One journal module in agent-run-core. |

Runner-ups: `signal_descendants` #94 (20×2×2 = 80, exact cross-repo copy agent-quota vs
agent-run-platform), `isolated` #203 (72), minijinja `response::new` #198 (64), `busy`/`busy_v1` #221
(60), `hook_block` #133 (~56), `managed_tool_name` #27 (56), `bounded` #10/#83/#190 (~45).

## Would a simple pre-filter help?

**Size-based filters do not work.** The smallest side in the whole set is 8 lines, so the finest
useful threshold already discards 41 pairs, and real and false candidates have the same size
distribution:

| drop if smaller side < N lines | pairs dropped | non-precision dropped | real (SLR+NC) lost | precision after |
|---:|---:|---:|---:|---:|
| 10 | 41 | 28 | 13 of 76 | 0.243 |
| 12 | 65 | 46 | 19 of 76 | 0.243 |
| 15 | 120 | 83 | 37 of 76 | 0.217 |
| 20 | 169 | 118 | 51 of 76 | 0.191 |

Template forks and wrappers are not small, and many genuine duplications are small helpers, so line
count does not separate the classes.

**"Pure call forward" is not detectable by a simple test.** 51 pairs (17% of all, 23% of the 224
non-precision pairs) are `wrapper_or_stub`, but a textual test "the smaller body calls the other
side's symbol" flags 268/300 pairs, including 61 of the 76 real ones — because same-named siblings
(self/parallel `validate`, `drop`, `serve`) match trivially. Isolating forwards needs real
call-graph/delegation analysis, not line or call-text heuristics, and would remove at most ~51 of 224
false positives.

**A path-based exclusion is the one free win.** Excluding template machinery — either path contains
`/xtask/`, or either repo is `agent-mcp-template` — removes 81 pairs (80 `template_fork` + 1
`same_topic_only`), loses **0 of 76** real candidates, and raises precision from 0.253 to
**0.347** (76/219). This is recommended as a hard pre-filter for the unification backlog, because
template-generated forks are intentional. The 5 remaining template forks are 3 shadcn dialog
wrappers (#121, #251, #256) and 2 generated per-tool handlers (#147, #279), also excludable by path
(`components/ui/`) if desired.

**Similarity thresholds are counterproductive.** Cutting at ≥ 0.91 raises precision to 0.337 but
discards 21 of 76 real candidates (28%); ≥ 0.93 gives 0.368 but loses 51 real. The band table shows
why: precision is flat at ~31% across 0.91–0.95, so only a cut near 0.95 would help, and it would
leave just 13 pairs.

After the xtask/template exclusion, the 143 residual non-precision pairs are `same_topic_only` 87,
`wrapper_or_stub` 51, `template_fork` 5. The dominant residual noise is "same topic, different
type/language": 25 cross-language `Language` trait impls, 13 different-struct `validate`s, 9
enum/constructor shape matches, 7 newtype `from_str`s, 34 other. That is not addressable by any size
filter — it needs type/trait-aware grouping (e.g. one `analyze`/`resolve`/`manifest` per `Language`
impl is by design) or human review of the top-value list above.
