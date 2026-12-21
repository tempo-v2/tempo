-- Learning publishes its ordered confirmation identity and eligibility range.
-- The range is an authoritative candidate bound, not a completed confirmation.
CREATE VIEW capture_recall_start AS
SELECT card_id,after_completion AS started_at_completion FROM capture_recall;
CREATE VIEW capture_recall_ready_before AS
SELECT completed AS before_completion FROM study_recent_completion
ORDER BY completed DESC LIMIT 1 OFFSET 2;
