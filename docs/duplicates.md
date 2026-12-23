# Duplicate code and search hooks

## Duplicates

`agent-memory duplicates` reports identical pieces of code in different places, without
changing anything. It compares the files of the indexed snapshot (not tests, vendor or
generated files) after removing comments and whitespace, so copies that differ only in
layout are found; renamed identifiers are not. Blocks shorter than `--min-lines` (default
6) are ignored, `--cross-repo` keeps only blocks that appear in two or more repositories.
A private index is read through the resident, like `search`.

```bash
agent-memory duplicates [--cwd DIR] [--workspace NAME] [--min-lines N] [--cross-repo] [--json]
```

```text
Duplicates of workspace atlas: 2 groups, 1 across repositories; blocks of 6+ lines; 6 files compared.
1. 2 copies, 25 lines duplicated in total, cross-repo
   12 lines  alpha@a1b2c3d:src/calc.rs:1-12
   13 lines  beta@9f8e7d6:src/title.rs:3-15
   Hint: ...
```

Groups are ranked by total duplicated lines. The same text is the socket method
`duplicates` that the CLI uses; it is a CLI-only tool, not offered as an MCP tool. A long
report ends in a cursor for the next page (pages end between two groups, and the structured
result of a page lists its groups), and `--json` prints every group with all refs.

`--mode renamed` also finds blocks that differ only in identifier names and literals.
`--mode near` finds pairs of whole functions and methods (the index's symbol chunks of code
files; SQL, schemas, markup, styles and data files have none) that differ in a few lines:
at least `--similarity` percent alike (default 85) after renaming, of at least
`--min-lines` normalized lines (default 8 in this mode), each group with its similarity and
the lines that differ. A pair is left out when the exact or renamed report already holds
it: when one run of equal renamed lines covers at least 80% of both functions.

```
Duplicates of workspace atlas: 1 groups, 0 across repositories; functions of 8+ lines (near mode: names and literals ignored); 6 files compared.
1. 2 copies, 48 lines duplicated in total, in repo alpha, 91% similar, 2 lines differ
   24 lines  alpha@a1b2c3d:src/weight.rs:1-24
   24 lines  alpha@a1b2c3d:src/mass.rs:1-24
   Hint: near mode: same code up to a few lines; compare the two and extract one function, or accept the copy.
```

The mode is the `mode` argument of that socket method
(`exact`, `renamed`, `near`; `similarity` in percent). Near mode compares whole functions,
so a short function where one of eight lines differs is less alike than a long one; raise
`min_lines` to see only larger functions, or lower `--similarity` to 50.

### Duplicate views for the Hub

The Hub's Memory → Duplicates view reads four more socket methods. They are not MCP tools;
agents keep only the CLI. Each answers one page (text plus `data`) under the 64 KiB frame;
lists continue with the returned `cursor`. A refusal is a page whose `data.error` names it.
State is kept in `duplicates.sqlite` next to the index.

- `duplicate_summary {history?}`: the exact, renamed and near counts the resident computes
  after each index refresh, off the refresh worker, and stores with the time. They are
  recomputed only when the indexed code changed (a digest of the code chunks); otherwise
  only `checked_at` moves. `data.summary` holds `total`, `cross_repo` and `repos` (per
  repository: groups with a copy in it), each `{exact, renamed, near}`, plus `computed_at`,
  `checked_at` (Unix seconds), `seconds`, `files`, `min_lines` (6), `near_min_lines` (8)
  and `similarity` (85). `renamed` counts the renamed groups whose copies are not all
  identical; identical ones are `exact`. `data.history` lists up to `history` entries
  (default 30, at most 100; 200 are kept), newest first: `{computed_at, exact, renamed,
  near, cross_repo}`. `summary` is `null` before the first computation. All three counts
  come from one load of the files: 1.6 to 1.9 s on agent-mcp.
- `duplicate_candidates {corpus?, limit?}`: semantic candidate pairs from the stored
  embeddings, most similar first. `corpus` `code` (default) compares whole functions and
  methods of production code of 8+ lines; `docs` compares documentation sections, agent
  notes and the sections of note documents (`note-N#slug`) of 300+ bytes (changelogs
  excluded; the note chunk and the sections of one document count as one file). Exact cosine brute force over all units; a pair
  is kept when it is among the 5 nearest units of one end and has a cosine of at least 0.85.
  Pairs within one file, pairs whose texts are equal after whitespace (the exact report's),
  tests, vendored code and template machinery (`xtask/`, `scaffold/`, `components/ui/`,
  repositories named `*-template`) are left out. The prototype measured precision flat at
  about 31% over 0.91-0.95, so the threshold only bounds the set. `data`: `model`,
  `threshold`, `top_k`, `units`, `found`, `total` (at most `limit`, default 300, 1 to 1000),
  `offset`, `pairs` (`rank`, `similarity`, `cross_repo`, `a`/`b`: `reference`, `repo`,
  `path`, `name`, `lines`) and `more`. Computed once per index generation and cached:
  3.5 s for 6,599 functions and 0.75 s for 1,664 documentation chunks on agent-mcp.
- `duplicate_check_start {corpus?, limit?}`: starts the semantic check. The default is code.
  Set `corpus` to `docs` for documents or `all` for one resumable check of both
  sets on one index snapshot. The limit applies independently to each set.
  Code and document pairs have distinct rubrics and are never compared across
  sets. Either set may be empty. Only two empty sets refuse a combined start.
  For each selected set the service takes the top
  `limit` candidates (default 300, at most 600), splits them into batches of at most 75 pairs
  (fewer when the texts are long; each side is cut to 60 lines and 3,000 bytes) and admits
  one Agent Run job per batch through `agent-run start-batch` of the workspace's `[run]`
  configuration (`binary`, `home`, `broker_socket`). Each job runs with the read-only
  `review` profile in the workspace root. The task carries the rubric and asks for one JSON
  object in the finish summary; no `output_schema` is sent, because Agent Run accepts it
  only for the claude-code harness and the default chain starts with `opencode-go`. The
  resident reads the labels from the answer text (bare, fenced or after other text) and
  drops unknown labels and pair numbers. It returns
  at once with `data.check`; the resident polls the agents (every 20 s, for at most 3 h) and
  resumes an unfinished check after a restart. At most one check per workspace is active:
  a second start returns `error: "busy"` with the active check. The model comes from
  `[agents]` (below). When Run refuses a start with a typed error (quota exhausted, model
  unavailable, cooldown, invalid request), the next model of the chain is tried; an
  admission with an unknown outcome (`BatchOutcomeUnknown`, `RuntimeError`, `IOError`,
  `StorageError`, an unreadable reply or a call over 120 s) stops the check rather than
  start the work twice. Each `agent-run` call is bounded to 120 s.
  Refusals: `disabled` (no `[agents]` section, the job is not enabled, or no model is
  allowed), `unavailable` (no Run support), `no_candidates`, `busy`. Only the service UID
  and `[service] duplicate_check_uid` may call it; other peers get the error
  `unauthorized`. Nothing starts a check but this method. Before each admission the
  model is checked against the workspace's current `[agents]` chain and allowlist: a check
  recorded under an older configuration and resumed after a restart records a refusal for
  every model no longer allowed (and fails when none is) instead of starting it.
- `duplicate_check {label?}`: the latest check and one page of its labelled pairs.
  `data.check`: `id`, `corpus`, `status` (`starting`, `running`, `done`, `failed`),
  `started_at`, `finished_at`, `models` (the chain), `pairs`, `batches`, `labelled`,
  `counts` per label, `precision` ((`same_logic_rewrite` + `near_copy`) / labelled),
  `agents` (`agent_id`, `batch`, `pairs`, `model`, `status`, `error`), `refusals` and
  `error`. `data.results`: `rank`, `similarity`, `cross_repo`, `a`, `b`, `label`,
  `confidence` (1 to 3) and `reason`; `label` filters them. `check` is `null` before the
  first check. `data.supports_combined` advertises the combined start.
  `data.completed_by_corpus` reports the latest successful summaries keyed by
  `code` and `docs`, including legacy jobs. A missing result is null. A check
  that returned labels for only one nonempty set preserves the previous result
  for the other. Each result pair reports its corpus. A combined check reports
  aggregate totals and the same job timestamps on both summaries.
  `data.last_completed` is the newest check that finished `done`, in the same
  shape as `check` (the same check when the latest is done; `null` before one): it stays
  while a later check runs or fails or a start is refused. Checks are never deleted.
  `data.can_start` is `true` only when the caller may start a check (see
  `duplicate_check_start`), the job is enabled and leaves an allowed model, Run support is
  built in and no check is active. Reading never starts or records a check.

The review labels are:
`same_logic_rewrite` and `near_copy` are real unification candidates, `template_fork`,
`wrapper_or_stub` and `same_topic_only` are not. The documentation corpus uses the same
labels with wording for text.

The semantic check is the Run job `semantic_check` of the workspace `[agents]` section (see
"Agent jobs and model choice"): it runs only with `[agents.jobs.semantic_check] enabled =
true`, and its built-in chain is the default one (`opencode-go/deepseek-v4.1-flash:max`,
then `glm/glm-5.4:low`). A workspace that may only use some providers lists them in
`allowed`. The exact, renamed and near summary needs no model and is always computed.

## Session and search hooks

`agent-memory hook context --host claude|codex` wires this into a host without shell glue.
It reads the hook JSON from stdin (`cwd`, `session_id`, `hook_event_name`) and prints the
`hookSpecificOutput.additionalContext` envelope that `agent-quota hook context` uses:
`SessionStart` (startup, resume, compact or clear) delivers the full brief, and
`UserPromptSubmit` a workspace's counts line only when its digest differs from the last
line this hook printed for that workspace in the session. The digest names the workspace,
not its totals, so a line is printed once until the next `SessionStart`, however the totals
change. Moving between an overview and one of its workspaces therefore does not repeat a
line, and an overview prints only the lines not yet shown and the `More:` pointer. The record is a private JSON file (mode
0600) at `$XDG_STATE_HOME` or `~/.local/state`, `/agent-memory/hooks/<session_id>`, pruned
after seven days. The hook never fails: any error prints nothing and exits 0, within two
seconds.

```json
{"hooks":{
  "SessionStart":[{"hooks":[{"type":"command","command":"agent-memory hook context --host claude"}]}],
  "UserPromptSubmit":[{"hooks":[{"type":"command","command":"agent-memory hook context --host claude"}]}]
}}
```

`agent-memory hook search --host claude|codex` handles tool events. When a
`PreToolUse` or `PostToolUse` event shows a grep (the `Grep` tool, or a `grep`/`rg`
command of a shell tool) over files inside an indexed repository, it prints one line
suggesting `memory_search` (and `memory_show` for nearby lines): at most once per
session and workspace, as context only, never blocking the tool. Paths outside every
indexed repository, a workspace without an index, a plain `grep` of standard input and
a session without an id stay silent. When `.agent-memory` belongs to the memory service
and the hook's user cannot read it, the resident decides over its socket, as for `hook
context`: without a reachable resident the hook stays silent. The same greps feed a local
miss log,
`agent-memory/hooks/misses.jsonl` under `$XDG_STATE_HOME` (default `~/.local/state`):
the hook's own per-user state directory, writable where the workspace's `.agent-memory`
belongs to the memory service user. One JSON record per nudge, and per grep that
follows a `memory_search`, `memory_show` or `memory_pack` call of the same session
(`kind` `nudge` or `fallback`, timestamp, workspace, repository, `indexed`, tool,
pattern, paths and the preceding memory call; patterns and queries are redacted and
cut to 200 characters). It is recorded on `PreToolUse` only, so a host that registers
both events logs one grep once; `PostToolUse` may still carry the hint. The file is
mode 0600, at most 256 KiB with the oldest half dropped, in a mode 0700 directory.
Nothing leaves the machine. The per-session state is a private file next to the miss
log, pruned after 7 days; the log itself is never pruned by age.

```json
{"hooks":{
  "PreToolUse":[{"hooks":[{"type":"command","command":"agent-memory hook search --host claude"}]}],
  "PostToolUse":[{"hooks":[{"type":"command","command":"agent-memory hook search --host claude"}]}]
}}
```
