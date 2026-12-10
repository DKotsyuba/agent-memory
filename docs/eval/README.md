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
