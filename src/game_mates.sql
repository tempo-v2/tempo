-- A single Catalog owner for each distinct short-mate puzzle start.
CREATE TABLE game_mate_cards (
    position_id TEXT PRIMARY KEY,
    card TEXT NOT NULL UNIQUE REFERENCES tactics(id),
    distance INTEGER NOT NULL CHECK(distance BETWEEN 1 AND 2)
) STRICT, WITHOUT ROWID;

-- A finding is retained even when played, part of an earlier lesson, or shared
-- with another game. Game occurrence identity does not key Study behavior.
CREATE TABLE game_mate_findings (
    game_id TEXT NOT NULL REFERENCES games(id),
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    position_id TEXT NOT NULL,
    distance INTEGER NOT NULL CHECK(distance BETWEEN 1 AND 2),
    outcome TEXT NOT NULL CHECK(outcome IN ('played','covered','published','duplicate')),
    card TEXT REFERENCES tactics(id),
    PRIMARY KEY(game_id,ply)
) STRICT, WITHOUT ROWID;

CREATE TABLE game_mate_audit (
    card TEXT PRIMARY KEY REFERENCES tactics(id),
    outcome TEXT CHECK(outcome IN ('awaiting_capture','kept','replaced','withdrawn'))
) STRICT, WITHOUT ROWID;
CREATE INDEX game_mate_audit_pending ON game_mate_audit(card) WHERE outcome IS NULL;

-- Mutable current card pointers may be revised while their prior content
-- remains addressable, even if the previous material lesson was never issued.
CREATE TABLE archived_game_tactic_content (
    card TEXT NOT NULL REFERENCES tactics(id),
    version TEXT NOT NULL,
    name TEXT NOT NULL,
    route TEXT NOT NULL,
    title TEXT NOT NULL,
    answers TEXT NOT NULL,
    title_after_answer INTEGER NOT NULL,
    PRIMARY KEY(card,version)
) STRICT, WITHOUT ROWID;

DROP INDEX jobs_visible_latest;
CREATE INDEX jobs_visible_latest ON jobs(id)
    WHERE operation NOT IN ('compare_all','capture_all','fork_all','compare_game') AND operation!='mate_all';
DROP INDEX jobs_visible_failed;
CREATE INDEX jobs_visible_failed ON jobs(id)
    WHERE status='failed' AND operation NOT IN ('compare_all','capture_all','fork_all','compare_game') AND operation!='mate_all';
DROP INDEX jobs_active_user;
CREATE INDEX jobs_active_user ON jobs(status,provider,operation,username,id)
    WHERE parent_id IS NULL AND operation NOT IN ('publish','compare_game')
      AND operation NOT IN ('mate_audit','mate_backfill') AND status IN ('queued','running');
