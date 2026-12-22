# Retrieval and index architecture

## Crates

- `agent-memory-core` owns the SQLite schema, data model, retrieval, evidence coordinates, and source, embedding, and language contracts.
- `agent-memory-source-git` reads Git objects and commit history. `agent-memory-source-run` collects verified Run reports. `agent-memory-source-pool` reads authorized Pool observer projections.
- `agent-memory-mcp` defines the resident socket protocol and hosts the MCP stdio tools.
- `agent-memory-embed-openai` implements the OpenAI-compatible provider.
- The `agent-memory` binary owns workspace discovery, CLI commands, and the explicit plug-in registry. Its Git, Run, Pool, and OpenAI plug-ins are default-on Cargo features.

The Rust, TypeScript (TS/TSX/JS), Python, CSS/SCSS, HTML and Go language crates own their pinned Tree-sitter grammars and embedded queries. They extract declarations and doc comments, resolve language-specific imports and calls, detect tests, and identify evidence spans. The frontend graph carries stylesheet imports, JSX and HTML selector use, DOM lookups, custom property references and literal translation entries. Other tracked languages retain line-window search. The `agent-memory-proto-*` crates extract contracts for their respective protocols.

## Protocols, paths, and refresh

The default-on HTTP, RPC/socket, MCP, SQL, and configuration plug-ins attach provider and consumer evidence to source. HTTP contracts preserve method, path template, operation, and section. Hub observer contracts preserve the resource, adapter, and native call evidence. Dynamic or ambiguous endpoints appear with their reason in graph-stats and source links.

Ranked sources always come first on a search page, and relations never reorder them. The two pages differ only in how much navigation follows the sources:

- The resident and MCP page (also `search --evidence`) may add one bridging path and up to two related refs. `graph: false` or `--no-graph` removes them.
- The plain CLI page lists sources only. `--graph` adds the related refs and up to two typed chain lines after them.

`memory_trace` and `agent-memory trace` follow the full chains. A contract match is one traversal hop. If a symbol has no direct contract, search can use an explicitly labeled same-file match.

## Result pages

A search returns the best few matches, not every occurrence. Use exact text search, such as `rg`, for a complete list.

Every listed row carries readable text. A record without a file path, such as a Run report or an archived turn, shows its title and best matching line, and a row with neither is dropped. Archived turns take one slot only when their whole text matches once case, punctuation and id-like tokens (agent, turn and pool ids, UUIDs and long hexadecimal digests) are set aside; numbers still tell turns apart. A note row names its category, status and date, and a note body of at most 700 bytes is shown whole.

A matching Markdown table row is shown whole up to 800 bytes. A full page gives up that width, lower ranks first, before any listed row gives up its text. Other long lines are cut between words around the first query term and marked with `…`. Search, show and pack then name the `memory_show` call with `full=true` that reads the cut lines.

A code file with a generated-code header, the same marker that excludes it from the syntax graph, ranks behind hand-written code unless the question names the file.

## Indexed code languages

The default code patterns cover Rust, TypeScript and JavaScript, Python, Go, C and C++, C#, Java, Kotlin, Scala, Swift, Ruby, PHP, shell, SQL, PowerShell and web templates and styles. Languages without a grammar use line-window search. `init` stores the patterns in the workspace config. A stored list that still equals an earlier default follows the current one; an edited list is used as written. The first refresh after an upgrade indexes the added files and, with embeddings on, embeds them.

## Trace and pack

Example commands:

    agent-memory trace 'agent-hub@origin/main:server/src/observations.ts:65-66' --depth 4 --query 'Quota snapshot adapter'
    agent-memory pack 'agent-hub@origin/main:server/src/observations.ts:64-99' --query 'Quota snapshot' --budget 1600
    agent-memory show 'agent-hub@origin/main:server/src/observations.ts:64-99' --query 'Quota snapshot'

Pack also accepts an entire quoted chain line. Windows are ordered by relevance across refs, include complete indexed guards when applicable, and share a byte budget. Pass the printed --cursor with the same refs and query to continue. Give a larger budget when a complete window cannot fit.

Build checks Git revisions, Run report metadata, configuration, and the embedding fingerprint before refreshing an unchanged index. Changed snapshots retain matching chunk rows and vectors, including chunks readdressed under a new Git revision. The graph is rebuilt against the new snapshot and only new or changed embedding inputs are sent to the provider.

Search consolidates identical excerpts across indexed snapshots and labels matching worktrees. A hit in a branch overlay has the ref `repo@<12-character head>:path:lines`, a `branch` field and `(branch NAME)` on its list line, where NAME is the branch, or the directory of a detached checkout. Its score is multiplied by 0.9, so the base wins a near tie. When the base and a branch hold the same span or declaration, the base copy is kept and marked `(also changed in NAME)`. It gives each symbol one seed slot shared with its doc comments and evidence spans. Displayed refs use the member's base alias for the index's pinned base revision, or a 12-character commit prefix. Existing full refs still work.

Run build once on an older index to migrate its stored search vectors to normalized int8. The provider fingerprint probe remains f32 and is checked against a fresh f32 embedding. Migration keeps the original chunk and model identities and compacts the SQLite file when there are enough free pages to reclaim. An unmigrated read-only index continues to use its original f32 vectors.

Chain expansion follows indexed calls, references, and contracts. A file-only endpoint fallback is limited to an isolated seed with a small endpoint neighborhood, and its evidence is labeled. Endpoint keys and handler evidence rank paths against the query. A weak first contract cannot be promoted just because it crosses a repository boundary.

## Profiling and evaluation

The resident overlaps lexical retrieval with a fresh embedding request. It
caches completed evidence pages by index generation and request. Its
`query-cache.sqlite` stores a bounded set of exact embedding vectors keyed by
model fingerprint and a digest of the redacted input. The embedding probe
remains mandatory before using a cached vector. New questions still depend on
provider latency. Build retains redacted first-parent syntax projections in
`history-projections.sqlite` and reads Git patches only for missing commits.
Both caches live alongside the workspace index. Refresh computes a candidate graph
and reconciles the live rows by stable identity. This preserves existing rows for
unchanged observations and keeps publication atomic. The candidate's nodes and
spans are staged beside the live graph; its roles, edges and unresolved
observations stay in memory and are compared key-ordered with the live rows, which a
separate read-only connection loads while files parse, so publication writes only
the changed rows. Protocol detection and the closing source stamp run beside the
single SQLite writer. `build --json` reports each phase in `timings`; the phases
`history_read`, `protocol_extract`, `protocol_bind` and `embedding_worker` overlap
the others. Complete redacted file
bodies are deduplicated in the index so show and pack can skip Git reads for
pinned snapshots. Missing bodies still resolve through Git.

The OpenAI transport shares pooled connections across readers and negotiates
HTTP/2 on supporting HTTPS endpoints. The resident warms the connection with
the configured probe independently of socket request admission. A fresh query
can prepare bounded graph neighborhoods while awaiting the vector. The
newline-delimited search JSON reports the embedding request and decode time
as `embedding_ms` when it calls the provider.

Run the evaluator against an existing index with a development dataset.

```sh
agent-memory eval dev-set.json > results.json
```

A dataset is a JSON array with `id`, `type`, `question`, and `gold` for each
case. Gold contains `repo`, `path`, inclusive `start_line` and `end_line`,
and an optional `role`. Repository commits can use `repo` and `commit`.
An optional `hops` list names `from` and `to` as zero-based positions in
`gold` plus an optional edge `kind`. For chain and impact questions without
typed hops, the report uses adjacent gold spans in dataset order as a proxy.

The JSON report includes file and span hit rates and MRR up to ten seeds.
`answer` covers the MCP first-search page, measured with a fresh query
embedding for each question, and reports its lines, bytes and latency.
Chain measures the compact paths available in search output. Show uses the first seed, pack
uses the visible chains and the first five seeds, and trace starts from the first
seed. A direct trace call can take comma-separated refs or a copied chain.
Packs give explicitly supplied refs precedence over copied chains and can add
a directly referenced constant or a topical contract's other endpoint. Recall counts distinct gold evidence covered and precision counts the
matching lines or hops among all lines or hops shown. Latencies exclude
process startup and socket transport. Diagnostics identify unindexed gold,
ranked-out evidence, absent graph hops, and missed windows.
