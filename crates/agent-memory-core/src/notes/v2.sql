-- Notes store v2: vacuum batch bookkeeping and review notice history.
CREATE TABLE vacuum_batches (
    batch_id TEXT PRIMARY KEY REFERENCES note_batches(id),
    max_actions INTEGER NOT NULL,
    actions INTEGER NOT NULL DEFAULT 0,
    deadline INTEGER NOT NULL,
    forget_after_days INTEGER NOT NULL,
    work TEXT NOT NULL,
    execution_id TEXT,
    closed_reason TEXT
) WITHOUT ROWID;
CREATE INDEX vacuum_execution ON vacuum_batches(execution_id) WHERE execution_id IS NOT NULL;
CREATE TABLE review_notices (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    digest TEXT NOT NULL,
    unverified INTEGER NOT NULL,
    batch TEXT
);
