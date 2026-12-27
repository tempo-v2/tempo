-- Learning binds credit to an issued attempt, independently of the Queue lease.
-- No grant is inferred from an already active predecessor review.
CREATE TABLE capture_grant (
    card_id TEXT PRIMARY KEY,
    attempt INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE VIEW capture_grant_eligible AS
SELECT c.card_id FROM capture_recall_eligible c
WHERE EXISTS(SELECT 1 FROM capture_recall r WHERE r.card_id=c.card_id)
   OR NOT EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.card_id);

CREATE TRIGGER capture_grant_start AFTER INSERT ON capture_recall BEGIN
    DELETE FROM capture_grant WHERE card_id=new.card_id;
END;
CREATE TRIGGER capture_grant_restart AFTER UPDATE ON capture_recall BEGIN
    DELETE FROM capture_grant WHERE card_id=old.card_id OR card_id=new.card_id;
END;
CREATE TRIGGER capture_grant_finish AFTER DELETE ON capture_recall BEGIN
    DELETE FROM capture_grant WHERE card_id=old.card_id;
END;
