CREATE TRIGGER capture_recall_unhold AFTER UPDATE OF tactic_hold_until ON prepared_queue
WHEN old.tactic_hold_until IS NOT NULL AND new.tactic_hold_until IS NULL
 AND new.active=1 AND new.tactic_source='captured' BEGIN
    INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
    SELECT new.card_id,new.kind,new.availability_version,0,0
    WHERE EXISTS(SELECT 1 FROM capture_recall_outstanding WHERE card_id=new.card_id)
      AND NOT EXISTS(SELECT 1 FROM queue_issued WHERE card_id=new.card_id);
END;
