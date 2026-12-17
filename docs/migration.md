# Index upgrades and moving Markdown into notes

## Upgrade an index

Keep the resident and the MCP client on the same release. Before replacing
the binary, back up the workspace state, including `notes.sqlite`. Use an
owner-controlled SQLite backup or a consistent offline snapshot. For a local index, run `agent-memory build`
with the new binary. For a registered index, restart the resident and request
`agent-memory refresh` as the service owner. Check `agent-memory status` and
restart long-lived MCP sessions. For older vector indexes, the build handles
the [int8 conversion](retrieval.md#protocols-paths-and-refresh). See the
[archive rehearsal and upgrade runbook](conversations.md#local-archive-tiering)
for an independently deployed conversation archive.

## Notes schema v6 rehearsal (unreleased)

Use isolated copies only. Steps 1–3 of Memory Spaces share one migration.
Even a read can upgrade a store. Normal note opens in the previous release
reject v6, but direct readers such as quota usage and checkpoint evidence can
bypass that check. Stop every old process and keep older binaries away from v6.

1. Stop all access, including background jobs. Record the last committed
   write and verify a restorable SQLite backup. An offline snapshot must
   keep the database and its WAL together. Copying the main file alone
   can lose committed writes.
2. Opening v5 creates a private `notes.sqlite.v5.bak` before migration.
   A retry reuses it only if its schema and rows match the current store.
   Use an independent file. Symlinks and Unix hard links to the source are
   refused. SQLite header and page layout differences are harmless. On a stale
   or aliased backup error, keep access stopped, verify the current store and WAL
   against the recorded boundary, and preserve the old backup and any
   sidecars together under a separate private name. Reopen the current
   v5 store to create and verify a fresh backup.
3. Check IDs, revisions, states, links, journal and receipts before admitting
   writes. Until then, rollback may use the verified v5 snapshot and old
   binary after confirming the write boundary. **Once writes are enabled,
   fix forward.** Stop writes on failure, preserve the current store and
   recover all later changes and receipts on a compatible schema. Stay
   read-only if continuity cannot be proven.

The first successful v1 call binds the notes store to the registered workspace
name. `unregister --delete-index` retains notes by default. Register the same
root again under the **same name**. A different name or conflicting labels on
legacy notes cause `store_mismatch`. Legacy-only stores stay unbound until v1
use. Preserve a mixed store for offline reconciliation. No rename command or
automatic relabeling is provided.

An authorized restore with lost history requires explicit acceptance of the
loss and a new `store_id` before writes resume. Clients must rediscover the
generation and reconcile outstanding operations before retrying. Raw file
replacement is unsupported and can silently retain a stale generation.
The offline core helper `spaces_v1::rotate_store_id` has no operator command.
This rehearsal does not authorize production use.

## Checkpoint backup and recovery rehearsal (unreleased)

The private `checkpoints.sqlite` file holds both legacy checkpoints and
the separate v1 heads, generation and save receipts. Owner discovery adds
the v1 tables in one transaction. Reads never provision them. The file uses
SQLite's rollback journal. Checkpoint and notes commits are independent.

1. Stop all users and writers, including hooks. Record the canonical root,
   workspace name, `store_id`, `checkpoint_store_id` and last acknowledged
   task revisions. Back up both databases outside disposable index state.
   Use verified SQLite backups or consistent offline file sets including
   `checkpoints.sqlite-journal` if present and the notes WAL. Never discard a
   hot journal. Preserve owner-only checkpoint permissions and independent
   regular files.
2. Verify recovery on private copies with the same registration. Check
   SQLite integrity, both generations, legacy assignments and captures, and
   v1 heads and receipts against the recorded boundary. Restore the entire
   checkpoint store, including its receipts. Rebuilding the index cannot
   recreate them. If continuity is uncertain, keep access stopped.
3. If an authorized recovery accepts loss of checkpoint history, rotate
   `checkpoint_v1_identity.checkpoint_store_id` before reopening. Verify
   the original singleton, workspace and root, then assign a fresh
   `'cp_' || lower(hex(randomblob(16)))` in one offline transaction and
   verify exactly one row changed. No operator command performs this step.
   Rotate a notes generation that lost history separately as described above.
   Never relabel retained task heads or rewrite old fingerprints.
4. Clients must rediscover both generations and reconcile ambiguous saves
   and references before further writes. A retained task pinned to an old
   notes generation returns `store_mismatch` even after rediscovery. Use
   a fresh task key and an explicitly reviewed draft for a new assignment.
   A raw file swap can reuse a stale identity and is unsupported.

## Move Markdown knowledge into notes

Memory does not scan, classify or import Markdown on its own. Tracked
Markdown stays searchable as documentation. To keep its knowledge as notes,
write them through the ordinary note tools (`memory_note_add`,
`memory_note_update`, `memory_note_supersede`), one reviewed note at a time. Duplicate checks, content limits, redaction and the live-note quota
apply as for any other note.

A large manual transfer can exceed the rolling note write rate. Suspend that
rate for one workspace explicitly and restore it when the transfer is done:

```sh
agent-memory --workspace NAME mode migration   # suspend ordinary note write rates
agent-memory --workspace NAME mode status      # show the current mode
agent-memory --workspace NAME mode default     # restore the configured limits
```

The mode covers only the selected workspace and starts no jobs. It stays
active until you switch it off. Return to default mode before downgrading
to an older release that cannot read the new settings. See [note write
limits](notes.md#bulk-writes-migration-mode) for the full scope.

## Retired automatic Markdown migration

Releases up to 0.8.51 offered an automatic migration (`agent-memory migrate`,
`agent-memory markdown-cleanup`, the resident `markdown_migration` method and
Hub's **Start migration**). These are removed. The resident rejects the old
method as an invalid request and starts no classifier jobs. Existing data
stays as it was:

- Notes written by an earlier migration are ordinary notes. Their journal
  entries and receipts remain in `notes.sqlite`.
- A workspace config that still has `[agents.jobs.markdown_migration]` loads
  unchanged. The section has no effect and can be removed.
- The private `markdown-migration.json` plan and its lock file next to the
  index are no longer read. Keep them with a backup or delete them.
- Search coverage recorded by an applied migration still applies. An exact
  Markdown file version stays out of text search while every note that covers
  it is active, current and unchanged. A changed file or note makes the file
  searchable again on the next refresh. Git evidence remains available by
  reference. Nothing records new coverage.
