# Agent-written memory ("notes") — design

Status: draft for owner review, 2026-12-09. Scope: design only. Requirements come from the owner
decisions of 2026-12-09. They appear in the task brief and are restated in §1.

Today every row in the index is *derived*: Git snapshots, commits, and verified Run/Pool records.
Notes are the first *authored* source. Agents write them through MCP, and later edits, staleness
checks and vacuum keep them in shape. Most of the choices below follow from one difference.
A derived row can be rebuilt from its source. A note cannot, so it has to be stored durably,
written quickly and every change has to be reversible.

## 1. Requirements (owner, 2026-12-09)

| # | Requirement | Where addressed |
|---|---|---|
| R1 | Seven categories (`fact`, `decision`, `convention`, `gotcha`, `howto`, `todo`, `task`), each its own list with its own extra indexing and link kinds. `task` was added by the owner on 2026-12-09 (§3.3) | §3, §4 |
| R8 | Notes stay strictly private inside memory: no Git export, ever (owner, 2026-12-09) | §2, §15 |
| R9 | The category set is defined in one place; adding a category is a one-line change plus its extension table (owner, 2026-12-09) | §3.3 |
| R2 | Optional links to code (`repo@rev:path:A-B`, symbols, commits); free-form labels | §3.3, §3.4 |
| R3 | Anyone with the memory MCP may write; no approval | §5, §9 |
| R4 | Timestamp, author (Run agent id / session, model), workspace on every entry | §3.2 |
| R5 | Code-linked entries are flagged possibly stale automatically when the code changes | §7 |
| R6 | Vacuum: periodic cheap background agent started via Agent Run (model/effort/schedule from memory config). It removes noise, duplicates and outdated entries and compresses them. Doubtful entries go to "unverified", not deleted. Journal with undo | §10, §11 |
| R7 | Unverified entries trigger a background Bridge inject to the orchestrator. The owner reviews (confirm / fix / delete) | §12 |

## 2. Key decisions (summary)

1. **Separate durable store `notes.sqlite`** in `.agent-memory/` is the source of truth. The main
   index gets a *projection* of it (chunks, nodes, edges, vectors) like archived reports. Reason:
   a refresh holds one `IMMEDIATE` write transaction on the main index for the whole build
   (`src/build.rs` `refresh::begin` … `tx.commit()`, embedding included), which can last minutes.
   A note write must take milliseconds and must not wait for that. Authored data also needs its own
   backup and `--delete-index` story. Notes never leave `.agent-memory/`: there is no Git export
   and no sync (R8).
2. **One `notes` table plus per-category extension tables and per-category views**, not six
   independent tables. Each category is still "a separate list": it has its own view, its own
   extension columns, partial indexes and allowed link kinds. Ids, revisions, the journal,
   supersede chains, FTS and projection stay shared.
3. **Notes are first-class search results with tiering.** Active notes rank like docs. Unverified
   notes are always placed below every code and doc seed. Stale notes are labeled and down-weighted.
   Superseded and forgotten notes never appear as seeds.
4. **Every mutation is journaled with full before/after snapshots inside the same transaction.**
   Undo works per entry or per batch (a vacuum run is a batch) and is itself journaled.
5. **Anchors store a content fingerprint**, not just a line range. On refresh the anchor is
   re-located (same blob, moved text, same symbol body). The note is flagged stale only when the
   anchored code actually changed or disappeared.
6. **Anyone can write, and guardrails do not depend on trust.** The guardrails are redaction,
   size limits, per-author quotas, exact-duplicate collapse and soft delete. Every destructive
   step can be undone. Hard purge is CLI-only, for the service owner.
7. **One category registry.** `agent_memory_core::notes::CATEGORIES` lists each category's
   name, fields (with choices and defaults), link vocabulary and rationale multiplier. Validation,
   the tool schemas, the `link_kinds` table, the `v_<category>` views and ranking all derive from
   it. Adding a category is one registry entry plus its `note_<name>` extension table (R9).
8. **Memory never talks to Bridge directly.** Bridge is outside memory's source set, and Run is the
   sole Bridge sender for maintenance notices. Memory publishes a review digest. Run's maintenance
   path turns it into a Bridge inject (§12).

## 3. Data model

### 3.1 Where it lives

```
<project>/.agent-memory/
  config.toml          # + [notes] and [notes.vacuum] sections (§13)
  index.sqlite         # main index: gains projection rows, schema v10
  notes.sqlite         # NEW: authored notes, revisions, links, journal (WAL, 0600)
```

The resident is the only writer of `notes.sqlite`. It serializes writes with a per-workspace
`tokio::sync::Mutex`. Readers (the search fresh lane, `memory_note_list`) use their own read
connections under WAL. Shared-access callers never open the file. They go through the socket, the
same as reads today.

### 3.2 Core tables (`notes.sqlite`, `user_version = 1`)

```sql
CREATE TABLE notes (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,      -- ref "note-<id>", never reused
    category      TEXT NOT NULL,                          -- validated against the registry (§2.7)
    state         TEXT NOT NULL DEFAULT 'active' CHECK (state IN
                    ('active','unverified','superseded','forgotten')),
    title         TEXT NOT NULL,                          -- redacted, <= 120 chars
    body          TEXT NOT NULL,                          -- redacted, <= 4000 bytes
    repo          TEXT,                                   -- member the note is about (nullable)
    revision      INTEGER NOT NULL DEFAULT 1,
    superseded_by INTEGER REFERENCES notes(id),
    text_digest   BLOB NOT NULL,                          -- sha256(normalized category+title+body)
    -- authorship (R4) -----------------------------------------------------------
    created_at    INTEGER NOT NULL,                       -- unix ms
    updated_at    INTEGER NOT NULL,
    author_kind   TEXT NOT NULL CHECK (author_kind IN ('run','session','cli','vacuum','owner')),
    author_id     TEXT,          -- Run agent id / lineage, or session id
    author_launch TEXT,          -- AGENT_RUN_LAUNCH_ID as reported by the MCP front end
    author_model  TEXT,          -- e.g. claude-sonnet-5-5 (verified when possible)
    author_uid    INTEGER NOT NULL,                       -- kernel peer UID (always trustworthy)
    author_verified INTEGER NOT NULL DEFAULT 0,           -- 1 when Run confirmed launch->agent/model
    client        TEXT,          -- MCP clientInfo name/version
    workspace     TEXT NOT NULL, -- recorded for export; storage is per workspace anyway
    -- review / staleness --------------------------------------------------------
    confirmed_at  INTEGER,       -- owner confirmation (pins against vacuum deletion)
    confirmed_by  TEXT,
    stale_since   INTEGER,       -- NULL = fresh
    stale_reason  TEXT,          -- 'lines-changed' | 'symbol-changed' | 'path-removed' | 'branch-gone' | ...
    unverified_reason TEXT,      -- why it was moved to unverified (vacuum or author)
    seq           INTEGER NOT NULL,                       -- global mutation sequence of the last change
    projected_seq INTEGER NOT NULL DEFAULT 0              -- seq last projected into index.sqlite
);
CREATE INDEX note_category_state ON notes(category, state, updated_at DESC);
CREATE INDEX note_state ON notes(state, updated_at DESC);
CREATE INDEX note_stale ON notes(stale_since) WHERE stale_since IS NOT NULL;
CREATE INDEX note_author ON notes(author_id, created_at);
CREATE UNIQUE INDEX note_live_digest ON notes(text_digest) WHERE state IN ('active','unverified');
CREATE INDEX note_dirty ON notes(id) WHERE projected_seq < seq;

CREATE TABLE note_revisions (          -- full history; update = new revision, same id
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    at INTEGER NOT NULL, actor TEXT NOT NULL,
    title TEXT NOT NULL, body TEXT NOT NULL, fields TEXT NOT NULL,  -- fields = category JSON
    PRIMARY KEY (note_id, revision)
) WITHOUT ROWID;

CREATE TABLE note_labels (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    label TEXT NOT NULL,                                  -- [a-z0-9._/-]{1,32}
    PRIMARY KEY (note_id, label)
) WITHOUT ROWID;
CREATE INDEX label_lookup ON note_labels(label, note_id);

CREATE VIRTUAL TABLE notes_fts USING fts5(title, body, labels, extra,
    content='', tokenize='unicode61');                    -- contentless; maintained by the writer
```

`notes_fts` serves `memory_note_list query=` and the search fresh lane (§6.3). `extra` holds the
searchable category fields (symptom, rationale, command, …).

### 3.3 Per-category extensions (R1)

Each category has a 1:1 extension table and a view `v_<category>` (`notes JOIN ext`). Extra
indexes exist only where that category has a real query pattern.

| Category | Extension columns | Extra index / purpose |
|---|---|---|
| `fact` | `source_hint` (where it was observed) | none beyond links |
| `decision` | `status` (`accepted`/`rejected`/`proposed`), `decided_by` (`owner`/`orchestrator`/`agent`), `decided_at`, `rationale`, `alternatives` | `(status, decided_at)`; rationale goes to FTS `extra` |
| `convention` | `strength` (`must`/`should`), `scope` rows in `note_scopes(note_id, repo, glob)` | `note_scopes(repo, glob)`: "which rules apply to this path" (§6.4) |
| `gotcha` | `symptom`, `trigger`, `workaround`, `severity` (`low`/`med`/`high`) | symptom/trigger go to FTS `extra`; symbol link index (§3.4) |
| `howto` | `command` (redacted), `verified_at`, `verified_by` (Run id), `prereqs` | `(verified_at)` for age-based re-verification |
| `todo` | `status` (`open`/`done`, default `open`) | `(status)` |
| `task` | `status` (`backlog`/`open`/`in_progress`/`blocked`/`done`/`cancelled`, default `open`), `priority` (`p0`–`p3`), `assignee` (Run agent id or free text), `parent` (task `note-N`) | partial `(status, priority) WHERE status IN ('open','in_progress','blocked')`; `(parent)` |

`todo` is technical debt or a follow-up noticed while working: open or done, nothing more; wishes and ideas are tasks with status `backlog`. `task`
is an actionable work item with a lifecycle. `backlog` is a recorded idea or owner wish not yet decided; `open` is decided and waiting in the queue. Status changes are free (no transition table): `backlog` ↔ `open` and every other move are plain `memory_note_update` edits; `backlog` is outside the partial index, brief sections, the `open tasks` count and vacuum rules. There is no CHECK on `status`, so adding the value needed no migration; `memory_note_list` filters tasks by `status`,
`assignee` and `parent`. A task's `parent` must be an existing task and may not form a cycle.

Category fields are passed as a `fields` object in the tools and validated per category. Changing
the category of a note is allowed through `update`. The old extension row moves into the revision
JSON and a new one is created.

### 3.4 Links and anchors (R2)

```sql
CREATE TABLE note_links (
    id INTEGER PRIMARY KEY,
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,          -- see matrix below
    target_type TEXT NOT NULL CHECK (target_type IN
        ('code','file','symbol','commit','path_glob','report','pool','note')),
    target TEXT NOT NULL,        -- normalized ref as stored in memory refs
    -- code/file/symbol anchors only:
    repo TEXT, rev TEXT, path TEXT, first_line INTEGER, last_line INTEGER,
    symbol_key TEXT,
    anchor_digest BLOB,          -- sha256 of whitespace-normalized anchored lines (or symbol body)
    anchor_excerpt TEXT,         -- <= 5 redacted lines, for show and for vacuum review
    anchor_base INTEGER NOT NULL DEFAULT 1,  -- 0 = only in an unmerged worktree
    status TEXT NOT NULL DEFAULT 'fresh' CHECK (status IN ('fresh','moved','stale','gone')),
    checked_gen TEXT             -- index generation of the last staleness check
);
CREATE INDEX link_note ON note_links(note_id);
CREATE INDEX link_file ON note_links(repo, path) WHERE repo IS NOT NULL;
CREATE INDEX link_symbol ON note_links(symbol_key) WHERE symbol_key IS NOT NULL;
CREATE INDEX link_target ON note_links(target_type, target);

CREATE TABLE link_kinds (category TEXT, kind TEXT, PRIMARY KEY (category, kind)) WITHOUT ROWID;
```

`link_kinds` is seeded by migration and checked by the writer. It is the per-category link
vocabulary:

| Category | Allowed link kinds |
|---|---|
| fact | `about` (code/file/symbol/path_glob), `source` (report/pool/commit/code/file), `see` (note/code/file) |
| decision | `affects` (code/file/symbol/path_glob), `decided_in` (report/pool/code/file), `implemented_by` (commit), `see` (note/code/file) |
| convention | `applies_to` (path_glob/file/symbol), `example` (code), `see` (note/code/file) |
| gotcha | `triggered_by` (code/symbol), `fixed_by` (commit), `seen_in` (report), `see` (note/code/file) |
| howto | `uses` (code/file), `verified_by` (report), `requires` (note) |
| todo | `touches` (code/file/symbol), `from` (report/pool/code/file), `done_by` (commit), `see` (note/code/file) |
| task | `touches` (code/file/symbol), `from` (report/pool/code/file), `done_by` (commit), `blocked_by` (note), `see` (note/code/file) |

0.8.11: record and related-reading kinds (`decided_in`, `source`, `from`, `see`) also accept
repository files and spans, so a decision can link to its ADR or a report file. Those
targets are anchored and checked on refresh exactly like code anchors (§7). The matrix is
the `CATEGORIES` table in `notes/mod.rs`; tool descriptions and refusals are generated from it.

Targets must resolve when the note is written. A code ref has to exist in the served snapshot, a
symbol has to match `nodes.symbol_key`, and a report has to exist in the archive. Unresolved refs
are rejected with the reason. This keeps staleness tracking honest: every anchor has a known
starting point. `path_glob` is the only target that may match nothing.

A ref given with a worktree revision is normalized to the member base when the anchored text
exists there. Otherwise it stays worktree-anchored (`anchor_base = 0`), see §7.

### 3.5 Why one table plus extensions rather than six tables

A single id space (`note-N`) lets refs, supersede and links work across categories. A gotcha often
turns into a convention, and a todo closes into a fact. There is also one FTS, one projection path,
one journal and one revision table, where six tables would need six copies or `UNION ALL`
everywhere. The "separate list" comes from the views, extension columns, partial indexes and the
link-kind matrix. The cost is one join, which is negligible at hundreds to thousands of notes.

### 3.6 Journal (R6)

```sql
CREATE TABLE note_batches (
    id TEXT PRIMARY KEY,         -- 'b-<ulid>'; every MCP call gets an implicit single-entry batch
    actor_kind TEXT NOT NULL, actor_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('write','vacuum','review','refresh','undo','import')),
    started_at INTEGER NOT NULL, finished_at INTEGER,
    summary TEXT, undone_by TEXT REFERENCES note_batches(id)
) WITHOUT ROWID;
CREATE TABLE note_journal (
    id INTEGER PRIMARY KEY,
    batch_id TEXT NOT NULL REFERENCES note_batches(id),
    at INTEGER NOT NULL,
    op TEXT NOT NULL,            -- add|update|supersede|forget|merge|move_unverified|confirm|
                                 -- reanchor|stale|unstale|undo
    note_id INTEGER NOT NULL,
    reason TEXT,                 -- required for vacuum/review ops
    before TEXT,                 -- full JSON snapshot: note row + extension + labels + links
    after TEXT
);
CREATE INDEX journal_note ON note_journal(note_id, at);
CREATE INDEX journal_batch ON note_journal(batch_id, id);
```

The journal row is written in the same transaction as the mutation. Snapshots are post-redaction
and never hold secrets. Journal retention: 180 days (configurable), with the oldest pruned during
vacuum. Hard purge also prunes that note's journal rows (§9).

## 4. Indexing

### 4.1 Projection into the main index

The main index treats notes like archived reports. Each live note (`active`, `unverified`)
becomes:

- one **chunk** with `source='note'`, `role='note'`, `ref='note-<id>'`, `date=updated_at`. Title is
  `"[<category>] <title>"`. Body is the body plus rendered category fields and labels. It gets the
  normal FTS (`lexical`) row and an embedding (redacted input, same provider, reused when the
  `input_digest` is unchanged);
- one **node** of kind `note:<category>` with node role `note`;
- one **edge** per resolved link. Edge type `note_<kind>` (e.g. `note_triggered_by`) goes from the
  note node to the code/symbol/commit/report node, with confidence 1.0. Evidence is
  `note-<id> link <n>`. `show`/`trace` on a code ref therefore list the notes about it as incoming
  links with no extra code paths.

Schema v10 of the main index:
- rebuilds `chunks` and `source_records` CHECK constraints to admit `source='note'` and
  `role='note'`. SQLite cannot alter a CHECK, so this is a copy-and-swap that preserves row ids,
  which keeps `embeddings` and `chunk_nodes` valid. FTS is rebuilt from content. This is a one-time
  cost on the first v10 build, in the same style as the int8 vector migration;
- adds `CREATE INDEX chunk_note ON chunks(source, ref) WHERE source='note'`.

Projection runs in two places:
1. **Notes-only fast path.** After a write, the workspace is marked `notes_dirty`. The refresh
   worker, if idle, embeds the dirty notes (a handful of inputs, outside any transaction), opens a
   short `IMMEDIATE` transaction, replaces the note chunks/nodes/edges, bumps the generation and
   commits. Typical latency is under 2 s with embeddings and under 100 ms lexical-only.
2. **Full refresh.** At the start of its transaction the refresh reads a consistent `notes.sqlite`
   snapshot and projects all live notes together with the staleness check (§7). Notes written
   during a long refresh stay dirty (`projected_seq < seq`). The fast path picks them up right
   after the refresh commits.

### 4.2 Read-your-writes: the fresh lane

Until a note is projected, `memory_search` also runs the query against `notes_fts` for dirty notes
only (indexed `note_dirty`, usually 0–3 rows). It fuses them into the lexical list at the rank a
normal note would get. This keeps "I just wrote it and cannot find it" from happening without
coupling the write to the refresh lock. The fresh lane is lexical only.

### 4.3 Vectors

No separate vector store. Note chunks live in the main `embeddings` table and the warm resident
vector set. Workspaces with `embeddings = false` stay lexical. Notes are sent to the embedding
provider under the same redaction rule as code and docs. The owner already approved this for the
other sources, so the note docs and `init` output will say notes are included.

## 5. MCP tools

All tools take the common `workspace` / `cwd` selection and return compact text plus
`structuredContent` (JSON with the same fields and `next_arguments` where useful). That matches the
existing five tools. Write tools are new resident `Method` variants (`NoteAdd`, `NoteUpdate`, …).
The `handle` peer-UID allowlist applies unchanged, so any allowlisted UID may write (R3).

### 5.1 Identity

The MCP front end (`agent-memory mcp`) attaches an `author` hint to each write request. The hint is
built from the process environment (`AGENT_RUN_LAUNCH_ID` and any Run agent id variable present)
and from MCP `clientInfo`. The optional `model` tool parameter overrides the model. The resident
adds the kernel peer UID and PID. When the Run broker is configured, the resident looks up the
launch id through the read-only operator API to get the agent id, lineage and model, and sets
`author_verified = 1`. Unverifiable hints are stored as given, with `author_verified = 0`.
Identity is attribution, not an access control.

### 5.2 Tool list

Phase 1 adds five tools, all visible to every client:

| Tool | Required | Optional | Effect |
|---|---|---|---|
| `memory_note_add` | `category`, `title`, `body` | `labels[]`, `links[]`, `fields{}`, `state` (`active` default, or `unverified` when the author is unsure), `repo`, `model` | creates `note-N` |
| `memory_note_update` | `id` | `title`, `body`, `labels[]` (replace), `add_labels[]`, `links[]` (replace), `add_links[]`, `remove_links[]`, `fields{}`, `category`, `state` (`active`/`unverified`), `reason`, `expect_revision` | new revision of the same claim |
| `memory_note_supersede` | `id`, `title`, `body` | same as add + `reason` | new note, old becomes `superseded` → new; for a *changed* claim (decisions must use this) |
| `memory_note_list` | — | `category`, `state` (`active` default; `unverified`, `stale`, `superseded`, `forgotten`, `all`), `label`, `author`, `repo`, `ref` (notes anchored inside a file or span), `query` (FTS within notes), `since`, `sort` (`updated`/`created`/`stale`), `limit` ≤ 20, `cursor` | list page |
| `memory_note_forget` | `id`, `reason` | — | soft delete: `state='forgotten'`, removed from projection, kept in journal; undoable |

`memory_show note-N` shows a single note: body, fields, links with live status, revision list and
supersede chain. `memory_pack` and `memory_trace` accept `note-N` too. No separate show tool.

Phase 3 adds:

| Tool | Profile | Effect |
|---|---|---|
| `memory_note_review` | all | `{id, action: confirm/fix/delete, title?, body?, fields?, reason?}`. `confirm` sets `active` and `confirmed_*`. `fix` = update + confirm. `delete` = forget. Intended for the orchestrator with the owner |
| `memory_note_undo` | all | `{batch}` or `{journal_id}`; reverts with conflict detection (§11) |
| `memory_note_merge` | vacuum | `{ids[], survivor, title, body, reason}`; survivor gets a new revision, others → `superseded` by survivor |
| `memory_note_triage` | vacuum | `{id, action: move_unverified/reanchor/unstale/forget, reason, link?, ref?}` with the vacuum restrictions of §10.4 |

Vacuum-profile tools are listed only when the MCP is started with
`agent-memory mcp --notes-profile vacuum --batch <id>` (§10.3).

`links[]` items have the form `{kind, target}`. `target` is a memory ref: `repo@rev:path:A-B`,
`repo@rev:path`, `symbol:<symbol_key>`, `repo@<sha>` (commit), `repo:<glob>` (path glob),
`ag-…`, `pool-…` or `note-N`.

### 5.3 Output format

Text output is compact, ASCII and line-oriented, like the search page. Examples:

```
note-57 added · gotcha · active · agent-mcp · rev 1
title: Refresh over the socket is owner-only
anchor: agent-memory@origin/main:src/resident.rs:1663-1665 (triggered_by, fresh)
labels: socket, auth
redacted: 0 · quota: 7/20 this hour
Similar (not merged): note-12 "Shared socket callers cannot refresh" 0.91
Next: memory_note_supersede {"id":"note-12", ...} if note-57 replaces it
```

```
Notes · gotcha · active · 1-3 of 14 · agent-mcp
1. note-57 Refresh over the socket is owner-only · 2026-12-09 ag-…7f2 sonnet-5-5 · socket,auth
2. note-31 Pack clamps budgets above 8 KiB · 2026-12-02 session …c01 opus-5-5 · STALE lines-changed
3. note-08 Refresh holds one write tx for the whole build · 2026-11-30 owner · confirmed
Next page: memory_note_list {"category":"gotcha","cursor":"…"}
```

Errors use the existing safe error codes plus `note_invalid` (validation failure with field and
reason), `note_unresolved_ref`, `note_too_large`, `note_quota`, `note_conflict`
(`expect_revision` mismatch) and `note_forbidden` (profile restriction). An exact duplicate is not
an error: the reply is `note-12 already records this (exact duplicate); nothing added`.

## 6. Notes in `memory_search`

### 6.1 Ranking rules

Notes enter the normal hybrid RRF lists as chunks with `role='note'`. Search applies these rules
after fusion, next to the existing role multipliers in `search.rs`:

| Note condition | Multiplier | Priority tier (lower sorts first) |
|---|---|---|
| active, confirmed | ×1.10 | code query: 1 (with docs); else 1 |
| active | ×1.00 | 1 |
| active + rationale query, `decision`/`convention` | ×1.65 (same as Pool decisions) | 1 |
| active + rationale query, `gotcha`/`fact` | ×1.30 | 1 |
| stale (any link `stale`/`gone`) | ×0.70, label `STALE <reason>` | unchanged |
| `todo` with status `done`, `task` with status `done`/`cancelled` | excluded unless the query is about notes | — |
| unverified | ×0.50, label `UNVERIFIED` | **4: below every code, test and doc seed** |
| superseded / forgotten | never a seed (reachable via show/history) | — |

At most **two note seeds** per search page, so notes cannot crowd out evidence. The exceptions are
when the query is about notes ("todo", "decision", a `note-` ref) or when `facets` target a note
label. Notes have no source lines, so the search page renders them as
`N. [note:gotcha] note-57 <title> — <first body line>` with a one-line provenance suffix.

### 6.2 Code-first is preserved

In code queries (`prefer_code`), production code keeps tier 0, so a note never displaces the code
it describes. The note appears as related context instead, see §6.4.

### 6.1.1 Status questions and archived documents (0.8.x)

A **status question** carries an issue or merge request id (`!386`, `#123`, `AB-225`) or a status
word (`status`, `progress`, `state`, `done`, `blocked`, `remaining`, "where are we") without
naming code to find. Rationale questions are never status questions. For one, live `task`,
`decision` and open `todo` notes get ×2.5, ×2.2 and ×1.6 and join tier 0, and Run/Pool report
sections dated within 90 days of the newest indexed report get ×2.0 and join tier 0 too. Both
therefore rank above documentation, which stays in tier 1. Unverified notes keep tier 4 and code
keeps its tier. Every other question ranks as before.

For every question, a documentation chunk whose path has an `archive`, `archives`, `archived` or
`old` directory component gets ×0.6 and is held at tier 2 or below. Code under such a path is not
affected.

### 6.3 Fresh lane

See §4.2. Dirty notes get the score a projected note would get under these rules.

### 6.4 Attached notes footer (per-category indexes paying off)

After the seeds are chosen, search looks up at most **two** notes linked to the shown refs, with a
budget of 300 bytes or less:
- `gotcha` via `link_file`/`link_symbol` overlapping a shown span;
- `convention` via `note_scopes` globs matching a shown path;
- an accepted `decision` via `affects` on a shown file.

```
Notes on shown code: note-57 gotcha "Refresh over the socket is owner-only" · note-22 convention (must) "…"
```

`show` and `pack` on a code ref list the same notes among their links (incoming `note_*` edges).

## 7. Staleness detection on refresh (R5)

Inputs per anchor: `repo`, `rev`, `path`, line range, `symbol_key`, `anchor_digest`. A full
refresh with changed snapshots runs this per code/file/symbol link after it builds the new chunk
and node set. The work happens inside the refresh transaction, reading the new rows.

1. **Same blob.** `source_files(repo, new_base, path)` digest equals the blob at the anchored rev →
   `fresh`, and the rev advances to the new base.
2. **Moved text.** The file changed but the whitespace-normalized anchored lines occur exactly once
   in the new file → `moved`: lines are re-pointed and the rev advanced. Journaled as `reanchor`,
   actor `refresh`. Not stale.
3. **Symbol.** The anchor has a `symbol_key` and the new snapshot has that node → compare the
   digest of its body. Equal → `moved`/`fresh` with re-pointed lines. Different →
   `stale: symbol-changed`.
4. **Changed.** The file exists but the text is not found → `stale: lines-changed`.
5. **Gone.** The path is absent from the new base → `gone: path-removed`. Rename detection is left
   to vacuum, which can search for the excerpt.
6. **Worktree anchors** (`anchor_base = 0`) follow their worktree HEAD. Once the text appears in the
   base, the anchor is promoted to base. When the worktree leaves the config and the text is not
   in base → `gone: branch-gone`.
7. **Commits** are immutable. A commit that becomes unreachable from every indexed ref →
   `gone: commit-unreachable`. Reports and pools never go stale.
8. **Path globs** (`applies_to`) matching zero files → `stale: scope-empty`.
9. **howto age.** `verified_at` older than `notes.howto_reverify_days` (default 90) →
   `stale: unverified-age`, a soft flag shown in list views but not in search labels.
10. **todo touches.** A `touches` anchor that went stale → `stale: code-changed-maybe-done`.

A note is stale when any link is `stale` or `gone`. Then `stale_since` and the first
`stale_reason` are set. When all links are fresh again (after re-anchoring by an agent or vacuum),
the flag is cleared and an `unstale` entry is journaled. Status changes are written to
`notes.sqlite` **after** the main transaction commits. They are recomputed from scratch on every
refresh, so a crash between the two commits only delays the flag and never corrupts it. Staleness
never changes `state`. Moving a note to `unverified` is a vacuum or owner decision.

Cost: one digest comparison per anchor. A text search runs only for changed files. With a few
thousand anchors this adds well under a second to a refresh.

## 8. Dedupe and supersede

- **Exact duplicate** (same `text_digest` among live notes): nothing is written. The existing id
  is returned and the duplicate's labels and links are added to it (journaled).
- **Near duplicate** (same category, FTS top-5 against `notes_fts`, then cosine ≥ 0.90 on the
  title+body embedding when vectors are available, else BM25 overlap ≥ 0.8): the note *is* created,
  so writing stays frictionless. The reply lists up to three candidates with
  `memory_note_supersede`/`update` hints. A `similar` pair row
  (`note_similar(a, b, score, seen_at)`) is recorded for vacuum. The embedding for the check is the
  same one the projection will store, so it is computed once.
- **Update vs supersede.** `update` refines the same claim (wording, links, labels, fields) and
  bumps `revision`. `supersede` records that the claim changed: the old note becomes `superseded`
  with `superseded_by`, stays readable in `show` and history, and leaves search.
  `decision` notes reject `update` of `title`/`body` once `status='accepted'`. A changed decision
  must be superseded so the old reasoning stays on record.
- `expect_revision` gives optimistic concurrency when two agents edit the same note.

## 9. Secret redaction, limits and quotas

**Redaction.** `title`, `body`, `fields`, `labels` and anchor excerpts pass through the existing
`Redactor::text` before storage, embedding or journaling. The unredacted text is never stored. The
reply reports how many spans were redacted. Labels and link targets must pass `safe_identifier`.
A note whose body is more than 50 % redaction placeholders is rejected (`note_invalid`,
"mostly secret material").

**Size limits** (config `[notes]`, defaults):

| Limit | Default |
|---|---|
| title | 120 chars |
| body | 4,000 bytes (notes are atomic; longer material belongs in docs) |
| each field value | 1,000 bytes |
| labels | ≤ 8, each ≤ 32 chars `[a-z0-9._/-]` |
| links | ≤ 16 |

**Quotas** (per author key = verified Run lineage, else `uid + clientInfo + launch id`):

| Quota | Default | On excess |
|---|---|---|
| adds per author per hour | 20 | `note_quota` with reset time and "update an existing note" hint |
| mutations per author per hour | 60 | `note_quota` |
| adds per workspace per day | 300 | `note_quota` |
| live notes per workspace | 5,000 | warn in replies from 80 %; refuse adds at 100 % until vacuum or owner cleans up |
| unverified queue | 300 | vacuum stops moving notes to unverified and reports `queue full` |

Quota counters come from the journal (`note_author` index, sliding window), so they survive
restarts with no extra state. The owner UID and CLI are exempt.

**Hard purge.** `agent-memory forget note-N` (CLI, service owner only, matching the existing
`forget ID`) deletes the note, its revisions, links, projection and journal snapshots. Use it for
leaked secrets that redaction missed. It is not available over MCP and cannot be undone.

## 10. Vacuum job (R6)

### 10.1 Configuration

```toml
[notes.vacuum]
enabled = true
schedule = "daily 03:30"        # or interval_hours = 24
min_work = 10                   # skip when fewer new/changed/stale/similar notes since last batch
model = "claude-haiku-5-5"
effort = "low"
max_actions = 60                # resident-enforced per batch
max_minutes = 20
forget_after_days = 30          # superseded / done-todo notes older than this may be forgotten
```

### 10.2 Who launches it

Memory decides *whether* vacuum is due and *what* it should do. Agent Run *launches* the agent,
which keeps Run's model, quota and accounting in one place.

- `agent-memory notes vacuum-plan --json` (also a socket method, owner/allowlisted UIDs) returns
  `{due, reason, batch_id, model, effort, max_actions, max_minutes, workdir, brief, mcp_args}`.
  It creates the `note_batches` row (`kind='vacuum'`, unfinished) only when `due`.
- The **launcher** calls the plan on schedule and, when due, starts a Run agent with the given
  model, effort, workdir and brief. The memory MCP server is configured with `mcp_args`
  (`mcp --notes-profile vacuum --batch <id>`).
- Owner decision 2026-12-10 (Q1 closed): Run has no scheduler; the **memory resident is the
  launcher**. Its daily scheduler (`src/resident/vacuum.rs`) runs only when the workspace sets
  `[agents.jobs.vacuum] enabled = true`. Inside the `[notes.vacuum] schedule` window it applies
  the plan, starts the agent with `agent-run start --profile <run_profile>` and the `vacuum` chain
  of `[agents]` (shared model choice, `src/agents.rs`), tries the next model when Run refuses a
  start, binds the started execution to the batch (`note_vacuum` action `bind`), watches
  `agent-run agents --active` and closes the batch when the agent is gone. One window day is
  used once; no start happens while an agent is active; the durable record
  `.agent-memory/job-vacuum.json` is written before each Run call, so a restart never repeats a
  start. The Run MCP catalog has fixed arguments, so the scheduled agent's memory MCP runs with
  `--batch open`: it joins the workspace's open batch, and only the bound execution may once the
  batch is bound.
- The vacuum run's report is excluded from report ingestion automatically (its execution id is
  added to the workspace's excluded runs via the batch row), so housekeeping does not pollute
  memory.

### 10.3 What the vacuum agent gets

- Tools: the read tools (`memory_search`, `memory_show`, `memory_pack`, `memory_trace`,
  `memory_note_list`) plus the vacuum profile: `memory_note_update`, `memory_note_merge`,
  `memory_note_triage`, `memory_note_supersede`. No `memory_note_add` (vacuum compresses, it does
  not invent), no `memory_note_undo` and no purge.
- No filesystem write and no Git. Its Run launch uses a read-only workdir policy, because it only
  needs memory.
- The brief (generated, versioned in the binary) contains: the work list (ids of new, changed,
  stale and similar-pair notes since the last batch, capped at 3 × `max_actions`), the rules of
  §10.4, the output format, and "when in doubt, move to unverified with a reason".

### 10.4 Rules enforced by the resident (not only by the prompt)

Every vacuum mutation must carry the batch id from its MCP args and a non-empty `reason`. The
resident refuses (`note_forbidden`):
- more than `max_actions` mutations in the batch, or any mutation after `max_minutes`;
- any change to a note with `confirmed_at` set, except flagging it stale or reanchoring it;
- `forget`, unless one of these holds: (a) exact duplicate of a live note; (b) `superseded` and
  older than `forget_after_days`; (c) `todo` with status `done`/`dropped` and older than
  `forget_after_days`; (d) the note is already `unverified` and was rejected by an owner review.
  Everything else that looks wrong goes to `move_unverified`;
- `merge` across categories, or merging into a survivor that is not live.

Typical vacuum actions: merge near-duplicates into one tighter note, rewrite a verbose note
(`update`), re-anchor a stale note after checking the code with `memory_show`, `unstale` when the
change is irrelevant, `move_unverified` when the code contradicts the note or provenance is thin,
and close `todo`s whose `done_by` commit is visible.

On completion the agent's final answer is free text. The resident closes the batch when the agent's
Run execution finishes (or at `max_minutes`) and writes `summary` with counts per action.

## 11. Journal and undo

- `memory_note_undo {batch}` replays the batch's journal entries in reverse. For each entry, if the
  note's current snapshot equals `after`, it restores `before`. Otherwise the entry is skipped and
  reported as a conflict (`note-31: changed after this batch by note_update at …`). The undo is a
  new batch of `kind='undo'` that references the original (`undone_by`). Undoing an undo is a redo.
- `memory_note_undo {journal_id}` reverts a single entry with the same rule.
- CLI mirrors: `agent-memory notes journal [--batch ID] [--note note-N] [--since …]`,
  `agent-memory notes undo ID`.
- Who may undo: anyone with the MCP (R3). Undo is journaled like everything else, so misuse is
  visible and reversible. Exception: undoing an owner `review` batch requires the owner UID or CLI.

## 12. Unverified queue and Bridge notification (R7)

### 12.1 Queue

The queue is `state='unverified'` (`v_unverified`), ordered oldest first, each item with
`unverified_reason`. `memory_status` gains one line:
`notes: 412 live · 9 unverified (oldest 2026-12-07) · 14 stale · last vacuum b-… 2026-12-09 03:41`.

### 12.2 Notification contract

Memory exposes a socket method `review_digest` (allowlisted UIDs) that returns:

```json
{"kind":"agent-memory/notes-review","workspace":"agent-mcp","unverified":9,
 "oldest_at":"2026-12-07T03:41:00Z","sample":[{"id":"note-31","category":"gotcha",
 "title":"…","reason":"code contradicts: budget clamp now 8 KiB"}],
 "batch":"b-…","digest":"sha256:…",
 "next":"memory_note_list {\"state\":\"unverified\"}"}
```

Delivery goes through Run, because Run is Bridge's sole sender for maintenance notices:
- When a vacuum batch closes with `unverified > 0`, and also daily if the queue is non-empty, Run's
  maintenance path (or the vacuum launcher, through a Run notice API) creates a maintenance notice
  addressed to the orchestrator bound for the workspace (Q2). Bridge delivers it as a
  **background inject**, not as a user turn.
- Notice text, at most 6 lines: count, oldest age, up to 3 sample titles, and the `next` call.
  Example: `agent-memory: 9 notes need confirmation in agent-mcp (oldest 2 days). Review them with
  the owner: memory_note_list {"state":"unverified"}`.
- Throttle: at most one notice per workspace per 24 h. The exceptions are a queue that grew by ≥ 10
  since the last notice, or a vacuum batch that produced new items, at most once per batch. The
  `digest` (sha256 of sorted ids) suppresses identical repeats. A `memory_note_review` call
  snoozes notices for 12 h.

### 12.3 Review

The orchestrator shows the owner the list (`memory_note_list state=unverified`, plus
`memory_show note-N` for detail). Each decision goes through `memory_note_review`:
- `confirm` → `active`, `confirmed_at/by`; protected against vacuum deletion.
- `fix` → new revision + confirm.
- `delete` → `forgotten` (soft, undoable by the owner).

All actions of one review session share a batch, created on the first call and closed after 30
minutes idle.

## 13. Configuration summary

`[notes]` holds `enabled` (false hides note tools and stops projection) and the limits of §9 as
keys (`body_max_bytes`, `adds_per_hour`, `mutations_per_hour`, `adds_per_day`, `max_live`,
`max_unverified`), plus `howto_reverify_days`, `journal_retention_days` and `max_note_seeds`.
`[notes.vacuum]` is described in §10.1. The service config sets defaults and the workspace config
overrides them, following the `[embedding]` layering rule.

## 14. Hub view sketch (phase 3, read-only)

A page per workspace, rendered from a new read-only `notes_overview` socket method:

```
agent-mcp · Notes                       412 live · 9 unverified · 14 stale · vacuum 03:41 ok
[fact 120] [decision 64] [convention 41] [gotcha 88] [howto 37] [todo 62 open]   label: [____]
--------------------------------------------------------------------------------------------
Unverified (9)            reason                                   age   author
 note-31 gotcha  Pack…    code contradicts: clamp now 8 KiB        2d    vacuum b-…
 ...
Stale (14)                link                                     since
 note-08 howto   Rebuild… agent-memory@…:xtask/src/main.rs:40-62   1d    lines-changed
Recent (20)  ·  Vacuum batches (b-…: 12 merged, 5 rewritten, 3 → unverified, 0 forgotten)  [journal]
```

Detail pane: body, fields, links with live status, revisions diff and journal entries. Actions stay
in the orchestrator and CLI. Undo buttons wait until Hub has an authenticated write path (Q5).

## 15. Migration and compatibility

- **Main index v9 → v10**: CHECK widening by copy-and-swap with ids preserved, the `chunk_note`
  index, and the new node kind and edge types (free text columns, no schema change). It runs on
  the first build of the new binary. An older binary refuses a v10 index, as it does for any newer
  `user_version`.
- **`notes.sqlite`** is created on the first write, or by `init`. It has its own `user_version` and
  migrations in `crates/agent-memory-core/src/notes/`. That is a core module, not a plug-in crate,
  because notes are part of the store and retrieval contract, not an external source.
- **MCP**: the five existing tools are unchanged. New tools are additive. `memory_show` and `pack`
  accept `note-N`. Older clients see a longer tool list and nothing else.
- **Socket protocol**: new `Method` variants under protocol `version: 1`. They are additive enum
  variants, so an older resident replies `invalid resident request`, which the MCP front end maps
  to "notes need a newer agent-memory resident".
- **In-process fallback** (service UID with the resident down) is read-only: notes are readable
  through the projection and writes fail with `notes_unavailable`. Since 0.8.11 every fallback
  reply and the write refusal start with the reason (`Read-only fallback: no agent-memory
  resident listens at <socket>; …`). The MCP falls back only when nothing listens on the socket
  (or, for reads, when the resident answers with another socket protocol, named as such); a
  reachable resident of another package version is still used, with the mismatch named.
- **Version handshake (0.8.11)**: a request carries `client` (the package version) and each
  result page carries `service` (the resident's). Both are optional fields where released
  receivers ignore unknown fields; the `Response` envelope rejects unknown fields in released
  clients and never changes. On a mismatch every MCP reply starts with `agent-memory MCP is
  outdated (client X, service Y): restart the MCP server or the session` (or `agent-memory
  service is outdated …` when the resident is older; a resident without `service` is older
  than 0.8.11). An error reply has no page, so the MCP uses the last version it saw, or asks
  once with `status`. A request without `client` comes from an MCP older than 0.8.11; the
  resident starts its note write replies with the outdated line for it.
- **`notes.sqlite` v3 (0.8.11)**: `notes.external_id TEXT` plus the partial unique index
  `note_live_external(workspace, external_id COLLATE NOCASE)` over live notes. Version 1 and 2
  stores migrate in place on the first writable open; a read-only open of an older store
  first runs that migration (only the store owner opens it directly). Journal snapshots
  written before v3 read with no `external_id`.
- **Index lifecycle**: `unregister --delete-index` would delete `.agent-memory/notes.sqlite`. It now
  requires `--include-notes`, or else it keeps `notes.sqlite` and deletes the rest (phase 2).
- **No export**: notes never leave memory (R8). There is no `notes export` and no Git sync.
- **Backups**: `notes.sqlite` is small. A private SQLite backup by the service owner (for example
  `sqlite3 notes.sqlite ".backup <private path>"`) is the supported backup.

## 16. Test plan

Unit (core, `cargo nextest run -p agent-memory-core --offline --locked`):
- validation (categories, fields, link-kind matrix, labels, sizes) and redaction: credentials in
  any stored field are never stored; mostly-secret notes are rejected;
- dedupe (exact collapse merges labels/links; near-duplicates via BM25 and a fake embedder);
  update/supersede rules, the accepted-decision rule, `expect_revision` conflicts;
- journal and undo: before/after on every op, restore, conflict skip, undo of undo; quotas with an
  injected clock;
- staleness resolver over fixture snapshots, one case per §7 rule, including duplicated text
  (ambiguous → stale).

Store/migration: a v9 fixture → v10 keeps chunk ids, embeddings, FTS hits and archived reports;
projecting twice yields identical rows and bumps the generation only on change.

Resident/integration (binary tests over a private socket under `AGENT_RUN_TEST_SOCKET_TMP`):
- a write during a long refresh (embedder stalled) returns in under 200 ms and is visible via the
  fresh lane, then via projection after commit;
- a disallowed UID is refused; allowlisted UIDs can write; author verification with a fake Run
  broker (verified and unverified paths);
- fast path latency budget, lexical-only and with the fake embedder;
- the vacuum profile: tools listed only with the flag; `max_actions`, `max_minutes`, confirmed-note
  protection and forget preconditions enforced; batch closes and summary written;
- `review_digest` throttling and digest suppression with a fake clock.

MCP: tool list and JSON schema snapshot; wire-shape tests for each tool, like the existing
`facet_wire_shapes`; compact text golden files for add/list/show/errors.

Retrieval quality (`agent-memory eval`): add a note-aware dev slice (about 20 cases) with gold
`note-N` refs. Gates: no regression on the existing set's file/span MRR (± 1 %); unverified notes
never outrank a gold code seed; at most two note seeds per page; the attached-notes footer stays
within the page budget.

Gate: `cargo xtask check` at the end of each phase.

## 17. Phased delivery

Estimates are focused worker-days, including tests and docs.

**Phase 1 — write, list and search (≈ 6 days)**
- `notes.sqlite` schema, writer, redaction, limits, quotas, exact and near dedupe, journal (with
  CLI undo, so forget is reversible from day one).
- MCP tools add/update/supersede/list/forget, socket methods, identity hints and Run verification.
- Main index v10, projection (fast path + full refresh), fresh lane, ranking tiers, `show note-N`,
  attached-notes footer, `memory_status` line.
- Acceptance: agents write and find notes in a real task; existing eval does not regress; a write
  during a forced rebuild is not blocked.

**Phase 2 — staleness (≈ 3 days)**
- Anchor fingerprints (already captured in phase 1, so no backfill), the resolver in full refresh,
  status write-back, stale labels in search/list/show, re-anchor via update, worktree promotion.
- Acceptance: fixture repos cover every §7 case; a real edit to an anchored function flags its note
  within one refresh.

**Phase 3 — vacuum, review and notify (≈ 5 days in memory + ≈ 2–3 days in Run/Bridge + ≈ 2 days Hub)**
- Vacuum plan/launch command, MCP vacuum profile and enforcement, merge/triage tools,
  `memory_note_review`, `memory_note_undo`, `review_digest`, batch lifecycle, excluded vacuum runs.
- Run: schedule or timer launcher, maintenance notice from `review_digest`; Bridge inject
  delivery (existing path).
- Hub read-only page.
- Acceptance: a seeded workspace with planted duplicates, stale notes and wrong claims is vacuumed
  within the budget. Duplicates merge, wrong claims land in unverified, nothing confirmed is
  touched. One undo restores everything. The orchestrator receives one background notice and the
  review flow clears the queue.

Total memory-side work is about 14 days, plus about 4–5 days in Run, Bridge and Hub.

## 18. Open questions for the owner

Resolved on 2026-12-09 for phase 1: new notes default to `active` (Q6); notes are embedded like
docs (Q7); the quota defaults stay and are configurable (Q8); notes stay private with no Git
export (Q4, R8); orchestrator identity is `uid + clientInfo` plus a Bridge or Claude Code session
id from the environment when present (Q3). Q1, Q2 and Q5 remain open for phase 3.

1. **Vacuum launcher.** Should Agent Run gain a generic schedule feature (recommended: reusable,
   keeps launches inside Run's accounting), or is a systemd user timer calling `agent-run start`
   acceptable as the phase 3 mechanism?
2. **Notice recipient.** Which orchestrator receives the review notice: the most recently active
   orchestrator bound to a session whose cwd is in the workspace (recommended), a fixed session
   from config, or every bound orchestrator of the workspace?
3. **Orchestrator identity.** Orchestrator (non-Run) sessions have no `AGENT_RUN_LAUNCH_ID`. Is
   there a stable session id we can read (a Bridge or Claude Code session id in the environment),
   or is `uid + clientInfo` enough for attribution?
4. **Notes in Git?** Should notes stay private in `.agent-memory/` (current design), or should a
   periodic `notes export` be committed to a docs path so humans see them in review? The latter
   would also make them visible to non-MCP tools.
5. **Hub actions.** Read-only Hub in phase 3 (recommended), or should Hub get confirm/undo buttons,
   which needs an authenticated Hub → memory write path?
6. **Default state for new notes.** The design uses `active` by default (no approval, R3) with
   ranking below code. Should notes from unverified authors (no Run verification) start as
   `unverified` instead?
7. **Embedding of notes.** Notes go to the embedding provider like code and docs. Confirm, or
   keep notes lexical-only.
8. **Quota defaults.** 20 adds per author per hour and 5,000 live notes per workspace are guesses.
   Adjust if pool runs with many members are expected to write heavily.

## 19. Phase 1 implementation notes

Phase 1 shipped in 0.8.0. These points refine or deviate from the text above:

- **Dirty tracking** uses one global mutation counter: every change (including forget, supersede
  and undo) sets `notes.seq`, and a note is dirty while `projected_seq < seq`. A per-note
  `projected_rev` would miss state-only changes that keep the revision.
- **Writer**: the resident keeps one notes connection per workspace behind a `std::sync::Mutex`
  and runs writes on the blocking pool. Each write is one `IMMEDIATE` transaction (WAL,
  `synchronous=FULL`); measured latency is 12–100 ms, dominated by the commit `fsync`.
- **Projection**: the refresh worker projects dirty notes after each write signal, after every
  build and at every source check, before the first build none (the build projects them). Note
  nodes are updated in place so incoming `see` edges survive. No `node_roles` rows are written
  for notes; ranking reads the note metadata from the node body.
- **Near duplicates** are lexical at write time (FTS top 5 in the same category, term Dice ≥ 0.8,
  recorded in `note_similar`). Embedding cosine at write time was left out to keep writes off the
  provider; the vacuum (phase 3) can add it.
- **Run verification** reads Run's `state.db` read-only (`attempt_launches.launch_id →
  execution_id → agents`), requires the launch's UID to match the peer when bound, and records
  the root agent as the lineage and the agent's model. The read-only operator API named in §5.1
  has no launch lookup yet. Verification only runs when the workspace's `[run]` source is enabled.
- **Quota exemption**: the service owner UID is exempt only without a Run launch or agent id, so
  Run agents running under the owner UID are still limited. The CLI is always exempt.
- **`enabled = false`** returns `note_disabled` from the write tools rather than hiding them; the
  tool list is static per MCP session.
- **Fallback**: without a running resident, `memory_note_list` and `show note-N` work in process;
  writes return `notes_unavailable`.
- **Not yet verified**: `memory_pack` and `memory_trace` starting from `note-N`; they resolve
  through the projected chunk and node but have no dedicated tests.

## 20. Phase 2 implementation notes

Phase 2 shipped in 0.8.1 (`crates/agent-memory-core/src/notes/stale.rs`). These points refine
or deviate from §7:

- **Where it runs**: inside the full refresh, after the graph is staged and before the note
  nodes are staged, reading the new `source_files` and the staged graph. The result is carried
  into the staged note projections, so search shows the new label in the same generation. An
  unchanged refresh (same source stamp) skips the check; the howto age flag waits for the next
  rebuild. A failed check is logged and leaves the previous statuses.
- **Rule 1** compares the fingerprint of the anchored lines at the same position in the new file
  (the old blob is no longer stored). Whole-file anchors compare the whole text, so any change
  flags them `lines-changed`.
- **Rules 2–3**: a text search for the normalized window runs only when the same position does
  not match. More than one occurrence is resolved by the enclosing declaration's span when the
  anchor has a `symbol_key`; otherwise it is stale. For a `symbol:` link the declaration may
  move to another file. A code link whose text changed inside a still-present declaration is
  `symbol-changed`. Declarations are looked up among `kind='symbol'` nodes only.
- **Rule 6**: worktree anchors are followed by checkout name, read from the previous snapshot's
  worktree labels; base promotion is tried first.
- **Rule 7**: a commit present in the staged graph is reachable; otherwise `git merge-base
  --is-ancestor` runs against each indexed revision of the member. An unknown answer (missing
  object) keeps the previous status.
- **Per-link reasons** are not stored; they are recomputed on every refresh. The note keeps the
  first reason in link order (`stale_reason`) and the time it was first flagged
  (`stale_since`). `checked_gen` is unused.
- **Write-back**: one `IMMEDIATE` transaction after the index commit. Notes edited since the
  check are skipped. A bare revision advance updates the link rows without a journal entry or a
  sequence bump. Flag changes (`stale`, `unstale`) and re-pointed or promoted anchors
  (`reanchor`) bump the sequence and are journaled in one batch of kind `refresh`, actor
  `refresh`. When the staged projection already shows the result, the note stays projected.
- **Projection text**: code and file links render as `repo:path` in the chunk body, so advancing
  or re-pointing anchors does not change the embedding input. The fast path embeds only chunks
  whose input digest changed.
- **Re-anchor via update**: an `add_links` code, file or symbol link replaces a non-fresh link
  of the same kind on the same file (or the same symbol for `symbol:` links), or a link with the
  identical target. After any update the flag is recomputed from the link statuses (and the
  howto age); clearing it is part of the `update` journal entry, not a separate `unstale`.
- **Undo** compares snapshots without the refresh-maintained fields (link status, revision,
  path, lines, base flag, code/file target text and the stale flag), so later refreshes do not
  block undoing an author's change. The restored anchors are checked again by the next refresh.
- **`unregister --delete-index`** removes everything in `.agent-memory/` except `notes.sqlite`
  and its WAL files; `--include-notes` removes the directory.

## 21. Phase 3 implementation notes (memory side)

Phase 3's memory side shipped in 0.8.2 (`crates/agent-memory-core/src/notes/vacuum.rs`,
`curate.rs`, `src/notes.rs`). The Run launcher and schedule, the Bridge notice and the Hub page
live in other repositories; §21.3 is their contract. These points refine or deviate from
§10–§12:

- **Commands.** §10.2's `vacuum-plan`/`vacuum-launch` became `agent-memory notes vacuum
  plan|apply|close` over one socket method `note_vacuum {action, force?, batch?, execution?,
  reason?}`. `plan` never writes (except closing expired batches); `apply` is `plan` plus opening
  the batch when due. There is no `vacuum-launch` wrapper in memory: launching is Run's job.
- **Schema v2** of `notes.sqlite`: `vacuum_batches(batch_id, max_actions, actions, deadline,
  forget_after_days, work, execution_id, closed_reason)` beside the `note_batches` row (kind
  `vacuum`, `finished_at` NULL while open) and `review_notices(at, digest, unverified, batch)`.
  At most one vacuum batch is open per workspace.
- **Work list** order: stale, near-duplicate (a `note_similar` pair seen since the last vacuum
  with a live partner), new, changed, then forget candidates (superseded notes and done todos
  older than `forget_after_days`). Confirmed notes appear only when stale. "Since the last
  vacuum" is the start of the latest batch that was not undone. Capped at 3 × `max_actions`.
- **Budget.** The `actions` counter is incremented inside the mutation's transaction, so a
  refused or failed call uses no budget. The deadline is `max_minutes` after `apply`; a call
  after it is refused, and the next `plan`, `apply` or `review-digest` closes the batch with
  reason `deadline`.
- **Enforcement** happens in the resident before the core write, keyed on the batch the MCP
  front end attaches to every write (`AuthorHint.batch`, from `--batch`). In the vacuum
  profile only update, supersede, merge and triage are accepted, each with a non-empty reason.
  "Flagging stale" on a confirmed note (§10.4) is the refresh's job, not a vacuum tool, so the
  vacuum may only `reanchor` a confirmed note. Forget case (a) compares normalized title and
  body against live notes of any category; case (c) accepts `done` only (todos have no
  `dropped` status); case (d) needs a `reject` journal entry in a review batch that was not
  undone. Merge and triage without a vacuum batch are refused.
- **Attribution.** Vacuum changes are stored with author kind `vacuum` and are exempt from the
  hourly quotas; the batch budget bounds them. The first `AGENT_RUN_AGENT_ID` (or launch id) seen
  on a vacuum write binds the batch's `execution_id`; `close --execution` binds it when the agent
  wrote nothing.
- **Triage actions.** `reanchor` replaces the named link (default: the first non-fresh code,
  file or symbol link) with `ref`, journaled as `reanchor`. `unstale` re-fingerprints every
  stale or gone code, file or symbol link at the base revision, journaled as `unstale`; path
  globs and commits cannot be unstaled. `move_unverified` respects `max_unverified` (refused
  as "queue full").
- **Merge** supersedes the merged notes first (journal op `merge`, `superseded_by` = survivor),
  then stores the survivor's new revision with the union of labels and links (journal op
  `merge`). An accepted decision keeps its wording as in update.
- **Review** adds `reject` to §5.2's `confirm/fix/delete`: it keeps the note unverified with
  `rejected by review: <reason>`, which is what forget case (d) needs. A review session is the
  author's review batch whose last call is less than 30 minutes old.
- **Undo** of a vacuum batch also closes it (reason `undone`). The owner-only rule for review
  batches allows the owner UID without a Run launch or agent id.
- **Notify rules**, in order: empty queue → no; digest equal to the last acknowledged notice →
  no; a vacuum batch closed after the last notice and the last review, which moved notes to
  unverified and was not the last notice's batch → yes (once per batch, even inside the review
  snooze); a review within 12 h → no; a notice within 24 h → yes only if the queue grew by 10;
  otherwise yes. Only `--ack` records a notice; reading the digest changes nothing.
- **Run exclusion.** `Workspace::excluded_runs()` adds every `vacuum_batches.execution_id`, so
  the refresh stamp changes when a vacuum is bound and the report is dropped like any excluded
  run.

### 21.1 Acceptance coverage

`notes::vacuum_tests` (core) and `notes::a_scripted_vacuum_agent_tidies_notes_within_budget_and_one_undo_restores_them`
(integration: real resident, CLI and two MCP clients) seed duplicates, a stale note, a wrong
claim and a confirmed note; a scripted agent started with the plan's `mcp_args` and
`AGENT_RUN_AGENT_ID` merges, moves to unverified and unstales within a budget of 3; the
confirmed edit, an ineligible forget, a missing reason and the fourth action are refused;
`close` reports the counts and the bound execution; `review-digest` notifies once and stays
quiet after `--ack`; one owner `memory_note_undo` restores every note, including the stale flag.

### 21.2 Not done in memory

The Bridge background inject and the Hub page (§14, `notes_overview`) are not implemented;
`schedule`/`interval_hours` are parsed but only the launcher reads them.

### 21.3 Integration contract for Run, Bridge and Hub

All commands run on the host with the workspace selected by `--root <dir>` (or the working
directory) and optionally `--workspace <name>`; with `--json` they print the structured result,
and a refused call exits non-zero after printing `{"error":{"code","field","reason"}}`. The CLI
reaches the resident over its socket (`--socket` overrides), so the caller needs an allowlisted
UID, not file access. The same calls are resident socket methods (`{"version":1,"selection":
{"cwd"|"workspace"},"method":"note_vacuum"|"review_digest","arguments":{…}}`).

Launcher (Run schedule or timer), per workspace, on `schedule`/`interval_hours`:

1. `agent-memory --json --root <dir> notes vacuum apply` →
   `{due, reason, batch_id, workspace, workdir, model, effort, max_actions, max_minutes,
   deadline, work[], mcp_args[], brief, brief_version}`. If `due` is false, stop.
2. Start a Run agent with `model`, `effort`, working directory `workdir`, a read-only workdir
   policy, a wall-clock limit of `max_minutes`, `brief` as the prompt, and one MCP server
   `agent-memory <mcp_args…>` (`--root <workdir> --workspace <name> mcp --notes-profile vacuum
   --batch <batch_id>`). Run must export `AGENT_RUN_AGENT_ID` (or `AGENT_RUN_EXECUTION_ID`) to
   the MCP process, which binds the execution to the batch.
3. When the execution ends (any outcome): `agent-memory --json --root <dir> notes vacuum close
   <batch_id> --execution <execution id> [--reason finished|failed|timeout]` →
   `{batch, summary, execution_id, closed_now}`. Closing twice is harmless.
4. Then, and once a day for every workspace: `agent-memory --json --root <dir> notes
   review-digest` → `{kind:"agent-memory/notes-review", workspace, unverified, oldest_at,
   sample[{id,category,title,reason}], batch, digest, next, notify, why, notice}`. If `notify`
   is true, send `notice` (at most six lines) as a maintenance notice to the orchestrator bound
   to the workspace; Bridge delivers it as a background inject. After delivery:
   `agent-memory --root <dir> notes review-digest --ack <digest>`. A `note_conflict` on ack
   means the queue changed; read the digest again.

Run must not ingest the vacuum execution's report: memory excludes it itself once the
execution id is bound, so no Run-side filter is needed. The owner reverts a whole run with
`agent-memory notes undo <batch_id>` or `memory_note_undo {"batch":…}`.

Hub reads the same resident methods with opt-in structured fields (0.8.49):

- `status.data.notes_summary` is null when no notes store exists. Otherwise it holds
  `live`, `unverified`, `oldest`, `stale`, `pending`, `openTasks`, `backlogTasks`
  and `categories`, all excluding documents. The legacy status text is unchanged.
- `note_list` accepts `notes_only: true`, applying the exclusion before pagination and
  echoing `data.notes_only: true`, and `include_detail: true`, adding each note's
  structured `items[].detail` from the row's revision. Pages may be shorter when
  necessary to fit the 256 KiB frame. Follow the returned cursor until it is absent.
- `review_digest` with `notes_only: true` returns the number, oldest date and sample
  of unverified notes excluding documents. It echoes `data.notes_only: true` and
  accepts no acknowledgement or cursor. It cannot change the store. A mixed queue
  has `notify: false` and `why: null` because notice decisions cover the full queue.

Old residents ignore the optional arguments and do not send the markers. Callers must
check the marker before treating the returned values as notes-only.

## 22. Memory brief (0.8.3)

`crates/agent-memory-core/src/notes/brief.rs`, `src/brief.rs`. A session-start digest so agents
keep project rules across compaction and resume. Contract for deliverers (a Claude Code
SessionStart hook, Agent Run through Bridge):

- **Surface.** `agent-memory brief [--cwd] [--workspace] [--budget] [--counts] [--json]`, socket
  method `brief {budget?, counts?}` (cwd and workspace travel in the request selection) and MCP
  tool `memory_brief`. Pure reads of `notes.sqlite`; the resident answers in its notes lane.
  Empty output (no data, exit 0) when no workspace, no live notes, or `[notes] enabled = false`.
- **Selection.** Active notes only. Per-section caps: conventions 6, gotchas 3, tasks in
  progress 4, urgent open tasks 3, decisions 3, facts 3. Conventions: rules of other repos
  last, then `must` first, then the cwd's repo (or a label of its name), then newest. Gotchas: the
  cwd's repo first, then severity, then recency; with a repo of the cwd, that repo's and
  workspace-wide (no `repo`). Tasks: `in_progress`, and `open` with p0/p1, by priority; `backlog` tasks are never listed, only counted in the `Review:` line as `Backlog: N tasks`. Decisions:
  `accepted` (or no status) created within seven days. Facts: `confirmed_at` set, or `repo` / a
  link in the cwd's repo.
  `Review:` counts live `unverified` and live `stale` notes. The cwd's repo is the member whose
  checkout or configured worktree contains it (deepest wins).
- **Budget.** Default 1,800 bytes, clamped to 256–16,384. `(+K more)` follows the shown items
  and counts every note not shown (cap or budget). Over budget: titles 100 → 80 characters, then
  the Review line, then items from the bottom section up to each section's floor of two, then
  one, then none; only then whole sections drop.
- **Digest.** First 16 hex of SHA-256 over workspace, scope, live count, and for each shown
  section its included `note-N@revision`, trimmed counts and the review counts: equal digest, equal
  text. `--counts` hashes only the six counts and the workspace.
- **Hook** `agent-memory hook context --host claude|codex`: `SessionStart` prints the brief and
  resets the session's counts record; `UserPromptSubmit` prints the counts line when its digest
  differs from the record, then stores it (`<state>/agent-memory/hooks/<session_id>`, 0700 dir,
  0600 file, symlinks refused, files older than seven days pruned; ids that are not plain
  identifiers are hashed into the file name). The envelope matches `agent-quota hook context`.
  The whole call is bounded at 1.8 s and every failure is silent with exit 0.

## 23. Reply text (0.8.4)

Every MCP reply is compact templated text, with no `structuredContent` unless the server runs with `--structured` (0.8.5; Claude Code shows structured content to the model instead of the text, and errors name their code in the text). Templates: (`src/templates/*.txt.j2`, `src/reply.rs`, one shared
MiniJinja environment with strict undefined values and a fuel limit); the structured data
(`Outcome`, `ListPage`, status report) travels only in `structuredContent` behind `--structured`. Core returns data, not
text, for outcomes, lists and the status counts; `show` keeps its core-built detail text. The
resident's socket status page keeps its text form for the CLI follower and adds the structured
status as `data`; the MCP front end turns it into the CLI's summary (`human::status_reply`).

**Overview above the workspaces (0.8.5).** `brief` from a directory that no served workspace
contains but that contains served workspaces (`Served::overview`, `notes::overview_method`)
returns one counts line per workspace with live notes, sorted by name, and
`More: memory_brief(workspace=<name>)`. `data.digest` hashes the per-workspace digests, so the hook
shows the lines at a prompt only when a count changed. The CLI asks the resident when it finds no
workspace config; any failure there prints nothing.
