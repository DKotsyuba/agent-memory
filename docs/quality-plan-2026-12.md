# Memory quality plan, December 2026

Status: proposal for an owner decision on notes 29 (chain recall) and 31 (fresh search
latency). Both need a new dependency, an external service or a measurement fix before
code changes can be judged. The other notes of the same batch (27, 28, 30) were resolved
in code and are summarized at the end for context.

All numbers come from a private copy of the agent-mcp workspace index (10 repositories,
1721 files, 105k chunks, 205k graph nodes, 470k edges) taken on 2026-12-10, measured with
the 0.8.11 code plus this branch, on dobi (12 cores, load average 4–10 from other agents).

## 1. Chain recall (note-29)

### Baseline

`agent-memory eval` with `agent-memory-design/eval/dev-set.verified-hops.json` (40
questions, 70 typed hops: 51 `calls`, 9 `serves socket-op`, 4 `serves http-route`,
3 `translates`, 2 `references`, 1 `serves observer`):

| Metric | Covered / gold |
|---|---|
| Chain, exact typed hops in the compact paths | 4 / 70 |
| Chain, hops whose two files are connected | 15 / 70 |
| Trace from the first seed | 2 / 70 |

Failure causes reported by the evaluator: chain `edge_missing` 33, `wrong_start_seed` 16,
`beam_or_ranking_pruned` 15, `reachability_budget` 2.

**The gold anchors have drifted.** The DEV gold was written against the 2026-12-07
snapshot with line ranges only. Several anchors now point at different code. For example,
the gold span `agent-quota src/service.rs:3299-3313` now lies inside the test
`identity_and_title_are_published_on_both_snapshots_only`, and `agent-hub
server/src/redeem.ts:91-116` now covers three local bindings. Many of the 33
`edge_missing` failures are therefore anchors that miss the declaration they used to name,
not edges the graph lacks. The 13/70 in note-29 was measured when the gold was fresh. The
4/70 above cannot be compared with it.

Graph headroom, from the same index:

- 49.5k resolved `calls` edges, 89.8k unresolved call observations: 88.0k "no indexed
  target" and 1.8k "ambiguous target".
- 32.7k of the unresolved calls name a symbol that exists in the same repository
  (generic names such as `new`, `from`, `len`, `get` excluded): 25.6k Rust, 3.5k
  TypeScript, 1.0k TSX, 0.5k Python, 0.4k JavaScript. This is an upper bound. Most are
  method calls on a receiver whose type the resolver does not know.

### Options

| # | Option | New dependency | Expected gain | Cost and risk |
|---|---|---|---|---|
| 0 | **Re-anchor the DEV gold**: anchor each gold span to a symbol (`repo`, `path`, symbol name) or pin it to a commit the index keeps. Re-run the 70 hops. | none | Makes every later change measurable. | About half a day. The 40 questions must stay unchanged. Only the anchors move. |
| A | **Scoped resolver improvements** using existing tree-sitter facts. Break ties among ambiguous targets by same file, then module path (`crate::a::b` → `src/a/b.rs`), then the primary revision, then production over test. Type receivers from local facts: `self`/`Self`, typed parameters, `let x = Type::new(..)`/`Type { .. }`, TS `this` and typed parameters. | none | Up to the 1.8k ambiguous calls plus part of the 32.7k same-repo misses. The share of the 51 gold `calls` hops this recovers is unknown until 0 is done. | 2–4 days per language. Wrong edges pollute chains, so each heuristic needs a precision check on a sample (target ≥ 95 %) and its own reason label in `unresolved_links`. |
| B | **Exact indexes from language servers**: rust-analyzer `scip` for Rust, `scip-typescript` (tsc) for TS/TSX. Import occurrences as `calls`/`references` edges keyed by exact symbol, behind the existing language trait (RUST-PLAN "Later option"). | `scip` crate + protobuf, or the external `scip` CLI with JSON output; rust-analyzer, Node and TypeScript on the host | Near-exact call and reference edges for Rust and TypeScript, which hold 66 of the 70 gold hops' endpoints. Expected to remove most real `edge_missing` failures. | rust-analyzer runs build scripts and proc macros, so it executes repository code. It must run sandboxed, off the refresh path, per changed repository and revision. Indexing takes about 1–3 min and 1–3 GB RAM per large repository (agent-run), so it cannot fit the 10 s refresh and has to be an asynchronous enrichment that publishes later. Adds toolchain pinning and failure handling. |
| C | **Chain ranking**: start seeds and beam width (31 of the failures are `wrong_start_seed` or pruning). | none | Unknown until 0. Independent of A and B. | Small code change. Risk of longer, noisier chain lines, so it needs the precision metric next to recall. |

**Recommendation.** Do 0 first; without it, no chain change can be judged. Then C and
the ambiguity tie-breaks of A, which are cheap and can be reverted. Take on B only if
`edge_missing` still accounts for more than about a third of the re-anchored hops. If B
goes ahead, ship it as an out-of-band enrichment with its own sandbox rather than as part
of refresh.

No chain change was made in this branch: without re-anchored gold, a resolver change could
not be shown to help or to keep precision.

## 2. Fresh search latency (note-31)

### Baseline

CLI `search --stdin` over the 40 DEV questions, fresh query embeddings
(`text-embedding-3-small`, 1536 dims, HTTP/2 to api.openai.com):

| | p50 | p90 |
|---|---|---|
| Hybrid search, total | 169.7 ms | 191.8 ms |
| of which the embedding request (`embedding_ms`) | 131.6 ms | 155.2 ms |
| BM25-only search | 66.7 ms | 106.9 ms |
| Answer page with fresh embedding (`eval`, `answer`) | 166 ms | 183 ms |

The RUST-PLAN target (search ≤ 0.4 s p50 including the network embedding) is met.
Note-31 asks whether to go below it. About 75–80 % of a fresh search is the provider
round trip. The local part is about 40 ms on top of an embedding, or about 65 ms with BM25
alone. The resident already overlaps lexical retrieval with the embedding request and
caches exact repeated queries.

### Options

| # | Option | New dependency | Expected latency | Cost and risk |
|---|---|---|---|---|
| A | **Local OpenAI-compatible embedding server** (llama.cpp `llama-server --embedding`, Hugging Face text-embeddings-inference, or Ollama) with a small model such as `bge-small-en-v1.5` (384 d), `nomic-embed-text-v1.5` (768 d) or `gte-small`. The provider already accepts literal loopback HTTP (`base_url = "http://127.0.0.1:PORT/v1"`), so this needs no code change. | None in the crate. A sidecar service on the host. | About 5–20 ms per query on CPU, so fresh search p50 about 45–75 ms. | One full re-embed when the fingerprint changes: 105k chunks at an estimated 100–500 chunks/s on CPU is about 4–18 min. Retrieval quality may drop, so the switch is gated on the DEV eval (span hit@5, answer gold lines) being no worse. The sidecar adds 0.3–1.5 GB RAM, an extra service to run and monitor, and needs a decision on fallback when it is down. Removes per-token API cost and the dependence on the network. Credential handling for keyless loopback providers must be checked before rollout. |
| B | **In-process ONNX** (`ort` + `tokenizers`) with the same models. | Yes: ONNX Runtime native library (tens of MB) and tokenizers. | About 3–10 ms per query. | Larger binary and packaging (native library per target), model files to ship and verify, CPU use inside the resident. Same re-embed and quality gate as A. |
| C | **Stay on the OpenAI provider.** Keep the warm connection and the exact query cache. Optionally request fewer dimensions (smaller index and vectors, no latency gain). | none | Unchanged, about 170 ms p50. | None. Latency stays network-bound. |
| D | **Lexical first page when the embedding is late**: answer from BM25 and facets if the vector has not arrived after a short deadline. | none | Bounded by the deadline (for example 80 ms). | Quality drops exactly for the questions that needed the vector. The page varies with network timing, which also makes evaluation noisy. Not recommended. |

**Recommendation.** If lower latency matters to the owner, trial A on a private index
copy with two candidate models. Compare the DEV eval and latency, and adopt only if search
and answer metrics stay within noise. B is the same idea with an in-process dependency;
consider it only if a sidecar is unacceptable. Otherwise C: the current latency already
meets the plan target.

## 3. Context: notes resolved in this branch

- **Note-30, refresh of one repository.** 27.5 s → 9.0 s build time (median of three
  paired release runs; process wall time 28.1 → 9.4 s) for an incremental refresh of the
  whole workspace on a private copy of the live index. Peak memory during the refresh
  rises from 0.73 to 1.24 GB. Every graph table, chunk binding and refresh stamp stays
  byte-identical to the 0.8.11 build. The remaining time is dominated by:
  - source collection, 1.3 s, of which about 0.7 s is Agent Run answer verification
    through `agent-run answer` subprocesses;
  - tree-sitter parsing, about 1.8 s CPU-parallel;
  - single-writer SQLite staging of candidate nodes and spans (declaration 1.2 s,
    history 0.8 s, links 0.6 s);
  - chunk staging, 0.5 s;
  - publication, 0.9 s.

  The next structural step would be per-repository reuse of parse results (an
  in-process facts cache keyed by blob digest in the resident) and a candidate graph that
  stays entirely in memory. The latter needs the post-index consumers (work links, note
  projection, note anchor checks) to read the candidate without SQL.
- **Note-27, first search answer size.** On DEV, three numbered refs within 2.4 KiB beat
  five: the average page fell 3419 → 2970 bytes with more gold lines (144 → 149) and the
  same 15/40 questions with gold evidence. A 0.5.0-like compact page (about 1.6 KB) loses
  3 of those questions and 90 gold lines. The remaining components (definitions,
  bridging path, second window, related lines) cost 65–115 bytes each and add no DEV gold
  lines. They target replay cases (constants, bridges) that DEV does not exercise, so
  they stay. Whether the page pays off in agent calls still needs the agent benchmark
  harness.
- **Note-28, Q3/Q9/Q10.** Two local defects fixed. A facet whose symbol was shown under
  another seed was reported missing, with a follow-up search suggested; this occurred on
  the Q3-like question. Related callees were listed without their names; on the Q10-like
  question the `publish` callee now reads ``calls `publish` …``. The Q9 "startup clock
  origin" could not be located without the original question or answer key. It remains
  open.
- **Note-28, Q9 "startup clock origin" (2026-12-11, branch fix/mem-q9).** Diagnosed on a
  private copy of the live index with 0.8.12; no code change, see section 4.

## 4. Q9 "startup clock origin": why search misses it

The original benchmark wording and key are not in this repository, so three readings of the
phrase were checked. The one with code behind it is the startup clock of an agent-run
**managed service**: its origin is `managed_service_generations.created_at`, and the
readiness timeout is `now() - created_at >= startup_timeout_seconds`. True answer refs at
`agent-run@799bffb4139d`:

- `crates/agent-run-store/src/managed_services.rs:202-215`: the `Create` action inserts the
  row with `created_at = at` (the origin is established here).
- `crates/agent-run-core/src/managed_services.rs:50-51`: `created_at`, "Admission time of
  this generation, in Unix seconds".
- `crates/agent-run-core/src/managed_services.rs:761` and `:698`, `:948-949`: the timeout
  and probe budget are measured from it.

Two neighbours use the same words for other things and compete for the same query:
`crates/agent-run-store/src/lib.rs:855-899` (`startup_deadline_at = at + deadline_seconds`,
the execution startup owner) and `crates/agent-run-platform/src/process.rs:283-332` (`BootClock`,
`boot_clock`, `read_boot_clock`: boot time and tick rate behind process birth times).

### Reproduction

Three Q9-like questions with gold on the refs above, run with `agent-memory eval` on the
private index:

| Question | Gold file rank | Gold lines in the answer page |
|---|---|---|
| "Where is a managed service's startup clock origin established?" | 6 | 0 / 21 |
| "the startup clock origin" | not in the top 10 | 0 / 7 |
| "startup clock origin: which timestamp a service's startup timeout is measured from" | not in the top 10 | 0 / 9 |

### Causes, in order of weight

1. **Query vocabulary.** The code never says "clock" or "origin". It says `created_at`,
   "Admission time" and `startup_timeout_seconds`. The phrase belongs to the benchmark and
   to notes, not to the source, so neither the lexical nor the vector match is strong. This
   is the main cause and it is not a ranking defect.
2. **Transcripts quoting the phrase.** For the two keyword forms the first two seeds are
   agent-turn chunks `ag-turn-194efc…` and `ag-turn-970b743…`, then `note-28`: earlier
   memory sessions that contain the words "startup clock origin". A bare keyword query is
   not a `code_query`, so production code gets no tier over them, and an orchestrator turn
   gets the 1.10 multiplier (`search.rs`, `retrieve`). Each replay of the question adds
   more such chunks.
3. **Equal-weight fusion on common words.** The lexical expression is an OR of the terms.
   For the natural question the five seeds above the gold are exact-word matches:
   `current_unix_millis` (agent-bridge `bridge-core/src/service.rs:2238-2243`, "clock"),
   `ClaimStartup` (`ops/payload.rs:385-396`, "startup"), `BootClock` and `boot_clock`
   (`process.rs:283-290`, `:325-332`), and an unrelated `managed_state.rs:1408-1536`
   ("managed"). The right chunk arrives sixth, outside the default page of three refs.
4. Not chunking, not a missing symbol: the gold spans are indexed as their own refs and
   rank when found.

### What was tried

Semantic weight 1.2 instead of 1.0 for plain-language code questions (`prefer_code` and no
identifier in the query), one line in `search.rs`. Result on the same index: the gold left
the top 10 for the natural question, and DEV fell (file hit@5 0.800 → 0.775, hit@10 0.950
→ 0.925, span hit@10 0.725 → 0.675, answer gold lines 149 → 144; chain hops covered 4 → 5).
Reverted. The DEV set does not distinguish the two weights at the noise level, so this
direction has no support.

### Proposal

| # | Step | Where | New dependency |
|---|---|---|---|
| 1 | Get the original Q9 wording and key from the benchmark and confirm which reading is meant (managed service `created_at`, execution `startup_deadline_at`, or `BootClock`). Until then no change can be verified. | benchmark owner | none |
| 2 | Add a Q9 case to the held-out draft with `symbol` and `anchor_rev`, and write it in words the code uses as well as in the benchmark's words. | `docs/eval` | none |
| 3 | Stop transcripts from leading a bare keyword query: for a query that is neither a rationale, status nor notes query, put conversational turn roles below the tier of code and documents, and drop their 1.10 multiplier. Untested. It changes history search, so it needs the frozen held-out set and a check that replay questions which are answered by turns still pass. | `search.rs` `retrieve` | none |
| 4 | Map the question onto code vocabulary before retrieval (a small curated noun-to-identifier table per workspace, or a model-written facet). A general solution needs a language model call per query, which is a new dependency and adds latency. | query side | table: none; model: yes |

Recommended order: 1, then 2, then 3 measured on 2. Step 4 only if the benchmark shows
that vocabulary, not ranking, costs most questions.
