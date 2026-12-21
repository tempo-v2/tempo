-- Store materializes the intersection of separately owned confirmation start
-- facts and active, unheld, addressed Queue reservations. Eligibility changes
-- touch at most the one card that changed; readiness itself remains Learning's.
CREATE TABLE capture_recall_candidates (
    card_id TEXT PRIMARY KEY,
    started_at_completion INTEGER
) STRICT, WITHOUT ROWID;
CREATE INDEX capture_recall_candidate_order
ON capture_recall_candidates(started_at_completion,card_id);

CREATE VIEW capture_recall_candidate_input AS
SELECT s.card_id,s.started_at_completion FROM capture_recall_start s
JOIN queue_pending q ON q.card_id=s.card_id
JOIN prepared_queue p ON p.card_id=q.card_id AND p.availability_version=q.availability
WHERE p.active=1 AND p.tactic_source='captured' AND p.tactic_hold_until IS NULL;

INSERT INTO capture_recall_candidates SELECT * FROM capture_recall_candidate_input;

CREATE TRIGGER capture_candidate_marker_insert AFTER INSERT ON capture_recall BEGIN
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_marker_update AFTER UPDATE OF card_id,after_completion ON capture_recall BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_marker_delete AFTER DELETE ON capture_recall BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
END;
CREATE TRIGGER capture_candidate_pending_insert AFTER INSERT ON queue_pending BEGIN
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_pending_update AFTER UPDATE OF card_id,availability ON queue_pending BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_pending_delete AFTER DELETE ON queue_pending BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
END;
CREATE TRIGGER capture_candidate_availability_insert AFTER INSERT ON prepared_queue BEGIN
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_availability_update AFTER UPDATE OF card_id,active,availability_version,tactic_source,tactic_hold_until ON prepared_queue BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
    INSERT OR IGNORE INTO capture_recall_candidates
    SELECT * FROM capture_recall_candidate_input WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_candidate_availability_delete AFTER DELETE ON prepared_queue BEGIN
    DELETE FROM capture_recall_candidates WHERE card_id=old.card_id;
END;
