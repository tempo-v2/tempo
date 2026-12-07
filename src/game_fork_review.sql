CREATE TABLE game_fork_review (
 game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
 ply INTEGER NOT NULL,
 piece TEXT NOT NULL CHECK(piece IN ('knight','rook','pawn','bishop','queen','king')),
 movement TEXT NOT NULL CHECK(length(movement) BETWEEN 4 AND 5),
 PRIMARY KEY(game_id,ply)
) STRICT, WITHOUT ROWID;

-- The stopped upgrade projects the exact retained browser membership, without
-- changing qualification, receipts, or the original evidence.
INSERT INTO game_fork_review(game_id,ply,piece,movement)
SELECT f.game_id,f.ply,root.value ->> '$.piece',f.verified_move
FROM fork_findings f INDEXED BY fork_review_findings
CROSS JOIN json_each(f.roots) root
WHERE f.verified_move IS NOT NULL AND f.verified_move = (root.value ->> '$.movement');

DROP INDEX fork_review_findings;
