ALTER TABLE queue_issued ADD COLUMN obligation INTEGER;
ALTER TABLE queue_issued ADD COLUMN pending_accepted_at INTEGER;

CREATE TABLE study_order_state (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  revision INTEGER NOT NULL DEFAULT 0,
  captured_revision INTEGER,
  generation INTEGER NOT NULL DEFAULT 0,
  required_stage INTEGER,
  forecast_stage INTEGER,
  head INTEGER,
  day TEXT,
  basis INTEGER,
  cursor INTEGER NOT NULL DEFAULT 0,
  size INTEGER NOT NULL DEFAULT 0,
  complete INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO study_order_state(singleton) VALUES(1);
CREATE TABLE study_order_entry (
  generation INTEGER NOT NULL,
  ordinal INTEGER NOT NULL,
  card TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('opening','tactic')),
  availability INTEGER NOT NULL,
  schedule INTEGER NOT NULL,
  balance INTEGER,
  pending_after INTEGER,
  pending_accepted_at INTEGER,
  obligation INTEGER,
  PRIMARY KEY(generation,ordinal)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER study_order_due_added AFTER INSERT ON daily_due
WHEN EXISTS(SELECT 1 FROM daily_day WHERE day=new.day AND due_head=new.generation
  AND day=(SELECT current_day FROM daily_clock))
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_due_removed AFTER DELETE ON daily_due
WHEN EXISTS(SELECT 1 FROM daily_day WHERE day=old.day AND due_head=old.generation
  AND day=(SELECT current_day FROM daily_clock))
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_clock AFTER UPDATE OF openings,tactics,current_day ON daily_clock
WHEN old.openings<>new.openings OR old.tactics<>new.tactics OR old.current_day IS NOT new.current_day
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_lanes AFTER UPDATE OF due_head,openings_version,tactics_version,opening_new_head,
  tactic_new_head,opening_order,opening_extra,tactic_extra ON daily_day
WHEN new.day=(SELECT current_day FROM daily_clock)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_insertion AFTER INSERT ON daily_new
WHEN new.committed=0 AND EXISTS(SELECT 1 FROM daily_day WHERE day=new.day
  AND day=(SELECT current_day FROM daily_clock)
  AND new.generation=CASE new.kind WHEN 'opening' THEN opening_new_head ELSE tactic_new_head END)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_removal AFTER DELETE ON daily_new
WHEN old.committed=0 AND EXISTS(SELECT 1 FROM daily_day WHERE day=old.day
  AND day=(SELECT current_day FROM daily_clock)
  AND old.generation=CASE old.kind WHEN 'opening' THEN opening_new_head ELSE tactic_new_head END)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_slot AFTER UPDATE OF waiting,committed ON daily_new
WHEN old.committed=0 AND (new.waiting<>old.waiting OR new.committed<>old.committed)
  AND EXISTS(SELECT 1 FROM daily_day WHERE day=old.day AND day=(SELECT current_day FROM daily_clock)
  AND old.generation=CASE old.kind WHEN 'opening' THEN opening_new_head ELSE tactic_new_head END)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_pause AFTER UPDATE OF paused ON new_opening_settings
WHEN new.paused<>old.paused
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_pending_insert AFTER INSERT ON queue_pending
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_pending_update AFTER UPDATE ON queue_pending
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_pending_delete AFTER DELETE ON queue_pending
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_unlock_insert AFTER INSERT ON daily_new_unlock
WHEN new.generation=(SELECT opening_new_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock))
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_unlock_delete AFTER DELETE ON daily_new_unlock
WHEN old.generation=(SELECT opening_new_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock))
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_new_grade AFTER UPDATE OF due_at,schedule_version ON prepared_queue
WHEN (new.due_at IS NULL OR old.due_at IS NULL) AND new.schedule_version<>old.schedule_version
  AND EXISTS(SELECT 1 FROM daily_new n JOIN daily_day d ON d.day=n.day
  WHERE n.card_id=new.card_id AND n.day=(SELECT current_day FROM daily_clock) AND n.committed=0
    AND n.generation=CASE n.kind WHEN 'opening' THEN d.opening_new_head ELSE d.tactic_new_head END)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
CREATE TRIGGER study_order_pending_schedule AFTER UPDATE OF schedule_version ON prepared_queue
WHEN new.schedule_version<>old.schedule_version AND EXISTS(
    SELECT 1 FROM queue_pending WHERE card_id=new.card_id)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
