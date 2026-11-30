-- Null route metadata identifies an issued predecessor projection.
ALTER TABLE opening_root_route ADD COLUMN root_position TEXT;
ALTER TABLE opening_root_route ADD COLUMN moves BLOB CHECK(length(moves) BETWEEN 5 AND 5120 AND length(moves)%5=0);
ALTER TABLE opening_root_route ADD COLUMN prompts INTEGER CHECK(prompts BETWEEN 1 AND 512);
ALTER TABLE opening_root_run ADD COLUMN start_arrival TEXT CHECK(start_arrival IS NULL OR json_valid(start_arrival));
ALTER TABLE opening_root_run ADD COLUMN full_route INTEGER NOT NULL DEFAULT 0 CHECK(full_route IN (0,1));

-- Exact, canonical authored move sequences. The primary key also supports
-- the two adjacent-path queries used to find the longest played prefix.
CREATE TABLE opening_route_completion (
  day TEXT NOT NULL,
  repertoire TEXT NOT NULL,
  color TEXT NOT NULL,
  root_position TEXT NOT NULL,
  moves BLOB NOT NULL CHECK(length(moves) BETWEEN 5 AND 5120 AND length(moves)%5=0),
  PRIMARY KEY(day,repertoire,color,root_position,moves)
) WITHOUT ROWID, STRICT;
