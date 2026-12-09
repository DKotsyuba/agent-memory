-- notes.sqlite, user_version 1. The category set lives in notes::CATEGORIES; the writer
-- validates categories and link kinds, seeds link_kinds and creates the v_<category> views.
CREATE TABLE note_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE note_counter (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    value INTEGER NOT NULL
);
INSERT INTO note_counter VALUES (1, 0);

CREATE TABLE notes (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    category      TEXT NOT NULL,
    state         TEXT NOT NULL DEFAULT 'active' CHECK (state IN
                    ('active','unverified','superseded','forgotten')),
    title         TEXT NOT NULL,
    body          TEXT NOT NULL,
    repo          TEXT,
    revision      INTEGER NOT NULL DEFAULT 1,
    superseded_by INTEGER REFERENCES notes(id),
    text_digest   BLOB NOT NULL,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    author_kind   TEXT NOT NULL CHECK (author_kind IN ('run','session','cli','vacuum','owner')),
    author_id     TEXT,
    author_launch TEXT,
    author_model  TEXT,
    author_uid    INTEGER NOT NULL,
    author_verified INTEGER NOT NULL DEFAULT 0,
    client        TEXT,
    workspace     TEXT NOT NULL,
    confirmed_at  INTEGER,
    confirmed_by  TEXT,
    stale_since   INTEGER,
    stale_reason  TEXT,
    unverified_reason TEXT,
    -- Every mutation takes the next global sequence value. A note is dirty for the main
    -- index projection while projected_seq < seq.
    seq           INTEGER NOT NULL,
    projected_seq INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX note_category_state ON notes(category, state, updated_at DESC);
CREATE INDEX note_state ON notes(state, updated_at DESC);
CREATE INDEX note_stale ON notes(stale_since) WHERE stale_since IS NOT NULL;
CREATE INDEX note_author ON notes(author_id, created_at);
CREATE UNIQUE INDEX note_live_digest ON notes(text_digest) WHERE state IN ('active','unverified');
CREATE INDEX note_dirty ON notes(id) WHERE projected_seq < seq;
CREATE INDEX note_seq ON notes(seq);

CREATE TABLE note_revisions (
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    at INTEGER NOT NULL, actor TEXT NOT NULL,
    title TEXT NOT NULL, body TEXT NOT NULL, fields TEXT NOT NULL,
    PRIMARY KEY (note_id, revision)
) WITHOUT ROWID;

CREATE TABLE note_labels (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    PRIMARY KEY (note_id, label)
) WITHOUT ROWID;
CREATE INDEX label_lookup ON note_labels(label, note_id);

CREATE VIRTUAL TABLE notes_fts USING fts5(title, body, labels, extra,
    content='', contentless_delete=1, tokenize='unicode61');

-- Per-category extension tables, one row per note of that category.
CREATE TABLE note_fact (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    source_hint TEXT
);
CREATE TABLE note_decision (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    status TEXT, decided_by TEXT, decided_at TEXT, rationale TEXT, alternatives TEXT
);
CREATE INDEX decision_status ON note_decision(status, decided_at);
CREATE TABLE note_convention (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    strength TEXT
);
CREATE TABLE note_gotcha (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    symptom TEXT, "trigger" TEXT, workaround TEXT, severity TEXT
);
CREATE TABLE note_howto (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    command TEXT, verified_at TEXT, verified_by TEXT, prereqs TEXT
);
CREATE INDEX howto_verified ON note_howto(verified_at);
CREATE TABLE note_todo (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    status TEXT
);
CREATE INDEX todo_open ON note_todo(status);
CREATE TABLE note_task (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    status TEXT, priority TEXT, assignee TEXT, parent INTEGER REFERENCES notes(id)
);
CREATE INDEX task_open ON note_task(status, priority) WHERE status IN ('open','in_progress','blocked');
CREATE INDEX task_parent ON note_task(parent) WHERE parent IS NOT NULL;

-- Convention scopes: which rules apply to a path.
CREATE TABLE note_scopes (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    glob TEXT NOT NULL,
    PRIMARY KEY (note_id, repo, glob)
) WITHOUT ROWID;
CREATE INDEX scope_lookup ON note_scopes(repo, glob);

CREATE TABLE note_links (
    id INTEGER PRIMARY KEY,
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    target_type TEXT NOT NULL CHECK (target_type IN
        ('code','file','symbol','commit','path_glob','report','pool','note')),
    target TEXT NOT NULL,
    repo TEXT, rev TEXT, path TEXT, first_line INTEGER, last_line INTEGER,
    symbol_key TEXT,
    anchor_digest BLOB,
    anchor_excerpt TEXT,
    anchor_base INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL DEFAULT 'fresh' CHECK (status IN ('fresh','moved','stale','gone')),
    checked_gen TEXT
);
CREATE INDEX link_note ON note_links(note_id);
CREATE INDEX link_file ON note_links(repo, path) WHERE repo IS NOT NULL;
CREATE INDEX link_symbol ON note_links(symbol_key) WHERE symbol_key IS NOT NULL;
CREATE INDEX link_target ON note_links(target_type, target);

CREATE TABLE link_kinds (category TEXT, kind TEXT, PRIMARY KEY (category, kind)) WITHOUT ROWID;

CREATE TABLE note_similar (
    a INTEGER NOT NULL REFERENCES notes(id),
    b INTEGER NOT NULL REFERENCES notes(id),
    score REAL NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (a, b)
) WITHOUT ROWID;

CREATE TABLE note_batches (
    id TEXT PRIMARY KEY,
    actor_kind TEXT NOT NULL, actor_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('write','vacuum','review','refresh','undo','import')),
    started_at INTEGER NOT NULL, finished_at INTEGER,
    summary TEXT, undone_by TEXT REFERENCES note_batches(id)
) WITHOUT ROWID;
CREATE INDEX batch_actor ON note_batches(actor_id, started_at);
CREATE TABLE note_journal (
    id INTEGER PRIMARY KEY,
    batch_id TEXT NOT NULL REFERENCES note_batches(id),
    at INTEGER NOT NULL,
    op TEXT NOT NULL,
    note_id INTEGER NOT NULL,
    reason TEXT,
    before TEXT,
    after TEXT
);
CREATE INDEX journal_note ON note_journal(note_id, at);
CREATE INDEX journal_batch ON note_journal(batch_id, id);
CREATE INDEX journal_at ON note_journal(at, op);
