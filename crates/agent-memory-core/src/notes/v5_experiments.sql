-- Experiments are independent runs, even when they have identical note text.
DROP INDEX note_live_digest;
CREATE UNIQUE INDEX note_live_digest ON notes(text_digest)
    WHERE state IN ('active','unverified') AND category <> 'experiment';

CREATE TABLE note_experiment (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    subject TEXT NOT NULL,
    hypothesis TEXT NOT NULL,
    code_version TEXT NOT NULL,
    dataset_id TEXT NOT NULL,
    dataset_version TEXT NOT NULL,
    period_start TEXT NOT NULL,
    period_end TEXT NOT NULL,
    methodology TEXT NOT NULL,
    parameters TEXT NOT NULL CHECK (json_valid(parameters)),
    metrics TEXT NOT NULL CHECK (json_valid(metrics)),
    limitations TEXT NOT NULL,
    verdict TEXT NOT NULL,
    market_regime TEXT,
    cost_model TEXT
);
CREATE INDEX experiment_subject ON note_experiment(subject);
