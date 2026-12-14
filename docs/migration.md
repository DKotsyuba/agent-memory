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
