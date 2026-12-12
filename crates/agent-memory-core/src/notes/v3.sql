-- Notes store v3: an optional tracker id per note (for example AB-225 or !386). At most one
-- live note per workspace holds a given id, compared without ASCII case.
ALTER TABLE notes ADD COLUMN external_id TEXT;
CREATE UNIQUE INDEX note_live_external ON notes(workspace, external_id COLLATE NOCASE)
    WHERE external_id IS NOT NULL AND state IN ('active','unverified');
