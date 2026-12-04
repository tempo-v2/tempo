-- Queue retains the exact-version opening due override in its addressed row.
-- This stopped upgrade backfills only the new projection column.
ALTER TABLE prepared_queue ADD COLUMN opening_due_at INTEGER;
UPDATE prepared_queue
SET opening_due_at=(
    SELECT n.due_at FROM opening_next_study_day n
    JOIN cards c ON c.id=n.card AND c.answer_version=n.version
    WHERE n.card=prepared_queue.card_id
)
WHERE kind='opening' AND card_id IN (SELECT card FROM opening_next_study_day);

DROP TRIGGER prepare_due_insert;
DROP TRIGGER prepare_due_update;
CREATE TRIGGER prepare_due_insert AFTER INSERT ON learning BEGIN
  UPDATE daily_clock SET sequence=sequence+1;
  UPDATE prepared_queue SET due_at=min(new.due_at,coalesce(opening_due_at,new.due_at)),
    schedule_version=(SELECT sequence FROM daily_clock) WHERE card_id=new.card_id;
END;
CREATE TRIGGER prepare_due_update AFTER UPDATE OF last_at,due_at ON learning BEGIN
  UPDATE daily_clock SET sequence=sequence+1;
  UPDATE prepared_queue SET due_at=min(new.due_at,coalesce(opening_due_at,new.due_at)),
    schedule_version=(SELECT sequence FROM daily_clock) WHERE card_id=new.card_id;
  DELETE FROM daily_due WHERE card_id=new.card_id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;

DROP TRIGGER queue_opening_day_insert;
DROP TRIGGER queue_opening_day_update;
DROP TRIGGER queue_opening_day_delete;
CREATE TRIGGER queue_opening_day_insert AFTER INSERT ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET (opening_due_at,due_at)=(
    SELECT CASE WHEN c.answer_version=new.version THEN new.due_at END,
      CASE WHEN c.answer_version=new.version THEN min(l.due_at,new.due_at) ELSE l.due_at END
    FROM cards c LEFT JOIN learning l ON l.card_id=c.id WHERE c.id=new.card
  ) WHERE card_id=new.card AND kind='opening';
END;
CREATE TRIGGER queue_opening_day_update AFTER UPDATE OF due_at,version ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET (opening_due_at,due_at)=(
    SELECT CASE WHEN c.answer_version=new.version THEN new.due_at END,
      CASE WHEN c.answer_version=new.version THEN min(l.due_at,new.due_at) ELSE l.due_at END
    FROM cards c LEFT JOIN learning l ON l.card_id=c.id WHERE c.id=new.card
  ) WHERE card_id=new.card AND kind='opening';
END;
CREATE TRIGGER queue_opening_day_delete AFTER DELETE ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET opening_due_at=NULL,
    due_at=(SELECT due_at FROM learning WHERE card_id=old.card)
    WHERE card_id=old.card AND kind='opening';
END;
