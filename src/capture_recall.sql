-- Learning-owned obligations. Queue receives only addressed values.
CREATE TABLE capture_recall (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    card TEXT NOT NULL UNIQUE REFERENCES cards(id),
    version TEXT NOT NULL,
    phase TEXT NOT NULL CHECK(phase IN ('introduction','confirmation')),
    after_completion INTEGER NOT NULL CHECK(after_completion>=0),
    required INTEGER NOT NULL CHECK(required BETWEEN 3 AND 15)
) STRICT;
CREATE INDEX capture_recall_spacing ON capture_recall(phase,required,after_completion,generation);
CREATE INDEX capture_recall_card_spacing ON capture_recall(phase,required,card,after_completion,generation);
CREATE TABLE capture_recall_epoch (
    card TEXT PRIMARY KEY REFERENCES cards(id),
    generation INTEGER NOT NULL UNIQUE
) STRICT, WITHOUT ROWID;
CREATE TRIGGER capture_recall_remember_epoch AFTER INSERT ON capture_recall BEGIN
    INSERT INTO capture_recall_epoch(card,generation) VALUES(new.card,new.generation)
    ON CONFLICT(card) DO UPDATE SET generation=excluded.generation;
END;
-- Confirmation is authoritative Learning evidence, not disposable Queue state.
CREATE TABLE capture_recall_confirmed (
    card TEXT PRIMARY KEY REFERENCES cards(id),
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
