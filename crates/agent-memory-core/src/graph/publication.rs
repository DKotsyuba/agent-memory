//! Reconcile graph observations while keeping unaffected rows and node identities.

use anyhow::Result;
use rusqlite::{ToSql, Transaction, params};

const TABLES: [&str; 7] = [
    "nodes",
    "spans",
    "node_roles",
    "endpoints",
    "edges",
    "contract_hops",
    "unresolved_links",
];

/// Insert in observation order using fixed-size statements and count affected rows.
/// The suffix supplies any conflict handling after the VALUES tuples.
pub(super) fn insert_rows<'r, T, I>(
    tx: &Transaction<'_>,
    head: &str,
    columns: usize,
    suffix: &str,
    rows: &'r [T],
    values: impl Fn(&'r T) -> I,
) -> Result<u64>
where
    I: Iterator<Item = &'r dyn ToSql>,
{
    const BATCH_ROWS: usize = 64;
    let (batches, remainder) = rows.as_chunks::<BATCH_ROWS>();
    let mut written = 0;
    if rows.is_empty() {
        return Ok(written);
    }

    let tuple = format!("({})", vec!["?"; columns].join(","));
    if !batches.is_empty() {
        let full = format!("{head} {}{suffix}", [tuple.as_str(); BATCH_ROWS].join(","));
        let mut statement = tx.prepare_cached(&full)?;
        let mut parameters = Vec::with_capacity(BATCH_ROWS * columns);
        for batch in batches {
            parameters.extend(batch.iter().flat_map(&values));
            written += statement.execute(parameters.as_slice())? as u64;
            parameters.clear();
        }
    }
    if !remainder.is_empty() {
        let mut single = tx.prepare_cached(&format!("{head} {tuple}{suffix}"))?;
        for row in remainder {
            written += single.execute(rusqlite::params_from_iter(values(row)))? as u64;
        }
    }
    Ok(written)
}

/// Build the candidate graph separately so readers keep seeing the committed graph.
pub(crate) fn stage(tx: &Transaction<'_>) -> Result<()> {
    for name in TABLES {
        let sql: String = tx.query_row(
            "SELECT sql FROM main.sqlite_schema WHERE type='table' AND name=?",
            [name],
            |row| row.get(0),
        )?;
        tx.execute_batch(&sql.replacen("CREATE TABLE", "CREATE TEMP TABLE", 1))?;
    }
    tx.execute_batch(
        "CREATE TEMP TABLE graph_sequence(kind TEXT PRIMARY KEY, id INTEGER NOT NULL);
         INSERT INTO graph_sequence VALUES
           ('nodes', (SELECT coalesce(max(id),0)+1 FROM main.nodes)),
           ('spans', (SELECT coalesce(max(id),0)+1 FROM main.spans));
         INSERT INTO temp.nodes(id,ref,kind,title)
           SELECT id,char(0),'reserved','' FROM graph_sequence WHERE kind='nodes';
         INSERT INTO temp.spans(id,node_id,kind,first_line,last_line)
           SELECT spans.id,nodes.id,'reserved',1,1
           FROM graph_sequence spans CROSS JOIN graph_sequence nodes
           WHERE spans.kind='spans' AND nodes.kind='nodes';",
    )?;
    Ok(())
}

/// A typed edge observed by the indexer.
pub(crate) struct PendingEdge {
    pub(crate) src: i64,
    pub(crate) kind: String,
    pub(crate) dst: i64,
    pub(crate) evidence: String,
    pub(crate) confidence: f64,
}

impl PendingEdge {
    /// Primary key of the `edges` table.
    pub(crate) fn key(&self) -> (i64, &str, i64, &str) {
        (self.src, &self.kind, self.dst, &self.evidence)
    }
}

/// An unresolved observation recorded by the indexer.
pub(crate) struct PendingUnresolved {
    pub(crate) owner: i64,
    pub(crate) kind: String,
    pub(crate) target: String,
    pub(crate) evidence: String,
    pub(crate) reason: String,
}

impl PendingUnresolved {
    /// Primary key of the `unresolved_links` table.
    pub(crate) fn key(&self) -> (i64, &str, &str, &str) {
        (self.owner, &self.kind, &self.target, &self.evidence)
    }
}

/// The indexer's role, edge and unresolved rows of a staged refresh, each deduplicated by
/// key with the first observation kept. Publication merges them from memory with the rows
/// later steps staged in the same tables, instead of round-tripping them through SQLite.
#[derive(Default)]
pub(crate) struct CandidateRows {
    pub(crate) roles: Vec<(i64, String)>,
    pub(crate) edges: Vec<PendingEdge>,
    pub(crate) unresolved: Vec<PendingUnresolved>,
    /// The live rows, read in the background while the candidate was built.
    pub(crate) live: Option<std::thread::JoinHandle<Result<LiveRows>>>,
}

/// Number of live graph rows whose contents changed during publication.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GraphDelta {
    /// New or replaced observations.
    pub written: u64,
    /// Obsolete observations removed from the live graph.
    pub removed: u64,
}

/// Publish only distinct observations. Dependent rows are removed before their parent nodes.
/// `rows` holds the indexer's role, edge and unresolved rows kept in memory; the staged
/// tables then hold only rows added after indexing (or copies of indexed rows).
pub(crate) fn publish(tx: &Transaction<'_>, rows: Option<CandidateRows>) -> Result<GraphDelta> {
    let mut delta = GraphDelta::default();
    tx.execute_batch(
        "DELETE FROM temp.spans WHERE id=(SELECT id FROM graph_sequence WHERE kind='spans');
         DELETE FROM temp.nodes WHERE id=(SELECT id FROM graph_sequence WHERE kind='nodes');",
    )?;
    let mut merged = rows.map(|rows| Merged::prepare(tx, rows)).transpose()?;
    let specs: [(&str, &[&str], &[&str]); 7] = [
        (
            "nodes",
            &["id"],
            &[
                "ref",
                "kind",
                "repo",
                "rev",
                "path",
                "language",
                "symbol_key",
                "title",
                "body",
            ],
        ),
        (
            "spans",
            &["id"],
            &[
                "node_id",
                "kind",
                "first_line",
                "last_line",
                "first_byte",
                "end_byte",
            ],
        ),
        ("node_roles", &["node_id", "role"], &[]),
        (
            "endpoints",
            &["node_id"],
            &[
                "owner_id",
                "protocol",
                "namespace",
                "key",
                "role",
                "evidence",
                "unresolved_reason",
                "resolution",
                "rule",
            ],
        ),
        (
            "edges",
            &["src", "type", "dst", "evidence"],
            &["confidence", "evidence_span"],
        ),
        (
            "contract_hops",
            &["src", "dst", "protocol", "key"],
            &["confidence", "evidence"],
        ),
        (
            "unresolved_links",
            &["owner", "type", "target", "evidence"],
            &["reason"],
        ),
    ];
    // A prior row with the same stable identity stays in place unless its contents changed.
    for (table, keys, values) in specs {
        if let Some(written) = merged
            .as_mut()
            .map(|merged| merged.upsert(tx, table))
            .transpose()?
            .flatten()
        {
            delta.written += written;
            continue;
        }
        let cols = keys
            .iter()
            .chain(values)
            .copied()
            .collect::<Vec<_>>()
            .join(",");
        let conflict = if values.is_empty() {
            "DO NOTHING".to_string()
        } else {
            let set = values
                .iter()
                .map(|column| format!("{column}=excluded.{column}"))
                .collect::<Vec<_>>()
                .join(",");
            let changed = values
                .iter()
                .map(|column| format!("main.{table}.{column} IS NOT excluded.{column}"))
                .collect::<Vec<_>>()
                .join(" OR ");
            format!("DO UPDATE SET {set} WHERE {changed}")
        };
        tx.execute_batch(&format!(
            "INSERT INTO main.{table}({cols}) SELECT {cols} FROM temp.{table} WHERE true
             ON CONFLICT({}) {conflict}",
            keys.join(","),
        ))?;
        delta.written += tx.changes();
    }
    for (table, keys, _) in specs.into_iter().rev() {
        if let Some(removed) = merged
            .as_mut()
            .map(|merged| merged.delete(tx, table))
            .transpose()?
            .flatten()
        {
            delta.removed += removed;
            continue;
        }
        let key = keys
            .iter()
            .map(|column| format!("candidate.{column}=live.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        tx.execute_batch(&format!(
            "DELETE FROM main.{table} AS live
             WHERE NOT EXISTS (SELECT 1 FROM temp.{table} AS candidate WHERE {key});",
        ))?;
        delta.removed += tx.changes();
    }
    for table in TABLES.into_iter().rev() {
        tx.execute_batch(&format!("DROP TABLE temp.{table};"))?;
    }
    tx.execute_batch("DROP TABLE graph_sequence;")?;
    Ok(delta)
}

type EdgeKey = (i64, String, i64, String);
type UnresolvedKey = (i64, String, String, String);

/// The in-memory reconciliation of the role, edge and unresolved tables: what to write and
/// what to remove so the live tables equal the candidate.
struct Merged {
    roles: Changes<(i64, String)>,
    edges: Changes<(EdgeKey, f64, Option<i64>), EdgeKey>,
    unresolved: Changes<(UnresolvedKey, String), UnresolvedKey>,
}

/// Rows to write and keys to remove for one table.
type Changes<Row, Key = Row> = (Vec<Row>, Vec<Key>);

/// The live role, edge and unresolved rows a candidate is reconciled against, each in
/// primary-key order.
pub(crate) struct LiveRows {
    roles: Vec<((i64, String), ())>,
    edges: Vec<(EdgeKey, (f64, Option<i64>))>,
    unresolved: Vec<(UnresolvedKey, String)>,
}

impl LiveRows {
    /// Read the published rows. A separate reader sees the same rows as the refresh writer,
    /// which stages its graph and leaves these tables untouched until publication.
    pub(crate) fn load(conn: &rusqlite::Connection) -> Result<Self> {
        Ok(Self {
            roles: sorted_rows(
                conn,
                "SELECT node_id,role FROM main.node_roles ORDER BY node_id,role",
                |row| Ok(((row.get(0)?, row.get(1)?), ())),
            )?,
            edges: sorted_rows(
                conn,
                "SELECT src,type,dst,evidence,confidence,evidence_span FROM main.edges
                 ORDER BY src,type,dst,evidence",
                edge_row,
            )?,
            unresolved: sorted_rows(
                conn,
                "SELECT owner,type,target,evidence,reason FROM main.unresolved_links
                 ORDER BY owner,type,target,evidence",
                unresolved_row,
            )?,
        })
    }
}

/// Read rows in the key order the query names. Text keys use SQLite's binary collation,
/// which orders like Rust strings.
fn sorted_rows<K, V>(
    conn: &rusqlite::Connection,
    sql: &str,
    row: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<(K, V)>,
) -> Result<Vec<(K, V)>> {
    let mut query = conn.prepare(sql)?;
    let rows = query.query_map([], row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn edge_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(EdgeKey, (f64, Option<i64>))> {
    Ok((
        (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
        (row.get(4)?, row.get(5)?),
    ))
}

fn unresolved_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(UnresolvedKey, String)> {
    Ok((
        (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
        row.get(4)?,
    ))
}

/// Merge two key-ordered row lists; on an equal key the `first` row wins, as an
/// `INSERT OR IGNORE` after it would be ignored.
fn merge_sorted<K: Ord, V>(first: Vec<(K, V)>, second: Vec<(K, V)>) -> Vec<(K, V)> {
    let mut merged = Vec::with_capacity(first.len() + second.len());
    let mut second = second.into_iter().peekable();
    for row in first {
        while let Some(next) = second.next_if(|next| next.0 < row.0) {
            merged.push(next);
        }
        let _ = second.next_if(|next| next.0 == row.0);
        merged.push(row);
    }
    merged.extend(second);
    merged
}

/// Compare a key-ordered candidate with the key-ordered live rows: the candidate rows that
/// are new or changed, and the live keys the candidate lacks.
fn diff_sorted<K: Ord, V: PartialEq>(
    candidate: Vec<(K, V)>,
    live: Vec<(K, V)>,
) -> (Vec<(K, V)>, Vec<K>) {
    let mut writes = Vec::new();
    let mut removals = Vec::new();
    let mut live = live.into_iter().peekable();
    for row in candidate {
        while let Some((key, _)) = live.next_if(|next| next.0 < row.0) {
            removals.push(key);
        }
        match live.next_if(|next| next.0 == row.0) {
            Some((_, values)) if values == row.1 => {}
            _ => writes.push(row),
        }
    }
    removals.extend(live.map(|(key, _)| key));
    (writes, removals)
}

impl Merged {
    /// Combine the indexer's rows with the rows staged after indexing, then compare the
    /// result with the live rows.
    fn prepare(tx: &Transaction<'_>, rows: CandidateRows) -> Result<Self> {
        let CandidateRows {
            roles,
            edges,
            unresolved,
            live,
        } = rows;
        let live = match live.map(std::thread::JoinHandle::join) {
            Some(Ok(Ok(live))) => live,
            // The background read is an optimization; read on the writer instead.
            _ => LiveRows::load(tx)?,
        };
        // Indexed rows come first; a staged row with the same key is ignored, as
        // `INSERT OR IGNORE` ignored it behind the indexed row.
        let roles = merge_sorted(
            roles.into_iter().map(|role| (role, ())).collect(),
            sorted_rows(
                tx,
                "SELECT node_id,role FROM temp.node_roles ORDER BY node_id,role",
                |row| Ok(((row.get(0)?, row.get(1)?), ())),
            )?,
        );
        let edges = merge_sorted(
            edges
                .into_iter()
                .map(|edge| {
                    (
                        (edge.src, edge.kind, edge.dst, edge.evidence),
                        (edge.confidence, None),
                    )
                })
                .collect(),
            sorted_rows(
                tx,
                "SELECT src,type,dst,evidence,confidence,evidence_span FROM temp.edges
                 ORDER BY src,type,dst,evidence",
                edge_row,
            )?,
        );
        let unresolved = merge_sorted(
            unresolved
                .into_iter()
                .map(|row| ((row.owner, row.kind, row.target, row.evidence), row.reason))
                .collect(),
            sorted_rows(
                tx,
                "SELECT owner,type,target,evidence,reason FROM temp.unresolved_links
                 ORDER BY owner,type,target,evidence",
                unresolved_row,
            )?,
        );
        let (role_writes, role_removals) = diff_sorted(roles, live.roles);
        Ok(Self {
            roles: (
                role_writes.into_iter().map(|(role, ())| role).collect(),
                role_removals,
            ),
            edges: {
                let (writes, removals) = diff_sorted(edges, live.edges);
                (
                    writes
                        .into_iter()
                        .map(|(key, (confidence, span))| (key, confidence, span))
                        .collect(),
                    removals,
                )
            },
            unresolved: diff_sorted(unresolved, live.unresolved),
        })
    }

    /// Write the new and changed rows of a merged table; `None` for the other tables.
    fn upsert(&mut self, tx: &Transaction<'_>, table: &str) -> Result<Option<u64>> {
        let written = match table {
            "node_roles" => insert_rows(
                tx,
                "INSERT INTO main.node_roles(node_id,role) VALUES",
                2,
                " ON CONFLICT DO NOTHING",
                &std::mem::take(&mut self.roles.0),
                |(node, role)| [node as &dyn ToSql, role].into_iter(),
            )?,
            "edges" => insert_rows(
                tx,
                "INSERT INTO main.edges(src,type,dst,evidence,confidence,evidence_span) VALUES",
                6,
                " ON CONFLICT(src,type,dst,evidence) DO UPDATE SET
                   confidence=excluded.confidence,evidence_span=excluded.evidence_span",
                &std::mem::take(&mut self.edges.0),
                |((src, kind, dst, evidence), confidence, span)| {
                    [src as &dyn ToSql, kind, dst, evidence, confidence, span].into_iter()
                },
            )?,
            "unresolved_links" => insert_rows(
                tx,
                "INSERT INTO main.unresolved_links(owner,type,target,evidence,reason) VALUES",
                5,
                " ON CONFLICT(owner,type,target,evidence) DO UPDATE SET reason=excluded.reason",
                &std::mem::take(&mut self.unresolved.0),
                |((owner, kind, target, evidence), reason)| {
                    [owner as &dyn ToSql, kind, target, evidence, reason].into_iter()
                },
            )?,
            _ => return Ok(None),
        };
        Ok(Some(written))
    }

    /// Remove the live rows of a merged table that the candidate lacks; `None` for the other
    /// tables.
    fn delete(&mut self, tx: &Transaction<'_>, table: &str) -> Result<Option<u64>> {
        let mut removed = 0;
        match table {
            "node_roles" => {
                let mut delete =
                    tx.prepare("DELETE FROM main.node_roles WHERE node_id=? AND role=?")?;
                for (node, role) in std::mem::take(&mut self.roles.1) {
                    removed += delete.execute(params![node, role])? as u64;
                }
            }
            "edges" => {
                let mut delete = tx.prepare(
                    "DELETE FROM main.edges WHERE src=? AND type=? AND dst=? AND evidence=?",
                )?;
                for (src, kind, dst, evidence) in std::mem::take(&mut self.edges.1) {
                    removed += delete.execute(params![src, kind, dst, evidence])? as u64;
                }
            }
            "unresolved_links" => {
                let mut delete = tx.prepare(
                    "DELETE FROM main.unresolved_links
                     WHERE owner=? AND type=? AND target=? AND evidence=?",
                )?;
                for (owner, kind, target, evidence) in std::mem::take(&mut self.unresolved.1) {
                    removed += delete.execute(params![owner, kind, target, evidence])? as u64;
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(removed))
    }
}

/// Update only chunk bindings whose source or target actually changed.
pub(super) fn reconcile_bindings(tx: &Transaction<'_>, bindings: &[(String, i64)]) -> Result<()> {
    tx.execute_batch(
        "CREATE TEMP TABLE candidate_bindings(chunk_id INTEGER,node_id INTEGER,
         PRIMARY KEY(chunk_id,node_id)) WITHOUT ROWID;",
    )?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO candidate_bindings
             SELECT id,? FROM main.chunks WHERE ref=?",
        )?;
        for (reference, node) in bindings {
            insert.execute(params![node, reference])?;
        }
    }
    tx.execute_batch(
        "DELETE FROM main.chunk_nodes AS live WHERE NOT EXISTS(
           SELECT 1 FROM candidate_bindings c WHERE c.chunk_id=live.chunk_id AND c.node_id=live.node_id);
         INSERT OR IGNORE INTO main.chunk_nodes SELECT chunk_id,node_id FROM candidate_bindings;
         DROP TABLE candidate_bindings;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keep a live edge untouched while changing confidence and removing a stale neighbor.
    #[test]
    fn only_different_rows_are_published() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = crate::store::writable(&dir.path().join("graph.sqlite"))?;
        conn.execute_batch(
            "INSERT INTO nodes(id,ref,kind,title) VALUES
             (10,'first','symbol','first'),(11,'second','symbol','second'),(12,'stale','symbol','stale');
             INSERT INTO edges(src,dst,type,confidence,evidence) VALUES
             (10,11,'calls',1.0,'retained'),(11,10,'calls',0.5,'updated'),(10,12,'calls',0.6,'stale');",
        )?;
        let tx = conn.transaction()?;
        stage(&tx)?;
        tx.execute_batch(
            "INSERT INTO temp.nodes(id,ref,kind,title) SELECT id,ref,kind,title FROM main.nodes WHERE id<>12;
             INSERT INTO temp.edges(src,dst,type,confidence,evidence) VALUES
             (10,11,'calls',1.0,'retained'),(11,10,'calls',0.9,'updated');",
        )?;
        let delta = publish(&tx, None)?;
        assert_eq!(
            delta,
            GraphDelta {
                written: 1,
                removed: 2
            }
        );
        tx.commit()?;
        let confidence: f64 =
            conn.query_row("SELECT confidence FROM edges WHERE src=11", [], |row| {
                row.get(0)
            })?;
        assert_eq!(confidence, 0.9);
        Ok(())
    }

    /// Read one table in key order as text, for comparing whole tables.
    fn dump(conn: &rusqlite::Connection, sql: &str) -> Result<Vec<String>> {
        let mut query = conn.prepare(sql)?;
        let columns = query.column_count();
        let rows = query.query_map([], |row| {
            (0..columns)
                .map(|at| Ok(format!("{:?}", row.get::<_, rusqlite::types::Value>(at)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(|values| values.join("|"))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The live graph after `publish`, with its delta. The candidate is staged in SQL, or
    /// with `memory` its indexed role, edge and unresolved rows come from memory and only
    /// a later step's rows (and a copied `changes` edge) are staged.
    fn published(memory: bool) -> Result<(GraphDelta, Vec<Vec<String>>)> {
        let dir = tempfile::tempdir()?;
        let mut conn = crate::store::writable(&dir.path().join("graph.sqlite"))?;
        conn.execute_batch(
            "INSERT INTO nodes(id,ref,kind,title) VALUES
             (10,'a','symbol','a'),(11,'b','symbol','b'),(12,'c','symbol','c'),(13,'gone','symbol','g');
             INSERT INTO node_roles VALUES (10,'production'),(11,'test'),(13,'production');
             INSERT INTO edges(src,dst,type,confidence,evidence) VALUES
             (10,11,'calls',1.0,'kept'),(11,10,'calls',0.5,'changed'),(10,13,'calls',0.6,'stale'),
             (12,10,'changes',1.0,'commit'),(12,11,'produced_by',1.0,'old link');
             INSERT INTO unresolved_links VALUES
             (10,'calls','x','kept','no indexed target'),(11,'calls','y','changed','no indexed target'),
             (13,'calls','z','stale','no indexed target');",
        )?;
        let tx = conn.transaction()?;
        stage(&tx)?;
        tx.execute_batch(
            "INSERT INTO temp.nodes(id,ref,kind,title) SELECT id,ref,kind,title FROM main.nodes WHERE id<>13;",
        )?;
        let edge = |src, kind: &str, dst, evidence: &str, confidence| PendingEdge {
            src,
            kind: kind.into(),
            dst,
            evidence: evidence.into(),
            confidence,
        };
        let unresolved = |owner, target: &str, evidence: &str, reason: &str| PendingUnresolved {
            owner,
            kind: "calls".into(),
            target: target.into(),
            evidence: evidence.into(),
            reason: reason.into(),
        };
        let mut rows = CandidateRows {
            roles: vec![(10, "production".into()), (12, "commit".into())],
            edges: vec![
                edge(10, "calls", 11, "kept", 1.0),
                edge(11, "calls", 10, "changed", 0.9),
                edge(11, "calls", 12, "new", 0.7),
                edge(12, "changes", 10, "commit", 1.0),
            ],
            unresolved: vec![
                unresolved(10, "x", "kept", "no indexed target"),
                unresolved(11, "y", "changed", "ambiguous target"),
            ],
            live: None,
        };
        for i in 0..65 {
            rows.edges
                .push(edge(10, "calls", 12, &format!("extra {i:02}"), 1.0));
        }
        rows.roles.sort();
        rows.edges.sort_by(|a, b| a.key().cmp(&b.key()));
        rows.unresolved.sort_by(|a, b| a.key().cmp(&b.key()));
        let staged = |tx: &Transaction<'_>, edges: &[PendingEdge]| -> Result<()> {
            for edge in edges {
                tx.execute(
                    "INSERT OR IGNORE INTO edges(src,type,dst,evidence,confidence) VALUES(?,?,?,?,?)",
                    params![edge.src, edge.kind, edge.dst, edge.evidence, edge.confidence],
                )?;
            }
            Ok(())
        };
        let candidate = if memory {
            // Only the `changes` edges are staged for work links to read back.
            staged(&tx, &rows.edges[..1])?;
            Some(rows)
        } else {
            staged(&tx, &rows.edges)?;
            for (node, role) in &rows.roles {
                tx.execute("INSERT INTO node_roles VALUES(?,?)", params![node, role])?;
            }
            for row in &rows.unresolved {
                tx.execute(
                    "INSERT INTO unresolved_links VALUES(?,?,?,?,?)",
                    params![row.owner, row.kind, row.target, row.evidence, row.reason],
                )?;
            }
            None
        };
        // A later step adds its own row, as work links and notes do.
        tx.execute(
            "INSERT OR IGNORE INTO edges(src,dst,type,confidence,evidence) VALUES(12,11,'produced_by',1.0,'new link')",
            [],
        )?;
        let delta = publish(&tx, candidate)?;
        tx.commit()?;
        let tables = [
            "SELECT * FROM nodes ORDER BY id",
            "SELECT * FROM node_roles ORDER BY 1,2",
            "SELECT * FROM edges ORDER BY 1,2,3,4,5",
            "SELECT * FROM unresolved_links ORDER BY 1,2,3,4",
        ]
        .into_iter()
        .map(|sql| dump(&conn, sql))
        .collect::<Result<_>>()?;
        Ok((delta, tables))
    }

    /// Rows merged from memory publish the same graph and delta as rows staged in SQL.
    #[test]
    fn memory_rows_publish_like_staged_rows() -> Result<()> {
        let (staged_delta, staged) = published(false)?;
        let (memory_delta, memory) = published(true)?;
        assert_eq!(memory, staged);
        assert_eq!(memory_delta, staged_delta);
        assert_eq!(
            staged_delta,
            GraphDelta {
                written: 70,
                removed: 6
            }
        );
        assert!(memory[2].iter().any(|row| row.contains("new link")));
        assert!(!memory[2].iter().any(|row| row.contains("old link")));
        Ok(())
    }

    /// Key-ordered merging keeps the first list's row on a shared key, and the diff reports
    /// new and changed rows and the live keys the candidate lacks.
    #[test]
    fn sorted_merge_and_diff() {
        let merged = merge_sorted(
            vec![(1, "first"), (3, "first")],
            vec![(2, "second"), (3, "second"), (4, "second")],
        );
        assert_eq!(
            merged,
            vec![(1, "first"), (2, "second"), (3, "first"), (4, "second")]
        );
        let (writes, removals) = diff_sorted(merged, vec![(0, "x"), (2, "second"), (3, "old")]);
        assert_eq!(writes, vec![(1, "first"), (3, "first"), (4, "second")]);
        assert_eq!(removals, vec![0]);
    }
}
