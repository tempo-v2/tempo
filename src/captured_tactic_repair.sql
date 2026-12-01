-- Keep the cards table and its foreign-key identity. Only replace the local
-- availability projection column and restore its Catalog-owned source.
DROP TRIGGER project_tactic_retirement;
DROP TRIGGER prepare_card_availability;
DROP VIEW active_cards;

ALTER TABLE cards DROP COLUMN retired;
ALTER TABLE cards ADD COLUMN retired INTEGER NOT NULL DEFAULT 0
    CHECK (retired IN (0,1) AND (retired=0 OR kind='tactic'));
UPDATE cards SET retired=1 WHERE id IN (SELECT id FROM tactics WHERE retired=1);

CREATE VIEW active_cards AS
    SELECT * FROM cards WHERE quarantined=0 AND retired=0 AND opening_retired=0;
CREATE TRIGGER prepare_card_availability AFTER UPDATE OF quarantined,retired,opening_retired ON cards BEGIN
    UPDATE prepared_queue SET active=NOT (new.quarantined OR new.retired OR new.opening_retired)
        WHERE card_id=new.id;
END;
CREATE TRIGGER project_tactic_retirement AFTER UPDATE OF retired ON tactics BEGIN
    UPDATE cards SET retired=new.retired WHERE id=new.id;
END;

CREATE INDEX tactic_authored ON tactics(id) WHERE game_id IS NULL;
CREATE INDEX tactic_capture_receipts_by_card ON tactic_capture_receipts(card_id);
CREATE TABLE tactic_import_provenance (
    card_id TEXT NOT NULL REFERENCES tactics(id),
    decision_id TEXT NOT NULL,
    decision TEXT NOT NULL CHECK(json_valid(decision)),
    PRIMARY KEY(card_id,decision_id)
) STRICT;
CREATE TABLE captured_tactic_repairs (
    old_card TEXT PRIMARY KEY REFERENCES tactics(id),
    corrected_card TEXT NOT NULL REFERENCES tactics(id),
    receipt TEXT NOT NULL CHECK(json_valid(receipt)),
    CHECK(old_card<>corrected_card)
) STRICT;
CREATE INDEX captured_tactic_repairs_destination ON captured_tactic_repairs(corrected_card);
