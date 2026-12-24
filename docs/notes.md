# Notes, agent jobs and handoffs

## Research and long-running tasks

Use `agent-memory notes dependencies --help` on the owner host to link a note revision
to a specific input, register a known issue or record a review. A warning does
not edit the original result. List affected revisions with
`memory_note_list {"state":"needs_recheck"}`. Ordinary mentions are not proof
of dependency. An unregistered error cannot trigger a warning.

Record independent runs as `experiment` notes with versioned inputs, parameters,
metrics, evidence, limitations and a verdict. For example, use
`memory_note_list {"experiment":{"market_regime":"sideways","metric":{"name":"return","unit":"R","min_exclusive":0,"after_costs":true}}}`.
Active experiment queries exclude stale and flagged results. Add
`"compare_to":"note-42"` inside the filter to compare with a known run.
Comparison does not supersede either result.

In the default MCP profile, use `memory_show_batch` with ordered `refs` and
an optional byte `budget`. Continue with the same inputs and returned cursor.
For `memory_note_add_batch` and `memory_note_update_batch`, supply an
`idempotency_key` and `items` of the form `{"key":"a","note":{...}}`.
Use `dry_run:true` to validate before committing an atomic batch. Updates need
expected revisions. Retry an uncertain commit with the same key and payload.
Normal write permissions and limits apply.

Focus `memory_brief` with optional `task`, `repo` and `path` fields, or ask for
the notes of one task with [`query` and `files`](#task-brief-by-phrase-or-files).
Use `memory_checkpoint_save` with a task, expected revision and checkpoint,
then `memory_checkpoint_get` to reconcile saved work against available evidence.
The service owner controls assignment. Workers need a verified execution matching
the assignment. Restoring a checkpoint does not restart any execution.

Schema 5 upgrades the notes store on first open. Preserve the private
`notes.sqlite.v4.bak` when upgrading from v4. A rollback to that snapshot
does not include subsequent writes. Preserve the newer store before recovery.

## Agent notes

Agents record durable findings with the MCP note tools: `memory_note_add`,
`memory_note_update`, `memory_note_supersede`, `memory_note_list` and
`memory_note_forget`. A note has a category, a one-line title, a body, labels,
category fields and links to code, files, symbols, commits, Run reports, Pool records
or other notes (`note-N`). A decision can name the repository document it was decided in
(`decided_in` an ADR or report file, `repo@rev:path` or a span `repo@rev:path:A-B`), and
`see` on every category but howto accepts files and spans besides notes; these anchors
are tracked for staleness like code links. The categories are:

| Category | Use | Fields |
| --- | --- | --- |
| `fact` | a verified statement about the system | `source_hint` |
| `decision` | a choice and its rationale | `status` (accepted, rejected, proposed), `decided_by`, `rationale`, `alternatives` |
| `convention` | a rule code should follow | `strength` (must, should) |
| `gotcha` | a trap and its workaround | `symptom`, `trigger`, `workaround`, `severity` |
| `howto` | a verified procedure | `command`, `prereqs`, `verified_at` |
| `todo` | tech debt or a follow-up noticed while working (wishes and ideas are `task`/`backlog`) | `status` (open, done) |
| `task` | an actionable work item | `status` (backlog, open, in_progress, blocked, done, cancelled), `priority` (p0–p3), `assignee`, `parent` |
| `document` | a long-form Markdown plan, research, analysis, review or spec (see [Documents](#documents)) | `doc_kind` (plan, research, analysis, review, spec; required), `status` (draft, current, superseded; default draft), `summary` (required, ≤300 chars) |

Any note can carry an `external_id` for an issue or merge request, such as
`AB-225` or `!386` (at most 64 bytes, no spaces). An active, unverified or
withdrawn note reserves its ID across all spaces in the workspace. Comparison
ignores ASCII case. A conflicting legacy add returns `note_conflict` on
`external_id`. Superseding a note keeps its ID unless the replacement names
another. On an editable General note, `memory_note_update` with an empty
`external_id` clears it.

Legacy tools select General. `memory_note_list` filters by exact `external_id`
within the requested state. A `memory_search` query equal to a live General
tracker ID starts with `External id AB-225: note-N …`. A reservation can
therefore block reuse even when that search finds no live note.

`backlog` is a recorded idea or owner wish that is not decided yet; `open` is decided and waiting in the queue. File wishes as `backlog`, move them to `open` when the work is accepted. Backlog tasks are not listed in the brief and do not count as open work.

`memory_note_list` orders a page before it is split into pages. `sort` is `updated`
(the default: newest change first), `created`, `stale` or `priority` (p0, p1, p2, p3,
then tasks without a priority; newest change first, then the highest id, within a
level). For `category: task` without a `sort`, the default is `priority`, so an older
p0 comes before a newer p2; pass `"sort":"updated"` for the newest change first. Every
other category is unchanged. `agent-memory notes list` takes the same values with
`--sort`. The order applies to the whole result: follow the cursor with the same
arguments.


Notes are private to the memory service: they live in `.agent-memory/notes.sqlite`
and are never exported to Git. Every write goes through the resident, which
redacts credentials, merges exact duplicates, reports near duplicates and applies
quotas. A write returns before the note is projected into the index; search finds
it at once through a fresh lane and through the index after the next projection.
Unverified notes rank below code and documentation. `memory_show note-N` shows the
full note, and `memory_status` reports note counts. `memory_note_update` edits a
note as a new revision: `body` replaces the text, while `append` adds a paragraph
after a blank line without rewriting the existing body (use one or the other).
The joined body keeps the size limit of its category.

### Size limits

A note is atomic: its body holds at most `body_max_bytes` (4000 by default). A
task also serves as the journal of its work, grown with `append`, so it holds
four times as much (16000 bytes), capped by `document_body_max_bytes`. A
document holds `document_body_max_bytes`. A refused write states the size the
body would have and the limit. A reply warns with the bytes left once less than
a fifth of the limit remains. Moving a note to a category with a smaller limit
is refused while its body does not fit. The Memory v1 capability report keeps
`body_max_bytes`, the limit of the other categories; a client that checks it
for tasks too stays on the safe side. A resident older than this change still
reads a larger task and applies 4000 bytes to its next body change.

Embeddings use only the title and the start of the body (1800 bytes together),
so search by meaning does not reach the end of a long journal; word search does.

### Writing from the CLI

`agent-memory notes add`, `update` and `supersede` send the request of the
matching MCP tool to the running resident, with the same validation, redaction,
quotas, attribution and reply. They never open a store themselves. The body
comes from a file or from stdin, so it needs no shell quoting:

```sh
agent-memory notes add --category gotcha --title "Fixture needs HOME" \
  --field severity=high --link about=app@HEAD:tests/run.rs --body-file - <<'END'
The test reads `$HOME`; set it to a temporary directory.
END
agent-memory notes update note-12 --append-file progress.md --field status=in_progress
```

`--link kind=target` and `--field name=value` repeat; a field value starting with
`{` or `[` is JSON and `name=null` clears the field.

The note goes to the workspace named with `--workspace`, else to the one the
resident serves for the working directory, and the reply names it. A directory
with its own `.agent-memory` is accepted only when the resident serves that very
root: a private workspace inside a served project, or a namesake of one
elsewhere, gets `nothing was written`. A resident older than this check cannot
confirm the root, so pass `--workspace` there. `--index-dir` is refused. The
launcher commands `notes vacuum` and `notes review-digest` choose their workspace
the same way, so they also need `--workspace` in a member's worktree that lies
inside another workspace.

An MCP note or checkpoint write without `workspace` is refused in the same case: its directory
has its own `.agent-memory`, and the resident serves only the enclosing project.
Set `workspace` to write there on purpose. MCP reads still answer from the
enclosing project.

If the resident does not confirm a write, or answers that it could not complete
it, the command says it may have been saved and does not send it again: check
`agent-memory notes list --state all` first.

### Where note text goes

Notes are stored only on the memory host. With embeddings **on** for a
workspace, the resident also sends the redacted title and the start of the body
(1800 bytes together, per document section for documents) of every note to the
configured embedding provider, as it does for code, documentation and search
queries. With embeddings **off** nothing is sent for indexing or search, and
`off` is the default of a new workspace. Redaction removes recognized
credentials only, not other private text.

To tell for the current workspace, run `agent-memory status`: the `Embeddings`
row reads `off (lexical search only)` or names the model of the last build. The
setting is `embeddings` in `.agent-memory/config.toml`; `[service] bm25 = true`
forces every workspace off. Agent jobs that are opted in under `[agents]`, such
as the vacuum, give note text to their own model provider whatever this setting
says.

### Measurements

Record a measurement once, as an `experiment` note with its inputs, parameters,
metrics and verdict. A document that needs the numbers links to that note with
`[result](mem:note-N)` instead of repeating them.

### Reading from another directory

`search`, `show`, `pack`, `trace`, `brief`, `status` and `notes list` take
`--workspace NAME` from any directory and read that workspace through the
resident, under the same access rules. Without it, a directory outside every
workspace gets an error that names the served workspaces to callers allowed to
list them (the service owner and its delegate). A ref, scope or link naming a
repository the workspace does not have is answered with the closest member name
and the list of members. A 0.8.58 CLI reading through a newer resident prints
that message but exits 0.

```toml
# Service or workspace config; workspace keys override service keys.
[notes]
# enabled = true
# adds_per_hour = 20        # per author
# mutations_per_hour = 60
# max_live = 5000           # active, unverified and withdrawn notes per workspace
# max_unverified = 300
# body_max_bytes = 4000      # a task holds four times this
# document_body_max_bytes = 65536
# max_note_seeds = 2        # note seeds per search page
# howto_reverify_days = 90  # older howto verifications are flagged
```

### Withdrawal and storage capacity

`agent-memory mode status` reports workspace capacity under **Live notes**
(`usage.max_live` in JSON). It counts active, unverified and withdrawn notes
in every space, including closed work spaces. The unverified count covers
only notes currently in that state. `memory_status` reports live General
notes, so its count can be lower.

Use [Memory v1](memory-v1.md) `memory_v1_note_withdraw` to take a recommendation
out of search and briefs while preserving its history. Withdrawal retains
both the storage slot and any tracker ID. Replaying a receipt does not
reactivate a note. An authorized General undo can restore the prior version
if the revision still matches, with no increase in capacity usage.

Legacy `memory_note_forget` on a live General note releases its slot and
tracker ID while retaining history. Legacy tools can display a withdrawn
note as `forgotten`. Check `current_state` with `memory_v1_note_get` to
distinguish the two. A withdrawn note keeps its reservations until
authorized disposal. To make room, forget eligible live notes or have the
owner adjust `max_live`.

### Bulk writes: migration mode

A bulk import by an agent would hit the hourly and daily quotas. The service owner (or
the Hub delegate) switches one workspace into migration mode before the import and back
afterwards:

```sh
agent-memory mode migration   # suspend the rate quotas of this workspace
agent-memory mode status      # mode, quotas and metered usage
agent-memory mode default     # enforce every quota again
```

The command selects the registered workspace containing the working directory, or the one
named with `--workspace`. It uses the resident's administrative settings method, so the
resident must run with an explicit service config. `--json` prints the settings snapshot.
The command starts no import or scan.

In migration mode, ordinary note writes by non-exempt authors skip `adds_per_hour`,
`mutations_per_hour` and `adds_per_day`. This covers MCP tools, note batches and undo.
Each such write marks its journal batch as unmetered in the same transaction. After
`mode default`, the quotas count the earlier writes again but never the marked ones. The
mode persists across restarts and has no timeout. It changes neither the saved or
configured base limits nor other workspaces. Storage (`max_live`), size and validation
limits, the `enabled` switch, attribution and permissions still apply. Running the current
mode again changes nothing. A review that joins a session's shared review batch stays
metered.

### Documents

A `document` is a note with a Markdown body of up to 64 KB (`document_body_max_bytes`).
It has the same id sequence (`note-N`), revisions, supersede, labels, author, journal,
undo and quotas as any note (one document counts as one note), plus the fields
`doc_kind`, `status` and `summary`. Superseding a document sets the old one's `status`
to `superseded`. A note cannot be moved into or out of the category; supersede instead.

Sections are the ATX headings (`#` … `######`) outside fenced code. Each has a slug: the
heading text lowercased, Unicode letters and digits kept, whitespace turned into `-`,
`-` and `_` kept, every other character dropped (`Risks & Mitigations` → `risks--mitigations`,
`Этап 2: Миграция` → `этап-2-миграция`); a heading without letters reads `section`, and a
repeated slug gets `-1`, `-2`, … in document order.

Links are standard Markdown links. A `mem:` target names memory and is checked on every
save: `[text](mem:note-142)`, a section `mem:note-150#risks` (the section must exist in
that document), code `mem:repo@rev:path:A-B` or a file `mem:repo@rev:path`, a commit
`mem:repo@sha`, a Run report `mem:ag-…` or a Pool record `mem:pool-…`. An unknown note,
a missing section or a malformed ref refuses the write and names the link, for example
`note_unresolved_ref: body: link [plan](mem:note-999) on line 4: note-999 does not exist`.
Checked links are stored as `mentions` links: they are graph edges, code and file anchors
are fingerprinted and go stale like note links (the document shows `STALE` and names
the link; rewrite it to the current ref to clear the flag), and `memory_show` of any note
lists the notes linking to it (`Linked from: note-150 document "…" #risks`). A link that
stays as written keeps its anchor when another part of the body is edited. Plain
`http(s)://` links are kept as `source` links (URL and link text) without a check. Links
inside code spans and fences are ignored; at most 256 body links per document. Explicit
`links` take `about` and `see` as for other notes.

Search indexes each section as a chunk of its own, `note-N#slug` (a long section continues
as `note-N#slug/2`), titled with the document title and the heading path, and the note
chunk `note-N` with the summary, the text before the first heading and the outline. A hit
reads `[note:document] note-150#risks Plan — Goals › Risks`. `memory_show note-N#slug`
returns that section with its subsections, the heading path and the nearby headings;
`memory_show note-N` returns the facts, summary, backlinks and outline first and then the
body, paged with a cursor. `memory_note_update` with `section` (a slug) and `body`
replaces the text under that heading, subsections included; with `append` it adds a
paragraph at the end of the section.

Hub read API (socket methods of the version-one protocol, not MCP tools; same access rules
as `note_list`). Each reply is a result page whose `data` holds the structured result and
whose `text` is a short summary; refusals come as `data.error` like the note tools.

- `document_list` `{kind?, status?, label?, state?, limit?}` with the request `cursor`:
  `data = {items, total, cursor?}`, most recently changed first; each item is
  `{id, title, kind, status, summary, labels, state, revision, updated_at, author, bytes, stale?}`.
  `state` is `active` (default), `unverified`, `superseded`, `forgotten`, `live` or `all`;
  `limit` 1–100 (default 50); pass `data.cursor` (also the page cursor) as the next
  request's `cursor`.
- `document_get` `{id}`: `data = {id, title, kind, status, summary, labels, state, revision,
  created_at, updated_at, author, model?, external_id?, stale?, markdown, outline, backlinks,
  links, revisions, superseded_by?, supersedes?}`. `outline` is `[{level, title, slug, line}]`;
  `backlinks` is `[{id, category, title, kind, section?}]`; `links` are the stored links
  (`mentions` with `label` = the `mem:` target as written and the anchor `status`, `source`
  with `label` = the link text, explicit `about`/`see`); `revisions` is
  `[{revision, at, actor, title}]`, newest first. Times are unix milliseconds.
- `document_revision` `{id, revision}`: `data = {id, revision, at, actor, title, markdown,
  fields, labels}` as stored for that revision.

For example `{"version":1,"selection":{"workspace":"agent-mcp"},"method":"document_get","arguments":{"id":"note-150"}}`.
Requests and the `document_get`/`document_revision` replies may be up to 256 KiB
(`MAX_DOCUMENT_FRAME`); other replies stay within 64 KiB. A resident older than this
release reads at most 64 KiB per request, so it refuses a large document write.

Storage: `notes.sqlite` schema version 4 adds the `note_document` table, a `label` column
on `note_links` and `url` link targets. Older stores upgrade in place on the first open;
the store is first copied to `notes.sqlite.v<N>.bak` (mode 0600, kept when present). An
older binary may reject an upgraded store. See the schema 5 rollback guidance above.

Links to code, files and symbols are anchored to the indexed revision with a
fingerprint of the linked lines. Every refresh that rebuilds the index checks them
against the new snapshot:

| Change | Result |
| --- | --- |
| same text at the same lines | fresh; the anchor advances to the new revision |
| same text elsewhere in the file (once), or the same declaration elsewhere | `moved`; lines (and path) are re-pointed |
| the anchored declaration changed | stale, `symbol-changed` |
| the text is gone or appears more than once | stale, `lines-changed` |
| the file is gone from the base | gone, `path-removed` |
| a worktree anchor whose text reached the base | promoted to the base |
| a worktree anchor whose branch left the index, text found in another indexed branch | re-anchored to that branch |
| a worktree anchor whose branch left the index, text not in the base or a branch | gone, `branch-gone` |
| a linked commit no longer reachable from an indexed revision | gone, `commit-unreachable` |
| a path glob that matches no file | stale, `scope-empty` |
| a `todo` whose touched code changed | stale, `code-changed-maybe-done` |
| a `howto` verified longer ago than `howto_reverify_days` | `unverified-age` (lists only) |

An open, in progress or blocked `task` gets a *possibly done* hint when its work looks
merged. It is not staleness: the task gets no `STALE` label, stale date, count or lower
rank. The strongest evidence wins and is part of the hint:

| Evidence | Hint |
| --- | --- |
| a `done_by` commit is in the member's base | `possibly-done: done_by repo@sha is in the base` |
| a base commit newer than the task's last update names `note-N` or its tracker id | `possibly-done: merged commit repo@sha (date) mentions AB-12, a hint only` |
| a base commit newer than that changed touched code | `possibly-done: touched code changed since the task's last update: target, a hint only` |

A mention must be a whole word, and a tracker id counts only with at least four characters,
letters and digits. Updating the task dismisses the two weaker hints; a `done_by` commit
stays until the task is closed or the link removed. Nothing changes a task's status.
Backlog and closed tasks are not judged. `memory_note_list` with `state: "possibly_done"`
lists the hinted tasks and the todos flagged `code-changed-maybe-done`. The check runs when
a refresh rebuilds the index, so a task recorded after the last source change is judged at
the next one.

A changed `touches` anchor of a task (other than backlog or cancelled) marks only that
link, because changing that code is the task's work. In the same way a changed document
behind a decision's `affects` link marks only the link: updating it is what the decision
asks for.

A shown document or note that a newer accepted decision `affects` carries the line
`newer decision note-N (date) concerns this, check it`. Link every document or note a
decision makes outdated with `affects`. A note stops warning once it is updated. A
document stops warning once its linked text changes, or when the indexed history shows a
change on or after the decision day. Commits older than the indexed history window are not
seen, so an old document may still carry the line.

A stale note keeps its state. Search ranks it lower and labels it `STALE <reason>`;
`memory_note_list` marks it and `state: "stale"` lists only stale notes;
`memory_show note-N` names the reason and the status of each link. Flag changes and
re-pointed anchors are journaled in a `refresh` batch. To re-anchor, pass the current
ref in `memory_note_update` `add_links`: it replaces the broken link of the same kind
on that file or symbol and clears the flag when no link is broken.

Every mutation is journaled. The service owner can review and revert changes on the
store directly:

```sh
agent-memory notes list --category task --status open              # by priority
agent-memory notes list --category gotcha --sort stale
agent-memory notes journal --note note-12
agent-memory notes undo b-1a2b3c4d5e6f7a8b   # a whole batch; j-42 reverts one entry
```

When `[run]` is enabled, the resident verifies an agent's `AGENT_RUN_LAUNCH_ID`
read-only against Run's `state.db` and records the agent lineage and model.

### Review, undo and the vacuum

`memory_note_review` records the owner's decision on a note, usually one from the
unverified queue (`memory_note_list {"state":"unverified"}`): `confirm` makes it active
and protects it from vacuum changes, `fix` edits and confirms it, `reject` keeps it
unverified with the reason (the vacuum may then forget it) and `delete` forgets it. The
calls of one review session (30 minutes idle) share one batch. `memory_note_undo
{"batch":"b-…"}` or `{"journal_id":N}` reverts a batch or one entry; entries changed later
are skipped and reported. Only the owner, without a Run launch, may undo an owner review
batch.

Undo skips rate checks. For callers subject to quotas, the whole undo rolls
back if it increases [workspace capacity usage](#withdrawal-and-storage-capacity)
above `max_live`, even in migration mode. An undo that keeps or lowers the
total can still proceed when the workspace is full.

The vacuum is an agent that tidies notes: it merges near duplicates, rewrites verbose
notes, re-anchors or unflags stale notes and moves doubtful notes to the unverified queue.
Memory decides whether a vacuum is due and what it may touch; Agent Run launches the
agent. The launcher calls

```sh
agent-memory --json notes vacuum plan            # due?, reason, work list; changes nothing
agent-memory --json notes vacuum apply           # opens a batch when due: brief, model, mcp_args
agent-memory --json notes vacuum close b-… --execution <run id>
agent-memory --json notes review-digest          # unverified queue and whether to notify
agent-memory --json notes review-digest --ack sha256:…
```

and starts the agent with the brief, model and effort from `apply`, and with the memory
MCP server run as `agent-memory <mcp_args>` (`mcp --notes-profile vacuum --batch b-…`).
That profile offers only the read tools, `memory_note_list`, `memory_note_update`,
`memory_note_supersede`, `memory_note_merge` and `memory_note_triage`
(`move_unverified`, `reanchor`, `unstale`, `forget`). The resident enforces the batch:
every change needs a reason and counts against `max_actions`, the batch refuses changes
after `max_minutes`, confirmed notes may only be re-anchored, merges stay within one
category, and `forget` is allowed only for an exact duplicate, a note superseded or a
`todo` done more than `forget_after_days` ago, or a note rejected by a review. One
`agent-memory notes undo b-…` reverts the whole run. The Run executions bound to vacuum
batches are excluded from the Run source.

```toml
[notes.vacuum]
# enabled = true
# min_work = 10              # skip when fewer notes need a look
# model = "claude-haiku-5-5" # only for an external launcher of `notes vacuum apply`
# effort = "low"
# max_actions = 60           # per batch, enforced by the resident
# max_minutes = 20
# forget_after_days = 30
# schedule = "daily 03:00-05:00"  # the resident's daily window, local time
# run_profile = "memory-vacuum"   # Agent Run profile of the scheduled agent
```

#### Daily vacuum in the resident

The resident can launch the vacuum itself, once a day per workspace. It is **off unless
the workspace config opts in** (see [Agent jobs](#agent-jobs-and-model-choice)):

```toml
[agents.jobs.vacuum]
enabled = true
```

Every minute the resident checks the window (`[notes.vacuum] schedule`, `daily HH:MM` for
one hour or `daily HH:MM-HH:MM`, default `daily 03:00-05:00`, local time, may cross
midnight). On the first check inside a window it runs `vacuum apply`; when a batch opens it
starts the agent with `agent-run start --profile <run_profile> --provider … --model …
--effort … --workdir <workspace root> --request-id memory-vacuum-…` (read-only, through
`[run] broker_socket` when set) using the `vacuum` chain of `[agents]`. When Run refuses a
start before admitting it (quota exhausted, no eligible account, cooldown) the next model is
tried with the same batch. After any other error the same start is sent once more under the
same request id, for which Run returns the agent it already admitted. If Run rejects the
request itself again, the next model is tried; if the outcome stays unknown (timeout, crash,
storage or runtime error), no other model is started. The started agent is bound to the batch, watched with `agent-run agents --active`,
and its batch is closed with the per-action summary once Run no longer lists it.

A window day is used once whatever happens (started, refused, not due, failed), and no
start happens while the previous agent is still active, even on a later day. The whole
state is the durable record `.agent-memory/job-vacuum.json` (day, batch, agent id, model,
every attempt and the result), written before Run is asked and after each attempt, so a
restarted resident neither repeats a day nor retries a start it never saw answered. Each
day is also kept for audit in [Vacuum history](#vacuum-history).
`agent-memory status` shows it:

```text
Vacuum daily 03:00-05:00, models claude/claude-sonnet-5-5:high → glm/glm-5.4:low
  last run 2026-12-11 running RUN_ID on glm/glm-5.4:low; refused: claude/claude-sonnet-5-5:high (quota_exhausted)
  next due 2026-12-12 03:00 (after the running agent finishes)
```

##### Vacuum history

The launch record only ever holds the latest day. Each day is also kept for audit as its
own private file, `.agent-memory/job-vacuum-<day>.json` (same owner-only permissions and
atomic write as the launch record, same fields). It is written by the save that settles the
day (`refused`, `failed`, `skipped` or `finished`), so it survives the Run execution
expiring, and a launch record left by an older resident is kept when the next day first
takes over. Before that, and for a day still `starting` or `running`, read the launch
record itself.

- **Look up a day**: read `job-vacuum-YYYY-MM-DD.json`. Only a strict calendar day names a
  file; nothing else from the record reaches a path. A day without a file usually had no
  recorded attempt (the job was off, the resident was down, or a running agent or an
  uncertain consolidation admission held the window), but it can also mean the audit file
  could not be written; the file's absence proves nothing by itself. The first settled
  result of a day is the one kept.
- **Joins**: `context` is the notes journal batch (`b-…`, the id `agent-memory notes undo`
  takes); `agent_id` and `consolidation_request_id` identify the Run execution and its
  request; `consolidation_cycle` names the archived consolidation cycle whose private
  preview it belongs to.
- **Safe labels only**: `stage` is the fixed code of the scheduler step that settled the
  day: `reconciliation`, `preparation`, `budget`, `archive_request`, `briefing`,
  `model_chain`, `vacuum_apply`, `evidence_recheck`, `interrupted`, `admission`,
  `completion`, `close`, `agent` (the notes-only agent ended without a successful answer).
  The kept file holds no free text: `result` is always left out,
  because a result can carry note evidence, experiment conflict lines or an older closing
  error even for a finished vacuum, and Run's refusal messages are dropped. For what a
  day did, read the launch record while it is still the latest day, or join through the
  batch, Run and cycle identifiers; the launch record's own result is never changed.
- **Days before step codes**: a record written by an older resident has no `stage`. Its
  refusal `consolidation preparation or subscription budget refused` covered four steps
  and is kept as `preparation_or_budget`; which step refused can no longer be told.
- **Audit only**: nothing reads these files. They never start, retry, reschedule or hold a
  launch, and a failure to write one is logged and never fails the launch.

The first page of the resident's `status` reply also carries the scheduler as structured
data, `result.data.vacuum` (absent from older residents, from in-process reads, and until
the scheduler's first check or after a failed one):

```json
{"enabled": true, "models": ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"],
 "window": "daily 03:00-05:00", "next_at_ms": 1797044400000,
 "last_run": {"state": "running", "model": "glm/glm-5.4:low", "started_at_ms": 1796958012000,
              "finished_at_ms": null, "actions": 4, "max_actions": 60,
              "by_action": {"merge": 2, "move_unverified": 1}},
 "last_completed": {"state": "finished", "model": null, "started_at_ms": 1796871600000,
                    "finished_at_ms": 1796872500000, "actions": 9, "max_actions": 60,
                    "by_action": {"merge": 3, "reanchor": 5, "update": 1}}}
```

`models`, `window` and `next_at_ms` are empty or `null` while the job is off. `last_run` is
the launch record's latest attempt; its `state` is the record's (`starting`, `running`,
`refused`, `failed`, `skipped`, `finished`), and `finished` means the agent ended
with a successful answer, or Run could not say how it ended. `last_completed` is the latest closed, not undone vacuum batch
an agent worked in (bound to a Run execution or holding journal entries); its `state` is
`finished`, `deadline` or `closed`. `actions` counts the tool calls the resident admitted in
the batch and `by_action` its journal entries per recorded operation name; both count
operations, not notes. `model` is the model Run admitted, known for `last_completed` only
while the launch record still names that batch. Whatever the store cannot answer is `null`.
No agent ids, batch ids, paths or error text appear.

Agent Run needs a profile that gives the agent the vacuum MCP server. A Run MCP catalog
entry has fixed arguments, so it names no batch: `--batch open` joins the workspace's open
vacuum batch, and once the scheduler has bound that batch to the agent it started, only
that Run execution may join it.

```toml
# Agent Run config: catalog entry
[mcp.memory-vacuum]
transport = "stdio"
command = "/path/to/bin/agent-memory"
args = ["mcp", "--notes-profile", "vacuum", "--batch", "open"]
```

and a `memory-vacuum` profile whose front matter selects it
(`mcp = ["memory-vacuum"]`) with a read-only workdir policy.

### Agent jobs and model choice

Every Run job the resident starts (the daily `vacuum`; `semantic_check` and later jobs
the same way) takes its models from one place, the workspace `[agents]` section:

```toml
[agents]
models = ["opencode-go/deepseek-v4.1-flash:max", "glm/glm-5.4:low"]  # primary, then fallbacks
allowed = []          # optional allowlist: "provider/model" or "provider/*"

[agents.jobs.vacuum]
enabled = true        # scheduled vacuum requires explicit opt-in
models = ["claude/claude-sonnet-5-5:high", "glm/glm-5.4:low"]  # optional per-job chain

[agents.jobs.semantic_check]
enabled = false
```

- Scheduled jobs and semantic checks still require explicit opt-in. A leftover
  `[agents.jobs.markdown_migration]` section from an older release still loads and has
  no effect (see [moving Markdown into notes](migration.md#move-markdown-knowledge-into-notes)).
- **Chain**, `provider/model[:effort]`: the job's `models`, else `[agents].models`, else
  the job's built-in chain (`vacuum`: `claude/claude-sonnet-5-5:high`, then
  `glm/glm-5.4:low`, because the vacuum rewrites notes), else the built-in default
  (`opencode-go/deepseek-v4.1-flash:max`, then `glm/glm-5.4:low`).
- **Allowlist.** When `allowed` is non-empty, every model of the chain (job overrides
  and fallbacks included) that matches no pattern is dropped; a chain left empty refuses
  the job with the reason, before Run is asked and before any batch opens.
- Malformed models, patterns and job names make the workspace config fail to load.

### Memory brief for sessions

Agents lose project rules after a context compaction or in a fresh session.
`agent-memory brief` prints a compact, deterministic digest of the notes worth keeping in
context. It reads `notes.sqlite` only (no embedding calls, well under 50 ms) and prints
nothing, exit 0, when there is no workspace, no notes, or `[notes] enabled = false`, so a
hook can run it blindly. A private index is read through the resident, like `search`.

```bash
agent-memory brief [--cwd DIR] [--workspace NAME] [--budget BYTES] [--json]
agent-memory brief "PHRASE" [--file PATH]...   # the notes of one task
agent-memory brief [--task note-N] [--repo NAME] [--path PATH]
agent-memory brief --counts          # one line for orchestrator sessions
```

```text
Project memory brief — atlas (all repos) · 11 notes · digest 4ccdace0c1a9e9ac
Conventions:
- Run cargo xtask check before every commit [note-1]
- Prefer small modules over long files [note-2]
Gotchas:
- The notes store is WAL: never copy notes.sqlite alone [note-3] → copy the -wal and -shm files too, or stop the resident first
Tasks in progress:
- note-4 Wire the brief into the Crew session hook (in_progress, ag-crew)
Urgent open tasks:
- note-5 Fix the stalled outbox on restart (open)
Recent decisions:
- Brief text is capped by bytes, not tokens [note-8]
Facts:
- The resident answers brief without embeddings [note-9]
For your task: memory_brief(query="…", files=[…]) or `agent-memory brief "…" --file <path>`.
```

Sections appear in this order and are omitted when empty, and each has a small cap.
Conventions (up to 4): `must` first, then the working directory's repository (or a label of
its name), then newest; rules scoped to another repository come last. Gotchas (2): that
repository's and workspace-wide ones, high severity first, with their workaround. Tasks in
progress (4): those whose title or body names the caller's branch, then those of the
caller's repository, then by priority; when any task is so linked, this section comes
first. Open `p0`/`p1` tasks (2), ordered the same way. Decisions accepted in the last seven
days (2). Facts (2): owner-confirmed ones or ones anchored in the working directory's
repository. The branch is read from the Git files of the caller's directory; `main`,
`master` and a detached head do not count.

Every `must` rule that applies to the caller's repository is kept while the budget allows,
whatever its age, and the other sections are trimmed to one entry before rules are dropped.
Every shown section counts the entries it leaves out in a `(+K more)` line, and a section
that lost every entry keeps its count when space is left; `Conventions` and
`Recent decisions` also name the way to list them. There are no review counts. The brief ends
with how to ask for the notes of one task. The default budget is 1,800 bytes. Titles are never cut to fit;
entries are dropped instead, from the bottom section up. The `digest` is a hash of the
included note ids and revisions, so a deliverer can skip a brief it already showed.
`--json` adds `workspace`, `repo`, `digest`, `bytes` and the included notes per section
next to `text`.

The same text is the socket method `brief` and the MCP tool `memory_brief` (`cwd`,
`workspace`, `budget`, `counts`). `--counts` prints
`Memory · <workspace>: tasks <open> open / <in progress> in progress / <blocked> blocked / <n> backlog · todo <n> open · digest <16 hex>`
with zero segments omitted except tasks (the `/ <n> backlog` segment appears only when there
is a backlog). The digest names the workspace and does not follow the totals, so a hook that
skips a digest it already showed prints the line once per session context. Every agent's
writes move the totals and a total says nothing about who is reading, so a change is no
reason to repeat the line; review totals are left out for the same reason, and `--json`
still reports them.

An orchestrator whose working directory lies above the served workspaces (for example
`~/projects` over `~/projects/agent-mcp` and `~/projects/sampledb`) gets an overview
instead of nothing: `brief` (and `--counts`, and `memory_brief` without a workspace) prints
one counts line per workspace that has notes, then a line naming `memory_brief(workspace=<name>)`
and `agent-memory brief --workspace <name>`.
The hook shows it at `SessionStart` and at a prompt only for workspaces whose line was
not shown yet. The resident supplies the list of served workspaces; without a running
resident the command prints nothing.

An explicit `memory_brief(task=…)` or `agent-memory brief --task …`, with `note-N` or the
task's external id and no phrase or files, answers with that task: status, date, its
description and the latest paragraph of its journal, then at most five related notes found
through its links (both ways, its parent and subtasks), the files it is anchored to and its
title, with the rules that apply to them. It lists no other mandatory rules. A closed task is
shown as such; an unknown reference or a note that is not a task is stated, with no general
notes in its place. A service older than the client has no task brief and the client says so.

A brief focused by `repo` or `path`, and one a hook or Bridge pull asks for with a configured
`--task`, keeps its two sections and prints no
workspace-wide counts. It names up to five stale notes that the focus itself matched, each
with its reason, under `Stale notes for this focus`.

#### Task brief by phrase or files

```bash
agent-memory brief "resident socket compatibility" [--file PATH]... [--task note-N] [--repo NAME]
```

`memory_brief` takes the same as `query` and `files`. The answer is at most five live notes
that are relevant to the task, each with its kind and status, date, key text (decision
rationale, gotcha symptom and workaround, document summary, otherwise the body), stale
reason and one linked file. It never adds general notes: when nothing qualifies it says so.

```text
Task brief — agent-mcp (agent-memory) · 1 of 420 notes · digest bde8b9cced2e7753
- note-131 [gotcha, severity high] 2026-12-10: Never add a field to the resident socket Response envelope: released clients deny unknown fields
  Symptom: older MCP fails to parse every resident reply after an upgrade Workaround: put new data in the result page (ResultPage) or a new protocol VERSION
Full note: memory_show(note-N) or `agent-memory show note-N`.
```

Selection reads the notes store only, without embeddings, so it also works in lexical
workspaces. A note qualifies when it covers enough of the phrase (rarer words count more,
a word in the title or labels counts more, endings are ignored for English and other
alphabets), is anchored to one of the files or scoped to it, or is named (`note-N`, the
task and its prerequisites). A long body without a title match must hold the words in one
passage, and at most two documents are chosen by text alone. Owner decisions and `must`
conventions that clearly apply come first, three at most. Stale matches that did not fit
are listed with their reason. Matching is lexical: a phrase in another language than the
notes finds little, and a subject that was never recorded can still return loosely related
notes. Done and cancelled tasks, done todos and superseded documents are left out.

A file may be repository-relative, `repo:path`, absolute or relative to the working
directory. The default budget is 4,000 bytes. A resident older than the client ignores
`query` and `files`; the client then states that the focus was not applied above the
general brief.

## Experiment conflicts and handoff

Experiment lists discover related structured results locally. The nightly
summary examines up to 16 recent runs and cites up to three disagreements.
Differences in inputs or measurement basis are reported for review. Results
never supersede an earlier note automatically. Free-text notes are outside
this comparison.

An assigned worker may supply `execution: "self"` on checkpoint reads and
saves. The resident resolves it from a live, verified execution in one workspace.
Assignment and revision checks still apply. See [`tests/checkpoint_live.py`](../tests/checkpoint_live.py) (`--help`)
for the two-worker qualification and [local archive tiering](conversations.md#local-archive-tiering)
for explicit rehearsal and upgrade. See [encrypted cold backups](conversations.md#opt-in-l4-and-l5-backups) for placement and recovery.

On a shared resident with allowed peers, set `service.checkpoint_owner_uid`
to one already allowed UID distinct from the service and its workers. Only
this UID may omit the execution selector to create, reassign or inspect tasks.
Without that setting, shared residents accept verified worker operations only.
A private resident without allowed peers retains local service ownership.
This setting does not grant registration or note-management privileges.
When configured, unregistering with `--include-notes` also requires this
checkpoint owner's UID because the purge deletes saved handoffs.
