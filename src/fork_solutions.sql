ALTER TABLE lichess_versions ADD COLUMN branches TEXT
  CHECK (branches IS NULL OR octet_length(branches)<=65536);
ALTER TABLE lichess_plays ADD COLUMN branch TEXT
  CHECK (branch IS NULL OR length(branch) BETWEEN 4 AND 5);
