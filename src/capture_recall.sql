-- A NULL basis means a previously reviewed capture is ready for confirmation.
CREATE TABLE capture_recall (
    card_id TEXT PRIMARY KEY,
    after_completion INTEGER
) STRICT, WITHOUT ROWID;
CREATE INDEX capture_recall_spacing ON capture_recall(after_completion);
CREATE VIEW capture_recall_waiting AS
SELECT r.card_id FROM capture_recall r
WHERE r.after_completion IS NOT NULL AND (
    SELECT count(*) FROM study_recent_completion c
    WHERE c.card<>r.card_id AND c.completed>r.after_completion
)<3;

CREATE VIEW capture_recall_eligible AS
SELECT id AS card_id FROM cards WHERE kind='tactic' AND tactic_captured=1;
