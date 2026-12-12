ALTER TABLE jobs ADD COLUMN parent_id INTEGER REFERENCES jobs(id);
CREATE UNIQUE INDEX job_child_operation ON jobs(parent_id, operation);
CREATE INDEX job_pending_games ON job_games(job_id, scanned, game_id);
ALTER TABLE missed_captures ADD COLUMN fen TEXT;
CREATE INDEX tactic_game_source ON tactics(game_id, game_ply);

-- A pre-split import may have accepted games it had yet to scan. Copy only
-- those addresses into the schema-2 scan child, keeping the original job and
-- links intact for the later detector split.
INSERT INTO jobs(provider,username,operation,status,parent_id)
SELECT 'archive','','scan_new','queued',parent.id
FROM jobs parent
WHERE parent.provider<>'archive' AND EXISTS(
    SELECT 1 FROM job_games pending WHERE pending.job_id=parent.id AND pending.scanned=0
)
ORDER BY parent.id;

INSERT INTO job_games(job_id,game_id,scanned)
SELECT child.id,pending.game_id,0
FROM jobs child
JOIN job_games pending ON pending.job_id=child.parent_id AND pending.scanned=0
WHERE child.provider='archive' AND child.operation='scan_new';

PRAGMA user_version = 2;
