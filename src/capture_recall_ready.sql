-- Learning publishes eligible confirmations and the accepted completion sequence
-- at which they began (NULL for an already-reviewed capture). Queue orders offers.
CREATE VIEW capture_recall_ready AS
SELECT r.card_id,r.after_completion AS started_at_completion FROM capture_recall r INDEXED BY capture_recall_spacing
WHERE (r.after_completion IS NULL OR r.after_completion<(
    SELECT completed FROM study_recent_completion ORDER BY completed DESC LIMIT 1 OFFSET 2
))
AND NOT EXISTS(SELECT 1 FROM capture_recall_waiting w WHERE w.card_id=r.card_id);
