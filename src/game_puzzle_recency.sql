-- Catalog publishes Games' typed calendar day for one addressed puzzle.
CREATE TABLE game_puzzle_day (
  card TEXT PRIMARY KEY REFERENCES cards(id) ON DELETE CASCADE,
  played_day TEXT
) STRICT, WITHOUT ROWID;

ALTER TABLE prepared_queue ADD COLUMN game_played_day TEXT;

CREATE TRIGGER project_published_game_puzzle_day AFTER INSERT ON game_puzzle_day BEGIN
  UPDATE prepared_queue SET game_played_day=new.played_day WHERE card_id=new.card;
END;

CREATE TRIGGER project_republished_game_puzzle_day AFTER UPDATE OF played_day ON game_puzzle_day BEGIN
  UPDATE prepared_queue SET game_played_day=new.played_day WHERE card_id=new.card;
END;

-- A corrected date fences staged and published work. Accepted reservations
-- retain their exact availability and schedule identities.
CREATE TRIGGER study_order_game_puzzle_day
AFTER UPDATE OF game_played_day,tactic_source ON prepared_queue
WHEN new.active=1 AND (old.tactic_source='games' OR new.tactic_source='games')
 AND (old.game_played_day IS NOT new.game_played_day OR old.tactic_source IS NOT new.tactic_source)
BEGIN
  UPDATE study_order_state SET revision=revision+1
    WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
  UPDATE daily_clock SET coverage=coverage+1 WHERE singleton=1 AND new.due_at IS NOT NULL;
  UPDATE daily_day SET due_head=NULL,due_coverage=NULL
    WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL AND new.due_at IS NOT NULL;
END;

DROP INDEX prepared_immediate_tactic;
CREATE INDEX prepared_immediate_tactic ON prepared_queue(availability_version,card_id)
  WHERE active=1 AND reserved=0 AND due_at IS NULL
    AND tactic_source='captured' AND tactic_hold_until IS NULL;
CREATE INDEX prepared_immediate_game ON prepared_queue(game_played_day,availability_version,card_id)
  WHERE active=1 AND reserved=0 AND due_at IS NULL
    AND tactic_source='games' AND tactic_hold_until IS NULL;
CREATE INDEX prepared_game_backlog ON prepared_queue(game_played_day,due_at,card_id)
  WHERE active=1 AND reserved=0 AND tactic_source='games' AND tactic_hold_until IS NULL;
CREATE INDEX prepared_game_hold_expiry ON prepared_queue(game_played_day,tactic_hold_until)
  WHERE tactic_source='games' AND tactic_hold_until IS NOT NULL;
