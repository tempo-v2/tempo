-- Rebuildable authored comparisons. Only the head generation is published.
CREATE TABLE contrast_head (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  generation INTEGER NOT NULL,
  introduced INTEGER NOT NULL DEFAULT 0,
  authored INTEGER NOT NULL DEFAULT 0,
  basis TEXT NOT NULL DEFAULT ''
) STRICT;
INSERT INTO contrast_head(singleton,generation) VALUES(1,0);
CREATE TABLE contrast_pair (
  generation INTEGER NOT NULL,
  id TEXT NOT NULL,
  rank INTEGER NOT NULL,
  tier INTEGER NOT NULL CHECK(tier BETWEEN 1 AND 4),
  color TEXT NOT NULL,
  a TEXT NOT NULL,
  b TEXT NOT NULL,
  content TEXT NOT NULL CHECK(length(CAST(content AS BLOB))<=8192),
  evidence TEXT NOT NULL,
  PRIMARY KEY(generation,id)
) WITHOUT ROWID, STRICT;
CREATE INDEX contrast_order ON contrast_pair(generation,rank,id);
CREATE UNIQUE INDEX contrast_positions ON contrast_pair(generation,a,b);
CREATE INDEX contrast_left ON contrast_pair(generation,json_extract(content,'$.boards[0].repertoire'),rank)
 WHERE json_extract(content,'$.boards[0].repertoire') <> json_extract(content,'$.boards[1].repertoire');
CREATE INDEX contrast_right ON contrast_pair(generation,json_extract(content,'$.boards[1].repertoire'),rank)
 WHERE json_extract(content,'$.boards[0].repertoire') <> json_extract(content,'$.boards[1].repertoire');
