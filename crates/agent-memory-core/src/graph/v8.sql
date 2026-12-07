CREATE TABLE source_blobs (
    digest BLOB PRIMARY KEY,
    body TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE source_files (
    repo TEXT NOT NULL,
    rev TEXT NOT NULL,
    path TEXT NOT NULL,
    digest BLOB NOT NULL REFERENCES source_blobs(digest),
    PRIMARY KEY (repo,rev,path)
) WITHOUT ROWID;
CREATE INDEX source_file_digest ON source_files(digest);
