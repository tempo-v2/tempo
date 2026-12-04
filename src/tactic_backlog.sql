-- Capture supplies a durable publication fact. Retained capture priority
-- and receipts represent completed captures from before this projection.
ALTER TABLE cards ADD COLUMN tactic_captured INTEGER NOT NULL DEFAULT 0
    CHECK (tactic_captured IN (0,1) AND (tactic_captured=0 OR kind='tactic'));
UPDATE cards SET tactic_captured=1 WHERE kind='tactic' AND
    (capture_order IS NOT NULL OR id IN (SELECT card_id FROM tactic_capture_receipts)
        OR id IN (SELECT corrected_card FROM captured_tactic_repairs));
CREATE TRIGGER record_tactic_capture AFTER INSERT ON tactic_capture_receipts BEGIN
    UPDATE cards SET tactic_captured=1 WHERE id=new.card_id AND tactic_captured=0;
END;

-- Queue's source-scoped index over the same current availability/schedule rows.
-- Catalog supplies capture acceptance and the published game occurrence.
ALTER TABLE prepared_queue ADD COLUMN tactic_source TEXT
    CHECK (tactic_source IN ('captured','games'));
ALTER TABLE prepared_queue ADD COLUMN tactic_hold_until TEXT;
UPDATE prepared_queue SET tactic_hold_until=(
    SELECT coalesce(h.until_day,'~') FROM study_card_holds h WHERE h.card=card_id
) WHERE kind='tactic';

UPDATE prepared_queue SET tactic_source=(
    SELECT CASE WHEN c.tactic_captured=1 THEN 'captured'
                WHEN c.source_game_id IS NOT NULL AND c.source_ply IS NOT NULL THEN 'games' END
    FROM cards c WHERE c.id=card_id
) WHERE kind='tactic';

CREATE TRIGGER prepare_tactic_source AFTER INSERT ON prepared_queue
WHEN new.kind='tactic' BEGIN
    UPDATE prepared_queue SET tactic_source=(
        SELECT CASE WHEN c.tactic_captured=1 THEN 'captured'
                    WHEN c.source_game_id IS NOT NULL AND c.source_ply IS NOT NULL THEN 'games' END
        FROM cards c WHERE c.id=new.card_id
    ), tactic_hold_until=(
        SELECT coalesce(h.until_day,'~') FROM study_card_holds h WHERE h.card=new.card_id
    ) WHERE card_id=new.card_id;
END;

CREATE TRIGGER project_tactic_source AFTER UPDATE OF tactic_captured,source_game_id,source_ply ON cards
WHEN new.kind='tactic' BEGIN
    UPDATE prepared_queue
    SET tactic_source=CASE WHEN new.tactic_captured=1 THEN 'captured'
                           WHEN new.source_game_id IS NOT NULL AND new.source_ply IS NOT NULL THEN 'games' END
    WHERE card_id=new.id;
END;

CREATE TRIGGER prepare_tactic_hold_insert AFTER INSERT ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=coalesce(new.until_day,'~')
    WHERE card_id=new.card AND kind='tactic';
END;

CREATE TRIGGER prepare_tactic_hold_update AFTER UPDATE OF until_day ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=coalesce(new.until_day,'~')
    WHERE card_id=new.card AND kind='tactic';
END;

CREATE TRIGGER prepare_tactic_hold_delete AFTER DELETE ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=NULL WHERE card_id=old.card AND kind='tactic';
END;

CREATE INDEX prepared_tactic_backlog_expiry ON prepared_queue(tactic_hold_until,card_id)
    WHERE tactic_hold_until IS NOT NULL;
CREATE INDEX prepared_tactic_source_expiry ON prepared_queue(tactic_source,tactic_hold_until)
    WHERE tactic_hold_until IS NOT NULL AND tactic_source IS NOT NULL;
CREATE INDEX prepared_tactic_backlog ON prepared_queue(tactic_source,due_at,card_id)
    WHERE active=1 AND reserved=0 AND tactic_source IS NOT NULL AND tactic_hold_until IS NULL;
