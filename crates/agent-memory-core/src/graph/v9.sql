CREATE TABLE work_runs (
    execution TEXT PRIMARY KEY,
    lineage TEXT NOT NULL,
    workdir TEXT NOT NULL,
    repo TEXT,
    started REAL NOT NULL,
    finished REAL,
    cursor INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX work_run_lineage ON work_runs(lineage);
CREATE TABLE work_pool_members (
    pool TEXT NOT NULL,
    member TEXT NOT NULL,
    lineage TEXT NOT NULL,
    PRIMARY KEY (pool,member,lineage)
) WITHOUT ROWID;
CREATE INDEX work_pool_lineage ON work_pool_members(lineage);
CREATE TABLE work_pool_cursors (
    pool TEXT PRIMARY KEY,
    event INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE work_pool_posts (
    record TEXT PRIMARY KEY,
    pool TEXT NOT NULL,
    member TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE work_commits (
    repo TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (repo,commit_id)
) WITHOUT ROWID;
CREATE INDEX work_agent_digest ON source_records(agent_id,digest) WHERE source='report' AND kind='conversation-agent';
