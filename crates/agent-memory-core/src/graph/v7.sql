-- Ref, revision, or classification updates leave the searchable text unchanged.
DROP TRIGGER chunks_update;
CREATE TRIGGER chunks_update AFTER UPDATE OF title, body ON chunks
WHEN old.title IS NOT new.title OR old.body IS NOT new.body BEGIN
    INSERT INTO lexical(lexical, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
    INSERT INTO lexical(rowid, title, body) VALUES (new.id, new.title, new.body);
END;

-- File-level lookup can constrain both repository and path before resolving a revision.
CREATE INDEX node_file_lookup ON nodes(repo,path,rev)
WHERE kind IN ('file','migration');
