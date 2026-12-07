ALTER TABLE embeddings RENAME TO embeddings_v5;
DROP INDEX embedding_model;
CREATE TABLE embeddings (
    chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions > 0),
    vector BLOB NOT NULL CHECK (length(vector)=4*dimensions OR length(vector)=4+dimensions),
    PRIMARY KEY (chunk_id,model_id)
);
CREATE INDEX embedding_model ON embeddings(model_id);
