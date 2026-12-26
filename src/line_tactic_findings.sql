CREATE TABLE line_tactic_findings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    game_id TEXT NOT NULL REFERENCES games(id),
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    detector TEXT NOT NULL CHECK(length(detector) BETWEEN 1 AND 48),
    detector_version INTEGER NOT NULL CHECK(detector_version>=1),
    position_id TEXT NOT NULL,
    played_move TEXT NOT NULL,
    fen TEXT NOT NULL,
    roots TEXT NOT NULL CHECK(octet_length(roots)<=32768),
    outcome TEXT CHECK(outcome IN ('kept','published','equivalent','best_outside_candidates','played_best')),
    evidence TEXT,
    verified_move TEXT,
    learner_mate INTEGER NOT NULL DEFAULT 0 CHECK(learner_mate IN (0,1)),
    retry_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    UNIQUE(game_id,ply,detector,detector_version)
) STRICT;

CREATE INDEX line_tactic_findings_ready
    ON line_tactic_findings(retry_at,game_id,ply,id) WHERE outcome IS NULL;
CREATE INDEX line_tactic_findings_mate
    ON line_tactic_findings(game_id,ply,position_id,played_move,fen) WHERE learner_mate=1;

-- Catalog identifies a lower-priority generated line by its exact published version.
CREATE TABLE game_line_tactic_publication (
    card TEXT PRIMARY KEY REFERENCES tactics(id),
    version TEXT NOT NULL,
    preference INTEGER NOT NULL CHECK(preference>=0)
) STRICT;
