-- Existing feedback remains addressable at its original depth and version.
ALTER TABLE game_tactic_feedback RENAME TO game_tactic_feedback_previous;
CREATE TABLE game_tactic_feedback (
    card TEXT NOT NULL,
    fen TEXT NOT NULL,
    best TEXT NOT NULL,
    version TEXT NOT NULL,
    played TEXT NOT NULL,
    depth INTEGER NOT NULL CHECK(depth IN (10,14)),
    scores TEXT NOT NULL CHECK(octet_length(scores)<=32768),
    targets TEXT NOT NULL CHECK(octet_length(targets)<=16),
    arrows TEXT CHECK(octet_length(arrows)<=25),
    PRIMARY KEY(card,fen,best,version)
) STRICT, WITHOUT ROWID;
INSERT INTO game_tactic_feedback SELECT * FROM game_tactic_feedback_previous;
DROP TABLE game_tactic_feedback_previous;

CREATE TABLE simple_game_tactic_work (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    revision INTEGER NOT NULL CHECK(revision > 0),
    archive INTEGER NOT NULL CHECK(archive IN (0,1)),
    position_id TEXT NOT NULL,
    played TEXT NOT NULL,
    fen TEXT NOT NULL,
    candidates TEXT NOT NULL CHECK(length(candidates) < 65536),
    legal TEXT NOT NULL CHECK(length(legal) <= 2048),
    scores TEXT NOT NULL DEFAULT '[]' CHECK(length(scores) < 32768),
    followups TEXT CHECK(length(followups)<65536),
    engine TEXT CHECK(length(engine) BETWEEN 1 AND 128),
    cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor BETWEEN 0 AND 258),
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
    retry_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    review_saved INTEGER NOT NULL DEFAULT 0 CHECK(review_saved IN (0,1)),
    outcome TEXT,
    UNIQUE(game_id, ply, revision)
);
CREATE INDEX simple_tactic_review_ready
ON simple_game_tactic_work(archive,retry_at,id) WHERE outcome IS NULL AND review_saved=0 AND cursor=0;
CREATE INDEX simple_tactic_review_continuation
ON simple_game_tactic_work(archive,retry_at,id) WHERE outcome IS NULL AND review_saved=0 AND cursor>0;
CREATE INDEX simple_tactic_study_ready
ON simple_game_tactic_work(archive,retry_at,id) WHERE outcome IS NULL AND review_saved=1;

CREATE TABLE simple_tactic_phase (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    reviewed_first INTEGER NOT NULL CHECK(reviewed_first IN (0,1))
) STRICT;
INSERT INTO simple_tactic_phase VALUES (1, 0);

CREATE TABLE simple_tactic_scheduling (
    review_saved INTEGER PRIMARY KEY CHECK(review_saved IN (0,1)),
    fresh_turns INTEGER NOT NULL CHECK(fresh_turns BETWEEN 0 AND 8),
    deferred_archive INTEGER CHECK(deferred_archive IN (0,1))
) STRICT;
INSERT INTO simple_tactic_scheduling VALUES (0, 0, NULL), (1, 0, NULL);

CREATE TABLE simple_tactic_previous_generation (
    work INTEGER NOT NULL REFERENCES simple_game_tactic_work(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    cursor INTEGER NOT NULL,
    PRIMARY KEY(work,generation)
) STRICT, WITHOUT ROWID;

CREATE TABLE missed_game_tactics (
    game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    revision INTEGER NOT NULL CHECK(revision > 0),
    mate INTEGER NOT NULL CHECK(mate IN (0,1)),
    played TEXT NOT NULL,
    movement TEXT NOT NULL,
    motif TEXT NOT NULL,
    continuation TEXT NOT NULL CHECK(length(continuation) <= 256),
    played_cp INTEGER,
    chosen_cp INTEGER,
    best_cp INTEGER,
    PRIMARY KEY(game_id, ply)
) WITHOUT ROWID;
