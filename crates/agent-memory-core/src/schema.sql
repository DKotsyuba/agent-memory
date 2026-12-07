CREATE TABLE metadata (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE source_records (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('report','pool')),
    external_id TEXT NOT NULL,
    agent_id TEXT,
    kind TEXT NOT NULL,
    digest TEXT,
    completed_at INTEGER,
    UNIQUE (source, external_id)
);
CREATE INDEX record_agent ON source_records(agent_id, source, completed_at);
CREATE INDEX record_source_time ON source_records(source, completed_at);

CREATE TABLE chunks (
    id INTEGER PRIMARY KEY,
    ref TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL CHECK (source IN ('doc','commit','report','code','pool')),
    file_kind TEXT CHECK (file_kind IN ('doc','code','config','migration','schema')),
    record_id INTEGER REFERENCES source_records(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('production','test','doc','commit','report')),
    repo TEXT,
    rev TEXT,
    path TEXT,
    first_line INTEGER NOT NULL CHECK (first_line > 0),
    last_line INTEGER NOT NULL CHECK (last_line >= first_line),
    date TEXT,
    title TEXT NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX chunk_file ON chunks(repo, rev, path, first_line, last_line);
CREATE INDEX chunk_source_date ON chunks(source, date);
CREATE INDEX chunk_role ON chunks(role);
CREATE INDEX chunk_record ON chunks(record_id) WHERE record_id IS NOT NULL;

CREATE VIRTUAL TABLE lexical USING fts5(title, body, content='chunks', content_rowid='id');
CREATE TRIGGER chunks_insert AFTER INSERT ON chunks BEGIN
    INSERT INTO lexical(rowid, title, body) VALUES (new.id, new.title, new.body);
END;
CREATE TRIGGER chunks_delete AFTER DELETE ON chunks BEGIN
    INSERT INTO lexical(lexical, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
END;
CREATE TRIGGER chunks_update AFTER UPDATE ON chunks BEGIN
    INSERT INTO lexical(lexical, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
    INSERT INTO lexical(rowid, title, body) VALUES (new.id, new.title, new.body);
END;

CREATE TABLE embeddings (
    chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions > 0),
    vector BLOB NOT NULL CHECK (length(vector) = 4 * dimensions),
    PRIMARY KEY (chunk_id, model_id)
) WITHOUT ROWID;
CREATE INDEX embedding_model ON embeddings(model_id);

CREATE TABLE nodes (
    id INTEGER PRIMARY KEY,
    ref TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    repo TEXT,
    rev TEXT,
    path TEXT,
    language TEXT,
    symbol_key TEXT,
    title TEXT NOT NULL,
    body TEXT
);
CREATE INDEX node_file ON nodes(repo, rev, path);
CREATE INDEX node_symbol ON nodes(symbol_key) WHERE symbol_key IS NOT NULL;
CREATE INDEX node_kind ON nodes(kind);

CREATE TABLE node_roles (
    node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('production','test','doc','commit','report')),
    PRIMARY KEY (node_id, role)
) WITHOUT ROWID;
CREATE INDEX node_role_lookup ON node_roles(role, node_id);

CREATE TABLE chunk_nodes (
    chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
    node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    PRIMARY KEY (chunk_id, node_id)
) WITHOUT ROWID;
CREATE INDEX node_chunk_lookup ON chunk_nodes(node_id, chunk_id);

CREATE TABLE spans (
    id INTEGER PRIMARY KEY,
    node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    first_line INTEGER NOT NULL CHECK (first_line > 0),
    last_line INTEGER NOT NULL CHECK (last_line >= first_line),
    first_byte INTEGER,
    end_byte INTEGER,
    CHECK (
        (first_byte IS NULL AND end_byte IS NULL)
        OR (first_byte IS NOT NULL AND end_byte IS NOT NULL AND first_byte >= 0 AND end_byte >= first_byte)
    )
);
CREATE INDEX span_node ON spans(node_id, first_line, last_line);
CREATE INDEX span_kind ON spans(kind);

CREATE TABLE edges (
    src INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    dst INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    type TEXT NOT NULL,
    confidence REAL NOT NULL CHECK (confidence > 0 AND confidence <= 1),
    evidence TEXT NOT NULL,
    evidence_span INTEGER REFERENCES spans(id) ON DELETE SET NULL,
    PRIMARY KEY (src, type, dst, evidence)
) WITHOUT ROWID;
CREATE INDEX edge_incoming ON edges(dst, type, src);
CREATE INDEX edge_evidence_span ON edges(evidence_span) WHERE evidence_span IS NOT NULL;

CREATE TABLE endpoints (
    node_id INTEGER PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
    owner_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    protocol TEXT NOT NULL,
    namespace TEXT,
    key TEXT,
    role TEXT NOT NULL CHECK (role IN ('provider','consumer')),
    evidence TEXT NOT NULL,
    unresolved_reason TEXT,
    CHECK ((key IS NULL) = (unresolved_reason IS NOT NULL))
);
CREATE INDEX endpoint_key ON endpoints(protocol, key, role, namespace);
CREATE INDEX endpoint_owner ON endpoints(owner_id);
