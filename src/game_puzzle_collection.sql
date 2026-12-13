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
    last_recent_retry INTEGER NOT NULL DEFAULT 0 CHECK(last_recent_retry IN (0,1)),
    mate_job INTEGER REFERENCES jobs(id),
    material_job INTEGER REFERENCES jobs(id),
    live_mate_job INTEGER REFERENCES jobs(id),
    live_material_job INTEGER REFERENCES jobs(id)
) STRICT;
INSERT INTO game_puzzle_archive(singleton,through_ordinal)
    SELECT 1,coalesce(max(ordinal),0) FROM games;

-- The reserved storage slot keeps predecessor occurrence keys intact.
-- The collection column is the authority for purpose and the actual detector revision.
ALTER TABLE simple_game_tactic_work ADD COLUMN collection_detector_revision INTEGER
    CHECK((revision=9223372036854775807 AND collection_detector_revision IS NOT NULL
           AND collection_detector_revision BETWEEN 1 AND 9223372036854775806)
          OR (revision<>9223372036854775807 AND collection_detector_revision IS NULL));

CREATE INDEX simple_collection_archive_pending ON simple_game_tactic_work(id)
    WHERE collection_detector_revision IS NOT NULL AND archive=1 AND outcome IS NULL;

CREATE INDEX simple_tactic_study_unpaused_archive
    ON simple_game_tactic_work(retry_at,id)
    WHERE outcome IS NULL AND review_saved=1 AND archive=1 AND collection_detector_revision IS NULL;

CREATE TABLE game_puzzle_reuse_pending (
    work INTEGER PRIMARY KEY REFERENCES simple_game_tactic_work(id),
    archive INTEGER NOT NULL CHECK(archive IN (0,1)),
    retry_at INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX game_puzzle_reuse_ready ON game_puzzle_reuse_pending(archive,retry_at,work);


CREATE TABLE game_puzzle_launches (
    request TEXT PRIMARY KEY REFERENCES lichess_starts(request)
) STRICT, WITHOUT ROWID;

CREATE INDEX tactic_personal_listed ON tactics(id) WHERE retired=0 AND game_id IS NULL;

DROP INDEX jobs_active_user;
CREATE INDEX jobs_active_user ON jobs(status,provider,operation,username,id)
    WHERE parent_id IS NULL AND operation NOT IN ('publish','compare_game')
      AND operation NOT IN ('mate_audit','mate_backfill') AND operation<>'mate_review_recovery'
      AND operation NOT IN ('collection_mate_all','collection_material_all','collection_mate_live','collection_material_live')
      AND status IN ('queued','running');
