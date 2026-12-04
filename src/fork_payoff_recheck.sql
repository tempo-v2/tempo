-- The schema-63 Submit receipt basis remains available after the fork work
-- token changes. Only verdicts already accepted at cutover enter this archive.
CREATE TABLE retained_fork_verdicts (
    game_id TEXT NOT NULL,
    ply INTEGER NOT NULL,
    dataset TEXT NOT NULL,
    detector_version INTEGER NOT NULL,
    fen TEXT NOT NULL,
    position_id TEXT NOT NULL,
    played_move TEXT NOT NULL,
    roots TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN
        ('kept','published','equivalent','best_outside_candidates','played_best')),
    PRIMARY KEY(game_id,ply)
) STRICT, WITHOUT ROWID;

INSERT INTO retained_fork_verdicts
SELECT f.game_id,f.ply,m.dataset,f.detector_version,f.fen,f.position_id,f.played_move,f.roots,f.outcome
FROM fork_findings f CROSS JOIN metadata m
WHERE f.outcome IS NOT NULL;

CREATE TABLE fork_payoff_recheck (
    game_id TEXT NOT NULL,
    ply INTEGER NOT NULL,
    card TEXT NOT NULL UNIQUE REFERENCES tactics(id),
    version TEXT NOT NULL,
    awaiting_mate INTEGER NOT NULL CHECK(awaiting_mate IN (0,1)),
    outcome TEXT CHECK(outcome IN ('kept','published','superseded')),
    learner_mate INTEGER NOT NULL DEFAULT 0 CHECK(learner_mate IN (0,1)),
    retry_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY(game_id,ply),
    FOREIGN KEY(game_id,ply) REFERENCES fork_findings(game_id,ply)
) STRICT;
CREATE INDEX fork_payoff_recheck_ready ON fork_payoff_recheck(retry_at,game_id,ply)
    WHERE outcome IS NULL AND awaiting_mate=0;

INSERT INTO fork_payoff_recheck(game_id,ply,card,version,awaiting_mate)
SELECT t.game_id,t.game_ply,t.id,l.version,a.card IS NOT NULL
FROM tactics t JOIN cards c ON c.id=t.id
JOIN lichess_cards l ON l.card=t.id
JOIN fork_findings f ON f.game_id=t.game_id AND f.ply=t.game_ply
LEFT JOIN game_mate_audit a ON a.card=t.id
    AND (a.outcome IS NULL OR a.outcome='awaiting_capture')
WHERE t.game_discovery=1 AND t.retired=c.retired AND c.quarantined=0
    AND (t.retired=0 OR a.card IS NOT NULL)
    AND f.outcome='published'
    AND NOT EXISTS(SELECT 1 FROM game_mate_findings m WHERE m.game_id=t.game_id AND m.ply=t.game_ply);
