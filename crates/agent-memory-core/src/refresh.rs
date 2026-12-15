//! Preserve unchanged chunks and verified vectors while publishing a new graph.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::chunk::Chunk;

/// Begin a graph rebuild while leaving previous chunk identities available for reuse.
pub fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::archive::preserve_legacy(&tx)?;
    crate::graph::publication::stage(&tx)?;
    tx.execute_batch(
        "CREATE TEMP TABLE live_chunks(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE old_vectors(digest BLOB PRIMARY KEY,chunk_id INTEGER NOT NULL) WITHOUT ROWID;",
    )?;
    Ok(tx)
}

/// Stage a compact index of prior vector row IDs for use after source refs move.
pub fn prepare_vectors(tx: &Transaction<'_>, model_id: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO old_vectors(digest,chunk_id)
         SELECT c.input_digest,min(c.id) FROM chunks c JOIN embeddings e ON e.chunk_id=c.id
         WHERE e.model_id=? AND c.input_digest IS NOT NULL GROUP BY c.input_digest",
        [model_id],
    )?;
    Ok(())
}

/// Keep complete redacted source blobs from the published snapshots for first evidence reads.
pub fn stage_sources(
    tx: &Transaction<'_>,
    files: &[crate::source::SnapshotFile],
    redactor: &crate::redact::Redactor,
) -> Result<()> {
    let identity = redactor.source_tag();
    if crate::store::meta(tx, "source_redaction")?.as_deref() != Some(identity.as_str()) {
        tx.execute("DELETE FROM source_files", [])?;
    }
    tx.execute_batch(
        "CREATE TEMP TABLE live_source_files AS SELECT * FROM source_files WHERE false;
        CREATE UNIQUE INDEX temp.live_source_key ON live_source_files(repo,rev,path);",
    )?;
    {
        let mut keep = tx.prepare_cached(
            "INSERT INTO live_source_files SELECT * FROM source_files WHERE repo=? AND rev=? AND path=?",
        )?;
        let mut add = tx.prepare_cached("INSERT INTO live_source_files VALUES(?,?,?,?)")?;
        let mut blob = tx.prepare_cached("INSERT OR IGNORE INTO source_blobs VALUES(?,?)")?;
        for file in files {
            if keep.execute(params![file.repo, file.rev, file.path])? == 0 {
                let digest = Sha256::digest(file.body.as_bytes());
                blob.execute(params![digest.as_slice(), file.body])?;
                add.execute(params![file.repo, file.rev, file.path, digest.as_slice()])?;
            }
        }
    }
    tx.execute_batch(
        "DELETE FROM source_files AS old WHERE NOT EXISTS(
           SELECT 1 FROM live_source_files c WHERE c.repo=old.repo AND c.rev=old.rev AND c.path=old.path);
         INSERT OR IGNORE INTO source_files SELECT * FROM live_source_files;
         DELETE FROM source_blobs AS b WHERE NOT EXISTS(SELECT 1 FROM source_files WHERE digest=b.digest);
         DROP TABLE live_source_files;",
    )?;
    crate::store::set_meta(tx, "source_redaction", &identity)?;
    Ok(())
}

/// Assign stable chunk IDs and preserve matching FTS and model entries.
pub fn stage(
    tx: &Transaction<'_>,
    chunks: &[Chunk],
    model_id: Option<&str>,
) -> Result<(Vec<i64>, Vec<usize>, usize)> {
    let mut same = tx.prepare_cached(
        "SELECT id,input_digest,title,body,role,record_id,date,file_kind FROM chunks WHERE ref=?",
    )?;
    let mut ancestors=tx.prepare_cached(
        "SELECT id,ref FROM chunks WHERE input_digest=?1 AND repo IS ?2 AND path IS ?3 AND source=?4
         AND first_line=?5 AND last_line=?6 AND id NOT IN(SELECT id FROM live_chunks) ORDER BY id LIMIT 8",
    )?;
    let references: std::collections::HashSet<_> =
        chunks.iter().map(|row| row.reference.as_str()).collect();
    let mut insert=tx.prepare_cached(
        "INSERT INTO chunks(ref,source,file_kind,record_id,role,repo,rev,path,first_line,last_line,date,title,body,input_digest)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(ref) DO UPDATE SET
          source=excluded.source,file_kind=excluded.file_kind,record_id=excluded.record_id,role=excluded.role,
          repo=excluded.repo,rev=excluded.rev,path=excluded.path,first_line=excluded.first_line,last_line=excluded.last_line,
          date=excluded.date,title=excluded.title,body=excluded.body,input_digest=excluded.input_digest RETURNING id",
    )?;
    let mut live = tx.prepare_cached("INSERT INTO live_chunks VALUES(?)")?;
    let mut copy=tx.prepare_cached(
        "INSERT OR IGNORE INTO embeddings(chunk_id,model_id,dimensions,vector)
         SELECT ?1,e.model_id,e.dimensions,e.vector FROM old_vectors old JOIN embeddings e ON e.chunk_id=old.chunk_id
         WHERE old.digest=?2 AND e.model_id=?3",
    )?;
    let mut present = tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE chunk_id=? AND model_id=?)",
    )?;
    let mut ids = Vec::with_capacity(chunks.len());
    let mut missing = Vec::new();
    let mut reused = 0;
    for (index, row) in chunks.iter().enumerate() {
        let digest = digest(row);
        let mut old = same
            .query_row([&row.reference], |r| {
                let previous: Option<Vec<u8>> = r.get(1)?;
                let body = r.get_ref(3)?.as_str()?;
                let title = r.get_ref(2)?.as_str()?;
                let metadata = r.get_ref(4)?.as_str()? == row.role
                    && r.get::<_, Option<i64>>(5)? == row.record_id
                    && r.get::<_, Option<String>>(6)? == row.date
                    && r.get::<_, Option<String>>(7)?.as_deref()
                        == row.file_kind.map(crate::classify::FileKind::as_str);
                Ok((
                    r.get::<_, i64>(0)?,
                    previous,
                    title == row.title && body == row.body,
                    metadata,
                ))
            })
            .optional()?;
        if old.is_none() && row.path.is_some() {
            let mut candidates = ancestors.query(params![
                digest.as_slice(),
                row.repo,
                row.path,
                row.source.as_str(),
                row.lines.first as i64,
                row.lines.last as i64
            ])?;
            while let Some(candidate) = candidates.next()? {
                if references.contains(candidate.get_ref(1)?.as_str()?) {
                    continue;
                }
                let id: i64 = candidate.get(0)?;
                tx.prepare_cached("UPDATE chunks SET ref=?,rev=?,role=?,record_id=?,date=?,file_kind=? WHERE id=?")?
                    .execute(params![row.reference,row.rev,row.role,row.record_id,row.date,row.file_kind.map(crate::classify::FileKind::as_str),id])?;
                old = Some((id, Some(digest.to_vec()), true, true));
                break;
            }
        }
        // A changed input policy invalidates the old vector even if the full displayed text is identical.
        if let Some((id, previous, _, _)) = old.as_ref()
            && previous.as_deref() != Some(digest.as_slice())
        {
            tx.prepare_cached("DELETE FROM embeddings WHERE chunk_id=?")?
                .execute([id])?;
        }
        let id = if let Some((id, Some(previous), true, true)) = old.as_ref()
            && previous.as_slice() == digest
        {
            *id
        } else {
            insert.query_row(
                params![
                    row.reference,
                    row.source.as_str(),
                    row.file_kind.map(crate::classify::FileKind::as_str),
                    row.record_id,
                    row.role,
                    row.repo,
                    row.rev,
                    row.path,
                    row.lines.first as i64,
                    row.lines.last as i64,
                    row.date,
                    row.title,
                    row.body,
                    digest.as_slice()
                ],
                |r| r.get(0),
            )?
        };
        live.execute([id])?;
        ids.push(id);
        if let Some(model_id) = model_id {
            let carried = old.is_some()
                && present.query_row(params![id, model_id], |r| r.get::<_, bool>(0))?;
            if carried || copy.execute(params![id, digest.as_slice(), model_id])? > 0 {
                reused += 1;
            } else {
                missing.push(index);
            }
        }
    }
    Ok((ids, missing, reused))
}

/// Store vectors generated only for changed inputs.
pub fn write_vectors(
    tx: &Transaction<'_>,
    model_id: &str,
    ids: impl Iterator<Item = i64>,
    vectors: &[Vec<f32>],
) -> Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT OR REPLACE INTO embeddings(chunk_id,model_id,dimensions,vector) VALUES(?,?,?,?)",
    )?;
    let mut ids = ids;
    for vector in vectors {
        let id = ids.next().context("missing chunk for returned vector")?;
        let bytes = crate::packed::Quantized::new(vector)?.encode();
        insert.execute(params![id, model_id, vector.len() as i64, bytes])?;
    }
    anyhow::ensure!(ids.next().is_none(), "embedding count mismatch");
    Ok(())
}

/// Import completed binary rows from the private embedding spool.
pub fn import_vectors(
    tx: &Transaction<'_>,
    model_id: &str,
    dimensions: usize,
    records: usize,
    staged_ids: &[i64],
    mut input: impl std::io::Read,
) -> Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT OR REPLACE INTO embeddings(chunk_id,model_id,dimensions,vector) VALUES(?,?,?,?)",
    )?;
    let mut bytes = vec![0; dimensions * 4];
    for _ in 0..records {
        let mut id = [0; 8];
        input.read_exact(&mut id)?;
        input.read_exact(&mut bytes)?;
        let row = usize::try_from(i64::from_le_bytes(id))?;
        let id = staged_ids
            .get(row)
            .context("invalid staged vector ordinal")?;
        let compact =
            crate::packed::Quantized::new(&crate::embedding::from_blob(&bytes)?)?.encode();
        insert.execute(params![id, model_id, dimensions as i64, compact])?;
    }
    Ok(())
}

/// Fan one verified vector out to the `targets` staged without one whose embedding input is
/// identical. The vector comes from the lowest live chunk ID with that input, and chunks that
/// already hold a vector keep it.
pub fn copy_duplicates(tx: &Transaction<'_>, model_id: &str, targets: &[i64]) -> Result<usize> {
    tx.execute_batch("CREATE TEMP TABLE duplicate_targets(id INTEGER PRIMARY KEY);")?;
    {
        let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO duplicate_targets VALUES(?)")?;
        for id in targets {
            insert.execute([id])?;
        }
    }
    let copied = tx.execute(
        "INSERT OR IGNORE INTO embeddings(chunk_id,model_id,dimensions,vector)
         SELECT target.id,e.model_id,e.dimensions,e.vector
         FROM duplicate_targets target JOIN chunks c ON c.id=target.id
         JOIN embeddings e ON e.model_id=?1 AND e.chunk_id=(
           SELECT min(r.id) FROM chunks r JOIN live_chunks live ON live.id=r.id
           JOIN embeddings re ON re.chunk_id=r.id AND re.model_id=?1
           WHERE r.input_digest=c.input_digest)
         WHERE e.chunk_id<>target.id",
        [model_id],
    )?;
    tx.execute_batch("DROP TABLE duplicate_targets;")?;
    Ok(copied)
}

/// Publish the candidate graph and prune obsolete refs and unverified models before commit.
/// `links` carries the candidate rows the indexer kept in memory.
pub fn finish(
    tx: &Transaction<'_>,
    model_id: Option<&str>,
    links: &mut crate::graph::ChunkLinks,
) -> Result<crate::graph::GraphDelta> {
    let delta = crate::graph::publication::publish(tx, links.take_rows())?;
    // Both deletes find their rows through narrow indexes instead of scanning wide rows.
    tx.execute(
        "DELETE FROM chunks WHERE id IN(
           SELECT c.id FROM chunks c WHERE c.id NOT IN(SELECT id FROM live_chunks))",
        [],
    )?;
    if let Some(model) = model_id {
        tx.execute(
            "DELETE FROM embeddings WHERE model_id<?1 OR model_id>?1",
            [model],
        )?;
    } else {
        tx.execute("DELETE FROM embeddings", [])?;
    }
    tx.execute_batch("DROP TABLE live_chunks; DROP TABLE old_vectors;")?;
    Ok(delta)
}

/// Keep the same bounded embedding input across fresh and incremental builds.
pub fn embedding_input(row: &Chunk) -> String {
    let parts = embedding_parts(row);
    let mut input = String::with_capacity(parts.iter().map(|part| part.len()).sum());
    for part in parts {
        input.push_str(part);
    }
    input
}

/// Split the bounded UTF-8 input into borrowed slices, including a partial separator.
fn embedding_parts(row: &Chunk) -> [&str; 3] {
    let limit = 1_800;
    let title_end = row.title.floor_char_boundary(row.title.len().min(limit));
    if title_end < row.title.len() {
        return [&row.title[..title_end], "", ""];
    }
    let separator = &"\n\n"[..(limit - title_end).min(2)];
    let body_limit = limit - title_end - separator.len();
    let body_end = row.body.floor_char_boundary(row.body.len().min(body_limit));
    [&row.title, separator, &row.body[..body_end]]
}

/// Fingerprint the exact displayed prefix sent to the embedding model.
pub(crate) fn input_digest(row: &Chunk) -> [u8; 32] {
    digest(row)
}

/// Hash the same bounded slices directly so unchanged chunks need no staging string.
fn digest(row: &Chunk) -> [u8; 32] {
    let mut digest = Sha256::new();
    for part in embedding_parts(row) {
        digest.update(part.as_bytes());
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::{Origin, chunks},
        classify::FileKind,
        store,
    };

    /// The borrowed digest and owned request preserve the original UTF-8 byte limit.
    #[test]
    fn embedding_prefix_matches_full_input_truncation() {
        let mut row = chunks(Origin::Report { id: "ag-test" }, None, "title", "body").remove(0);
        for (title, body) in [
            ("title".to_owned(), "é".repeat(900)),
            ("a".repeat(1_799), "body".to_owned()),
            ("a".repeat(1_799) + "é", "body".to_owned()),
            ("a".repeat(1_800), "body".to_owned()),
            ("a".repeat(1_801), "body".to_owned()),
        ] {
            row.title = title;
            row.body = body;
            let mut expected = format!("{}\n\n{}", row.title, row.body);
            expected.truncate(expected.floor_char_boundary(expected.len().min(1_800)));
            assert_eq!(embedding_input(&row), expected);
            let expected: [u8; 32] = Sha256::digest(expected.as_bytes()).into();
            assert_eq!(input_digest(&row), expected);
        }
    }

    /// Keep a vector and chunk row when an unchanged blob is readdressed by a new commit.
    #[test]
    fn unchanged_payload_keeps_row_and_vector() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("refresh.sqlite"))?;
        let chunk = |rev| {
            chunks(
                Origin::GitFile {
                    repo: "repo",
                    rev,
                    path: "src/lib.rs",
                    kind: FileKind::Code,
                },
                None,
                "source",
                "pub fn original() {}",
            )
        };
        let tx = begin(&mut conn)?;
        let (ids, missing, reused) = stage(&tx, &chunk("aaaaaaa"), Some("test-model"))?;
        assert_eq!((missing, reused), (vec![0], 0));
        write_vectors(&tx, "test-model", ids.iter().copied(), &[vec![1.0, 2.0]])?;
        finish(&tx, Some("test-model"), &mut Default::default())?;
        tx.commit()?;
        let tx = begin(&mut conn)?;
        prepare_vectors(&tx, "test-model")?;
        let (after, missing, reused) = stage(&tx, &chunk("bbbbbbb"), Some("test-model"))?;
        assert_eq!(ids, after);
        assert!(missing.is_empty());
        assert_eq!(reused, 1);
        finish(&tx, Some("test-model"), &mut Default::default())?;
        assert_eq!(store::lexical(&tx, "original", 5)?, after);
        assert!(store::by_ref(&tx, "repo@aaaaaaa:src/lib.rs:1-1")?.is_none());
        tx.commit()?;
        Ok(())
    }

    /// A vector is copied only to the named targets that share an embedded input, from the
    /// lowest live chunk holding one.
    #[test]
    fn duplicate_vectors_reach_only_targets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = store::writable(&dir.path().join("duplicates.sqlite"))?;
        let rows: Vec<_> = ["a.rs", "b.rs", "c.rs"]
            .into_iter()
            .flat_map(|path| {
                chunks(
                    Origin::GitFile {
                        repo: "repo",
                        rev: "aaaaaaa",
                        path,
                        kind: FileKind::Code,
                    },
                    None,
                    "same title",
                    "pub fn same() {}",
                )
            })
            .collect();
        let tx = begin(&mut conn)?;
        let (ids, missing, _) = stage(&tx, &rows, Some("test-model"))?;
        assert_eq!(missing.len(), 3);
        write_vectors(&tx, "test-model", [ids[0]].into_iter(), &[vec![1.0, 2.0]])?;
        assert_eq!(copy_duplicates(&tx, "test-model", &[ids[1]])?, 1);
        let vectors: Vec<i64> = tx
            .prepare("SELECT chunk_id FROM embeddings ORDER BY chunk_id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(vectors, vec![ids[0], ids[1]]);
        Ok(())
    }
}
