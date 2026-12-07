# Changelog

## Unreleased

## 0.1.1

- Add group-accessible resident sockets with an explicit caller UID allowlist for shared read tools.
- Keep workspace indexes private and reserve refresh for the service UID. Shared clients receive a clear error when the resident is unavailable.

## 0.1.0

- Index Git snapshots and durable Run and Pool records into isolated project workspaces.
- Search code, documentation, commits, and reports with hybrid ranking, typed graph paths, and evidence packs.
- Serve workspace indexes over an owner-authenticated Unix socket and expose read-only MCP tools over stdio.
- Refresh from local Git references and source APIs, and package a verified binary with service templates.
