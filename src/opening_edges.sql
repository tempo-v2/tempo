-- Like opening_reply_line, these are immutable references. Partial staging,
-- archival and reactivation never constitute publication. Only references
-- joined to the requested head generation are visible.
CREATE TABLE opening_line_edge (
  repertoire TEXT NOT NULL, color TEXT NOT NULL, position TEXT NOT NULL,
  movement TEXT NOT NULL, line TEXT NOT NULL, ply INTEGER NOT NULL,
  PRIMARY KEY(line,ply)
) STRICT, WITHOUT ROWID;
CREATE INDEX opening_edge_at ON opening_line_edge(repertoire,color,position,line,ply);
CREATE INDEX opening_edge_move ON opening_line_edge(repertoire,color,position,movement,line,ply);
