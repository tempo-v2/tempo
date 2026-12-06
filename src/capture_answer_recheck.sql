-- Freeze the set of committed captures eligible for the same-piece policy pass.
-- The predecessor evidence and Submit receipts stay at their original address.
ALTER TABLE capture_qualification ADD COLUMN accepted_answers TEXT
    CHECK(accepted_answers IS NULL OR (
        octet_length(accepted_answers)<=4096 AND json_valid(accepted_answers)
        AND json_type(accepted_answers)='array' AND json_array_length(accepted_answers)>1
    ));

CREATE TABLE capture_answer_recheck (
    game_id TEXT NOT NULL,
    ply INTEGER NOT NULL,
    outcome TEXT CHECK(outcome IN ('kept','revised','published','mate_precedence')),
    withdrawn INTEGER NOT NULL DEFAULT 0 CHECK(withdrawn IN (0,1) AND (withdrawn=0 OR outcome IS 'mate_precedence')),
    mate_evidence TEXT CHECK(mate_evidence IS NULL OR (outcome IS 'mate_precedence' AND octet_length(mate_evidence)<=65536)),
    retry_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY(game_id,ply),
    FOREIGN KEY(game_id,ply) REFERENCES capture_qualification(game_id,ply)
) STRICT, WITHOUT ROWID;
CREATE INDEX capture_answer_recheck_ready
    ON capture_answer_recheck(retry_at,game_id,ply) WHERE outcome IS NULL;

INSERT INTO capture_answer_recheck(game_id,ply)
SELECT game_id,ply FROM capture_qualification WHERE outcome IS NOT NULL;

CREATE TABLE capture_answer_recheck_status (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    unresolved INTEGER NOT NULL,
    kept INTEGER NOT NULL DEFAULT 0,
    revised INTEGER NOT NULL DEFAULT 0,
    published INTEGER NOT NULL DEFAULT 0,
    mate_precedence INTEGER NOT NULL DEFAULT 0,
    withdrawn INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO capture_answer_recheck_status(singleton,unresolved) VALUES(1,changes());
CREATE TRIGGER capture_answer_recheck_done AFTER UPDATE OF outcome ON capture_answer_recheck
WHEN old.outcome IS NULL AND new.outcome IS NOT NULL BEGIN
    UPDATE capture_answer_recheck_status
    SET unresolved=unresolved-1, kept=kept+(new.outcome='kept'),
        revised=revised+(new.outcome='revised'), published=published+(new.outcome='published'),
        mate_precedence=mate_precedence+(new.outcome='mate_precedence'), withdrawn=withdrawn+new.withdrawn
    WHERE singleton=1;
END;
