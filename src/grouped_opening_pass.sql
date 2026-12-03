ALTER TABLE study_order_entry ADD COLUMN opening_pass TEXT
  CHECK(opening_pass IS NULL OR (json_valid(opening_pass) AND length(CAST(opening_pass AS BLOB))<=262144));
ALTER TABLE study_order_state ADD COLUMN opening_unavailable INTEGER NOT NULL DEFAULT 0
  CHECK(opening_unavailable IN (0,1));
ALTER TABLE study_order_state ADD COLUMN grouped_ready INTEGER NOT NULL DEFAULT 0
  CHECK(grouped_ready IN (0,1));
CREATE INDEX queue_tactic_pending_order ON queue_pending(available_after,accepted_at,card_id)
  WHERE kind='tactic';

CREATE TABLE queue_opening_pass (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  day TEXT NOT NULL,
  work INTEGER NOT NULL,
  plan TEXT NOT NULL CHECK(json_valid(plan) AND length(CAST(plan AS BLOB))<=262144),
  cursor INTEGER NOT NULL CHECK(cursor>=1)
) STRICT;

CREATE TABLE opening_pass_issued (
  run INTEGER NOT NULL REFERENCES opening_session_run(id),
  revision INTEGER NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  version TEXT NOT NULL,
  PRIMARY KEY(run,revision)
) WITHOUT ROWID, STRICT;
