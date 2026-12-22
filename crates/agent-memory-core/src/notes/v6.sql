-- One upgrade for spaces, withdrawals, pinned publications and receipts.
-- All earlier rows and journal snapshots belong to General (slot 1).
INSERT INTO note_meta(key,value) VALUES
    ('store_id','db_' || lower(hex(randomblob(16)))),
    ('spaces_cursor_key',lower(hex(randomblob(32)))),
    ('general_space_id','sp_' || lower(hex(randomblob(16))));
CREATE TABLE note_spaces (
    slot INTEGER PRIMARY KEY CHECK(slot>0),
    space_id TEXT NOT NULL UNIQUE,
    client_key TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK(kind IN ('durable','work')),
    name TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'open' CHECK(state IN ('open','closed')),
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0),
    CHECK((slot=1)=(client_key='general')),
    CHECK(state='open' OR kind='work')
);
INSERT INTO note_spaces(slot,space_id,client_key,kind,name)
    SELECT 1,value,'general','durable','General' FROM note_meta WHERE key='general_space_id';
CREATE INDEX note_open_spaces ON note_spaces(slot) WHERE state='open';

-- A non-null default on an existing SQLite table cannot be added with
-- REFERENCES. Check the target on insert and keep membership immutable.
ALTER TABLE notes ADD COLUMN space_slot INTEGER NOT NULL DEFAULT 1;
-- Vacuum, refresh, undo, import and review remain exclusively General.
ALTER TABLE note_batches ADD COLUMN space_slot INTEGER NOT NULL DEFAULT 1
    CHECK(space_slot=1 OR kind='write');
CREATE INDEX notes_by_space ON notes(space_slot,id);
CREATE INDEX notes_by_space_category ON notes(space_slot,category,state,id);
CREATE TRIGGER note_space_insert BEFORE INSERT ON notes
    WHEN NOT EXISTS(SELECT 1 FROM note_spaces WHERE slot=NEW.space_slot AND state='open')
    BEGIN SELECT RAISE(ABORT,'invalid note space'); END;
CREATE TRIGGER note_space_immutable BEFORE UPDATE OF space_slot ON notes
    WHEN NEW.space_slot<>OLD.space_slot
    BEGIN SELECT RAISE(ABORT,'note space is immutable'); END;
CREATE TRIGGER note_journal_space BEFORE INSERT ON note_journal
    WHEN NOT EXISTS(SELECT 1 FROM note_batches b JOIN notes n ON n.space_slot=b.space_slot
                    WHERE b.id=NEW.batch_id AND n.id=NEW.note_id)
    BEGIN SELECT RAISE(ABORT,'journal space mismatch'); END;

-- Only legacy writes coalesce by digest. Keep their constraint for e.g. undo.
ALTER TABLE notes ADD COLUMN independent INTEGER NOT NULL DEFAULT 0 CHECK(independent IN (0,1));
DROP INDEX note_live_digest;
CREATE UNIQUE INDEX note_legacy_digest ON notes(space_slot,text_digest)
    WHERE state IN ('active','unverified') AND category <> 'experiment' AND independent=0;
CREATE INDEX note_live_digest ON notes(space_slot,text_digest)
    WHERE state IN ('active','unverified');

-- A withdrawn recommendation leaves the live set without releasing its quota
-- or tracker ID. Pre-v6 forgets remain ordinary, uncharged disposals.
ALTER TABLE notes ADD COLUMN withdrawn INTEGER NOT NULL DEFAULT 0
    CHECK(withdrawn=0 OR (withdrawn=1 AND state='forgotten'));
-- Use narrow indexes for storage quota checks.
CREATE INDEX note_withdrawn ON notes(withdrawn) WHERE withdrawn=1;
DROP INDEX note_live_external;
CREATE UNIQUE INDEX note_live_external ON notes(workspace,external_id COLLATE NOCASE)
    WHERE external_id IS NOT NULL AND (state IN ('active','unverified') OR withdrawn=1);

-- Each target revision owns its direct evidence. Undo selects the old set by
-- revision. A later branch inherits from that exact head, never from max(revision).
CREATE TABLE note_publications (
    note_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    source_id INTEGER NOT NULL,
    source_revision INTEGER NOT NULL,
    source_slot INTEGER NOT NULL REFERENCES note_spaces(slot),
    publisher_uid INTEGER NOT NULL,
    attached_revision INTEGER NOT NULL CHECK(attached_revision<=revision),
    derived INTEGER NOT NULL DEFAULT 0 CHECK(derived IN (0,1)),
    PRIMARY KEY(note_id,revision,source_id,source_revision),
    FOREIGN KEY(note_id,revision) REFERENCES note_revisions(note_id,revision),
    FOREIGN KEY(note_id,attached_revision) REFERENCES note_revisions(note_id,revision),
    FOREIGN KEY(source_id,source_revision) REFERENCES note_revisions(note_id,revision)
) WITHOUT ROWID;
CREATE INDEX published_sources ON note_publications(source_id,source_revision);

-- Keep the existing UID-scoped legacy keys and migration markers untouched.
-- Versioned keys are unique across all principals and methods in this store.
ALTER TABLE note_write_receipts ADD COLUMN fingerprint_version INTEGER;
ALTER TABLE note_write_receipts ADD COLUMN method TEXT;
CREATE UNIQUE INDEX note_operation_key ON note_write_receipts(request_key)
    WHERE fingerprint_version IS NOT NULL;

-- A metered all-unchanged v1 batch has one quota unit but no undoable journal.
ALTER TABLE note_write_receipts ADD COLUMN mutation_actor TEXT;
ALTER TABLE note_write_receipts ADD COLUMN mutation_at INTEGER;
CREATE INDEX note_receipt_usage ON note_write_receipts(mutation_at, mutation_actor)
    WHERE mutation_at IS NOT NULL;
