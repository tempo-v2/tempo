-- Learning publishes only the identity of an outstanding confirmation.
-- Queue can restore its addressed reservation without consulting the
-- confirmation's private spacing state or reimplementing readiness policy.
CREATE VIEW capture_recall_outstanding AS
SELECT card_id FROM capture_recall;

DROP TRIGGER queue_work_invalidate;
CREATE TRIGGER queue_work_invalidate AFTER UPDATE OF availability_version,active ON prepared_queue
WHEN new.active=0 OR new.availability_version<>old.availability_version OR (new.active=1 AND old.active=0 AND new.tactic_source='captured') BEGIN
    DELETE FROM queue_pending WHERE card_id=new.card_id;
    DELETE FROM queue_issued WHERE card_id=new.card_id;
    INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
    SELECT new.card_id,new.kind,new.availability_version,0,0
    WHERE new.active=1 AND new.tactic_source='captured'
      AND EXISTS(SELECT 1 FROM capture_recall_outstanding WHERE card_id=new.card_id);
END;
