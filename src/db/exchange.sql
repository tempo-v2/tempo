CREATE TABLE exchange_check (
 card TEXT PRIMARY KEY REFERENCES game_puzzle_study(card),
 puzzle TEXT NOT NULL, version TEXT NOT NULL, game TEXT NOT NULL, ply INTEGER NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('pending','disputed','verified','rejected')),
 retry INTEGER NOT NULL, primary_puzzle TEXT NOT NULL, primary_version TEXT NOT NULL,
 alias_puzzle TEXT, alias_version TEXT,
 UNIQUE(puzzle,version), UNIQUE(primary_puzzle,primary_version), UNIQUE(alias_puzzle,alias_version)
) STRICT, WITHOUT ROWID;

CREATE VIEW queue_exchange_priority AS
 SELECT card_id,due_at,(SELECT until_day FROM study_card_holds WHERE card=p.card_id) AS held_until,
 game_played_day,game_recency_exempt,availability_version AS introduction_order,EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id) AS urgent
 FROM prepared_queue p WHERE kind='tactic' AND active=1 AND tactic_source='games'
 AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND h.until_day IS NULL);

CREATE TRIGGER exchange_pause AFTER INSERT ON exchange_check WHEN new.status<>'verified' BEGIN
 UPDATE prepared_queue SET tactic_hold_until='~~' WHERE card_id=new.card;
 UPDATE daily_clock SET coverage=coverage+1,personal_tactics=personal_tactics+1;
 UPDATE daily_day SET due_head=NULL,due_coverage=NULL
 WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL;
 UPDATE study_order_state SET revision=revision+1;
END;

CREATE TRIGGER exchange_restore AFTER DELETE ON exchange_check WHEN old.status<>'verified' BEGIN
 UPDATE prepared_queue SET tactic_hold_until=(SELECT coalesce(until_day,'~') FROM study_card_holds WHERE card=old.card)
 WHERE card_id=old.card;
 UPDATE daily_clock SET coverage=coverage+1,personal_tactics=personal_tactics+1;
 UPDATE daily_day SET due_head=NULL,due_coverage=NULL
 WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL;
 UPDATE study_order_state SET revision=revision+1;
END;

CREATE TRIGGER prepare_tactic_hold_insert AFTER INSERT ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=coalesce(new.until_day,'~')
    WHERE card_id=new.card AND kind='tactic' AND tactic_hold_until IS NOT '~~';
END;

CREATE TRIGGER prepare_tactic_hold_update AFTER UPDATE OF until_day ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=coalesce(new.until_day,'~')
    WHERE card_id=new.card AND kind='tactic' AND tactic_hold_until IS NOT '~~';
END;

CREATE TRIGGER prepare_tactic_hold_delete AFTER DELETE ON study_card_holds BEGIN
    UPDATE prepared_queue SET tactic_hold_until=NULL WHERE card_id=old.card AND kind='tactic' AND tactic_hold_until IS NOT '~~';
END;

CREATE TRIGGER exchange_remove AFTER DELETE ON game_puzzle_study BEGIN
 DELETE FROM exchange_check WHERE card=old.card;
END;
