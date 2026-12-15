ALTER TABLE queue_issued ADD COLUMN opening_retry INTEGER
    CHECK(opening_retry IS NULL OR kind='opening');

-- Explicit withdrawal retires only the addressed continuation. Publishing a
-- different authoring generation alone does not invalidate retained routes.
CREATE TRIGGER withdraw_opening_route_miss AFTER UPDATE OF archived ON openings
WHEN old.archived=0 AND new.archived=1 BEGIN
    DELETE FROM opening_route_miss WHERE line=old.id;
END;
