CREATE TABLE unresolved_links (
    owner INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    type TEXT NOT NULL,
    target TEXT NOT NULL,
    evidence TEXT NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (owner,type,target,evidence)
) WITHOUT ROWID;
CREATE INDEX unresolved_link_type ON unresolved_links(type,reason);
