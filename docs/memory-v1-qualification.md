# Memory v1 candidate qualification

The development candidate on 2026-12-18 advertised 18 v1 tools. Both modes
of the [independent Node consumer](../tests/memory_v1_consumer.mts) passed
against the actual candidate bridge, using a synthetic notes resident and
a separate synthetic archive socket peer. Both modes also passed on the
final consumer. The notes smoke verified that identical task drafts in
different work spaces receive distinct IDs under the default duplicate
policy. It also compared loose and tight budgets on a two-section brief,
with the tight budget truncating the General section and returning a
continuation. The TypeScript guide snippet read one note. See the [smoke commands and fixture prerequisites](memory-v1.md#independent-node-smoke).

| Check | Observed result |
| --- | --- |
| Candidate test suite | 791 passed, 3 skipped. |
| Candidate and released 0.8.57 mixed binaries | Checked bridge and resident pairing, notes migration, and old read and write refusal on the migrated store. |
| Synthetic owner checkpoint and paired handoff | Checked owner checkpoint behavior and paired note handoff with reply loss. |

Live simultaneous Run access and a live archive daemon under separate
UIDs remain separate qualification work. Release packages, comparison
with embeddings enabled, and approved release thresholds have yet to
be verified. The published 0.8.57 build lacks v1. The candidate
observations below do not establish intermediate schema compatibility.

## Reproduce the measured baseline

The tables show the first two baseline runs of the
[benchmark](../tests/memory_v1_bench.py) on Linux on 2026-12-18, using the
Cargo development profile with embeddings disabled. Build a reviewed
candidate and pass its absolute executable path as `MEMORY`. Use Python 3.11+, Git, and a
short, private writable `TMPDIR` for the disposable fixture sockets.

```sh
cargo build --offline --locked --bin agent-memory
python3 -B tests/memory_v1_bench.py --memory "$MEMORY" --notes 100 --cold-probes 3 --probes 30
```

Each layout stores 100 synthetic notes. The fixture uses finite note
rates sized for seeding and measured writes. The workload keeps writes
metered and uses fixture-specific limits in place of normal workspace
quotas. Search and brief select one space
in the General and durable layouts, and eight of the ten work spaces in
the third layout. The limit is five items per selected space. Brief has a
16,384-byte shared item budget. Selection fan-out and returned item count
both differ across layouts, so the timings compare these workloads as run.

## Latency

Cells give p50 / nearest-rank p95 in milliseconds for one serial MCP call.
Each cold probe measures the first operation after resident and bridge
restart and discovery. The OS page cache is left alone. With three
cold samples, p95 equals the maximum. The 30 warm samples per operation
follow one unmeasured call per operation on a reused connection.

| Run | Layout | Phase | Note get | Note update batch | Search | Brief |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| 1 | General only | Cold | 3.29 / 4.82 | 33.65 / 37.28 | 8.02 / 8.39 | 7.25 / 8.12 |
| 1 | General only | Warm | 2.47 / 11.24 | 16.19 / 25.54 | 4.37 / 5.76 | 3.87 / 14.32 |
| 1 | One durable | Cold | 2.96 / 6.50 | 53.99 / 381.75 | 5.36 / 6.74 | 4.69 / 10.00 |
| 1 | One durable | Warm | 2.47 / 4.33 | 13.80 / 16.28 | 4.48 / 7.55 | 3.87 / 5.48 |
| 1 | Ten work | Cold | 3.01 / 3.61 | 23.39 / 23.52 | 22.09 / 29.22 | 13.12 / 15.14 |
| 1 | Ten work | Warm | 2.52 / 4.20 | 13.34 / 16.48 | 15.66 / 28.43 | 11.61 / 17.45 |
| 2 | General only | Cold | 3.32 / 4.86 | 21.43 / 24.40 | 5.45 / 5.64 | 5.04 / 5.26 |
| 2 | General only | Warm | 2.79 / 11.43 | 17.41 / 26.28 | 5.14 / 7.94 | 4.52 / 13.17 |
| 2 | One durable | Cold | 3.29 / 3.31 | 28.88 / 454.22 | 5.39 / 5.53 | 5.27 / 5.60 |
| 2 | One durable | Warm | 2.43 / 4.13 | 12.42 / 17.85 | 4.37 / 7.24 | 3.77 / 6.65 |
| 2 | Ten work | Cold | 4.08 / 4.39 | 23.22 / 30.01 | 20.95 / 33.32 | 17.05 / 21.28 |
| 2 | Ten work | Warm | 3.00 / 4.77 | 14.63 / 20.52 | 20.28 / 32.36 | 16.47 / 22.05 |

The one-durable outliers were isolated second cold update probes,
381.75 ms in the first baseline run and 454.22 ms in the second.
A third run used the same workload in the order General, ten work, one
durable. Its durable cold updates took 22.68, 21.93, and 24.31 ms in probe
order. A fourth run returned to the original order of General, one
durable, ten work. Its durable probes took 34.20, 91.50, and 43.23 ms.
The cause remains unresolved. Production performance and release
readiness require separate qualification.

## Response sizes

Cells give median compact structured-envelope bytes and median returned
items as bytes / items. JSON-RPC framing and display content are excluded.

| Run | Layout | Phase | Note get | Note update batch | Search | Brief |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| 1 and 2 | General only or one durable | Cold | 558 / 1 | 165 / 1 | 3331 / 5 | 3304 / 5 |
| 1 and 2 | General only or one durable | Warm | 559 / 1 | 166 / 1 | 3331 / 5 | 3305 / 5 |
| 1 and 2 | Ten work | Cold | 558 / 1 | 165 / 1 | 26465 / 40 | 16992 / 24 |
| 1 and 2 | Ten work | Warm | 559 / 1 | 166 / 1 | 26466 / 40 | 16986 / 24 |

## Resident memory and storage

Resident idle RSS is Linux `VmRSS` after warm probes and a short pause.
Peak is the maximum resident `VmHWM` among the sampled processes. These
figures cover the resident only. The post-seed synchronous lexical
rebuild measures the legacy index, which projects General notes only.
SQLite sizes are logical main-file lengths just after that rebuild.

| Run | Layout | Idle RSS (KiB) | Peak RSS (KiB) | Rebuild (ms) | Legacy index (bytes) | Notes store (bytes) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | General only | 52444 | 59260 | 314.06 | 348160 | 618496 |
| 1 | One durable | 51176 | 60972 | 314.25 | 266240 | 626688 |
| 1 | Ten work | 51756 | 61656 | 314.08 | 266240 | 630784 |
| 2 | General only | 55900 | 59032 | 314.11 | 348160 | 618496 |
| 2 | One durable | 51584 | 64456 | 314.29 | 266240 | 626688 |
| 2 | Ten work | 51696 | 61460 | 314.23 | 266240 | 630784 |

These two development runs describe one synthetic workload with
embeddings off. Release thresholds remain to be established.
