-- Admit projected agent notes. SQLite cannot alter a CHECK, so the table is copied with
-- unchanged row IDs, which keeps embeddings, chunk_nodes and the external-content FTS valid.
CREATE TABLE chunks_v10 (
    id INTEGER PRIMARY KEY,
    ref TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL CHECK (source IN ('doc','commit','report','code','pool','note')),
    file_kind TEXT CHECK (file_kind IN ('doc','code','config','migration','schema')),
    record_id INTEGER REFERENCES source_records(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('production','test','doc','commit','report','note')),
    repo TEXT,
    rev TEXT,
    path TEXT,
    first_line INTEGER NOT NULL CHECK (first_line > 0),
    last_line INTEGER NOT NULL CHECK (last_line >= first_line),
    date TEXT,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    input_digest BLOB
);
INSERT INTO chunks_v10(id,ref,source,file_kind,record_id,role,repo,rev,path,first_line,last_line,date,title,body,input_digest)
    SELECT id,ref,source,file_kind,record_id,role,repo,rev,path,first_line,last_line,date,title,body,input_digest FROM chunks;
DROP TABLE chunks;
ALTER TABLE chunks_v10 RENAME TO chunks;
CREATE INDEX chunk_file ON chunks(repo, rev, path, first_line, last_line);
CREATE INDEX chunk_source_date ON chunks(source, date);
CREATE INDEX chunk_role ON chunks(role);
CREATE INDEX chunk_record ON chunks(record_id) WHERE record_id IS NOT NULL;
CREATE INDEX chunk_input_digest ON chunks(input_digest) WHERE input_digest IS NOT NULL;
CREATE INDEX chunk_note ON chunks(source, ref) WHERE source='note';
CREATE TRIGGER chunks_insert AFTER INSERT ON chunks BEGIN
    INSERT INTO lexical(rowid, title, body) VALUES (new.id, new.title, new.body);
END;
CREATE TRIGGER chunks_delete AFTER DELETE ON chunks BEGIN
    INSERT INTO lexical(lexical, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
END;
CREATE TRIGGER chunks_update AFTER UPDATE OF title, body ON chunks
WHEN old.title IS NOT new.title OR old.body IS NOT new.body BEGIN
    INSERT INTO lexical(lexical, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
    INSERT INTO lexical(rowid, title, body) VALUES (new.id, new.title, new.body);
END;
