CREATE TABLE opening_reply_job (
  command TEXT PRIMARY KEY,
  payload TEXT NOT NULL,
  expires_at INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending','saved','failed')),
  repertoire TEXT,
  color TEXT,
  generation INTEGER,
  base_generation INTEGER,
  reply_revision INTEGER,
  cursor INTEGER NOT NULL DEFAULT 0,
  prune_generation INTEGER,
  code TEXT,
  error TEXT,
  CHECK(generation IS NULL OR (base_generation IS NOT NULL AND reply_revision IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX one_opening_reply_job ON opening_reply_job(state) WHERE state='pending';
CREATE INDEX prune_opening_reply_job ON opening_reply_job(command) WHERE prune_generation IS NOT NULL;

CREATE TABLE opening_reply_job_retirement (
  command TEXT NOT NULL REFERENCES opening_reply_job(command),
  card TEXT NOT NULL REFERENCES cards(id),
  PRIMARY KEY(command,card)
) STRICT, WITHOUT ROWID;
