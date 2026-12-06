-- The archived game publishes a date, with the same precedence as
-- games::archived_source_day. Only a complete, valid calendar day qualifies.
CREATE VIEW game_puzzle_chronology AS
WITH chronology AS (
  SELECT id, coalesce(CASE WHEN json_valid(occurrence) THEN
                    coalesce(json_extract(occurrence,'$[0]'),json_extract(occurrence,'$[2]')) END,
                       replace(substr(played_on,1,64),'.','-')) AS day
  FROM games
)
SELECT id, CASE WHEN length(day)=10 AND date(day,'+0 days')=day THEN day END AS played_day
FROM chronology;

ALTER TABLE cards ADD COLUMN game_played_day TEXT;
ALTER TABLE prepared_queue ADD COLUMN game_played_day TEXT;
CREATE INDEX cards_game_puzzle_origin ON cards(source_game_id,id)
  WHERE kind='tactic' AND source_ply IS NOT NULL;

UPDATE cards SET game_played_day=(
  SELECT played_day FROM game_puzzle_chronology WHERE id=cards.source_game_id
) WHERE kind='tactic' AND source_ply IS NOT NULL;
UPDATE prepared_queue SET game_played_day=(
  SELECT game_played_day FROM cards WHERE id=card_id
) WHERE kind='tactic' AND tactic_source IS NOT NULL;

DROP TRIGGER prepare_card;
CREATE TRIGGER prepare_card AFTER INSERT ON cards
WHEN new.kind<>'opening' OR new.opening_retired=0 BEGIN
  INSERT INTO prepared_queue(card_id,kind,active,due_at,rank,reserved,tactic_source,game_played_day)
  VALUES (new.id,new.kind,NOT new.quarantined,NULL,NULL,0,
    CASE WHEN new.kind<>'tactic' THEN NULL
         WHEN new.tactic_captured=1 THEN 'captured'
         WHEN new.source_game_id IS NOT NULL AND new.source_ply IS NOT NULL THEN 'games' END,
    (SELECT game_played_day FROM cards WHERE id=new.id));
END;

CREATE TRIGGER publish_game_puzzle_day AFTER INSERT ON cards
WHEN new.kind='tactic' AND new.source_game_id IS NOT NULL AND new.source_ply IS NOT NULL BEGIN
  UPDATE cards SET game_played_day=(
    SELECT played_day FROM game_puzzle_chronology WHERE id=new.source_game_id
  ) WHERE id=new.id;
END;

CREATE TRIGGER republish_game_puzzle_day AFTER UPDATE OF source_game_id,source_ply ON cards
WHEN new.kind='tactic' AND
 (new.source_game_id IS NOT old.source_game_id OR (new.source_ply IS NULL)<>(old.source_ply IS NULL)) BEGIN
  UPDATE cards SET game_played_day=CASE WHEN new.source_ply IS NOT NULL THEN
    (SELECT played_day FROM game_puzzle_chronology WHERE id=new.source_game_id) END
  WHERE id=new.id;
END;

CREATE TRIGGER project_published_game_puzzle_day AFTER UPDATE OF game_played_day ON cards
WHEN new.game_played_day IS NOT old.game_played_day BEGIN
  UPDATE prepared_queue SET game_played_day=new.game_played_day WHERE card_id=new.id;
END;

CREATE TRIGGER publish_new_game_puzzle_day AFTER INSERT ON games BEGIN
  UPDATE cards SET game_played_day=(SELECT played_day FROM game_puzzle_chronology WHERE id=new.id)
  WHERE source_game_id=new.id AND kind='tactic' AND source_ply IS NOT NULL;
END;

CREATE TRIGGER publish_changed_game_puzzle_day AFTER UPDATE OF occurrence,played_on ON games
WHEN new.occurrence IS NOT old.occurrence OR new.played_on IS NOT old.played_on BEGIN
  UPDATE cards SET game_played_day=(SELECT played_day FROM game_puzzle_chronology WHERE id=new.id)
  WHERE source_game_id=new.id AND kind='tactic' AND source_ply IS NOT NULL;
END;

CREATE TRIGGER publish_removed_game_puzzle_day AFTER DELETE ON games BEGIN
  UPDATE cards SET game_played_day=NULL
  WHERE source_game_id=old.id AND kind='tactic' AND source_ply IS NOT NULL;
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

UPDATE daily_day SET due_head=NULL,due_coverage=NULL
WHERE day=(SELECT current_day FROM daily_clock);
UPDATE study_order_state SET basis=NULL,captured_revision=NULL WHERE singleton=1;
