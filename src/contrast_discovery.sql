-- Durable representative preference for an issued position and answer.
-- Only live introduced memberships may supply a version or reset identity.
CREATE TABLE contrast_binding (
  position TEXT NOT NULL,
  answer TEXT NOT NULL,
  repertoire TEXT NOT NULL,
  PRIMARY KEY(position,answer)
) WITHOUT ROWID, STRICT;

-- Rebuildable authored comparisons. Only the head generation is published.
CREATE TABLE contrast_head (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  generation INTEGER NOT NULL,
  introduced INTEGER NOT NULL DEFAULT 0,
  day TEXT NOT NULL DEFAULT '',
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
CREATE INDEX contrast_second_position ON contrast_pair(generation,b);
CREATE TABLE contrast_cross (
  generation INTEGER NOT NULL,
  repertoire TEXT NOT NULL,
  rank INTEGER NOT NULL,
  id TEXT NOT NULL,
  other TEXT NOT NULL,
  PRIMARY KEY(generation,repertoire,rank),
  UNIQUE(generation,repertoire,id),
  FOREIGN KEY(generation,id) REFERENCES contrast_pair(generation,id) ON DELETE CASCADE
) WITHOUT ROWID, STRICT;
CREATE INDEX contrast_cross_pair ON contrast_cross(generation,id);
