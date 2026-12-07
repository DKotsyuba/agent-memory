ALTER TABLE endpoints ADD COLUMN resolution TEXT;
ALTER TABLE endpoints ADD COLUMN rule TEXT NOT NULL DEFAULT '';
CREATE INDEX endpoint_protocol_role ON endpoints(protocol,role,resolution);
CREATE INDEX node_path_kind ON nodes(path,kind,repo,rev);
CREATE TABLE contract_hops(
    src INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    dst INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    protocol TEXT NOT NULL,
    key TEXT NOT NULL,
    confidence REAL NOT NULL,
    evidence TEXT NOT NULL,
    PRIMARY KEY(src,dst,protocol,key)
) WITHOUT ROWID;
CREATE INDEX contract_hop_incoming ON contract_hops(dst,protocol,src);
