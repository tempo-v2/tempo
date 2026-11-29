CREATE TABLE opening_review_plan (
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  anchor TEXT NOT NULL REFERENCES cards(id),
  segment TEXT NOT NULL CHECK(json_valid(segment)),
  PRIMARY KEY(day,generation,anchor)
) STRICT;

CREATE TABLE opening_review_head (
  day TEXT PRIMARY KEY,
  generation INTEGER NOT NULL,
  authoring INTEGER NOT NULL,
  algorithm INTEGER NOT NULL
) STRICT;

CREATE TABLE opening_line_run (
  id INTEGER PRIMARY KEY,
  day TEXT NOT NULL,
  segment TEXT NOT NULL CHECK(json_valid(segment)),
  practice INTEGER NOT NULL CHECK(practice IN (0,1)),
  cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor BETWEEN 0 AND 12),
  revision INTEGER NOT NULL DEFAULT 0,
  phase TEXT NOT NULL DEFAULT 'prompt'
    CHECK(phase IN ('prompt','accepted','correction','complete','changed','closed')),
  feedback TEXT CHECK(feedback IS NULL OR json_valid(feedback)),
  assessment INTEGER REFERENCES attempts(id),
  role TEXT CHECK(role IN ('scheduled','recall','rehearsal'))
) STRICT;

CREATE TABLE opening_line_current (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  run INTEGER NOT NULL UNIQUE REFERENCES opening_line_run(id)
) STRICT;

CREATE TABLE opening_review_claim (
  card TEXT PRIMARY KEY REFERENCES cards(id),
  run INTEGER NOT NULL REFERENCES opening_line_run(id),
  day TEXT NOT NULL,
  schedule INTEGER NOT NULL,
  availability INTEGER NOT NULL
) STRICT;
CREATE INDEX opening_review_claim_run ON opening_review_claim(run);

CREATE TABLE opening_review_singleton (
  day TEXT NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  schedule INTEGER NOT NULL,
  PRIMARY KEY(day,card,schedule)
) STRICT;

CREATE TABLE opening_recall_seen (
  day TEXT NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  PRIMARY KEY(day,card)
) STRICT;

CREATE TABLE opening_line_receipt (
  run INTEGER NOT NULL REFERENCES opening_line_run(id),
  revision INTEGER NOT NULL,
  action TEXT NOT NULL,
  reply TEXT NOT NULL CHECK(length(CAST(reply AS BLOB)) <= 32768),
  PRIMARY KEY(run,revision)
) STRICT;

-- New attempts store safe display prefixes independently of historical
-- context. A NULL prefix is an issued direct-position board.
CREATE TABLE study_opening_setup (
  attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
  route TEXT CHECK(route IS NULL OR json_valid(route))
) STRICT;

CREATE TABLE opening_review_setup (
  day TEXT NOT NULL,
  generation INTEGER NOT NULL,
  card TEXT NOT NULL REFERENCES cards(id),
  availability INTEGER NOT NULL,
  prefix TEXT NOT NULL CHECK(json_valid(prefix)),
  PRIMARY KEY(day,generation,card)
) STRICT;

-- Deck's existing API does not distinguish original due filler from retries.
-- Keep the existing deck/repeat reservation projection and this separate purpose.
CREATE TABLE opening_due_deck (
  card TEXT PRIMARY KEY REFERENCES cards(id),
  purpose TEXT NOT NULL CHECK(purpose IN ('original','predecessor'))
) STRICT;
INSERT INTO opening_due_deck
SELECT d.card_id,'predecessor' FROM deck d JOIN cards c ON c.id=d.card_id
WHERE c.kind='opening';
CREATE TRIGGER opening_due_deck_release AFTER DELETE ON deck
WHEN EXISTS(SELECT 1 FROM opening_due_deck WHERE card=old.card_id) BEGIN
  DELETE FROM opening_due_deck WHERE card=old.card_id;
END;

CREATE TABLE opening_line_assessment (
  attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
  run INTEGER NOT NULL REFERENCES opening_line_run(id),
  revision INTEGER NOT NULL,
  fen TEXT NOT NULL,
  UNIQUE(run,revision)
) STRICT;
