-- Notes store v4: long-form Markdown documents. The `document` category's extension table,
-- and note_links rebuilt to accept `url` targets (web links of a document body) and to keep
-- a `label`: the `mem:` target as written in the body, or a web link's text.
CREATE TABLE note_document (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    doc_kind TEXT, status TEXT, summary TEXT
);
CREATE INDEX document_kind ON note_document(doc_kind, status);

CREATE TABLE note_links_v4 (
    id INTEGER PRIMARY KEY,
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    target_type TEXT NOT NULL CHECK (target_type IN
        ('code','file','symbol','commit','path_glob','report','pool','note','url')),
    target TEXT NOT NULL,
    repo TEXT, rev TEXT, path TEXT, first_line INTEGER, last_line INTEGER,
    symbol_key TEXT,
    anchor_digest BLOB,
    anchor_excerpt TEXT,
    anchor_base INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL DEFAULT 'fresh' CHECK (status IN ('fresh','moved','stale','gone')),
    checked_gen TEXT,
    label TEXT
);
INSERT INTO note_links_v4(id,note_id,kind,target_type,target,repo,rev,path,first_line,last_line,
    symbol_key,anchor_digest,anchor_excerpt,anchor_base,status,checked_gen)
SELECT id,note_id,kind,target_type,target,repo,rev,path,first_line,last_line,
    symbol_key,anchor_digest,anchor_excerpt,anchor_base,status,checked_gen FROM note_links;
DROP TABLE note_links;
ALTER TABLE note_links_v4 RENAME TO note_links;
CREATE INDEX link_note ON note_links(note_id);
CREATE INDEX link_file ON note_links(repo, path) WHERE repo IS NOT NULL;
CREATE INDEX link_symbol ON note_links(symbol_key) WHERE symbol_key IS NOT NULL;
CREATE INDEX link_target ON note_links(target_type, target);
