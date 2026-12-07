ALTER TABLE chunks ADD COLUMN input_digest BLOB;
CREATE INDEX chunk_input_digest ON chunks(input_digest) WHERE input_digest IS NOT NULL;
DROP TRIGGER chunks_update;
CREATE TRIGGER chunks_update AFTER UPDATE OF title,body ON chunks
WHEN new.title IS NOT old.title OR new.body IS NOT old.body BEGIN
    INSERT INTO lexical(lexical,rowid,title,body) VALUES('delete',old.id,old.title,old.body);
    INSERT INTO lexical(rowid,title,body) VALUES(new.id,new.title,new.body);
END;
