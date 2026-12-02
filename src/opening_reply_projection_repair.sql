WITH affected(repertoire,color) AS MATERIALIZED (
    SELECT DISTINCT repertoire,color FROM opening_reply_job
    WHERE state='saved' AND generation IS NOT NULL
)
DELETE FROM prepared_queue
WHERE card_id IN (
    SELECT p.card_id FROM affected a
    CROSS JOIN cards c INDEXED BY opening_position_lookup
    ON c.repertoire_id=a.repertoire AND c.color=a.color AND c.kind='opening'
    CROSS JOIN prepared_queue p ON p.card_id=c.id AND p.kind='opening' AND p.active=1
    WHERE NOT EXISTS(SELECT 1 FROM current_opening_cards WHERE id=p.card_id)
      AND NOT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=p.card_id)
      AND NOT EXISTS(SELECT 1 FROM queue_issued WHERE card_id=p.card_id)
);
