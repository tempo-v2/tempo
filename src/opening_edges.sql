-- Generation is part of both lookup keys. A prepared gap can precede its
-- membership row, so the reader always verifies membership as well.
CREATE TABLE opening_line_edge (
  repertoire TEXT NOT NULL, color TEXT NOT NULL, position TEXT NOT NULL,
  movement TEXT NOT NULL, line TEXT NOT NULL, ply INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  PRIMARY KEY(line,generation,ply)
) STRICT, WITHOUT ROWID;
CREATE INDEX opening_edge_at ON opening_line_edge(repertoire,color,generation,position,line,ply);
CREATE INDEX opening_edge_move ON opening_line_edge(repertoire,color,generation,position,movement,line,ply);
-- Gap batches and large replacements reserve a bounded number of unpublished
-- line identities. Only rows with a reservation may outlive membership.
CREATE TABLE opening_edge_pending (
    repertoire TEXT NOT NULL, color TEXT NOT NULL, generation INTEGER NOT NULL,
    line TEXT NOT NULL, expires INTEGER NOT NULL,
    PRIMARY KEY(repertoire,color,generation,line)
) STRICT, WITHOUT ROWID;
CREATE INDEX opening_edge_expiry ON opening_edge_pending(expires);
CREATE TRIGGER opening_edge_archive AFTER DELETE ON opening_catalog_line
WHEN NOT EXISTS(SELECT 1 FROM opening_edge_pending
    WHERE (repertoire,color,generation,line)=(old.repertoire,old.color,old.generation,old.line))
BEGIN
    DELETE FROM opening_line_edge WHERE line=old.line AND generation=old.generation;
END;
