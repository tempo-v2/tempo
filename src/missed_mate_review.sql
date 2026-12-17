CREATE INDEX IF NOT EXISTS retained_missed_mate
ON game_mate_findings(game_id,ply) WHERE outcome IN ('published','duplicate');

CREATE INDEX IF NOT EXISTS latest_explicit_archive_scan
ON jobs(id) WHERE provider='archive' AND operation='scan' AND parent_id IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS mate_review_recovery_job
ON jobs(operation) WHERE operation='mate_review_recovery';

CREATE TABLE IF NOT EXISTS mate_review_recovery_pending (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    game_id TEXT NOT NULL,
    ply INTEGER NOT NULL
) STRICT;
