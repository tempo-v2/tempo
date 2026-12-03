-- Queue's eligibility hold. NULL is a user removal from Study.
CREATE TABLE study_card_holds (
  card TEXT PRIMARY KEY REFERENCES cards(id),
  until_day TEXT
) STRICT, WITHOUT ROWID;
CREATE INDEX study_card_hold_expiry ON study_card_holds(until_day) WHERE until_day IS NOT NULL;

CREATE TABLE study_card_marks (
  card TEXT NOT NULL REFERENCES cards(id),
  version TEXT NOT NULL,
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  UNIQUE(card,version)
) STRICT;

CREATE TABLE study_card_annotations (
  card TEXT NOT NULL REFERENCES cards(id),
  version TEXT NOT NULL,
  revision INTEGER NOT NULL,
  notes TEXT NOT NULL,
  PRIMARY KEY(card,version)
) STRICT, WITHOUT ROWID;

CREATE TABLE study_card_action_receipts (
  request TEXT PRIMARY KEY,
  command TEXT NOT NULL,
  receipt TEXT NOT NULL
) STRICT, WITHOUT ROWID;

-- Catalog publishes the shortcut capability alongside the Study card. The
-- browser does not need a successful annotations read to open the editor.
ALTER TABLE cards ADD COLUMN personal_editable INTEGER NOT NULL DEFAULT 0 CHECK(personal_editable IN (0,1));
UPDATE cards SET personal_editable=1
WHERE kind='tactic' AND source_game_id IS NULL AND source_ply IS NULL
  AND EXISTS(SELECT 1 FROM tactics WHERE id=cards.id AND game_id IS NULL AND game_ply IS NULL);
