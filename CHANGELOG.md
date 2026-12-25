# Changelog

## Unreleased

- Rust 1.101.0 builds and checks the project. New dependency releases are resolved
  only after they are a week old. Unused dependencies fail the lint check. Release
  binaries no longer contain build machine paths.

## 0.8.65

- A memory job no longer tries its next model after an unclear Agent Run error such as `RuntimeError`, `IOError` or `StorageError`: Run may already have started the agent, so a second one could run in parallel. The start is now repeated once under the same request id, which returns the agent if it exists. If the answer stays unclear, the job is recorded as failed.

## 0.8.64

- Nightly consolidation no longer stops when the archive holds rows whose policy pin was removed or replaced. `prepare`, `complete`, `promote`, `review` and `owner_apply` work on visible rows only. They are still refused when a hidden row was already frozen into a cycle.
- The nightly notes cleanup can write again in workspaces that do not index Agent Run. Its ordinary batches were not marked as the scheduler's, so every change was refused with `the caller does not own this vacuum execution`.
- A nightly cleanup whose agent failed or ended blocked is recorded as `failed` with stage `agent`, not as `finished`.

## 0.8.63

- Remove `agent-memory hook context`, `agent-memory hook search` and `agent-memory conversations hook`. Agent Bridge alone delivers automatic context, through `hook bridge-pull`, while `hook lifecycle` records state. Existing hook configurations that still call a removed command exit 0 with no stdout and one short stderr line naming `agent-memory hook bridge-pull`.

## 0.8.62

- `hook bridge-pull` now decides the grep nudge through the resident's `locate` for delivered requests too. They asked `status`, which waits for a workspace reader, so under concurrent searches they answered `timeout` or `probe_failed` while shadow requests succeeded. A resident without `locate` now gives `probe_failed` in both modes.
- A `PreToolUse` request without `tool_input`, as Bridge sends for a Bash command over 4096 bytes, is answered `empty` with `input_not_projected` instead of `unavailable` with `missing_projection`.

## 0.8.61

- `hook bridge-pull` shadow requests now decide the grep nudge through the resident like delivered ones, instead of answering `resident_only`. They use the new write-free `locate` socket method; until the resident is upgraded they answer `probe_failed`.

## 0.8.60

- MCP note and checkpoint writes from a workspace the memory service does not serve, inside a project it does serve, no longer land in the enclosing project. They are refused with the name to pass as `workspace` to write there on purpose. MCP servers started before the update keep the old behaviour until they restart.
- `agent-memory notes vacuum` and `notes review-digest` choose their workspace like other note writes: they refuse `--index-dir` and a directory whose own workspace is not served, and name the workspace they used. Pass `--workspace` in such a directory.

## 0.8.59

### Search and reading

- Search pages list ranked sources first. The plain CLI page adds Related and relation chains only with `--graph`.
- Every listed result carries text. Matching table rows stay whole, long lines are cut between words with the exact command to read them, and short notes are shown whole with status and date. Long table rows are shortened before any result loses its text.
- Archived turns collapse only when their whole text matches apart from ids and punctuation. Generated code ranks below hand-written code.
- Stale and unverified notes are tagged on the plain page too. The answer page reports weak evidence with facets and says when a full result list may have left matches out.
- On the command line, search and pack pages name `agent-memory` commands instead of memory tools. `search` and `trace` through the memory service print every page instead of offering a cursor they cannot resume.
- Swift, Java, Kotlin, C#, Ruby, PHP, Scala and more C++, TypeScript and Python extensions are indexed by default, including in workspaces that hold the earlier default list. The first refresh indexes these files and, with embeddings on, embeds them.
- `show note-N` works before the first index build.

### Freshness

- Search, show and pack say when shown files differ from the caller's checkout, why its HEAD is not indexed, and when the checkout could not be checked.
- Search prefers the caller's own indexed branch over a matching base copy. Squash-merged and reverted branches no longer take overlay slots or get indexed, even after the base edits their files.
- Open, in-progress and blocked tasks whose work looks merged get a "possibly done" hint that is not staleness and that updating the task dismisses. `memory_note_list` accepts `state: possibly_done`.
- A newer accepted decision that `affects` a shown note or document is named next to it, also in batch reads. `affects` accepts notes. A changed document behind `affects`, or changed code behind a task's `touches`, marks only the link.
- Repository configuration can no longer start a signature program during history reads.

### Briefs

- `memory_brief` and `agent-memory brief` accept a phrase and files. The CLI also accepts a task, repository and path. An explicit task focus returns the task, its latest journal paragraph and related notes.
- Focused briefs list relevant stale notes, flag newer decisions and say when the focus matched nothing or was not applied. Decision cards show the decision before its rationale.
- The general brief shows whole titles and the caller's branch and repository tasks first. It keeps `must` conventions while the budget allows and counts the entries each section leaves out, with the listing command for conventions and recent decisions.
- The counts line appears once per context, without unverified and stale totals. The grep hint names the shell command. The skill, server instructions and tool descriptions give one rule on when to consult memory.

### Workspaces and notes

- Read commands and `notes list` accept `--workspace NAME` from any directory. Errors outside a workspace name the workspaces the caller may list. Unknown repository names are reported with the closest member and the member list.
- New `agent-memory notes add|update|supersede` write through the running resident, with bodies from a file or stdin. They write only to the workspace of the current directory or the one named with `--workspace`, refuse `--index-dir`, and name the workspace written. Writes from inside a project need a resident of this version or `--workspace`.
- Task note bodies may hold four times `body_max_bytes`. Size errors state the size and limit, and replies warn near the limit.
- The notes guide describes what note text is sent to the embedding provider and where measurements are recorded.

## 0.8.58

- Add the opt-in `agent-memory hook bridge-pull --host claude|codex` producer for Agent Bridge Pull v1 on `SessionStart`, `UserPromptSubmit` and `PreToolUse` of root and child actors. It returns the brief, checkpoints, restore evidence, changed counts and grep nudges as items, and keeps shown state in a bounded opaque Bridge cookie. Shadow requests write nothing (SQLite may create an empty `-wal` and a `-shm` next to a closed notes store). Delivered requests may upgrade notes and capture a root `SessionStart` transcript. `--archive-restore-read` lets shadow requests read committed restore evidence.
- `hook lifecycle` now also handles `SessionStart`, `UserPromptSubmit`, `PreToolUse` and `PostToolUse`. It records state and prints no context. `hook context` and `hook search` still print context.

## 0.8.57

- Prevent concurrent first searches from racing to initialize the same query cache.
- Reuse the compiled redaction patterns across readers while keeping credentials separate.
- Defer the embedding client and query cache until a resident search misses the response cache. Status, other tools and cached pages no longer need this setup.

## 0.8.56

- Release unused heap pages after indexing and duplicate analysis on glibc Linux. Idle readers release search sessions, including old vectors, even when the dashboard keeps polling status.
- Reduce temporary copies during index and graph publication, bound retained response and source data, and avoid redundant concurrent duplicate scans.

## 0.8.55

- Read a private nightly report by date or cycle even when unrelated archive sources have expired. Every original event of the requested cycle must still be authorized, including events the model did not cite. No new write permissions are granted.

## 0.8.54

- Keep private daily cleanup records with distinct archive, briefing and budget failure stages. A failed audit write cannot replay a scheduled launch.
- Show proposal eligibility, reasons and confirmed draft outcomes alongside evidence in the owner-only consolidation review. Older previews remain available without inferred results. Ask for self-contained, cited draft titles within the note limit.
- `memory_note_list` and the `note_list` socket method accept `sort: "priority"` (p0, p1, p2, p3, then notes without a priority; newest change, then id, within a level), applied before pagination. It is the default for `category: task` without an explicit `sort`; other categories and the explicit `updated`, `created` and `stale` orders are unchanged. `agent-memory notes list --sort priority` does the same.

## 0.8.53

- Share the packed search vectors across readers of the same workspace index to reduce memory use. A refresh keeps older searches on their original snapshot.

## 0.8.52

- Use `agent-memory mode migration` to suspend hourly and daily note write limits in one registered workspace. Check the mode with `agent-memory mode status` and restore the saved limits with `agent-memory mode default`. The mode persists across restarts. Bulk writes do not consume the restored allowance.
- Remove automatic Markdown imports, including `migrate`, `markdown-cleanup`, the resident `markdown_migration` method, classification jobs and nightly overlap hints. Previously imported notes and search coverage remain available. Existing importer configuration is ignored.

## 0.8.51

- Use project memory for discovery and history. Skip redundant lookups when the current context already answers a question.

## 0.8.50

- Inspect local Markdown inventory and estimate classification jobs with `migrate --check` without submitting content or replacing an existing plan.
- Distinguish repeated subsection headings in separate documents while retaining review for overlapping text and conflicting knowledge.

## 0.8.49

- Keep conversation archive access fenced until SQLite finishes checkpointing a committed deletion.
- Scope explicit conversation reads to the requested session and source time before applying archive snapshot limits. Stream bounded pages for ordinary conversation browsing.
- Verify Markdown search coverage from exact bytes returned by the existing Git batch reader.
- Reuse ordinary note usage queries to estimate migration write budgets, and use Quota's model validity boundary for nightly consolidation.
- Offer notes-only listing and review counts, with optional note detail in each list row.

## 0.8.48

- Scan workspaces at their full Markdown volume with bounded Run requests, durable per-wave recovery, paged review, and section and job progress estimates.
- Index duplicate candidates and parse dense Markdown outlines efficiently.
- Use exact, transaction-scoped note count budgets for approved migrations, with ordinary live-note capacity warnings and durable per-entry receipts.

## 0.8.47

- Classify Markdown with batch-local identifiers and accept structured results from the original verified Run execution.
- Preserve classifier admissions across service shutdown and resume incomplete scans without duplicate starts. Retry the same approved import after interrupted or partial completion.
- Let the resident owner reconcile a legacy interrupted scan after checking Run without admitting any new classifier jobs.
- Keep oversized sections visible for review and suppress only exact, fully covered Markdown versions in search. Preserve Git cleanup protections.

## 0.8.46

- Recover Claude records from deleted project-local worktrees and scratch paths under verified project streams, retaining row, parent, path and ownership checks.

## 0.8.45

- Support up to 2,048 Markdown sections per plan, retain plans after note quota refusals and report bounded migration diagnostics.

## 0.8.44

- Offer administrator-requested Markdown scans by default after registration. Both Hub and `agent-memory migrate` use the resident plan and respect explicit disables, provider restrictions and note permissions.

## 0.8.43

- Preview Markdown imports with opt-in Run classification, pinned duplicate checks, transactional application, reversible search suppression and a separate guarded Git cleanup command.
- Include bounded Markdown overlap hints in successful nightly consolidation reports.

## 0.8.42

- Combine duplicate checks for code and documents in one resumable job and preserve independent results from earlier checks.

## 0.8.41

- Add opt-in nightly L4 and L5 encrypted replicas, annual placement reports, session key revocation, queued physical removal and verified offline event recovery.

## 0.8.40

- Resolve configured sibling worktree roots before checking assignment without relaxing execution path validation.
- Run authorized archive maintenance in the local window independently of model jobs.

## 0.8.39

- Separate checkpoint assignment from shared resident and worker credentials.
  Shared deployments must name a distinct allowed checkpoint owner.

## 0.8.38

- Add bounded local experiment disagreement discovery to lists and scheduled reports.
- Resolve checkpoint execution "self" through the verified Run peer.
- Add a guarded offline archive pilot, an explicit schema upgrade and local tier maintenance.
- Verify event integrity before reading, reclassifying or forgetting compressed evidence.

## 0.8.37

- Track revision-specific research dependencies, surface recheck warnings and compare structured experiments.
- Add atomic note batches, ordered multi-reference reads, focused briefs and task checkpoints.
- Upgrade notes to schema 5 with a pre-upgrade backup. Older binaries require restoring the matching backup.

- Add an operator-only archive storage and event age report without changing event placement.

## 0.8.36

- Offer scoped conversation reads alongside the default MCP tools, preserving the separate replay and vacuum profiles.

## 0.8.35

- Reuse bounded file analysis across revisions and stage only history edges needed before publication.

## 0.8.34

- Recognize linked worktrees under configured discovery roots.
- Prefer scoped evidence in search, packs and traces while retaining related results.
- Batch graph publication and bound declaration lookups during incremental builds.

## 0.8.33

- Include recent messages alongside older evidence when a backlog exceeds the daily budget.
- Verify scheduled consolidation writes against the live Run process and its active attempt, including clients without launch environment variables.
- Explain the note page bound on invalid requests and keep the nightly reply format unambiguous.

## 0.8.32

- Use the provider-local native binding for scheduled consolidation and require a plain, verifiable finish payload.

## 0.8.31

- Bound offline indexing by encoded input size and keep interactive searches responsive during large imports.

## 0.8.30

- Add offline transcript search, owner-reviewed note changes and recovery, and durable nightly admission checks.

## 0.8.29

- Return full authorized transcript messages to Hub, paging between messages instead of clipping at 8 KiB.

## 0.8.28

- Manage live workspace note limits and timed migration windows. Expand scoped conversation capacity.

## 0.8.27

- Retain the text of image-bearing user messages and show verified Run deliveries in their recipient conversation.

## 0.8.26

- Expose the authorized workspace inventory to Hub and support end-of-turn transcript capture.
- Reconcile unverified promotions and support single-window Codex quota observations.

## 0.8.25

- Add scoped history imports, native child capture, descending transcript search and recovery controls.
- Integrate opt-in transcript consolidation with the existing daily Agent Run job.

## 0.8.24

- Add opt-in isolated conversation storage, transcript retrieval, hook ingestion and daily review previews.

## 0.8.23

- Require semantic duplicate reviewers to submit labels directly through Agent Run’s finish tool.

## 0.8.22

- Recover idle semantic duplicate reviews through the same Agent Run session and preserve already recorded batch admissions.
- Prefix new note cleanup and semantic duplicate review job titles with the workspace name.

## 0.8.21

- Expose an authorized manual duplicate check and preserve the last completed result during retries.

## 0.8.20

- Expose read-only note-cleanup schedule, model and recorded operation statistics in workspace status.

## 0.8.19

- `duplicates --mode near` compares whole functions and methods of code files: the index's symbol chunks, so SQL, schemas, markup, styles and data files have no units, and line windows are gone. It no longer repeats the exact groups. A pair is left out when one run of equal renamed lines (6+ lines) covers at least 80% of both functions, because the renamed report holds it. Defaults in this mode: functions of 8+ normalized lines, 85% similar (`min_lines` and `similarity` stay adjustable; omitted values on the socket follow the mode). On the agent-mcp workspace: 11,802 groups → 286 (100 across repositories), about 1.5 s. Empty near reports say "functions" instead of "blocks".
- Fixed: rebuilding files from overlapping chunks dropped lines when a symbol chunk (cut at its size limit) or a nested symbol chunk replaced lines already read; such lines are now kept. Exact groups on agent-mcp: 739 → 900, renamed rises likewise.
- Socket methods for the Hub's Memory → Duplicates view, not MCP tools (see README "Duplicate views for the Hub"):
  - `duplicate_summary`: exact, renamed (not identical) and near counts per repository and in total. The resident computes them after each index refresh in the background (one load of the files, 1.6 to 1.9 s on agent-mcp; skipped when a digest of the code chunks is unchanged) and keeps 200 entries in `duplicates.sqlite` for the trend.
  - `duplicate_candidates`: semantic candidate pairs from the stored embeddings, for code (whole functions, cross-file, top 5 per unit at cosine 0.85+, without exact copies, tests and template machinery such as `xtask/`) and for documentation and notes. Cached per index generation; 3.5 s for 6,599 functions and 0.75 s for 1,664 documentation chunks on agent-mcp.
  - `duplicate_check_start` and `duplicate_check`: the semantic check. One Agent Run `start-batch` (the workspace's `[run]` binary, home and broker socket; `review` profile) labels the top candidates in parallel batches of at most 75 pairs with the rubric `same_logic_rewrite` / `near_copy` / `template_fork` / `wrapper_or_stub` / `same_topic_only`. At most one check per workspace is active; status, agent ids and labels are stored, and an unfinished check resumes after a restart.
- The semantic check is the Run job `semantic_check` of the shared workspace `[agents]` section (0.8.17): it needs `[agents.jobs.semantic_check] enabled = true`, takes the default chain (`opencode-go/deepseek-v4.1-flash:max`, then `glm/glm-5.4:low`) unless configured, and walks it on typed Run refusals; an unknown admission outcome (`BatchOutcomeUnknown`, `RuntimeError`, `IOError`, `StorageError`, unreadable reply, 120 s timeout) stops it. Jobs carry no `output_schema` (Agent Run accepts it only for the claude-code harness); labels are parsed from the answer text.
- The `docs` corpus covers the sections of note documents (`note-N#slug`); the note chunk and the sections of one document are never paired with each other.

## 0.8.18

- Agent notes: long-form Markdown documents (category `document`, the same `note-N` ids).
  - Fields `doc_kind` (plan, research, analysis, review, spec; required), `status` (draft, current, superseded; default draft) and `summary` (required, at most 300 characters); a Markdown body of up to 64 KB (`[notes] document_body_max_bytes`, default 65536; other categories keep 4000 bytes). Revisions, supersede (the old document's status becomes `superseded`), labels, author and model, journal, undo and quotas as for any note; a document counts as one note. Notes do not move into or out of the category, and documents are not merged.
  - Field specifications can be required and bounded in characters; the tool descriptions say so (`summary (required, ≤300 chars)`).
  - Links in the body are standard Markdown links. `mem:` targets (`note-N`, `note-N#section`, `repo@rev:path[:A-B]`, `repo@sha`, `ag-…`, `pool-…`) are checked on save and refused with the exact link, line and reason; a section anchor must exist in the target document. They are stored as `mentions` links: graph edges, code anchors checked for staleness like note links, and backlinks: `memory_show` of any note lists the live notes linking to it (`Linked from: …`). A link written as before keeps its anchor when another part of the body changes. `http(s)` links are stored as `source` links with their text, unchecked. At most 256 body links per document; explicit `links` (`about`, `see`) keep the 16-link limit.
  - Section slugs: heading text lowercased, Unicode letters and digits kept, whitespace to `-`, `-` and `_` kept, other characters dropped; repeats get `-1`, `-2`, ….
  - Search indexes each section as its own chunk and embedding, `note-N#slug` (long sections continue as `note-N#slug/2`), titled with the heading path; the note chunk holds the summary, preamble and outline. `memory_show note-N#slug` returns the section with its path and nearby headings; `memory_show note-N` of a document starts with summary, backlinks and outline and pages the body with a cursor.
  - `memory_note_update` gains `section` (a heading slug): with `body` it replaces that section's text, with `append` it adds a paragraph at the section's end. No new MCP tools.
  - Hub read API, socket methods not offered through MCP: `document_list` (filters kind, status, label, state; cursor), `document_get` (Markdown, outline, backlinks, links, revisions) and `document_revision`. Requests and document replies may be up to 256 KiB (`MAX_DOCUMENT_FRAME`); other replies keep the 64 KiB frame.
- Storage: `notes.sqlite` schema version 4 adds `note_document`, the `note_links.label` column and `url` link targets (the links table is rebuilt in the upgrade transaction). Older stores upgrade in place on the first open by the new binary after a copy to `notes.sqlite.v<N>.bak` (mode 0600). An older binary refuses a version 4 store, so downgrade by restoring the copy.

## 0.8.17

- Agent jobs: one shared model choice for every Run job the resident starts, the workspace `[agents]` section: `models` (default chain `provider/model[:effort]`, primary then fallbacks), `allowed` (optional `provider/model` or `provider/*` allowlist; models outside it are dropped, an emptied chain refuses the job with the reason) and `[agents.jobs.<job>]` with `enabled` and an optional `models` chain. Every job is off by default: without an `[agents]` section no job runs, and a job runs only with `enabled = true`; built-in chains (default `opencode-go/deepseek-v4.1-flash:max`, `glm/glm-5.4:low`; `vacuum`: `claude/claude-sonnet-5-5:high`, `glm/glm-5.4:low`) apply only after that opt-in. Chain precedence: job `models`, `[agents].models`, built-in job chain, built-in default. Malformed entries fail the config load.
- Daily vacuum in the resident: with `[agents.jobs.vacuum] enabled = true` the resident opens a vacuum batch once per window day (`[notes.vacuum] schedule = "daily HH:MM-HH:MM"`, default `daily 03:00-05:00`, local time) and starts the cleanup agent through `agent-run start` (profile `[notes.vacuum] run_profile`, default `memory-vacuum`, read-only, request ids `memory-vacuum-…`). A refused start (quota exhausted, model unavailable, cooldown) tries the next model of the chain; an uncertain one is not retried. The started agent is bound to the batch and watched with `agent-run agents --active`; when it is gone the batch is closed with its summary. No second start while an agent is active, one launch per day, and the durable record `.agent-memory/job-vacuum.json` (day, batch, agent, model, attempts, result) is saved before every Run call, so a restart never starts twice. `agent-memory status` shows the window, the chain, the last run with refused models and the next due time.
- `agent-memory mcp --notes-profile vacuum --batch open` joins the workspace's open vacuum batch, for Run MCP catalog entries whose arguments are fixed; once the batch is bound to a Run execution, other executions are refused. The `note_vacuum` socket method gains action `bind` (batch, execution).
- `[notes.vacuum] model` and `effort` now only inform an external launcher of `notes vacuum apply`; the resident's scheduler uses `[agents]`.
- Active work branches are indexed without configuration. The resident runs `git worktree list` for each member at every source check. Linked worktrees under `[branches].roots` (default `worktrees` and `../worktrees` next to the project) become overlays at their committed HEAD. An overlay holds only the files its branch changed since it forked from the base. Configured `worktrees = [...]` now follow the same rule, so files the base changed after the fork are no longer indexed as stale branch copies. A branch drops out when it is merged into the base, is an ancestor of another active branch, has been idle longer than `idle_days` (14), loses its worktree, or adds no file that differs from the base. Uncommitted and staged edits are never indexed and do not trigger a refresh. A refresh indexes at most `max_overlays` (8) overlays and `max_files` (400) overlay files, most recently committed first; what does not fit is a build warning. `[branches] enabled = false` turns discovery off.
- Search: a hit in a branch overlay carries `branch` (structured result) and `(branch NAME)` on its line. Its ref is `repo@<head>:path:lines`, and its score is multiplied by 0.9 so the base wins a near tie. `status` lists the indexed branches under `Branches`.
- Notes: a worktree anchor whose branch left the index now follows its text into another indexed branch (for example the integration branch it was merged into) before it is marked `branch-gone`.

## 0.8.16

- Removed: the read-only MCP tool `memory_duplicates`. Duplicate search is a CLI-only tool used about once a month; agents no longer carry it in their context. `agent-memory duplicates` and the socket method it uses are unchanged.
- `agent-memory duplicates --mode exact|renamed|near` (default `exact`; the same `mode` on the socket method `duplicates`): `renamed` also reports blocks that differ only in identifier names and literals (Type-2 clones: names, numbers and strings read as placeholders, keywords and operators kept for Rust, TypeScript/JavaScript and Python, both lists for other C-like files). `near` reports, beside the exact groups, functions that differ in a few lines (Type-3 clones): the unit is a brace block of at least `min_lines` lines (a window of `min_lines` lines where braces do not structure the language), compared by MinHash signatures (64 hashes) with LSH banding (16 bands of 4 rows) over 5-token shingles and verified with the exact Jaccard similarity; pairs at least `--similarity` percent alike (default 80, 50 to 100) are kept with their similarity and the number of lines that differ, and units that are equal without renaming are left to the exact groups. Near groups add `similarity` and `differing` to the structured result and name the mode in the text; the default report reads as before. Skip directories, the generated-file check, the 20,000-line file bound, the boilerplate cap (a band bucket that holds more than 64 units) and the cursor paging apply to every mode.

## 0.8.15

- Fixed: the first page of a long `duplicates` report carried every group in its structured result and exceeded the socket frame limit ("invalid socket frame"). A page now ends between two groups, lists only the groups it prints (`more` says whether a next page exists), and local `--json` reads the pages one by one.

## 0.8.14

- `agent-memory duplicates [--workspace W] [--min-lines N] [--cross-repo]` reports duplicate code blocks of the indexed snapshot without changing anything: blocks of at least 6 lines (2 to 200) that are identical once comments and whitespace are removed, across files and repositories; tests, vendor and generated files are not compared. Groups are ranked by total duplicated lines, each copy is a `repo@rev:path:A-B` ref, and a line says whether the group crosses repositories. The same text is the socket method `duplicates` and the read-only MCP tool `memory_duplicates` (`min_lines`, `cross_repo`); long reports are paginated with a cursor, and `--json` prints every group.

## 0.8.13

- Agent notes, hooks:
  - Fixed: `agent-memory hook search` printed nothing on a shared host, where `.agent-memory` belongs to the memory service and the hook's user cannot read it, because it looked for the index file itself. When the local look finds nothing it now asks the resident over its socket (`status`, within the same 1.8 s budget), as `hook context` does; an unreachable resident means silence. The resident's `status` result names the member repository of the selected directory as `repo`, so the hint can name it; older residents omit it and the hint stays generic.

## 0.8.12

- Refresh speed (an incremental refresh of the agent-mcp workspace, 1721 files, 105k chunks, one changed repository): 27.5 s → 9.0 s build time (median of three paired release runs on a private copy of the live index; process wall time 28.1 → 9.4 s). Every graph table, chunk binding, vector, refresh stamp and `graph_delta` stays byte-identical to the previous build, so the published graph and its row identities do not change. Peak memory during a refresh rises from about 0.73 to 1.24 GB because the candidate and live child rows are held in memory.
  - Staged graph nodes no longer upsert into the candidate table with a per-row lookup into the live indexes: the live node and span identities are read once (on a separate read-only connection while files parse) and each candidate row is a plain insert. Declaration fell 6.2 → 1.2 s and history materialization 5.6 → 0.8 s.
  - Role, edge and unresolved rows stay in memory, deduplicated with the first observation kept; only commit `changes` edges are staged for work links. Publication merges them with rows later steps staged and compares them key-ordered with the live rows (read in the background), writing only the delta. Publication fell 2.1 → 0.9 s.
  - Protocol detection: the RPC plug-in parses only Rust files that spell a tagged variant after `::`, checks the variant before the costly ancestor walk, and binds files in parallel (`protocol::per_file`, output in file order); per-file extraction runs beside declaration, and workspace binding beside link and history writes. Protocols fell 7.1 → 0.5 s on the writer thread. `ProtocolPlugin::bind` now receives `&(dyn Definitions + Sync)`.
  - Run report answers are verified by up to six concurrent `agent-run answer` calls, with results taken in candidate order. Their verification fell from about 1.8 to 0.7 s.
  - The embedding probe runs while sources are stamped, and the closing source stamp is taken beside the index once sources are collected. A later source change still leaves the recorded stamp stale, so the next check refreshes again.
  - Vectors for duplicate embedding inputs are copied only to the rows sent for embedding, and chunk and model pruning use narrow indexes.
  - `build --json` timings add `embedding_probe`, `protocol_extract`, `protocol_bind`, `graph_rows`, `work_links`, `notes_graph` and `chunk_bindings`. `refresh::finish` takes the index's `ChunkLinks`.
- First search page (`memory_search`, `search --evidence`): numbered windows go to three refs (one more than the reserved facet seeds when there are more facets) and share at most 2400 bytes. On the 40-question development set the page fell 3419 → 2970 bytes on average with 149 instead of 144 gold lines shown (precision 0.081 → 0.107) and the same 15 questions with gold evidence; search, chain and pack metrics are unchanged.
- A facet counts as answered when any substantive block on the page covers it, so the footer no longer asks for a `Missing evidence for facet …` search when another seed already shows that facet's symbol.
- Related lines name a declaration target: ``calls `publish` agent-run@…:240-312``.
- Agent notes, hooks:
  - `agent-memory hook search --host claude|codex` reads `PreToolUse`/`PostToolUse` events and, when a grep (the `Grep` tool or a `grep`/`rg` command) targets an indexed repository, prints one line suggesting `memory_search`: at most once per session and workspace, context only, never blocking the tool. Silent outside indexed repositories, without an index, for a `grep` of standard input and without a session id.
  - Local miss log `agent-memory/hooks/misses.jsonl` in the hook's per-user state directory (`$XDG_STATE_HOME`, default `~/.local/state`), not in the workspace's `.agent-memory`, which hooks running as an agent user cannot write: one record per nudge and per grep that follows a `memory_search`/`memory_show`/`memory_pack` call in the session (`kind`, timestamp, workspace, repository, `indexed`, tool, pattern, paths, preceding memory call). Recorded on `PreToolUse` only, so a host registering both tool events logs one grep once. Redacted, mode 0600 in a mode 0700 directory, bounded to 256 KiB, no network.
  - Fixed: `hook context` printed the counts lines twice when a session started above the served workspaces (an overview) and then moved into one of them. The overview shown at `SessionStart` now counts as shown; a prompt repeats only a line whose counts changed.

## 0.8.11

- Agent feedback (sampledb), MCP and resident:
  - Version handshake. Requests carry the client's package version (`client`) and result pages the resident's (`service`); both are optional fields where released peers ignore unknown fields, so 0.8.x clients and residents keep working together. When the versions differ, every MCP reply, errors and note write refusals included, starts with one line such as `agent-memory MCP is outdated (client 0.8.11, service 0.8.12): restart the MCP server or the session` (or `agent-memory service is outdated (…): restart the agent-memory service, then retry` when the resident is the older side). After an error reply, which has no page, the MCP uses the last version it saw or asks once with `status`. An MCP older than 0.8.11 sends no version; the resident starts its note write replies to it with `agent-memory MCP is outdated (client older than 0.8.11, service 0.8.11): …`. The wire compatibility rules are documented on `agent_memory_mcp::VERSION`.
  - The read-only fallback is never silent: it runs only when no resident listens on the socket (or, for reads, when the resident speaks another socket protocol), and every fallback reply starts with `Read-only fallback: no agent-memory resident listens at <socket>; this reply comes from the local index and note writes are refused. …`. A note write then fails with that line plus `Note writes need the agent-memory resident, and this MCP could not reach it, …` (was `Notes need a running agent-memory resident of version 0.8.0 or newer`).
- Agent notes:
  - Decisions link to repository documents: `decided_in` accepts files and spans (`repo@rev:path`, `repo@rev:path:A-B`) besides Run reports and Pool records, so an ADR or report file can be the record of a decision. `see` on every category except howto, `from` on todos and tasks and `source` on facts accept files and spans too. These anchors are fingerprinted and checked on every refresh like code anchors (stale, moved, gone). Tool descriptions and refusals follow the validation table.
  - Optional `external_id` on any note (`memory_note_add`, `update`, `supersede`): a tracker id such as `AB-225` or `!386`, at most 64 bytes without spaces. A second live note of the workspace with the same id (ASCII case-insensitive) is refused with `note_conflict: external_id: live note-N already has this external_id (<title>); update note-N or supersede it …`; an exact duplicate text adopts the id. `memory_note_list external_id=…` filters exactly; a `memory_search` query that is exactly an id starts with `External id AB-225: note-N task · open · <title> (memory_show note-N)`; list lines and `memory_show` print the id; supersede keeps it unless the replacement names another, a vacuum merge survivor adopts a merged note's id, and update with an empty string clears it.
  - Undo retries an entry that would collide with a still-live note after the batch's other entries, so undoing a supersede restores the old note even when the replacement kept its text or tracker id.
- Storage: `notes.sqlite` schema version 3 adds `notes.external_id` and the partial unique index `note_live_external`. Version 1 and 2 stores upgrade in place on the first open by the new binary (a read-only open runs the migration first); existing notes keep their values with no external id. An older binary refuses a version 3 store (`notes store schema is unsupported`), so downgrade only with a backup.
- `memory_note_add`/`update`/`supersede` descriptions no longer end the link table with a doubled period.

## 0.8.10

- Agent feedback on the note tools (no protocol or schema change):
  - `memory_note_add`, `memory_note_update` and `memory_note_supersede` descriptions state the limits once (title ≤120 chars, body ≤4000 bytes, labels ≤8, links ≤16) and, per category, the accepted fields and values and the accepted link kinds with their target types. The text is generated from the writer's validation tables (`agent_memory_core::notes::limits_help`, `shape_help`, `target_help`), so it cannot drift from the code. A refused write names what it accepts: an unknown field lists the allowed ones, a choice field lists its values (`decided_by: use one of owner, orchestrator, agent`), a wrong link kind lists the category's kinds, and a malformed target lists the accepted spellings.
  - An MCP reply that has a next page ends in its own stable last line `Next cursor: <value>` (was `Next cursor <value>`). `memory_note_list`, `memory_pack` and the cursor error say to pass that value as `cursor`. The CLI keeps `Next cursor <value>`.
  - The full `memory_brief` shows, once, a `Stale:` hint line under the `Review:` line when stale notes are counted: stale means live notes whose anchored code changed since they were written; triage with `memory_note_list(state=stale)`, then re-anchor with `memory_note_update add_links`, or supersede or forget. The one-line counts and the overview are unchanged.
- Orchestrator feedback:
  - `hook context` remembers the counts digest per workspace in the session instead of one combined digest: `UserPromptSubmit` prints a workspace's line only when that workspace changed, so moving between an overview and one of its workspaces no longer repeats an unchanged line, and an overview prints only its changed lines plus the `More:` pointer. The session state file is now a JSON object `{"<workspace>":"<digest>"}` (an older plain-digest file reads as unshown once).
  - `memory_search` with a facet `repo` naming no member repository of the selected workspace prints `<repo> is not indexed in workspace <name>` before the results, once per repo.
  - `memory_note_update` accepts `append`: the text is added to the body as a new paragraph without rewriting it. `body` and `append` are mutually exclusive, an empty append is refused, and the joined body keeps the 4000-byte limit (`note_too_large`).
  - A search page whose excerpt did not fit its seed range adds `Nearby lines: memory_show <ref> full=true` to the footer.

## 0.8.9

- Tool descriptions explain the ref format once: `memory_search` describes `repo@commit:path:A-B` (repository, git commit of the indexed snapshot or base branch, path from the repo root, inclusive lines) and says to read refs with `memory_show`/`memory_pack` rather than as file paths; `memory_show` names the part `commit` instead of `rev`. Search output is unchanged.

## 0.8.8

- The notes status line (`memory_status`, read by Agent Hub) adds ` · N backlog tasks` after `open tasks` when any task is in backlog; `open tasks` keeps counting only open, in-progress and blocked tasks.

## 0.8.7

- Task notes have a new status, `backlog`: a recorded idea or owner wish that is not decided yet. `open` now means decided and waiting in the queue; `in_progress`, `blocked`, `done` and `cancelled` are unchanged. `backlog` is accepted wherever statuses are validated (`memory_note_add`/`update`, CLI), listable with `status=backlog`, and moves freely to and from the other statuses. Backlog tasks are not listed in the brief and no longer count as open work; the full brief shows one `Backlog: N tasks` pointer (on the `Review:` line) and the counts line adds `/ N backlog` after `blocked` when there are any (`Memory · ws: tasks 8 open / 3 in progress / 2 blocked / 20 backlog · …`). No storage migration: `status` has no CHECK constraint, so existing notes stay valid.
- Tool descriptions: `memory_note_add`/`update` explain backlog versus open, and the `todo` category is for tech debt only; owner wishes go to task/backlog.

## 0.8.6

- MCP server instructions and tool descriptions now say when and why to use each tool: memory_search first for any project question before grep or reading files (all repositories, docs, commits, work history and agent notes), memory_pack and memory_show instead of opening files, memory_trace for callers, callees and cross-repository links, memory_brief after a context reset, and memory_note_add for findings before finishing a task.

## 0.8.5

- The MCP server sends text only by default: no `structuredContent` for any tool. Claude Code shows `structuredContent` to the model instead of the text block, so 0.8.4's templated replies still reached the model as raw JSON. Errors carry their code in the text (`note_invalid: category: …`). `agent-memory mcp --structured` restores the structured payload (same data as before, `next_arguments` included) for tools and tests that parse it. Pagination works from the text: the reply ends in `Next cursor <value>`; pass it as the tool's `cursor` with the same arguments. Tool descriptions no longer mention structured results.
- A working directory above the served workspaces (an orchestrator in `~/projects`) now gets an overview instead of nothing. `agent-memory brief` (also `--counts`) and `memory_brief` without a workspace print one counts line per workspace that has notes, in name order, then `More: memory_brief(workspace=<name>)`; naming a workspace or being inside one gives the usual brief. `hook context` shows the overview at `SessionStart` and at `UserPromptSubmit` only when the combined digest changed. The resident answers it from its served list, so without a running resident there is no output.

## 0.8.4

- MCP replies are compact templated text for every tool, and JSON appears only in `structuredContent` (kept as before, so clients that read it are unaffected). Note writes (`memory_note_add`, `update`, `supersede`, `forget`, `review`, and the vacuum profile's `merge` and `triage`) answer with one headline (`Added note-72 · decision · active · rev 1`, `Updated …`, `Superseded note-1 with note-5 · …`, `Forgot …`, `Confirmed …`, `Duplicate: note-1 already records this · nothing added`, `Unchanged note-4 · rev 2`) and then only what the author must act on: labels, anchors, redactions, quota (non-owners), warnings, similar notes with the next call, and the batch to undo for review and merge outcomes. `memory_note_list` prints numbered lines `1. note-63 task · in_progress · p1 · <title> (updated 2026-12-10)` (list items gain a `priority` field in the structured result) and the family `Next cursor` line. `memory_note_undo` prints `Undo <batch> · restored note-…`.
- `memory_status` no longer prints the JSON report. The text is the summary the CLI `status` shows: state, last build, contents, members, warnings and the notes counts; the structured result carries the report, `service` and `notes`. The CLI `status` through a resident now also shows the notes row (a trailing notes line no longer hides the report).
- Replies are rendered from embedded MiniJinja templates (`src/templates/`) through one shared environment (strict undefined values, JSON-style booleans, fuel limit), with the search page; text stays within the family 8 KB cap.
- Brief tuning from a real 79-note workspace, where twelve convention titles used up the budget and left tasks and decisions as `(+9 more)`: every section has a cap (conventions 6, gotchas 3, tasks in progress 4, urgent open 3, decisions 3, facts 3) and a floor (its top two items), `(+K more)` comes after the shown items and counts every unshown note, and a tight budget cuts titles from about 100 to 80 characters first, then drops the review line, then shrinks the bottom sections toward their floors. Conventions are `must` first, then the working directory's repository (or a label of its name), then newest; rules scoped to another repository come last. Gotchas prefer the repository too.

## 0.8.3

- Project memory brief: `agent-memory brief [--cwd DIR] [--workspace NAME] [--budget BYTES] [--json]`, socket method `brief` and MCP tool `memory_brief` (`cwd`, `workspace`, `budget`). A compact, deterministic plain-text digest of the notes an agent loses after a context compaction or in a fresh session: all active conventions (`must` first), the top five gotchas (high severity first, with their workaround; for the repo of the cwd plus workspace-wide ones), tasks in progress, open `p0`/`p1` tasks, decisions accepted in the last seven days, owner-confirmed facts or facts anchored in the cwd's repo (at most five), and a `Review:` line with the unverified and stale counts. The default budget is 1,800 bytes; over budget, sections are trimmed from the bottom and each trimmed section ends in `(+K more)`. The header carries a 16-hex `digest` of the included note ids and revisions, so a deliverer can skip a brief it already showed. Pure SQLite reads of `notes.sqlite` (no embedding calls); a private index is read through the resident like search. It prints nothing and exits 0 when there is no workspace, no notes, or notes are disabled, so hooks can run it blindly. `--json` adds `workspace`, `repo`, `digest`, `bytes` and the included notes per section.
- `agent-memory brief --counts` (also `counts: true` on the socket method and MCP tool) prints one line for orchestrator sessions: `Memory · <workspace>: tasks <open> open / <in progress> in progress / <blocked> blocked · todo <n> open · unverified <n> · stale <n> · digest <16 hex>`, with zero segments omitted except tasks. Its digest covers the counts alone.
- `agent-memory hook context --host claude|codex` delivers the brief as host hook context, in the `hookSpecificOutput.additionalContext` envelope that `agent-quota hook context` emits. It reads the hook JSON from stdin: `SessionStart` (startup, resume, compact or clear) emits the full brief, `UserPromptSubmit` emits the counts line only when its digest differs from the last one shown in that session, kept in a private file under `$XDG_STATE_HOME` (or `~/.local/state`) `/agent-memory/hooks/<session_id>` (mode 0600, pruned after seven days). A session start clears that record, so the counts line returns at the next prompt. The hook never fails: any error prints nothing, exit 0, within two seconds.

## 0.8.2

- Agent notes phase 3, memory side: vacuum, review and notify. `agent-memory notes vacuum plan|apply|close` (socket method `note_vacuum`) decides whether a vacuum is due (`[notes.vacuum]`: `enabled`, `min_work`, `model`, `effort`, `max_actions`, `max_minutes`, `forget_after_days`, launcher-side `schedule`/`interval_hours`), opens one batch at a time with a bounded work list (stale, near-duplicate, new and changed notes since the last vacuum, then forget candidates; at most 3 × `max_actions`), and returns the versioned agent brief, model, effort, deadline and `mcp_args`. `close` writes a per-action summary and binds the Run execution; batches past their deadline close on the next plan or digest.
- `agent-memory mcp --notes-profile vacuum --batch <id>` offers the read tools plus `memory_note_update`, `memory_note_supersede` and the new `memory_note_merge` and `memory_note_triage` (`move_unverified`, `reanchor`, `unstale`, `forget`). The resident enforces the rules of design §10.4 with `note_forbidden`: budget and deadline per batch (refused calls use no budget), a reason on every change, confirmed notes only re-anchored, merges within one category into a live survivor, and `forget` only for exact duplicates, old superseded notes, old done todos or notes rejected by a review. Every vacuum change joins the batch, so one undo reverts the run. Vacuum changes are attributed to author kind `vacuum` and exempt from hourly quotas.
- New tools for every client: `memory_note_review` (`confirm`, `fix`, `reject`, `delete`; one batch per 30-minute session; confirmed notes record `confirmed_at/by`) and `memory_note_undo` (`batch` or `journal_id`; owner review batches are owner-only). Undoing a vacuum batch also closes it.
- `agent-memory notes review-digest [--ack DIGEST]` (socket method `review_digest`) returns the unverified queue for the Agent Run maintenance notice: count, oldest, three samples, the latest vacuum batch, `sha256` digest, the `next` call, a notice of at most six lines and `notify`. A notice is due once per vacuum batch that queued notes, otherwise at most once a day unless the queue grew by 10, never for an unchanged digest and not within 12 hours of a review. `--ack` records the delivered notice.
- The Run executions bound to vacuum batches join the workspace's excluded runs, so vacuum reports never enter memory. `[notes.vacuum]` layers key by key from the service to the workspace config.
- `notes.sqlite` schema version 2 adds `vacuum_batches` and `review_notices`; version 1 stores migrate on open.

## 0.8.1

- Agent notes phase 2: staleness. Every refresh that rebuilds the index checks each code, file and symbol anchor of a live note against the new snapshot. Unchanged text advances the anchor to the new revision. Text that moved (once) or a declaration that moved is re-pointed (`moved`). A changed declaration is `stale: symbol-changed`, missing or duplicated text `stale: lines-changed` and a removed file `gone: path-removed`. Worktree anchors follow their checkout by name, are promoted once their text is in the base and become `gone: branch-gone` when the worktree leaves the config. Commits no longer reachable from an indexed revision are `gone: commit-unreachable`, path globs that match nothing `stale: scope-empty`, a `todo` whose touched code changed `stale: code-changed-maybe-done`, and a `howto` verified longer ago than `howto_reverify_days` (default 90) gets the soft flag `unverified-age`.
- Statuses are written to `notes.sqlite` after the index commits and recomputed on every rebuild. Flag changes and re-pointed anchors are journaled in a `refresh` batch; plain revision advances are not. Staleness never changes a note's state or `updated_at`.
- Stale notes are labelled `STALE <reason>` and ranked lower in search (not for `unverified-age`), marked in `memory_note_list` (with a `stale` field in the structured result) and explained in `memory_show note-N` with the date and the status of each link.
- Re-anchoring: `memory_note_update` `add_links` with the current ref replaces a `stale`, `gone` or `moved` link of the same kind on the same file or symbol, and an update clears the flag once no link is broken. Undo ignores anchor positions and flags maintained by refreshes, so an author's change stays undoable after the base moves.
- `agent-memory unregister --delete-index` keeps `.agent-memory/notes.sqlite`; `--include-notes` deletes the notes too.
- Code and file links appear in the searchable note text as `repo:path`, without revision and lines, so re-anchoring does not change the embedded text. The notes fast path embeds only notes whose text changed.

## 0.8.0

- Agent notes (phase 1 of `docs/agent-notes-design.md`). Agents record durable findings in seven categories (`fact`, `decision`, `convention`, `gotcha`, `howto`, `todo`, `task`) with five new MCP tools: `memory_note_add`, `memory_note_update`, `memory_note_supersede`, `memory_note_list` and `memory_note_forget`. Notes live in a private `.agent-memory/notes.sqlite` (WAL, mode 0600) next to the index and are never exported to Git. The category set is one registry (`agent_memory_core::notes::CATEGORIES`); adding a category is one entry plus its `note_<name>` extension table.
- `task` is an actionable work item with a status lifecycle (`open`, `in_progress`, `blocked`, `done`, `cancelled`), optional priority `p0`–`p3`, assignee and parent task; `todo` is a follow-up with `open`/`done` only. `memory_note_list` filters by category, state, status, assignee, parent, label, author, repo, anchored ref, text and date.
- Writes are validated and redacted. They enforce size limits, exact-duplicate merge and lexical near-duplicate hints, per-author hourly quotas (20 adds by default) and a workspace cap (5,000 live notes); the `[notes]` table in the service or workspace config changes them. Code, file and symbol links are anchored to the served revision with a fingerprint of the linked lines. Every mutation is journaled with full before and after snapshots; `agent-memory notes undo <batch|j-N>` reverts it, and the undo is itself undoable. `agent-memory notes list` and `notes journal` read the store locally.
- Attribution: the MCP front end attaches `AGENT_RUN_LAUNCH_ID`, a Run agent id or a Bridge/Claude session id from its environment plus `clientInfo`; arguments named `author` are dropped. The resident adds the kernel peer UID and, when the workspace's Run source is enabled, verifies the launch read-only against Run's `state.db` to record the agent lineage and model. The service owner without a Run launch is exempt from quotas.
- Notes are searchable like any other source: each live note is projected into `index.sqlite` as a `note-N` chunk, a `note:<category>` node and typed `note_<kind>` edges to its links, embedded like docs in hybrid workspaces. A write never waits for the index: the resident projects dirty notes in one short transaction after each write and at every source check, full builds include them, and until then a fresh lane matches unprojected notes lexically so an agent reads its own writes. Unverified notes rank below every code and document seed; decisions and conventions rank higher for "why" questions; at most two note seeds appear per page unless the query is about notes; closed todos and tasks are left out.
- `memory_show note-N` (and `show note-N`) prints fields, anchored links with excerpts, revisions and the journal. Search pages show a `Notes on shown code` footer naming up to two gotchas, conventions or accepted decisions linked to the shown files, and `memory_status` adds a `Notes:` line with live, unverified, stale, open-task and pending-projection counts.
- Index schema v10 widens the chunk source and role checks for notes; the migration rewrites the chunk table in place (about 4 s for a 1.1 GB index).
- Without a running resident, the in-process fallback lists notes but refuses writes with `notes_unavailable`.
- Includes 0.7.2 to 0.7.5 (periodic fetch, Pool history fixes, vanished worktrees and config reload). The resident refresh loop wakes on fetched refs, refresh signals and note projections alike.

## 0.7.5

- Combines 0.7.1 (progress, readable CLI, resident read routing), 0.7.2 (periodic fetch), 0.7.3 (Pool history fixes) and 0.7.4 (vanished worktrees, config reload).

## 0.7.4

- A refresh no longer fails because a configured linked worktree was removed or pruned, or because its `HEAD` or blobs no longer resolve (`resolve Git revision: exit status: 128` left the previous index in place for days). The build skips each such worktree, retires its unmerged files and commits from the snapshot, and records a warning that names the repository, the path and the failing revision. Warnings are in the build report (`warnings`) and show as a `Warnings` row in `status`. A worktree that belongs to another repository is still a configuration error.
- A vanished worktree changes the source stamp, so the next refresh rebuilds and retires its content. Run directories (`run.workdirs` and configured checkouts) that do not exist or cannot be normalized no longer abort the Run source; reports under a removed worktree still match by path prefix and an unusable entry becomes a warning.
- The resident reads the workspace config again at every source check, so removing a worktree from `worktrees = [...]` takes effect without restarting the service. A config that cannot be read fails the refresh with `reload config of workspace NAME` and keeps the previous index.
- Git errors name the repository path and revision, for example `resolve HEAD in /path: git rev-parse: exit status: 128`.

## 0.7.3

- Fix Pool chat seats never linking to workspace Run lineages. Run records a chat seat's Pool store as `store_` plus the UUID's 32 hex digits, while the observer spells the same store as a UUID, so the store check dropped every chat seat admission. Closed chat pools expose no roster on the observer, so those admissions are their only link. Store IDs now compare by identity.
- Fix Pool collection failing under normal Pool activity. The observer's source revision advances more than once a second even when no pool changes, yet one revision fence was held across slow per-pool history reads and re-checked at the end, so any longer read ended in `stale` or "records changed mid-read". The inventory is now read first under one fence, per-pool reads follow with each pool's own revision, and a `stale` answer repeats the read up to three times. The unchanged-refresh stamp now covers per-pool revisions instead of the global revision, so it no longer changes on every check.
- Keep Run seat admissions for a lineage the index already holds a window for after Run prunes its agent row, so a link first observed after pruning still resolves.
- `status`, `--json` and `memory_status` report Pool source health: `Pool source  reachable, 48 pools seen, 2 in scope, 1 linked; Run attests 5 seats, 3 for another Pool store, 1 pools no longer retained`. The report carries `pool_health` with `reachable`, `pools_seen`, `pools_in_scope`, `pools_linked`, `seats_linked`, `run_attestations`, `run_attestations_other_store` and `run_attestations_missing_pool`, so an empty link set explains itself.
- Observer refusals name the operation and the observer's error code, for example `request inventory_snapshot could not be completed (stale)`.

## 0.7.1

- `agent-memory init` follows the first background build: one redrawn progress line on a terminal (`[#########......] 63%  embed  2 711/4 214 files  61 202/97 324 inputs  2m10s  ETA 1m15s`), plain lines at phase changes and every 15 s otherwise, then a summary with chunks, files, duration, embedding tokens and approximate cost, or the failure cause with exit status 1. Ctrl-C stops following only and prints how to resume. `init --no-follow` returns right after registration. New `agent-memory status --follow` (`-f`) follows a running build and `status --socket` overrides the socket.
- The build reports structured progress: phase (check, scan, parse, graph, embed, link, publish), files processed of total per file phase, chunks, embedding inputs done of total, elapsed time and an ETA while embedding. The weighted percent (documented in the README) never decreases. The socket status page keeps its 0.7.0 lines and adds one `Progress {json}` line; reports record the file count.
- CLI output is human-readable by default: `status` (workspace, state, last build time and age, contents, index size, embedding model and approximate cost, members with bases and revisions, last refresh), `build`, `graph-stats` and `eval` print aligned blocks and tables with KB/MB/GB sizes, durations, local times, thousands separators and `$0.34` amounts. The global `--json` flag prints the JSON that these commands printed in 0.7.0. `search --stdin` and MCP responses are unchanged, and plain `search` output ends in a newline.
- `search`, `show`, `trace` and `pack` run by a user who cannot read the project's `.agent-memory` now ask the resident over its socket instead of failing.
- `serve` logs its socket, version, workspace counts, refresh interval and registration roots at startup.
- `AGENT_MEMORY_HERMETIC=1` (always on in unit tests, set by the integration tests) ignores `/etc/agent-memory/config.toml` and the default socket so tests and demos cannot reach an installed service. Tests that previously ran `init` without a service config now pass one.
- `chrono` (already built through `rmcp`) is a direct dependency for local timestamps; `rustix` gains its `termios` feature for the terminal width.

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
