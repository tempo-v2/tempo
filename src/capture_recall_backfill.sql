-- Preserve FSRS history. Previously reviewed personal captures need one
-- fresh confirmation; unseen captures continue through their introduction.
INSERT INTO capture_recall(card_id)
SELECT c.id FROM cards c JOIN learning l ON l.card_id=c.id
WHERE c.kind='tactic' AND c.tactic_captured=1 AND c.retired=0;

INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
SELECT p.card_id,p.kind,p.availability_version,0,0
FROM prepared_queue p JOIN capture_recall r ON r.card_id=p.card_id
WHERE p.active=1 AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id);

-- A withdrawal clears the lease. Reactivation restores only its addressed
-- outstanding recall, preserving the Learning basis and previous schedule.
DROP TRIGGER queue_work_invalidate;
CREATE TRIGGER queue_work_invalidate AFTER UPDATE OF availability_version,active ON prepared_queue
WHEN new.active=0 OR new.availability_version<>old.availability_version OR (new.active=1 AND old.active=0 AND new.tactic_source='captured') BEGIN
    DELETE FROM queue_pending WHERE card_id=new.card_id;
    DELETE FROM queue_issued WHERE card_id=new.card_id;
    INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
    SELECT new.card_id,new.kind,new.availability_version,0,0
    WHERE new.active=1 AND new.tactic_source='captured'
      AND EXISTS(SELECT 1 FROM capture_recall WHERE card_id=new.card_id);
END;
