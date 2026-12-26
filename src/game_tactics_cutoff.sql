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
    game_id TEXT PRIMARY KEY REFERENCES games(id) ON DELETE CASCADE,
    after_job INTEGER NOT NULL DEFAULT 0,
    core_done INTEGER NOT NULL DEFAULT 0 CHECK(core_done IN (0,1)),
    target_excluded INTEGER NOT NULL DEFAULT 0 CHECK(target_excluded IN (0,1)),
    after_work INTEGER NOT NULL DEFAULT 0,
    reuse_done INTEGER NOT NULL DEFAULT 0 CHECK(reuse_done IN (0,1))
) STRICT, WITHOUT ROWID;
-- Keep completed old detector bytes as evidence without executing a new verdict.
CREATE TABLE game_tactic_cutoff_retired_seals (
    job INTEGER NOT NULL REFERENCES jobs(id),
    payload TEXT NOT NULL,
    game_id TEXT NOT NULL REFERENCES games(id),
    detector_version INTEGER NOT NULL,
    before_offset INTEGER NOT NULL,
    after_offset INTEGER NOT NULL,
    observations TEXT NOT NULL CHECK(octet_length(observations)<=524320),
    PRIMARY KEY(job,payload,before_offset)
) STRICT, WITHOUT ROWID;
ALTER TABLE simple_game_tactic_work ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE capture_qualification ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE capture_answer_recheck ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE fork_findings ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE fork_payoff_recheck ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE line_tactic_findings ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE job_games ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
ALTER TABLE game_puzzle_reuse_pending ADD COLUMN cutoff_excluded INTEGER NOT NULL DEFAULT 0 CHECK(cutoff_excluded IN (0,1));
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
