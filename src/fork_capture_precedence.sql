-- The accepted mate fact must survive either material submission order.
ALTER TABLE fork_findings ADD COLUMN learner_mate INTEGER NOT NULL DEFAULT 0
    CHECK(learner_mate IN (0,1));

-- Resolve accepted pre-cutover deliveries without reviving their worker path.
CREATE TABLE retained_fork_precedence_verdicts (
    game_id TEXT NOT NULL,
    ply INTEGER NOT NULL,
    dataset TEXT NOT NULL,
    detector_version INTEGER NOT NULL,
    fen TEXT NOT NULL,
    position_id TEXT NOT NULL,
    played_move TEXT NOT NULL,
    roots TEXT NOT NULL,
    recheck_version TEXT,
    outcome TEXT NOT NULL CHECK(outcome IN
        ('kept','published','equivalent','best_outside_candidates','played_best')),
    PRIMARY KEY(game_id,ply)
) STRICT, WITHOUT ROWID;

INSERT INTO retained_fork_precedence_verdicts
SELECT f.game_id,f.ply,m.dataset,f.detector_version,f.fen,f.position_id,
       f.played_move,f.roots,r.version,coalesce(r.outcome,f.outcome)
FROM fork_findings f CROSS JOIN metadata m
LEFT JOIN fork_payoff_recheck r USING(game_id,ply)
WHERE (SELECT user_version FROM pragma_user_version) BETWEEN 64 AND 67
  AND ((r.card IS NULL AND f.outcome IS NOT NULL)
       OR r.outcome IN ('kept','published'));

-- Reprocess active saved forks, including completed earlier rechecks. Existing
-- pending work is already eligible for the new policy and keeps its state.
INSERT INTO fork_payoff_recheck(game_id,ply,card,version,awaiting_mate)
SELECT t.game_id,t.game_ply,t.id,l.version,a.card IS NOT NULL
FROM tactics t JOIN active_cards c ON c.id=t.id
JOIN lichess_cards l ON l.card=t.id
JOIN fork_findings f ON f.game_id=t.game_id AND f.ply=t.game_ply
LEFT JOIN game_mate_audit a ON a.card=t.id
    AND (a.outcome IS NULL OR a.outcome='awaiting_capture')
WHERE t.game_discovery=1 AND t.retired=0 AND f.outcome='published'
    AND NOT EXISTS(SELECT 1 FROM game_mate_findings m WHERE m.game_id=t.game_id AND m.ply=t.game_ply)
ON CONFLICT(game_id,ply) DO UPDATE SET card=excluded.card,version=excluded.version,
    awaiting_mate=excluded.awaiting_mate,outcome=NULL,learner_mate=0,
    retry_at=0,failures=0,last_error=NULL
WHERE fork_payoff_recheck.outcome IS NOT NULL;
