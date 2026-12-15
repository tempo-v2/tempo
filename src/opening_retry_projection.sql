ALTER TABLE queue_issued ADD COLUMN opening_retry INTEGER
    CHECK(opening_retry IS NULL OR kind='opening');

-- This required fact carries only a current, validated route pause. Consumers
-- blocking ordinary issuance have no dependency on retry timing or labels.
CREATE VIEW current_opening_route_pause AS
SELECT m.line,m.version
FROM opening_route_miss m
CROSS JOIN active_opening_route_identity a ON (a.id,a.epoch)=(m.line,m.route_epoch)
CROSS JOIN cards c ON c.id=m.card AND c.answer_version=m.answer_version
CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
CROSS JOIN opening_catalog_reply r
ON (r.repertoire,r.color,r.generation,r.card)=(h.repertoire,h.color,h.generation,c.id)
WHERE c.kind='opening' AND r.quarantined=0 AND r.epoch=m.reply_epoch;
