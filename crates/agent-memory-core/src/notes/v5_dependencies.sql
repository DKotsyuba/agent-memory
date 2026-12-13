CREATE TABLE research_dependencies (
    workspace TEXT NOT NULL,
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('uses_version','based_on','corrects','replaces')),
    target TEXT NOT NULL,
    FOREIGN KEY (note_id,revision) REFERENCES note_revisions(note_id,revision),
    PRIMARY KEY (workspace,note_id,revision,kind,target)
) WITHOUT ROWID;

CREATE TABLE research_issues (
    id INTEGER PRIMARY KEY,
    workspace TEXT NOT NULL,
    target TEXT NOT NULL,
    reason TEXT NOT NULL,
    registered_at INTEGER NOT NULL,
    UNIQUE (workspace,target,reason)
);

CREATE TABLE research_warnings (
    workspace TEXT NOT NULL,
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    issue_id INTEGER NOT NULL REFERENCES research_issues(id),
    possible INTEGER NOT NULL CHECK(possible IN (0,1)),
    trace TEXT NOT NULL,
    FOREIGN KEY (note_id,revision) REFERENCES note_revisions(note_id,revision),
    PRIMARY KEY (workspace,note_id,revision,issue_id)
) WITHOUT ROWID;

CREATE TABLE research_reviews (
    id INTEGER PRIMARY KEY,
    issue_id INTEGER NOT NULL REFERENCES research_issues(id),
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('rechecked','excluded','reopened')),
    reason TEXT NOT NULL,
    evidence TEXT,
    reviewed_at INTEGER NOT NULL,
    FOREIGN KEY (note_id,revision) REFERENCES note_revisions(note_id,revision)
);
CREATE INDEX research_reviews_latest ON research_reviews(issue_id,note_id,revision,id DESC);


CREATE TABLE research_issue_actions (
    id INTEGER PRIMARY KEY,
    issue_id INTEGER NOT NULL REFERENCES research_issues(id),
    restored INTEGER NOT NULL CHECK(restored IN (0,1)),
    reason TEXT NOT NULL,
    changed_at INTEGER NOT NULL
);
CREATE INDEX research_issue_actions_latest ON research_issue_actions(issue_id,id DESC);

-- Exact duplicates can change metadata without changing the research result.
CREATE TABLE research_metadata_revisions (
    workspace TEXT NOT NULL,
    note_id INTEGER NOT NULL REFERENCES notes(id),
    revision INTEGER NOT NULL,
    previous_revision INTEGER NOT NULL CHECK(previous_revision < revision),
    FOREIGN KEY (note_id,revision) REFERENCES note_revisions(note_id,revision),
    FOREIGN KEY (note_id,previous_revision) REFERENCES note_revisions(note_id,revision),
    PRIMARY KEY (workspace,note_id,revision)
) WITHOUT ROWID;
