CREATE TABLE game_better_captures (
 game_id TEXT NOT NULL,
 ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
 movement TEXT NOT NULL CHECK(length(movement) BETWEEN 4 AND 5),
 PRIMARY KEY(game_id,ply),
 FOREIGN KEY(game_id,ply) REFERENCES fork_findings(game_id,ply)
) STRICT, WITHOUT ROWID;

-- Games skips all findings without an accepted fork move.
DROP INDEX fork_review_findings;
CREATE INDEX fork_review_findings ON fork_findings(game_id,ply,verified_move,roots)
 WHERE verified_move IS NOT NULL;
