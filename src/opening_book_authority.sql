-- The existing authoring clock is monotone, but only a change to published
-- Catalog routes or replies can advance it. Seeding or repairing a Queue
-- projection must not invalidate a verified Book read or a pending preview.
DROP TRIGGER daily_available_insert;
CREATE TRIGGER daily_available_insert AFTER INSERT ON prepared_queue BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.active=1 AND new.kind='opening'),
    tactics=tactics+(new.active=1 AND new.kind='tactic' AND new.tactic_source IS NULL),
    personal_tactics=personal_tactics+(new.active=1 AND new.tactic_source IS NOT NULL AND new.due_at IS NULL);
  UPDATE prepared_queue SET availability_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=new.card_id;
END;

DROP TRIGGER daily_available_change;
CREATE TRIGGER daily_available_change AFTER UPDATE OF active ON prepared_queue
WHEN new.active<>old.active BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.kind='opening'),
    tactics=tactics+(new.kind='tactic' AND new.tactic_source IS NULL),
    personal_tactics=personal_tactics+(new.tactic_source IS NOT NULL AND new.due_at IS NULL);
  UPDATE prepared_queue SET availability_version=(SELECT sequence FROM daily_clock)
    WHERE card_id=new.card_id;
  DELETE FROM daily_due WHERE card_id=new.card_id AND day=(SELECT current_day FROM daily_clock)
    AND generation IN ((SELECT due_generation FROM daily_clock),
      (SELECT due_head FROM daily_day WHERE day=(SELECT current_day FROM daily_clock)));
END;

DROP TRIGGER daily_definition_change;
CREATE TRIGGER daily_definition_change AFTER UPDATE OF answers ON cards
WHEN new.answers<>old.answers BEGIN
  UPDATE daily_clock SET sequence=sequence+1, openings=openings+(new.kind='opening'),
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

-- A Catalog head switch already advances opening_line_revision. These triggers
-- cover in-place edits to the currently published replies. Draft generations,
-- archived payloads and context/title changes are irrelevant to a Book read.
CREATE TRIGGER book_reply_insert AFTER INSERT ON opening_catalog_reply
WHEN new.quarantined=0 AND EXISTS(
    SELECT 1 FROM opening_catalog_head h CROSS JOIN cards c
    WHERE (h.repertoire,h.color,h.generation)=(new.repertoire,new.color,new.generation)
      AND c.id=new.card AND c.retired=0
) BEGIN
  UPDATE daily_clock SET authoring=authoring+1;
END;

CREATE TRIGGER book_reply_delete AFTER DELETE ON opening_catalog_reply
WHEN old.quarantined=0 AND EXISTS(
    SELECT 1 FROM opening_catalog_head h CROSS JOIN cards c
    WHERE (h.repertoire,h.color,h.generation)=(old.repertoire,old.color,old.generation)
      AND c.id=old.card AND c.retired=0
) BEGIN
  UPDATE daily_clock SET authoring=authoring+1;
END;

CREATE TRIGGER book_reply_quarantine AFTER UPDATE OF quarantined ON opening_catalog_reply
WHEN new.quarantined<>old.quarantined AND EXISTS(
    SELECT 1 FROM opening_catalog_head h CROSS JOIN cards c
    WHERE (h.repertoire,h.color,h.generation)=(new.repertoire,new.color,new.generation)
      AND c.id=new.card AND c.retired=0
) BEGIN
  UPDATE daily_clock SET authoring=authoring+1;
END;

CREATE TRIGGER book_reply_definition AFTER UPDATE OF answers,answer_version,retired ON cards
WHEN new.kind='opening' AND (new.retired<>old.retired OR (new.retired=0 AND
    (new.answers IS NOT old.answers OR new.answer_version IS NOT old.answer_version))) AND EXISTS(
    SELECT 1 FROM opening_catalog_head h CROSS JOIN opening_catalog_reply m
    ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
    WHERE (h.repertoire,h.color)=(coalesce(new.repertoire_id,''),new.color)
      AND m.card=new.id AND m.quarantined=0
) BEGIN
  UPDATE daily_clock SET authoring=authoring+1;
END;
