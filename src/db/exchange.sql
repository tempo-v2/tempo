CREATE TABLE exchange_check (
 card TEXT PRIMARY KEY REFERENCES cards(id),
 puzzle TEXT NOT NULL, version TEXT NOT NULL, game TEXT NOT NULL, ply INTEGER NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('pending','disputed','verified','rejected')),
 retry INTEGER NOT NULL, UNIQUE(puzzle,version)
) STRICT, WITHOUT ROWID;

CREATE VIEW queue_exchange_priority AS
 SELECT card_id,due_at,game_played_day,game_recency_exempt,availability_version AS introduction_order,EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id) AS urgent
 FROM prepared_queue p WHERE kind='tactic' AND active=1 AND tactic_source='games'
 AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND h.until_day IS NULL);

CREATE TRIGGER exchange_pause AFTER INSERT ON exchange_check WHEN new.status<>'verified' BEGIN
 UPDATE prepared_queue SET tactic_hold_until='~~' WHERE card_id=new.card;
 UPDATE daily_clock SET coverage=coverage+1,personal_tactics=personal_tactics+1;
 UPDATE study_order_state SET revision=revision+1;
END;

CREATE TRIGGER exchange_restore AFTER DELETE ON exchange_check WHEN old.status<>'verified' BEGIN
 UPDATE prepared_queue SET tactic_hold_until=(SELECT coalesce(until_day,'~') FROM study_card_holds WHERE card=old.card)
 WHERE card_id=old.card;
 UPDATE daily_clock SET coverage=coverage+1,personal_tactics=personal_tactics+1;
 UPDATE study_order_state SET revision=revision+1;
END;

CREATE TRIGGER exchange_overlay AFTER UPDATE OF tactic_hold_until ON prepared_queue
 WHEN old.tactic_hold_until='~~' AND new.tactic_hold_until IS NOT '~~'
 AND EXISTS(SELECT 1 FROM exchange_check WHERE card=new.card_id AND status<>'verified') BEGIN
 UPDATE prepared_queue SET tactic_hold_until='~~' WHERE card_id=new.card_id;
END;

CREATE TRIGGER exchange_rebind AFTER UPDATE ON game_puzzle_study
 WHEN new.publication_current=0 OR new.withdrawn=1 OR new.card<>old.card OR new.bound_version<>old.bound_version
 OR new.bound_puzzle<>old.bound_puzzle OR new.publication_version<>old.publication_version BEGIN
 DELETE FROM exchange_check WHERE card=old.card;
END;

CREATE TRIGGER exchange_remove AFTER DELETE ON game_puzzle_study BEGIN
 DELETE FROM exchange_check WHERE card=old.card;
END;
