CREATE TABLE game_tactic_feedback (
    card TEXT NOT NULL,
    fen TEXT NOT NULL,
    best TEXT NOT NULL,
    version TEXT NOT NULL,
    played TEXT NOT NULL,
    depth INTEGER NOT NULL CHECK (depth = 10),
    scores TEXT NOT NULL CHECK (octet_length(scores) <= 32768),
    targets TEXT NOT NULL CHECK (octet_length(targets) <= 16),
    PRIMARY KEY (card, fen, best, version)
) STRICT, WITHOUT ROWID;

CREATE TABLE game_tactic_feedback_pending (
    card TEXT PRIMARY KEY
) STRICT, WITHOUT ROWID;
