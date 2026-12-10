-- Priority goals share receipt identity, while the ordinary allowance planner
-- only resolves goals without an authored Game route.
ALTER TABLE opening_priority ADD COLUMN game_line TEXT;
ALTER TABLE opening_priority ADD COLUMN game_prefix TEXT
  CHECK(game_prefix IS NULL OR (json_valid(game_prefix) AND octet_length(game_prefix)<=16384));
ALTER TABLE opening_priority ADD COLUMN game_generation INTEGER NOT NULL DEFAULT 0;
DROP INDEX opening_priority_active;
CREATE UNIQUE INDEX opening_priority_active ON opening_priority(target,reply_epoch)
WHERE game_line IS NULL AND reply_epoch>=0 AND state IN ('preparing','pending','blocked');
DROP INDEX opening_priority_sequence;
CREATE INDEX opening_priority_sequence ON opening_priority(id)
WHERE game_line IS NULL AND state IN ('preparing','pending','blocked');
CREATE INDEX opening_game_priority_sequence ON opening_priority(id)
WHERE game_line IS NOT NULL AND state='preparing';
CREATE UNIQUE INDEX opening_game_priority_route ON opening_priority(target,reply_epoch,game_line,game_prefix)
WHERE game_line IS NOT NULL AND state='preparing';

CREATE VIEW opening_game_goals AS
SELECT id,target,reply_epoch,game_generation,game_prefix
FROM opening_priority INDEXED BY opening_game_priority_sequence
WHERE game_line IS NOT NULL AND state='preparing';

-- Queue owns the sparse part of its addressed lease. Earlier charged
-- introductions retain their ordinary pending work separately.
CREATE TABLE opening_game_lease (
  work INTEGER PRIMARY KEY REFERENCES queue_issued(work) ON DELETE CASCADE,
  goal INTEGER NOT NULL REFERENCES opening_priority(id),
  generation INTEGER NOT NULL,
  introduction INTEGER NOT NULL CHECK(introduction IN (0,1))
) STRICT;

CREATE TABLE study_order_game_scan (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  day TEXT NOT NULL,
  revision INTEGER NOT NULL,
  after_goal INTEGER NOT NULL
) STRICT;
