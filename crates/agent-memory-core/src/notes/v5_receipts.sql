-- Committed batch write receipts survive process restarts and journal undo.
CREATE TABLE note_write_receipts (
    actor TEXT NOT NULL,
    request_key TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    receipt TEXT NOT NULL,
    PRIMARY KEY (actor, request_key)
) WITHOUT ROWID;
