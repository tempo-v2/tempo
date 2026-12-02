-- Queue invalidates the published head for an affected uncommitted slot.
-- Resolve the active lane from the prepared card before seeking its slot.
DROP TRIGGER study_order_new_grade;

CREATE TRIGGER study_order_new_grade AFTER UPDATE OF due_at,schedule_version ON prepared_queue
WHEN (new.due_at IS NULL OR old.due_at IS NULL) AND new.schedule_version<>old.schedule_version
  AND EXISTS(
    SELECT 1 FROM daily_day d
    CROSS JOIN daily_new n ON n.day=d.day
      AND n.generation=CASE new.kind WHEN 'opening' THEN d.opening_new_head ELSE d.tactic_new_head END
      AND n.card_id=new.card_id
    WHERE d.day=(SELECT current_day FROM daily_clock) AND n.kind=new.kind AND n.committed=0)
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;
