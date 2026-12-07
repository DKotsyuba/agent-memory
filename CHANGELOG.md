# Changelog

## Unreleased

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
