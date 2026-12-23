-- Explicit membership of the retired automatic-discovery scope. Saved verdicts,
-- score frames and attempts retain their original addresses and contents.
CREATE TABLE game_tactic_cutoff_exclusions (
    game_id TEXT PRIMARY KEY REFERENCES games(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE TABLE game_tactic_cutoff_revision (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL
) STRICT;
INSERT INTO game_tactic_cutoff_revision VALUES(1,0);
CREATE TABLE game_tactic_cutoff_repair (
    game_id TEXT PRIMARY KEY REFERENCES games(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
ALTER TABLE simple_game_tactic_work ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX simple_game_tactic_work_cutoff_repair ON simple_game_tactic_work(game_id,cutoff_excluded);
ALTER TABLE capture_qualification ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX capture_qualification_cutoff_repair ON capture_qualification(game_id,cutoff_excluded);
ALTER TABLE capture_answer_recheck ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX capture_answer_recheck_cutoff_repair ON capture_answer_recheck(game_id,cutoff_excluded);
ALTER TABLE fork_findings ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX fork_findings_cutoff_repair ON fork_findings(game_id,cutoff_excluded);
ALTER TABLE fork_payoff_recheck ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX fork_payoff_recheck_cutoff_repair ON fork_payoff_recheck(game_id,cutoff_excluded);
ALTER TABLE line_tactic_findings ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX line_tactic_findings_cutoff_repair ON line_tactic_findings(game_id,cutoff_excluded);
ALTER TABLE job_games ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
CREATE INDEX job_games_cutoff_repair ON job_games(game_id,cutoff_excluded);
ALTER TABLE game_puzzle_reuse_pending ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
DROP INDEX simple_tactic_review_ready;
CREATE INDEX simple_tactic_review_ready ON simple_game_tactic_work(archive,retry_at,id) WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor=0;
DROP INDEX simple_tactic_review_continuation;
CREATE INDEX simple_tactic_review_continuation ON simple_game_tactic_work(archive,retry_at,id) WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor>0;
DROP INDEX simple_tactic_study_ready;
CREATE INDEX simple_tactic_study_ready ON simple_game_tactic_work(archive,retry_at,id) WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=1;
DROP INDEX simple_collection_archive_pending;
CREATE INDEX simple_collection_archive_pending ON simple_game_tactic_work(id) WHERE cutoff_excluded=0 AND collection_detector_revision IS NOT NULL AND archive=1 AND outcome IS NULL;
DROP INDEX simple_tactic_study_unpaused_archive;
CREATE INDEX simple_tactic_study_unpaused_archive ON simple_game_tactic_work(retry_at,id) WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=1 AND archive=1 AND collection_detector_revision IS NULL;
DROP INDEX capture_qualification_ready;
CREATE INDEX capture_qualification_ready ON capture_qualification(retry_at,game_id,ply) WHERE cutoff_excluded=0 AND outcome IS NULL;
DROP INDEX capture_answer_recheck_ready;
CREATE INDEX capture_answer_recheck_ready ON capture_answer_recheck(retry_at,game_id,ply) WHERE cutoff_excluded=0 AND outcome IS NULL;
DROP INDEX fork_findings_ready;
CREATE INDEX fork_findings_ready ON fork_findings(retry_at,game_id,ply) WHERE cutoff_excluded=0 AND outcome IS NULL;
DROP INDEX fork_payoff_recheck_ready;
CREATE INDEX fork_payoff_recheck_ready ON fork_payoff_recheck(retry_at,game_id,ply) WHERE cutoff_excluded=0 AND outcome IS NULL AND awaiting_mate=0;
DROP INDEX line_tactic_findings_ready;
CREATE INDEX line_tactic_findings_ready ON line_tactic_findings(retry_at,game_id,ply,id) WHERE cutoff_excluded=0 AND outcome IS NULL;
CREATE INDEX job_pending_cutoff_games ON job_games(job_id,scanned,game_id) WHERE cutoff_excluded=0;
CREATE INDEX job_cutoff_progress ON job_games(job_id,game_id) WHERE cutoff_excluded=0;
CREATE INDEX simple_tactic_census ON simple_game_tactic_work(id) WHERE cutoff_excluded=0 AND outcome IS NULL;
DROP INDEX game_puzzle_reuse_ready;
CREATE INDEX game_puzzle_reuse_ready ON game_puzzle_reuse_pending(archive,retry_at,work) WHERE cutoff_excluded=0;
CREATE TRIGGER game_puzzle_reuse_cutoff_refresh AFTER UPDATE OF cutoff_excluded ON simple_game_tactic_work
WHEN new.cutoff_excluded<>old.cutoff_excluded BEGIN
    UPDATE game_puzzle_reuse_pending SET cutoff_excluded=new.cutoff_excluded WHERE work=new.id;
END;
CREATE TRIGGER capture_qualification_cutoff_status AFTER UPDATE OF cutoff_excluded ON capture_qualification
WHEN old.cutoff_excluded<>new.cutoff_excluded AND old.outcome IS NULL BEGIN
    UPDATE capture_status SET unresolved=unresolved+old.cutoff_excluded-new.cutoff_excluded, retrying=retrying+(old.cutoff_excluded-new.cutoff_excluded)*(new.last_error IS NOT NULL) WHERE singleton=1;
END;
CREATE TRIGGER fork_findings_cutoff_status AFTER UPDATE OF cutoff_excluded ON fork_findings
WHEN old.cutoff_excluded<>new.cutoff_excluded AND old.outcome IS NULL BEGIN
    UPDATE fork_status SET unresolved=unresolved+old.cutoff_excluded-new.cutoff_excluded WHERE singleton=1;
END;
CREATE TRIGGER capture_answer_recheck_cutoff_status AFTER UPDATE OF cutoff_excluded ON capture_answer_recheck
WHEN old.cutoff_excluded<>new.cutoff_excluded AND old.outcome IS NULL BEGIN
    UPDATE capture_answer_recheck_status SET unresolved=unresolved+old.cutoff_excluded-new.cutoff_excluded WHERE singleton=1;
END;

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
   unresolved=unresolved-(new.outcome IS NOT NULL)*(old.cutoff_excluded=0),
   retrying=retrying+((new.last_error IS NOT NULL)-(old.last_error IS NOT NULL))*(old.cutoff_excluded=0)
 WHERE singleton=1;
END;
DROP TRIGGER fork_status_transition;
CREATE TRIGGER fork_status_transition AFTER UPDATE OF outcome ON fork_findings
 WHEN old.outcome IS NULL AND new.outcome IS NOT NULL BEGIN
 UPDATE fork_status SET published=published+(new.outcome IS 'published'),
    unresolved=unresolved-(old.cutoff_excluded=0) WHERE singleton=1;
END;
DROP TRIGGER capture_answer_recheck_done;
CREATE TRIGGER capture_answer_recheck_done AFTER UPDATE OF outcome ON capture_answer_recheck
WHEN old.outcome IS NULL AND new.outcome IS NOT NULL BEGIN
    UPDATE capture_answer_recheck_status
    SET unresolved=unresolved-(old.cutoff_excluded=0), kept=kept+(new.outcome='kept'),
        revised=revised+(new.outcome='revised'), published=published+(new.outcome='published'),
        mate_precedence=mate_precedence+(new.outcome='mate_precedence'), withdrawn=withdrawn+new.withdrawn
    WHERE singleton=1;
END;
