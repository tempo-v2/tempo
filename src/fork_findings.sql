-- Preserve missing-FEN predecessor findings byte for byte. Games owns this
-- archived completion of their original, addressed position.
CREATE TABLE archived_capture_positions (
 game_id TEXT NOT NULL, ply INTEGER NOT NULL, detector_version INTEGER NOT NULL,
 fen TEXT NOT NULL,
 PRIMARY KEY(game_id,ply,detector_version),
 FOREIGN KEY(game_id,ply,detector_version)
   REFERENCES missed_captures(game_id,ply,detector_version)
) STRICT, WITHOUT ROWID;

CREATE TABLE fork_findings (
 game_id TEXT NOT NULL REFERENCES games(id), ply INTEGER NOT NULL,
 detector_version INTEGER NOT NULL CHECK(detector_version=1),
 position_id TEXT NOT NULL, played_move TEXT NOT NULL, fen TEXT NOT NULL, roots TEXT NOT NULL,
 outcome TEXT CHECK(outcome IN ('kept','published','equivalent','best_outside_candidates','played_best')),
 evidence TEXT, retry_at INTEGER NOT NULL DEFAULT 0, failures INTEGER NOT NULL DEFAULT 0,
 last_error TEXT,
 PRIMARY KEY(game_id,ply)
) STRICT;
CREATE INDEX fork_findings_ready ON fork_findings(retry_at,game_id,ply) WHERE outcome IS NULL;

-- Only capture-owned cards may be revised by capture requalification.
ALTER TABLE tactics ADD COLUMN game_discovery INTEGER NOT NULL DEFAULT 0 CHECK(game_discovery IN (0,1));

ALTER TABLE capture_qualification ADD COLUMN removed_card INTEGER NOT NULL DEFAULT 0 CHECK(removed_card IN (0,1));
DROP TRIGGER capture_status_transition;
CREATE TRIGGER capture_status_transition AFTER UPDATE OF outcome,last_error ON capture_qualification
WHEN old.outcome IS NULL BEGIN
 UPDATE capture_status SET
   kept=kept+(new.outcome IS 'kept'),
   narrowed=narrowed+(new.outcome IS 'narrowed'),
   published=published+(new.outcome IS 'published'),
   removed=removed+CASE WHEN new.outcome IN ('equivalent','best_outside_candidates','played_best')
     THEN new.removed_card ELSE 0 END,
   rejected_unpublished=rejected_unpublished+CASE WHEN new.outcome IN ('equivalent','best_outside_candidates','played_best')
     THEN NOT new.removed_card ELSE 0 END,
   unresolved=unresolved-(new.outcome IS NOT NULL),
   retrying=retrying+(new.last_error IS NOT NULL)-(old.last_error IS NOT NULL)
 WHERE singleton=1;
END;

CREATE TABLE fork_status (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 found INTEGER NOT NULL, published INTEGER NOT NULL, unresolved INTEGER NOT NULL
) STRICT;
INSERT INTO fork_status VALUES (1,0,0,0);
CREATE TRIGGER fork_status_insert AFTER INSERT ON fork_findings BEGIN
 UPDATE fork_status SET found=found+1, unresolved=unresolved+1 WHERE singleton=1;
END;
CREATE TRIGGER fork_status_transition AFTER UPDATE OF outcome ON fork_findings
 WHEN old.outcome IS NULL AND new.outcome IS NOT NULL BEGIN
 UPDATE fork_status SET published=published+(new.outcome IS 'published'),
    unresolved=unresolved-1 WHERE singleton=1;
END;

DROP INDEX jobs_visible_latest;
CREATE INDEX jobs_visible_latest ON jobs(id)
 WHERE operation NOT IN ('compare_all','capture_all','fork_all','compare_game');
DROP INDEX jobs_visible_failed;
CREATE INDEX jobs_visible_failed ON jobs(id)
 WHERE status='failed' AND operation NOT IN ('compare_all','capture_all','fork_all','compare_game');

ALTER TABLE cards ADD COLUMN title_after_answer INTEGER NOT NULL DEFAULT 0 CHECK(title_after_answer IN (0,1));
