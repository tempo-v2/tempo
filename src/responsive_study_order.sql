-- Retire the interim scan basis and rebuild the old ordered Game offers.
-- Issued work and the canonical goal/receipt tables survive unchanged.
ALTER TABLE study_order_game_scan DROP COLUMN revision;
DELETE FROM study_order_game_scan;
UPDATE study_order_state SET basis=NULL WHERE singleton=1;

DROP TRIGGER study_order_unscheduled_tactic;
CREATE TRIGGER study_order_unscheduled_tactic AFTER UPDATE OF due_at ON prepared_queue
WHEN new.kind='tactic' AND new.active=1 AND old.reserved=0
  AND (old.due_at IS NULL)<>(new.due_at IS NULL)
  AND NOT (old.due_at IS NULL AND EXISTS(
      SELECT 1 FROM queue_issued q WHERE q.card_id=old.card_id
        AND q.availability=old.availability_version AND q.schedule=old.schedule_version))
BEGIN
  -- Exact leased work already left the prepared order at issuance. Resets
  -- and first grades outside its lease still change ordinary membership.
  UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
