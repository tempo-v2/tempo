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
-- Immutable issued identity, intentionally not a foreign key to a mutable obligation.
CREATE TABLE capture_recall_issued (
    attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
    generation INTEGER NOT NULL,
    card TEXT NOT NULL,
    version TEXT NOT NULL
) STRICT;
CREATE TABLE capture_recall_game_play (
    play INTEGER PRIMARY KEY REFERENCES lichess_plays(id),
    generation INTEGER,
    card TEXT,
    version TEXT,
    CHECK((generation IS NULL AND card IS NULL AND version IS NULL)
       OR (generation IS NOT NULL AND card IS NOT NULL AND version IS NOT NULL))
) STRICT;
