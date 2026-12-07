//! Reconcile graph observations while keeping unaffected rows and node identities.

use anyhow::Result;
use rusqlite::{Transaction, params};

const TABLES: [&str; 7] = [
    "nodes",
    "spans",
    "node_roles",
    "endpoints",
    "edges",
    "contract_hops",
    "unresolved_links",
];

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

/// Number of live graph rows whose contents changed during publication.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GraphDelta {
    /// New or replaced observations.
    pub written: u64,
    /// Obsolete observations removed from the live graph.
    pub removed: u64,
}

/// Publish only distinct observations. Dependent rows are removed before their parent nodes.
pub(crate) fn publish(tx: &Transaction<'_>) -> Result<GraphDelta> {
    let mut delta = GraphDelta::default();
    tx.execute_batch(
        "DELETE FROM temp.spans WHERE id=(SELECT id FROM graph_sequence WHERE kind='spans');
         DELETE FROM temp.nodes WHERE id=(SELECT id FROM graph_sequence WHERE kind='nodes');",
    )?;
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
        let delta = publish(&tx)?;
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
}
