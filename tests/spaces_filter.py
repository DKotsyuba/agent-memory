#!/usr/bin/env python3
"""Measure pre-ranking note scope filters with only Python and SQLite FTS5.

Run `python3 tests/spaces_filter.py`. The two FTS tables and all synthetic notes
live in a private in-memory database. Python 3.11+ and SQLite 3.43+ with FTS5
are required.

The base FTS table matches notes/schema.sql. The query follows notes/read.rs
`fresh`: live-state filter, BM25, note ID tie-break, then LIMIT. The experiment
uses the entire live set because a scoped notes search must include projected as
well as dirty notes. The extra FTS table tests adding an indexed scope column to
that table. A zero BM25 weight excludes direct scoring of the scope term, but
the extra token still changes document length. Both tables use corpus-wide IDF.

Timings include SQL execution and fetching IDs on a warm connection. They
exclude result hydration, socket and MCP overhead, disk and cold cache effects,
and production SQLite build differences. Scope validation, cursors, brief,
projections, and embeddings require their own integration checks.
"""

import argparse
from contextlib import closing
from math import ceil
import random
import sqlite3
from statistics import median
import sys
from time import perf_counter_ns


LIVE = "n.state IN ('active', 'unverified')"
TEXT_COLUMNS = "{title body labels extra}"
LIMIT = 20
PROBE_BUDGET_MS = 250
GLOBAL = f"""
    SELECT f.rowid
    FROM notes_fts f CROSS JOIN notes n ON n.id = f.rowid
    WHERE notes_fts MATCH :expression AND {LIVE}
    ORDER BY bm25(notes_fts), f.rowid LIMIT :limit
"""
POST_LIMIT = f"""
    WITH ranked AS MATERIALIZED ({GLOBAL})
    SELECT ranked.rowid FROM ranked JOIN notes n ON n.id = ranked.rowid
    WHERE n.space_id = :space
"""
SCOPED_RANKED = f"""
    SELECT f.rowid
    FROM notes_fts f {{join}} notes n ON n.id = f.rowid
    WHERE notes_fts MATCH :expression AND {LIVE} AND n.space_id = :space
    ORDER BY bm25(notes_fts), f.rowid LIMIT :limit
"""
SCOPED_SPACE_FIRST = f"""
    SELECT f.rowid
    FROM notes n INDEXED BY note_space_state CROSS JOIN notes_fts f ON f.rowid = n.id
    WHERE n.space_id = :space AND {LIVE} AND notes_fts MATCH :expression
    ORDER BY bm25(notes_fts), f.rowid LIMIT :limit
"""
TOKEN_RANKED = f"""
    SELECT f.rowid
    FROM scoped_fts f CROSS JOIN notes n ON n.id = f.rowid
    WHERE scoped_fts MATCH :token_expression AND {LIVE} {{scope}}
    ORDER BY bm25(scoped_fts, 1, 1, 1, 1, 0), f.rowid LIMIT :limit
"""
QUERIES = {
    "global": GLOBAL,
    "post-limit": POST_LIMIT,
    "sql-join": SCOPED_RANKED.format(join="JOIN"),
    "fts-first": SCOPED_RANKED.format(join="CROSS JOIN"),
    "space-first": SCOPED_SPACE_FIRST,
    "scope-token": TOKEN_RANKED.format(scope="AND n.space_id = :space"),
}
CASES = (
    ("common / general", '"common"', "sp_00"),
    ("common / work A", '"common"', "sp_01"),
    ("common / work B", '"common"', "sp_02"),
    ("rare / general", '"rare"', "sp_00"),
    ("rare / work A", '"rare"', "sp_01"),
    ("rare / work B (empty)", '"rare"', "sp_02"),
    ("common OR rare / work A", '"common" OR "rare"', "sp_01"),
)


def fixture(rows):
    """Yield notes spread over ten small work spaces and one dominant general space."""
    for note_id in range(1, rows + 1):
        ordinal, slot = divmod(note_id, 200)
        space = slot + 1 if slot < 10 else 0
        common = ordinal % 5 != 0
        rare = (space == 0 and note_id % 521 == 0) or (
            space == 1 and ordinal % 37 == 1
        )
        # Strong general-space matches crowd weak work-space matches off a global page.
        title = "common common common" if common and space == 0 else "synthetic note"
        marker = ("common " if common else "") + ("rare " if rare else "")
        body = marker + "background detail about a synthetic note " * (1 + ordinal % 7)
        state = "superseded" if note_id % 67 == 0 else (
            "unverified" if note_id % 11 == 0 else "active"
        )
        yield note_id, f"sp_{space:02d}", state, title, body


def populate(conn, rows):
    """Create the reduced notes table, both FTS layouts, and warm-store statistics."""
    conn.executescript("""
        PRAGMA temp_store = MEMORY;
        CREATE TABLE notes (
            id INTEGER PRIMARY KEY,
            space_id TEXT NOT NULL,
            state TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL
        );
        CREATE INDEX note_space_state ON notes(space_id, state);
        CREATE VIRTUAL TABLE notes_fts USING fts5(title, body, labels, extra,
            content='', contentless_delete=1, tokenize='unicode61');
        CREATE VIRTUAL TABLE scoped_fts USING fts5(title, body, labels, extra, scope,
            content='', contentless_delete=1, tokenize='unicode61');
    """)
    conn.executemany("INSERT INTO notes VALUES (?, ?, ?, ?, ?)", fixture(rows))
    conn.executescript("""
        INSERT INTO notes_fts(rowid, title, body, labels, extra)
        SELECT id, title, body, '', '' FROM notes;
        INSERT INTO scoped_fts(rowid, title, body, labels, extra, scope)
        SELECT id, title, body, '', '', 'scope' || substr(space_id, 4) FROM notes;
        INSERT INTO notes_fts(notes_fts) VALUES('optimize');
        INSERT INTO scoped_fts(scoped_fts) VALUES('optimize');
        ANALYZE;
    """)


def ids(conn, name, params):
    """Fetch ordered IDs, or return None if a query that can lead with notes times out."""
    sql = QUERIES[name]
    if name not in ("sql-join", "space-first"):
        return [row[0] for row in conn.execute(sql, params)]

    deadline = perf_counter_ns() + PROBE_BUDGET_MS * 1_000_000
    conn.set_progress_handler(lambda: perf_counter_ns() >= deadline, 100)
    try:
        return [row[0] for row in conn.execute(sql, params)]
    except sqlite3.OperationalError as error:
        if error.sqlite_errorcode != sqlite3.SQLITE_INTERRUPT:
            raise
        return None
    finally:
        conn.set_progress_handler(None, 0)


def verify(conn, label, params, spaces):
    """Check pages against an unlimited ranked oracle and report interrupted plans."""
    space = params["space"]
    unlimited = dict(params, limit=-1)
    all_matches = ids(conn, "global", unlimited)
    eligible = [note_id for note_id in all_matches if spaces[note_id] == space]
    expected = eligible[:LIMIT]

    shadow_params = dict(unlimited, token_expression=f"{TEXT_COLUMNS} : ({params['expression']})")
    shadow_matches = [
        row[0] for row in conn.execute(TOKEN_RANKED.format(scope=""), shadow_params)
    ]
    shadow = [note_id for note_id in shadow_matches if spaces[note_id] == space]
    if set(shadow) != set(eligible):
        raise AssertionError(f"{label}: adding the token column changed which notes match")

    interrupted = {}
    for name, reference in (
        ("sql-join", expected),
        ("fts-first", expected),
        ("space-first", expected),
        ("scope-token", shadow[:LIMIT]),
    ):
        actual = ids(conn, name, params)
        if actual is None:
            interrupted[name] = "verification"
            continue
        if actual != reference:
            raise AssertionError(f"{label} / {name}: expected {reference}, got {actual}")

    late = ids(conn, "post-limit", params)
    if set(late) != {note_id for note_id in all_matches[:LIMIT] if spaces[note_id] == space}:
        raise AssertionError(f"{label}: post-limit control did not filter the global top {LIMIT}")
    if label.startswith("common / work") and (len(expected) != LIMIT or late):
        raise AssertionError(f"{label}: fixture must demonstrate total post-limit starvation")
    if label == "rare / work B (empty)" and (not all_matches or eligible):
        raise AssertionError(f"{label}: fixture must have only out-of-scope matches")
    print(
        f"\n{label}: {len(all_matches):,} global matches, {len(eligible):,} in scope, "
        f"{len(expected)} in page, {len(late)} post-limit, "
        f"scope token changes page order or membership: {shadow[:LIMIT] != expected}"
    )
    return interrupted


def measure(conn, params, samples, interrupted):
    """Report warm interleaved distributions and list interrupted probes separately."""
    queries = list(QUERIES)
    timings = {name: [] for name in queries}
    for name in queries:
        if name not in interrupted and (
            ids(conn, name, params) is None or ids(conn, name, params) is None
        ):
            interrupted[name] = "warmup"
    rng = random.Random(42)
    for _ in range(samples):
        rng.shuffle(queries)
        for name in queries:
            if name in interrupted:
                continue
            start = perf_counter_ns()
            result = ids(conn, name, params)
            elapsed = (perf_counter_ns() - start) / 1_000_000
            if result is None:
                interrupted[name] = "measurement"
            else:
                timings[name].append(elapsed)
    for name, values in timings.items():
        if name in interrupted:
            print(f"  {name:12} {interrupted[name]} timed out at ~{PROBE_BUDGET_MS} ms "
                  f"({len(values)} of {samples} samples completed)")
            continue
        p95 = sorted(values)[ceil(0.95 * len(values)) - 1]
        print(
            f"  {name:12} p50 {median(values):8.3f} ms  p95 {p95:8.3f} ms  "
            f"min {min(values):8.3f} ms  max {max(values):8.3f} ms"
        )


def main():
    """Run the bounded fixture, print plans, and fail if a correctness check fails."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--rows", type=int, default=50_000, help="note count (6,000–100,000)")
    parser.add_argument("--samples", type=int, default=21, help="samples per query (5–101)")
    args = parser.parse_args()
    if not 6_000 <= args.rows <= 100_000 or not 5 <= args.samples <= 101:
        parser.error("--rows must be 6,000–100,000 and --samples must be 5–101")
    if sys.version_info < (3, 11):
        parser.error("requires Python 3.11+ to identify interrupted probes")
    if sqlite3.sqlite_version_info < (3, 43, 0):
        parser.error(f"requires SQLite 3.43+ with FTS5, found {sqlite3.sqlite_version}")

    # SQLite's temporary data also stays in memory. There is no input DB path.
    with closing(sqlite3.connect(":memory:")) as conn:
        populate(conn, args.rows)
        spaces = dict(conn.execute("SELECT id, space_id FROM notes"))
        counts = dict(conn.execute("SELECT space_id, count(*) FROM notes GROUP BY space_id"))
        print(f"SQLite {sqlite3.sqlite_version}, {args.rows:,} notes, LIMIT {LIMIT}, "
              f"{args.samples} warm samples per query")
        print(f"sql-join and space-first have a ~{PROBE_BUDGET_MS} ms per-query probe budget.")
        print(f"Notes per space: {counts}")
        for index, (label, expression, space) in enumerate(CASES):
            token = "scope" + space.removeprefix("sp_")
            params = {
                "expression": expression,
                "space": space,
                "limit": LIMIT,
                "token_expression": f"{TEXT_COLUMNS} : ({expression}) AND scope : {token}",
            }
            if index == 0:
                # All cases bind the same SQL shapes, so show the plan once per shape.
                for name, sql in QUERIES.items():
                    print(f"\n{name} EXPLAIN QUERY PLAN")
                    for _, _, _, detail in conn.execute("EXPLAIN QUERY PLAN " + sql, params):
                        print(f"  {detail}")
            interrupted = verify(conn, label, params, spaces)
            measure(conn, params, args.samples, interrupted)
    print("\nScope, ranking and starvation checks passed for all completed probes.")


if __name__ == "__main__":
    main()
