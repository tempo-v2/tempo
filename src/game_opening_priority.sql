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

-- Game rounds are completion identities on the existing Queue lease.
ALTER TABLE queue_issued ADD COLUMN game_goal INTEGER;
ALTER TABLE queue_issued ADD COLUMN game_generation INTEGER;
ALTER TABLE queue_issued ADD COLUMN game_restore_pending INTEGER NOT NULL DEFAULT 0;
ALTER TABLE queue_issued ADD COLUMN game_introduction INTEGER NOT NULL DEFAULT 0;

CREATE TABLE study_order_game_scan (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  day TEXT NOT NULL,
  revision INTEGER NOT NULL,
  after_goal INTEGER NOT NULL
) STRICT;
