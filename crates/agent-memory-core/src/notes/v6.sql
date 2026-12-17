-- Unreleased. Extend this migration with the space catalog and provenance before
-- shipping. All earlier rows and journal snapshots belong to general (slot 1).
INSERT INTO note_meta(key,value) VALUES
    ('store_id','db_' || lower(hex(randomblob(16)))),
    ('general_space_id','sp_' || lower(hex(randomblob(16))));
ALTER TABLE notes ADD COLUMN space_slot INTEGER NOT NULL DEFAULT 1 CHECK(space_slot=1);

-- Only legacy writes coalesce by digest. Keep their constraint for e.g. undo.
ALTER TABLE notes ADD COLUMN independent INTEGER NOT NULL DEFAULT 0 CHECK(independent IN (0,1));
DROP INDEX note_live_digest;
CREATE UNIQUE INDEX note_legacy_digest ON notes(text_digest)
    WHERE state IN ('active','unverified') AND category <> 'experiment' AND independent=0;
CREATE INDEX note_live_digest ON notes(space_slot,text_digest)
    WHERE state IN ('active','unverified');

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
