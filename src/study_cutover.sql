-- One-time schema-36 retirement. No legacy controller remains executable.
CREATE TABLE study_work (
  attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
  work INTEGER NOT NULL UNIQUE
) STRICT;

UPDATE queue_state SET last_kind=(SELECT last_kind FROM study) WHERE singleton=1;
ALTER TABLE study DROP COLUMN last_kind;

-- Recover genuinely issued but unaccepted work before removing old controllers.
INSERT OR IGNORE INTO queue_pending
SELECT c.id,c.kind,p.availability_version,0,0,NULL
FROM study s JOIN attempts a ON a.id=s.active JOIN cards c ON c.id=a.card_id
JOIN prepared_queue p ON p.card_id=c.id
WHERE c.kind='opening' AND a.result IS NULL AND p.active=1;
INSERT OR IGNORE INTO queue_pending
SELECT g.card,p.kind,p.availability_version,0,0,NULL
FROM opening_review_claim g JOIN opening_line_current x ON x.run=g.run
JOIN prepared_queue p ON p.card_id=g.card
WHERE p.active=1 AND p.availability_version=g.availability AND p.schedule_version=g.schedule;
INSERT OR IGNORE INTO queue_pending
SELECT a.card_id,p.kind,p.availability_version,0,0,NULL
FROM opening_root_run r JOIN opening_line_current x ON x.run=r.run
JOIN attempts a ON a.id=r.teach_attempt JOIN prepared_queue p ON p.card_id=a.card_id
WHERE a.result IS NULL AND p.active=1;

-- An ordinary tactical attempt can continue unchanged, with a Queue-owned lease.
INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at)
SELECT c.id,c.kind,p.availability_version,p.schedule_version,0
FROM study s JOIN attempts a ON a.id=s.active JOIN cards c ON c.id=a.card_id
JOIN prepared_queue p ON p.card_id=c.id
WHERE c.kind='tactic' AND a.result IS NULL;
INSERT INTO study_work
SELECT s.active,q.work FROM study s JOIN attempts a ON a.id=s.active
JOIN queue_issued q ON q.card_id=a.card_id;
DELETE FROM queue_pending WHERE card_id IN (SELECT card_id FROM queue_issued);
UPDATE study SET active=NULL WHERE active IN
  (SELECT a.id FROM attempts a JOIN cards c ON c.id=a.card_id WHERE c.kind='opening');

-- The next-day Learning obligation is content-versioned, not queue-versioned.
DROP TRIGGER opening_next_study_day_reset;
DROP TRIGGER opening_next_study_day_version;
ALTER TABLE opening_next_study_day RENAME TO retired_opening_next_study_day;
CREATE TABLE opening_next_study_day (
  card TEXT PRIMARY KEY REFERENCES cards(id),
  version TEXT NOT NULL,
  due_day TEXT NOT NULL,
  due_at INTEGER NOT NULL
) STRICT;
INSERT INTO opening_next_study_day
SELECT o.card,c.answer_version,o.due_day,o.due_at
FROM retired_opening_next_study_day o JOIN cards c ON c.id=o.card
JOIN prepared_queue p ON p.card_id=c.id AND p.availability_version=o.availability
WHERE c.answer_version IS NOT NULL;
DROP TABLE retired_opening_next_study_day;
CREATE TRIGGER opening_next_study_day_reset AFTER DELETE ON learning BEGIN
  DELETE FROM opening_next_study_day WHERE card=old.card_id;
END;
CREATE TRIGGER opening_next_study_day_version AFTER UPDATE OF answer_version ON cards
WHEN new.answer_version IS NOT old.answer_version BEGIN
  DELETE FROM opening_next_study_day WHERE card=new.id;
END;

-- Queue's projection subscribes to Learning facts. Study never updates it.
DROP TRIGGER prepare_due_insert;
DROP TRIGGER prepare_due_update;
CREATE TRIGGER prepare_due_insert AFTER INSERT ON learning BEGIN
  UPDATE daily_clock SET sequence=sequence+1;
  UPDATE prepared_queue SET due_at=min(new.due_at,coalesce(
    (SELECT n.due_at FROM opening_next_study_day n JOIN cards c ON c.id=n.card AND c.answer_version=n.version WHERE n.card=new.card_id),new.due_at)),
    schedule_version=(SELECT sequence FROM daily_clock) WHERE card_id=new.card_id;
END;
CREATE TRIGGER prepare_due_update AFTER UPDATE OF last_at,due_at ON learning BEGIN
  UPDATE daily_clock SET sequence=sequence+1;
  UPDATE prepared_queue SET due_at=min(new.due_at,coalesce(
    (SELECT n.due_at FROM opening_next_study_day n JOIN cards c ON c.id=n.card AND c.answer_version=n.version WHERE n.card=new.card_id),new.due_at)),
    schedule_version=(SELECT sequence FROM daily_clock) WHERE card_id=new.card_id;
  DELETE FROM daily_due WHERE card_id=new.card_id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;
CREATE TRIGGER queue_opening_day_insert AFTER INSERT ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET due_at=min((SELECT due_at FROM learning WHERE card_id=new.card),new.due_at)
    WHERE card_id=new.card;
END;
CREATE TRIGGER queue_opening_day_update AFTER UPDATE OF due_at ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET due_at=min((SELECT due_at FROM learning WHERE card_id=new.card),new.due_at)
    WHERE card_id=new.card;
END;
CREATE TRIGGER queue_opening_day_delete AFTER DELETE ON opening_next_study_day BEGIN
  UPDATE prepared_queue SET due_at=(SELECT due_at FROM learning WHERE card_id=old.card)
    WHERE card_id=old.card;
END;

-- Publication was atomic. A queued/applying edit has no partial content effect;
-- close it explicitly and retain the complete accepted payload for recovery.
CREATE TABLE retired_study_edits (
  dataset TEXT NOT NULL,
  command TEXT NOT NULL,
  payload TEXT NOT NULL,
  state TEXT NOT NULL,
  error TEXT,
  PRIMARY KEY(dataset,command)
) WITHOUT ROWID;
INSERT INTO retired_study_edits
SELECT dataset,command,payload,
  CASE WHEN state IN ('queued','applying') THEN 'failed' ELSE state END,
  CASE WHEN state IN ('queued','applying') THEN
    'Study editing was retired during schema 37 migration. This edit was not published. Re-enter it in Openings.'
    ELSE error END
FROM approved_opening_edit;
DROP TABLE approved_opening_edit;

DROP TABLE opening_line_receipt;
DROP TABLE opening_line_assessment;
DROP TABLE opening_review_claim;
DROP TABLE opening_line_current;
DROP TABLE opening_root_run;
DROP TABLE opening_line_run;
DROP TABLE opening_root_step;
DROP TABLE opening_root_anchor;
DROP TABLE opening_root_route;
DROP TABLE opening_root_seen;
DROP TABLE opening_direct_seen;
DROP TABLE opening_recall_seen;
DROP TABLE opening_route_completion;
DROP TABLE opening_review_singleton;
DROP TABLE opening_review_setup;
DROP TABLE study_opening_setup;
DROP TABLE opening_review_plan;
DROP TABLE opening_review_head;
DROP TABLE opening_due_deck;
DROP TABLE repeat_order;
DROP TABLE repeat_obligation;
DROP TABLE deck;
