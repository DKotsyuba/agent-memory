# Evaluation sets

`agent-memory eval SET.json` reads a JSON array of questions. Each question has `id`,
`type`, `question` and `gold` spans (`repo`, `path`, `start_line`, `end_line`, optional
`role`). Optional `hops` name typed edges between gold spans. The evaluator ignores the
other fields used here: `symbol`, `anchor_rev` and `key_facts`.

The development set (40 questions) and its verified-hop variant live in
`agent-memory-design/eval/`. The 12-question agent benchmark keeps its answer keys outside
this repository and is not used here.

## `heldout-2-draft.json` (unverified draft)

Draft of the second held-out set requested in note-32. **Status: unverified. Do not use
it to tune or to report held-out results.**

- 8 questions: 6 code location, 1 impact, 1 decision rationale. Hub terminal (2), Quota
  forecasting (1), Bridge replay origins (1), the memory service itself (4). The topics
  avoid the DEV set and the benchmark's Q3 (Hub initial task) and Q10 (Bridge unknown
  outcome) areas.
- Every gold span names its `symbol` and the indexed commit it was read from
  (`anchor_rev`), so it can be re-anchored when line numbers drift. Line-only anchors
  drifted in the DEV set (see `docs/quality-plan-2026-12.md`).
- **Not independent.** The agent that tuned the first search page (feat/mem-quality,
  2026-12-11) wrote it after its changes, partly from code it had just seen through
  memory search. Its first run is therefore optimistic: span hit@5 0.875 and answer-page
  gold recall 0.39. It cannot stand in for a held-out score.

Before freezing it:

1. Have an author who has not tuned retrieval review every question and gold span
   against the code at `anchor_rev`, and replace questions written in the code's own
   vocabulary.
2. Add cross-project chains with typed `hops` (Hub → service, Run → Stats, Pool → Bridge),
   which make up most of the agent benchmark, so the set covers chains as DEV does.
3. Grow it to at least 20 questions, freeze it in `agent-memory-design/eval/`, and record
   its digest. Then evaluate each release once against the frozen copy.

## `heldout-2.json` (independent set, unverified)

Second held-out set requested in note-32. **Status: unverified. Review it before use; do
not report held-out results from it yet.**

- 30 questions, 47 gold spans and 4 typed hops: 18 code location, 6 cross-file,
  3 cross-project chain, 2 cross-repository and 1 call chain. The chains cover
  Run → Quota (`serves`), Pool → Run (`serves`), Hub → Stats (`serves`) and the
  Stats socket → task validation (`calls`).
- Written 2026-12-11 by deepseek-v4.1-flash (Tier D, `opencode-go`), a different model
  family from the draft's author. It did not read `heldout-2-draft.json` or the DEV
  questions; topics and gold were found with plain `git show` and file reads, not with
  `memory_search`.
- Every gold span records the indexed commit it was read from (`commit`, repeated as
  `anchor_rev`), its `symbol` and the question's `key_facts`, so anchors can be checked
  and moved when lines drift. The evaluator ignores `symbol`, `anchor_rev` and
  `key_facts`.
- The commits are the workspace index's primary revisions, so the spans match the
  indexed chunks. Each span was confirmed to lie inside one indexed chunk, and each hop
  was confirmed against a graph edge between the declared spans.
- It still needs an independent review against the code at `anchor_rev` and a freeze in
  `agent-memory-design/eval/` with a recorded digest (steps 1 and 3 above) before it can
  serve as a held-out score.
