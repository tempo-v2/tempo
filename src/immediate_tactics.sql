-- Accepted Capture and published game exercises already have a Queue source.
-- Unscheduled exercises from either intake are ready outside the daily allocation.
DROP TRIGGER project_tactic_capture;
DROP INDEX prepared_capture_order;
DROP INDEX prepared_ordinary_tactic;
CREATE INDEX prepared_ordinary_tactic ON prepared_queue(card_id)
  WHERE kind='tactic' AND active=1 AND reserved=0 AND due_at IS NULL AND tactic_source IS NULL;
CREATE INDEX prepared_reserved_regular_new ON prepared_queue(kind,card_id)
  WHERE active=1 AND reserved=1 AND due_at IS NULL AND tactic_source IS NULL;
CREATE INDEX prepared_immediate_tactic ON prepared_queue(
    CASE tactic_source WHEN 'captured' THEN 0 ELSE 1 END,availability_version,card_id)
  WHERE active=1 AND reserved=0 AND due_at IS NULL
    AND tactic_source IS NOT NULL AND tactic_hold_until IS NULL;

ALTER TABLE study_order_entry ADD COLUMN affects_kind_order INTEGER NOT NULL DEFAULT 1
  CHECK(affects_kind_order IN (0,1));
ALTER TABLE daily_clock ADD COLUMN personal_tactics INTEGER NOT NULL DEFAULT 0;
DROP TRIGGER study_order_clock;
CREATE TRIGGER study_order_clock AFTER UPDATE OF openings,tactics,current_day,personal_tactics ON daily_clock
WHEN old.openings<>new.openings OR old.tactics<>new.tactics OR old.current_day IS NOT new.current_day
  OR old.personal_tactics<>new.personal_tactics
BEGIN
  UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;

-- Fresh personal publication changes the combined order without changing
-- the basis of the ordinary introduction lane.
DROP TRIGGER daily_available_insert;
CREATE TRIGGER daily_available_insert AFTER INSERT ON prepared_queue BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.active=1 AND new.kind='opening'),
    authoring=authoring+(new.active=1 AND new.kind='opening'),
    tactics=tactics+(new.active=1 AND new.kind='tactic' AND new.tactic_source IS NULL),
    personal_tactics=personal_tactics+(new.active=1 AND new.tactic_source IS NOT NULL AND new.due_at IS NULL);
  UPDATE prepared_queue SET availability_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=new.card_id;
END;

DROP TRIGGER daily_available_change;
CREATE TRIGGER daily_available_change AFTER UPDATE OF active ON prepared_queue
WHEN new.active<>old.active BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.kind='opening'),
    authoring=authoring+(new.kind='opening'),
    tactics=tactics+(new.kind='tactic' AND new.tactic_source IS NULL),
    personal_tactics=personal_tactics+(new.tactic_source IS NOT NULL AND new.due_at IS NULL);
  UPDATE prepared_queue SET availability_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=new.card_id;
  DELETE FROM daily_due WHERE card_id=new.card_id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;

-- A promotion fences drafts captured from the old candidate pool. Rebase
-- an already fresh ordinary lane only when its exact published membership
-- is unchanged. The combined order still needs the newly eligible puzzle.
CREATE TRIGGER daily_personal_tactic_source AFTER UPDATE OF tactic_source ON prepared_queue
WHEN old.tactic_source IS NULL AND new.tactic_source IS NOT NULL AND new.due_at IS NULL
BEGIN
  UPDATE daily_day SET tactics_version=tactics_version+1
    WHERE day=(SELECT current_day FROM daily_clock)
      AND tactics_version=(SELECT tactics FROM daily_clock)
      AND new.active=1 AND old.availability_version<=high_water AND old.schedule_version<=high_water
      AND NOT EXISTS(SELECT 1 FROM daily_new
        WHERE day=daily_day.day AND generation=daily_day.tactic_new_head
          AND card_id=new.card_id AND committed=0);
  DELETE FROM daily_new WHERE card_id=new.card_id AND committed=0
    AND day=(SELECT current_day FROM daily_clock)
    AND generation=(SELECT d.tactic_new_head FROM daily_day d
      WHERE d.day=(SELECT current_day FROM daily_clock));
  UPDATE daily_clock SET tactics=tactics+1 WHERE singleton=1 AND new.active=1
    AND EXISTS(SELECT 1 FROM daily_day d WHERE d.day=daily_clock.current_day
      AND old.availability_version<=d.high_water AND old.schedule_version<=d.high_water);
  UPDATE study_order_state SET revision=revision+1
    WHERE singleton=1 AND (basis=revision OR captured_revision=revision) AND new.active=1;
END;

DROP TRIGGER daily_definition_change;
CREATE TRIGGER daily_definition_change AFTER UPDATE OF answers ON cards
WHEN new.answers<>old.answers BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.kind='opening'),
    authoring=authoring+(new.kind='opening'),
    tactics=tactics+CASE WHEN new.kind='tactic' THEN EXISTS(
      SELECT 1 FROM prepared_queue WHERE card_id=new.id AND tactic_source IS NULL) ELSE 0 END,
    personal_tactics=personal_tactics+CASE WHEN new.kind='tactic' THEN EXISTS(
      SELECT 1 FROM prepared_queue WHERE card_id=new.id AND tactic_source IS NOT NULL
        AND due_at IS NULL AND active=1) ELSE 0 END;
  UPDATE prepared_queue SET availability_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=new.id;
  DELETE FROM daily_due WHERE card_id=new.id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;

DROP TRIGGER prepare_due_delete;
CREATE TRIGGER prepare_due_delete AFTER DELETE ON learning BEGIN
  UPDATE daily_clock SET sequence=sequence+1,
    openings=openings+EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=old.card_id AND kind='opening'),
    tactics=tactics+EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=old.card_id
      AND kind='tactic' AND tactic_source IS NULL);
  UPDATE prepared_queue SET due_at=NULL,schedule_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=old.card_id;
  DELETE FROM daily_due WHERE card_id=old.card_id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;

-- A first assessment outside an issued Queue lease and a reset can change
-- unscheduled membership. Fence the combined order against either transition.
CREATE TRIGGER study_order_unscheduled_tactic AFTER UPDATE OF due_at ON prepared_queue
WHEN new.kind='tactic' AND new.active=1 AND old.reserved=0
  AND (old.due_at IS NULL)<>(new.due_at IS NULL)
BEGIN
  UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;

DROP TRIGGER daily_new_tactic_grade;
CREATE TRIGGER daily_new_tactic_grade AFTER INSERT ON learning
WHEN EXISTS(SELECT 1 FROM prepared_queue
            WHERE card_id=new.card_id AND kind='tactic' AND tactic_source IS NULL)
BEGIN
  UPDATE daily_day SET tactic_first_grades=tactic_first_grades+1
  WHERE day=(SELECT current_day FROM daily_clock);
END;

-- Discard the old lane basis while preserving already charged and issued work.
UPDATE daily_clock SET tactics=tactics+1 WHERE singleton=1 AND EXISTS(
    SELECT 1 FROM prepared_queue WHERE tactic_source IS NOT NULL AND due_at IS NULL);
DELETE FROM daily_new WHERE committed=0 AND card_id IN (
    SELECT card_id FROM prepared_queue WHERE tactic_source IS NOT NULL AND due_at IS NULL);
