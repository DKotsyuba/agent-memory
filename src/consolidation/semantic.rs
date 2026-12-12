//! Optional vector projection of authorized, redacted archive events.

use std::collections::{HashMap, hash_map::Entry};

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use super::{Event, Scope};

const BATCH_SIZE: usize = 32;
const MAX_DIMENSIONS: usize = 16_384;
const FLOAT_BYTES: usize = size_of::<f32>();
type TextDigest = [u8; 32];

/// The exact nonblank redacted text revision projected for an event.
fn text_digest(text: &str) -> Option<TextDigest> {
    (!text.trim().is_empty()).then(|| Sha256::digest(text.as_bytes()).into())
}

/// Select at most `limit` events with no vector for their current text revision.
/// Input order is preserved and blank events never enter the indexing backlog.
pub(crate) fn pending(
    db: &Connection,
    scope: &Scope,
    events: &[Event],
    fingerprint: &str,
    limit: usize,
) -> Result<Vec<Event>> {
    ensure!(!fingerprint.is_empty(), "empty embedding fingerprint");
    if limit == 0 || events.is_empty() {
        return Ok(Vec::new());
    }
    if !initialized(db)? {
        return Ok(events
            .iter()
            .filter(|event| !event.text.trim().is_empty())
            .take(limit)
            .cloned()
            .collect());
    }

    let mut statement = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM consolidation_vectors
         WHERE workspace = ?1 AND principal = ?2 AND fingerprint = ?3
           AND event_id = ?4 AND digest = ?5)",
    )?;
    let mut pending = Vec::new();
    for event in events {
        let Some(digest) = text_digest(&event.text) else {
            continue;
        };
        let current: bool = statement.query_row(
            params![
                scope.workspace,
                scope.principal,
                fingerprint,
                event.id,
                &digest[..]
            ],
            |row| row.get(0),
        )?;
        if !current {
            pending.push(event.clone());
            if pending.len() == limit {
                break;
            }
        }
    }
    Ok(pending)
}

fn initialized(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type = 'table' AND name = 'consolidation_vectors')",
        [],
        |row| row.get(0),
    )?)
}

fn dimension(db: &Connection, scope: &Scope, fingerprint: &str) -> Result<Option<usize>> {
    Ok(db
        .query_row(
            "SELECT length(vector) / 4 FROM consolidation_vectors
             WHERE workspace = ?1 AND principal = ?2 AND fingerprint = ?3 LIMIT 1",
            params![scope.workspace, scope.principal, fingerprint],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .map(usize::try_from)
        .transpose()?)
}

fn norm(vector: &[f32]) -> Result<f64> {
    ensure!(
        !vector.is_empty() && vector.len() <= MAX_DIMENSIONS,
        "invalid embedding dimension"
    );
    let squared: f64 = vector.iter().map(|&value| f64::from(value).powi(2)).sum();
    ensure!(
        squared.is_finite() && squared > 0.0,
        "invalid embedding values"
    );
    Ok(squared.sqrt())
}

fn data_version(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

/// Projects redacted event text and counts the unique texts sent to the embedder.
/// Each successful batch is durable and reusable on retry. The callback runs
/// outside SQLite transactions. Callers own authorization and revocation.
pub(crate) fn index<F>(
    db: &mut Connection,
    scope: &Scope,
    events: &[Event],
    fingerprint: &str,
    mut embed: F,
) -> Result<usize>
where
    F: FnMut(&[String]) -> Result<Vec<Vec<f32>>>,
{
    ensure!(!fingerprint.is_empty(), "empty embedding fingerprint");
    if events.is_empty() {
        return Ok(0);
    }
    db.pragma_update(None, "secure_delete", "ON")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS consolidation_vectors (
             workspace TEXT NOT NULL,
             principal TEXT NOT NULL,
             fingerprint TEXT NOT NULL,
             event_id TEXT NOT NULL,
             digest BLOB NOT NULL CHECK (length(digest) = 32),
             vector BLOB NOT NULL CHECK (
                 length(vector) BETWEEN 4 AND 65536 AND length(vector) % 4 = 0
             ),
             PRIMARY KEY (workspace, principal, fingerprint, event_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS consolidation_vectors_digest
             ON consolidation_vectors (workspace, principal, fingerprint, digest);",
    )?;
    let version = data_version(db)?;
    let mut dimensions = dimension(db, scope, fingerprint)?;
    let mut embedded = 0;

    for batch in events.chunks(BATCH_SIZE) {
        let mut vectors = HashMap::<TextDigest, Vec<u8>>::new();
        let mut projections = Vec::new();
        let mut missing = Vec::new();
        let mut texts = Vec::new();
        {
            let mut cached = db.prepare_cached(
                "SELECT vector FROM consolidation_vectors
                 WHERE workspace = ?1 AND principal = ?2 AND fingerprint = ?3
                   AND digest = ?4 LIMIT 1",
            )?;
            for event in batch {
                let digest = text_digest(&event.text);
                if let Some(digest) = digest
                    && let Entry::Vacant(slot) = vectors.entry(digest)
                {
                    let vector = cached
                        .query_row(
                            params![scope.workspace, scope.principal, fingerprint, &digest[..]],
                            |row| row.get::<_, Vec<u8>>(0),
                        )
                        .optional()?;
                    match vector {
                        Some(vector) => {
                            ensure!(
                                dimensions == Some(vector.len() / FLOAT_BYTES),
                                "inconsistent cached embedding dimension"
                            );
                            slot.insert(vector);
                        }
                        None => {
                            slot.insert(Vec::new());
                            missing.push(digest);
                            texts.push(event.text.clone());
                        }
                    }
                }
                projections.push((&event.id, digest));
            }
        }

        if !texts.is_empty() {
            ensure!(
                data_version(db)? == version,
                "semantic cache changed during indexing"
            );
            let result = embed(&texts)?;
            ensure!(result.len() == texts.len(), "embedding batch size mismatch");
            for (digest, vector) in missing.into_iter().zip(result) {
                norm(&vector)?;
                ensure!(
                    *dimensions.get_or_insert(vector.len()) == vector.len(),
                    "inconsistent embedding dimension"
                );
                vectors.insert(
                    digest,
                    vector.into_iter().flat_map(f32::to_le_bytes).collect(),
                );
            }
        }

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another connection may have purged or updated the cache during embedding.
        ensure!(
            data_version(&tx)? == version,
            "semantic cache changed during indexing"
        );
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO consolidation_vectors
                     (workspace, principal, fingerprint, event_id, digest, vector)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (workspace, principal, fingerprint, event_id) DO UPDATE
                 SET digest = excluded.digest, vector = excluded.vector
                 WHERE digest <> excluded.digest",
            )?;
            let mut clear = tx.prepare_cached(
                "DELETE FROM consolidation_vectors
                 WHERE workspace = ?1 AND principal = ?2 AND fingerprint = ?3 AND event_id = ?4",
            )?;
            for (id, digest) in projections {
                if let Some(digest) = digest {
                    upsert.execute(params![
                        scope.workspace,
                        scope.principal,
                        fingerprint,
                        id,
                        &digest[..],
                        vectors[&digest],
                    ])?;
                } else {
                    clear.execute(params![scope.workspace, scope.principal, fingerprint, id])?;
                }
            }
        }
        tx.commit()?;
        embedded += texts.len();
    }
    Ok(embedded)
}

/// Returns event IDs in descending cosine order, breaking ties by event ID.
pub(crate) fn search(
    db: &Connection,
    scope: &Scope,
    fingerprint: &str,
    query: &[f32],
    limit: usize,
) -> Result<Vec<String>> {
    search_filtered(db, scope, fingerprint, query, limit, |_, _| true)
}

/// Ranks only currently visible events whose vectors match their exact text.
pub(super) fn search_visible(
    db: &Connection,
    scope: &Scope,
    events: &[Event],
    fingerprint: &str,
    query: &[f32],
    limit: usize,
) -> Result<Vec<String>> {
    let visible: HashMap<_, _> = events
        .iter()
        .map(|event| (event.id.as_str(), event.text.as_str()))
        .collect();
    search_filtered(db, scope, fingerprint, query, limit, |id, digest| {
        visible
            .get(id)
            .and_then(|text| text_digest(text))
            .is_some_and(|expected| expected.as_slice() == digest)
    })
}

/// Score the admitted vectors after checking scope, model and the row filter.
fn search_filtered(
    db: &Connection,
    scope: &Scope,
    fingerprint: &str,
    query: &[f32],
    limit: usize,
    include: impl Fn(&str, &[u8]) -> bool,
) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    ensure!(!fingerprint.is_empty(), "empty embedding fingerprint");
    let query_norm = norm(query)?;
    if !initialized(db)? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare_cached(
        "SELECT event_id, digest, vector FROM consolidation_vectors
         WHERE workspace = ?1 AND principal = ?2 AND fingerprint = ?3",
    )?;
    let mut rows = statement.query(params![scope.workspace, scope.principal, fingerprint])?;
    let mut ranked = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        if !include(id, row.get_ref(1)?.as_blob()?) {
            continue;
        }
        let bytes = row.get_ref(2)?.as_blob()?;
        ensure!(
            bytes.len() == query.len() * FLOAT_BYTES,
            "embedding query dimension mismatch"
        );
        let mut dot = 0.0;
        let mut squared = 0.0;
        for (&value, &component) in query.iter().zip(bytes.as_chunks::<FLOAT_BYTES>().0) {
            let component = f64::from(f32::from_le_bytes(component));
            dot += f64::from(value) * component;
            squared += component * component;
        }
        ensure!(
            squared.is_finite() && squared > 0.0,
            "invalid cached embedding values"
        );
        ranked.push((id.to_owned(), dot / (query_norm * squared.sqrt())));
    }
    ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(limit);
    Ok(ranked.into_iter().map(|(id, _)| id).collect())
}

/// Removes every fingerprint in this scope from the vector projection.
pub(crate) fn purge(db: &Connection, scope: &Scope) -> Result<()> {
    if initialized(db)? {
        db.pragma_update(None, "secure_delete", "ON")?;
        db.execute(
            "DELETE FROM consolidation_vectors WHERE workspace = ?1 AND principal = ?2",
            params![scope.workspace, scope.principal],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    fn scope(workspace: &str, principal: &str) -> Scope {
        Scope {
            workspace: workspace.into(),
            principal: principal.into(),
        }
    }

    fn event(id: &str, text: &str) -> Event {
        Event {
            id: id.into(),
            text: text.into(),
            session: "session".into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at: 0,
        }
    }

    fn no_embed(_: &[String]) -> Result<Vec<Vec<f32>>> {
        bail!("an unchanged input reached the embedder")
    }

    #[test]
    fn caches_exact_text_and_updates_only_changed_projections() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let mut events = [
            event("b", "first"),
            event("a", "first"),
            event("c", "second"),
        ];
        let count = index(&mut db, &scope, &events, "model", |texts| {
            assert_eq!(texts, ["first", "second"]);
            Ok(vec![vec![2.0, 0.0], vec![30.0, 40.0]])
        })?;
        assert_eq!(count, 2);
        assert_eq!(index(&mut db, &scope, &events, "model", no_embed)?, 0);
        assert_eq!(search(&db, &scope, "model", &[1.0, 0.0], 2)?, ["a", "b"]);

        events[0].text = "third".into();
        assert_eq!(
            index(&mut db, &scope, &events, "model", |texts| {
                assert_eq!(texts, ["third"]);
                Ok(vec![vec![0.0, 4.0]])
            })?,
            1
        );
        assert_eq!(
            search(&db, &scope, "model", &[0.0, 1.0], 5)?,
            ["b", "c", "a"]
        );

        events[0].text = "  ".into();
        assert_eq!(index(&mut db, &scope, &events, "model", no_embed)?, 0);
        assert_eq!(search(&db, &scope, "model", &[0.0, 1.0], 5)?, ["c", "a"]);
        Ok(())
    }

    #[test]
    fn isolates_cache_and_purge_by_workspace_principal_and_model() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let owner = scope("project", "owner");
        assert!(search(&db, &owner, "model", &[1.0], 1)?.is_empty());
        purge(&db, &owner)?;
        let other_user = scope("project", "other");
        let other_project = scope("other", "owner");
        let events = [event("same", "same")];
        for (partition, model) in [
            (&owner, "model"),
            (&other_user, "model"),
            (&other_project, "model"),
            (&owner, "other-model"),
        ] {
            assert!(search(&db, partition, model, &[1.0], 1)?.is_empty());
            assert_eq!(
                index(&mut db, partition, &events, model, |_| Ok(vec![vec![1.0]]))?,
                1
            );
        }
        purge(&db, &owner)?;
        purge(&db, &owner)?;
        assert!(search(&db, &owner, "model", &[1.0], 1)?.is_empty());
        assert!(search(&db, &owner, "other-model", &[1.0], 1)?.is_empty());
        assert_eq!(search(&db, &other_user, "model", &[1.0], 1)?, ["same"]);
        assert_eq!(search(&db, &other_project, "model", &[1.0], 1)?, ["same"]);
        Ok(())
    }

    #[test]
    fn rejects_invalid_batches_before_publishing_them() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events = [event("a", "first"), event("b", "second")];
        for invalid in [
            vec![vec![1.0]],
            vec![vec![1.0], vec![]],
            vec![vec![1.0], vec![0.0]],
            vec![vec![1.0], vec![f32::NAN]],
            vec![vec![1.0], vec![f32::INFINITY]],
            vec![vec![1.0], vec![1.0, 2.0]],
            vec![vec![1.0; MAX_DIMENSIONS + 1]; 2],
        ] {
            assert!(index(&mut db, &scope, &events, "model", |_| Ok(invalid.clone())).is_err());
            assert!(search(&db, &scope, "model", &[1.0], 10)?.is_empty());
        }
        index(&mut db, &scope, &events[..1], "model", |_| {
            Ok(vec![vec![1.0]])
        })?;
        assert!(
            index(&mut db, &scope, &events[1..], "model", |_| Ok(vec![vec![
                1.0, 2.0
            ]]))
            .is_err()
        );
        assert_eq!(search(&db, &scope, "model", &[1.0], 10)?, ["a"]);
        for query in [&[][..], &[0.0], &[f32::NAN], &[1.0, 0.0]] {
            assert!(search(&db, &scope, "model", query, 10).is_err());
        }
        Ok(())
    }

    #[test]
    fn indexes_in_bounded_batches_and_reuses_committed_work_on_retry() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope("project", "owner");
        let events: Vec<_> = (0..=BATCH_SIZE)
            .map(|index| event(&index.to_string(), &index.to_string()))
            .collect();
        let mut batches = 0;
        assert!(
            index(&mut db, &scope, &events, "model", |texts| {
                batches += 1;
                if batches == 2 {
                    bail!("provider unavailable");
                }
                assert_eq!(texts.len(), BATCH_SIZE);
                Ok(vec![vec![1.0]; texts.len()])
            })
            .is_err()
        );
        assert_eq!(batches, 2);
        assert_eq!(
            search(&db, &scope, "model", &[1.0], usize::MAX)?.len(),
            BATCH_SIZE
        );
        assert_eq!(
            index(&mut db, &scope, &events, "model", |texts| {
                assert_eq!(texts, [BATCH_SIZE.to_string()]);
                Ok(vec![vec![1.0]])
            })?,
            1
        );
        assert_eq!(
            search(&db, &scope, "model", &[1.0], usize::MAX)?.len(),
            events.len()
        );
        Ok(())
    }
}
