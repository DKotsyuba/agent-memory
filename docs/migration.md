# Upgrades and reviewed Markdown migration

## Upgrade an index

Keep the resident and the MCP client on the same release. Before replacing
the binary, back up the workspace state, including `notes.sqlite` and any
incomplete Markdown migration state. Use an owner-controlled SQLite backup or
a consistent offline snapshot. For a local index, run `agent-memory build`
with the new binary. For a registered index, restart the resident and request
`agent-memory refresh` as the service owner. Check `agent-memory status` and
restart long-lived MCP sessions. For older vector indexes, the build handles
the [int8 conversion](retrieval.md#protocols-paths-and-refresh). See the
[archive rehearsal and upgrade runbook](conversations.md#local-archive-tiering)
for an independently deployed conversation archive.

## Reviewed Markdown migration

After `agent-memory init` registers a project, use **Start migration** in Hub → Memory → Documents or run `agent-memory migrate` in the project as an authorized administrator. Both use the same resident and plan. Registration and viewing status do not start models. The resident needs Run access and note writes enabled. The workspace model chain and provider allowlist still apply.

Use `agent-memory --root /path/to/project migrate --check` with local workspace access to count Markdown files, sections and planned model jobs. This reads the checkout and local configuration directly and leaves the saved plan untouched. It does not check provider availability or consume quota. The last scan status can describe an older checkout or a previous version.

Use `agent-memory migrate --status` to review the plan and repeat with
`agent-memory migrate --status --offset N` using the returned offset. Eligible tracked Markdown sections are sent to the configured models in bounded batches and consume provider quota. Status reports durable progress by section and model job, with a remaining-time estimate once enough work settles. Review every page of the exact plan for categories, states, protected paths, and duplicate targets.

Confirm eligible rows in Hub or use `agent-memory migrate --apply TOKEN`. The preview counts the new note writes separately from duplicate pins and manual review. The ordinary note writer uses count limits scoped to the exact approved additions for that transaction. The configured limits remain in force for subsequent ordinary writes, and the preview shows when these additions would reach live-note capacity. Approval, source version, existing note revisions, and all content limits are verified before the atomic commit. Review rows and source files stay untouched. Changed evidence requires a fresh scan.

If the resident stops during classification, rerun `agent-memory migrate` on the same workspace and source snapshot. It continues from saved classifier admissions in the original Run store. A source, model, or Run store change during an incomplete scan stops recovery. If application is interrupted, retry `agent-memory migrate --apply TOKEN` with the same approval. Keep the workspace's private migration state together with its original notes database for recovery, and preserve the matching binary version once it has written new checkpoints or receipts.

For `legacy_interrupted`, review the previous classifier jobs in Run. From the resident service account, run `agent-memory migrate --workspace NAME --reconcile-interrupted` once the jobs have settled. The command records the reconciliation, checks the active Run listing, and returns the workspace to idle. It starts no jobs and writes no notes. Start a new scan separately when authorized.

Application writes eligible notes and verifies their revisions. After refresh, an exact file version can disappear from text search only when current searchable notes cover every section and the sections together match all file bytes. Git evidence remains available by reference. Inbound reference checks, build dependencies and external links protect files from cleanup and still allow exact search coverage. Required documentation, ambiguous sources and incomplete migrations remain searchable. A changed file or note invalidates coverage on refresh. Successful nightly consolidation may flag overlap but never runs a migration.

After application, copy the plan token from Hub. From the owning account run
`agent-memory --root ROOT markdown-cleanup --repo NAME --plan TOKEN` to preview cleanup.
Check external backlinks independently. Add `--apply` only after review to create a local deletion commit in a clean standalone checkout. No push is performed. Use Git revert to restore files. A new scan replaces the current plan.
