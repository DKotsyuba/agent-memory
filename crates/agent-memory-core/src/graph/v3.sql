ALTER TABLE source_records ADD COLUMN source_state TEXT NOT NULL DEFAULT 'retired'
    CHECK (source_state IN ('live','retired','imported-prototype'));
ALTER TABLE source_records ADD COLUMN digest_kind TEXT NOT NULL DEFAULT 'answer-sha256';
ALTER TABLE source_records ADD COLUMN title TEXT NOT NULL DEFAULT '';
ALTER TABLE source_records ADD COLUMN body TEXT NOT NULL DEFAULT '';
ALTER TABLE source_records ADD COLUMN repo TEXT;
CREATE TABLE forgotten_records (
    source TEXT NOT NULL CHECK (source IN ('report','pool')),
    external_id TEXT NOT NULL,
    PRIMARY KEY (source,external_id)
) WITHOUT ROWID;
CREATE INDEX record_source_state ON source_records(source,source_state);
