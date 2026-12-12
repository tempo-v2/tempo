CREATE INDEX IF NOT EXISTS retained_missed_mate
ON game_mate_findings(game_id,ply) WHERE outcome IN ('published','duplicate');

CREATE INDEX IF NOT EXISTS latest_explicit_archive_scan
ON jobs(id) WHERE provider='archive' AND operation='scan' AND parent_id IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS mate_review_recovery_job
ON jobs(operation) WHERE operation='mate_review_recovery';

INSERT INTO jobs(provider, username, operation, status, payload)
SELECT 'archive', '', 'mate_review_recovery', 'queued', json_array(game_id,ply)
FROM game_mate_findings
WHERE outcome IN ('published','duplicate')
  AND NOT EXISTS (SELECT 1 FROM jobs WHERE operation='mate_review_recovery')
ORDER BY game_id DESC, ply DESC LIMIT 1;
