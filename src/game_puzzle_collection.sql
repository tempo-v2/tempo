CREATE TABLE game_puzzle_collection (
    game TEXT NOT NULL,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    puzzle TEXT NOT NULL UNIQUE,
    version TEXT NOT NULL,
    played_day TEXT NOT NULL,
    found INTEGER NOT NULL CHECK(found IN (0,1)),
    motif TEXT NOT NULL,
    mate INTEGER NOT NULL CHECK(mate IN (0,1)),
    PRIMARY KEY(game,ply),
    FOREIGN KEY(puzzle,version) REFERENCES lichess_versions(puzzle,version)
) STRICT, WITHOUT ROWID;
CREATE INDEX game_puzzle_collection_day ON game_puzzle_collection(played_day,game,ply);
CREATE INDEX game_puzzle_collection_found ON game_puzzle_collection(found,played_day,game,ply);

CREATE TABLE game_puzzle_archive (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    through_ordinal INTEGER NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0 CHECK(paused IN (0,1)),
    revision INTEGER NOT NULL DEFAULT 0,
    mate_job INTEGER REFERENCES jobs(id),
    material_job INTEGER REFERENCES jobs(id)
) STRICT;
INSERT INTO game_puzzle_archive(singleton,through_ordinal)
    SELECT 1,coalesce(max(ordinal),0) FROM games;

CREATE INDEX simple_collection_archive_pending ON simple_game_tactic_work(id)
    WHERE revision=2 AND archive=1 AND outcome IS NULL;

CREATE INDEX simple_tactic_study_unpaused_archive
    ON simple_game_tactic_work(retry_at,id)
    WHERE outcome IS NULL AND review_saved=1 AND archive=1 AND revision<>2;

CREATE TABLE game_puzzle_reuse_pending (
    work INTEGER PRIMARY KEY REFERENCES simple_game_tactic_work(id)
) STRICT;


CREATE TABLE game_puzzle_launches (
    request TEXT PRIMARY KEY REFERENCES lichess_starts(request)
) STRICT, WITHOUT ROWID;
