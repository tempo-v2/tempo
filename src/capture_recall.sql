-- Learning-owned address registry is populated only from a validated Catalog target.
CREATE TABLE capture_recall_address (card TEXT PRIMARY KEY, version TEXT NOT NULL) STRICT, WITHOUT ROWID;
-- Learning-owned obligations. Queue receives only addressed values.
CREATE TABLE capture_recall (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    card TEXT NOT NULL UNIQUE REFERENCES capture_recall_address(card),
    version TEXT NOT NULL,
    phase TEXT NOT NULL CHECK(phase IN ('introduction','confirmation')),
    after_completion INTEGER NOT NULL CHECK(after_completion>=0),
    required INTEGER NOT NULL CHECK(required BETWEEN 3 AND 15)
) STRICT;
CREATE INDEX capture_recall_spacing ON capture_recall(phase,required,after_completion,generation);
CREATE INDEX capture_recall_card_spacing ON capture_recall(phase,required,card,after_completion,generation);
CREATE TABLE capture_recall_epoch (
    card TEXT PRIMARY KEY REFERENCES capture_recall_address(card),
    generation INTEGER NOT NULL UNIQUE
) STRICT, WITHOUT ROWID;
CREATE TRIGGER capture_recall_remember_epoch AFTER INSERT ON capture_recall BEGIN
    INSERT INTO capture_recall_epoch(card,generation) VALUES(new.card,new.generation)
    ON CONFLICT(card) DO UPDATE SET generation=excluded.generation;
END;
-- Confirmation is authoritative Learning evidence, not disposable Queue state.
CREATE TABLE capture_recall_confirmed (
    card TEXT PRIMARY KEY REFERENCES capture_recall_address(card),
    version TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK(generation>0)
) STRICT, WITHOUT ROWID;
-- The application binds only its current issued attempt in the same writer
-- transaction. No FK to Study attempts: SQLite prepares child reads when
-- unrelated attempts are inserted, coupling ordinary Study to this table.
-- Generations are likewise not FKs to mutable obligations.
CREATE TABLE capture_recall_issued (
    attempt INTEGER PRIMARY KEY,
    generation INTEGER NOT NULL,
    card TEXT NOT NULL,
    version TEXT NOT NULL
) STRICT;
-- An ordinary review issued after a particular successful recall. Absence is
-- deliberately distinct from that affirmative issued identity.
CREATE TABLE capture_recall_confirmed_issued (
    attempt INTEGER PRIMARY KEY,
    card TEXT NOT NULL,
    version TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK(generation>0)
) STRICT;
-- Required intake scheduling is independent of the disposable scan cursor.
CREATE TABLE capture_recall_intake_scheduler (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    next_lane INTEGER NOT NULL CHECK(next_lane BETWEEN 0 AND 2)
) STRICT;
INSERT INTO capture_recall_intake_scheduler VALUES(1,0);
-- Required Learning intake intents are accepted atomically with predecessor
-- answer receipts. The optional worker may drain them after the scan ends.
-- No FK: unrelated Study and Catalog writes must not inspect Learning tables.
CREATE TABLE capture_recall_required_intake (
    attempt INTEGER PRIMARY KEY CHECK(attempt>0),
    card TEXT NOT NULL,
    version TEXT,
    basis INTEGER,
    required INTEGER,
    generation INTEGER,
    dormant INTEGER NOT NULL DEFAULT 0 CHECK(dormant IN (0,1,2)),
    CHECK((version IS NULL AND basis IS NULL AND required IS NULL AND generation IS NULL) OR
          (version IS NOT NULL AND length(version)>0 AND basis IS NOT NULL AND basis>=0 AND required IS NOT NULL AND required BETWEEN 3 AND 15 AND generation IS NOT NULL AND generation>=0))
) STRICT;
CREATE INDEX capture_recall_required_intake_card ON capture_recall_required_intake(card);
CREATE INDEX capture_recall_required_intake_ready ON capture_recall_required_intake(dormant,attempt);
-- A publication can coalesce repeated addressed enrollment requests. The
-- worker resolves the current version, so a replay cannot erase newer work.
CREATE TABLE capture_recall_publication_intake (
    card TEXT PRIMARY KEY,
    dormant INTEGER NOT NULL DEFAULT 0 CHECK(dormant IN (0,1))
) STRICT, WITHOUT ROWID;
CREATE INDEX capture_recall_publication_ready ON capture_recall_publication_intake(dormant,card);
