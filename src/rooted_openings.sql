-- Rebuildable, background-prepared authored positions and anchor membership.
CREATE TABLE opening_root_route (
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  route INTEGER NOT NULL,
  repertoire TEXT NOT NULL,
  line TEXT NOT NULL,
  color TEXT NOT NULL,
  revision INTEGER NOT NULL,
  arrival TEXT CHECK(arrival IS NULL OR json_valid(arrival)),
  PRIMARY KEY(day,generation,route)
) STRICT;

CREATE TABLE opening_root_step (
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  route INTEGER NOT NULL,
  ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 511),
  card TEXT REFERENCES cards(id),
  availability INTEGER NOT NULL,
  schedule INTEGER NOT NULL,
  matches INTEGER NOT NULL CHECK(matches IN(0,1)),
  teaches INTEGER NOT NULL CHECK(teaches IN(0,1)),
  fact TEXT NOT NULL CHECK(json_valid(fact)),
  PRIMARY KEY(day,generation,route,ordinal)
) STRICT;

CREATE TABLE opening_root_anchor (
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  route INTEGER NOT NULL,
  PRIMARY KEY(day,generation,card,route)
) STRICT;

-- The existing run and command receipt keep their predecessor wire formats.
CREATE TABLE opening_root_run (
  run INTEGER PRIMARY KEY REFERENCES opening_line_run(id),
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  route INTEGER NOT NULL,
  cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor BETWEEN 0 AND 511),
  prompts INTEGER NOT NULL CHECK(prompts BETWEEN 1 AND 512),
  role TEXT CHECK(role IN('scheduled','teach','recall','rehearsal','replay')),
  work TEXT NOT NULL CHECK(json_valid(work) AND length(work)<=16384),
  teach_attempt INTEGER REFERENCES attempts(id),
  final_step TEXT CHECK(final_step IS NULL OR json_valid(final_step))
) STRICT;

CREATE TABLE opening_root_seen (
  day TEXT NOT NULL,
  identity TEXT NOT NULL,
  availability INTEGER NOT NULL,
  movement TEXT NOT NULL,
  PRIMARY KEY(day,identity,availability,movement)
) STRICT;

-- A direct Study result presents its full issued answer set together.
CREATE TABLE opening_direct_seen (
  day TEXT NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  availability INTEGER NOT NULL,
  answers TEXT NOT NULL CHECK(json_valid(answers)),
  PRIMARY KEY(day,card,availability)
) STRICT;

-- The FSRS interval remains in Learning. This independent dated obligation
-- supplies an earlier availability date when a same-day retry moves FSRS.
CREATE TABLE opening_next_study_day (
  card TEXT PRIMARY KEY REFERENCES cards(id),
  availability INTEGER NOT NULL,
  due_day TEXT NOT NULL,
  due_at INTEGER NOT NULL
) STRICT;

CREATE TRIGGER opening_next_study_day_reset AFTER DELETE ON learning
WHEN EXISTS(SELECT 1 FROM opening_next_study_day WHERE card=old.card_id)
BEGIN
  DELETE FROM opening_next_study_day WHERE card=old.card_id;
END;

CREATE TRIGGER opening_next_study_day_version AFTER UPDATE OF availability_version ON prepared_queue
WHEN EXISTS(SELECT 1 FROM opening_next_study_day WHERE card=new.card_id
            AND availability<>new.availability_version)
BEGIN
  DELETE FROM opening_next_study_day WHERE card=new.card_id;
  UPDATE prepared_queue SET due_at=(SELECT due_at FROM learning WHERE card_id=new.card_id)
    WHERE card_id=new.card_id;
END;

-- Retain the exact authored version for new direct Study attempts.
ALTER TABLE study_opening_setup ADD COLUMN availability INTEGER;
ALTER TABLE study_opening_setup ADD COLUMN issued_day TEXT;
