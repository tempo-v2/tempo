ALTER TABLE game_puzzle_collection ADD COLUMN first_piece TEXT
    CHECK(first_piece IN ('pawn','knight','bishop','rook','queen','king'));

-- The predecessor's motif display bytes stay available for archival comparison.
ALTER TABLE game_puzzle_collection ADD COLUMN verified_motif TEXT NOT NULL DEFAULT 'Unclassified'
    CHECK(length(verified_motif) BETWEEN 1 AND 80);

CREATE INDEX game_puzzle_collection_motif
    ON game_puzzle_collection(verified_motif,played_day,game,ply);
CREATE INDEX game_puzzle_collection_motif_found
    ON game_puzzle_collection(verified_motif,found,played_day,game,ply);
CREATE INDEX game_puzzle_collection_piece
    ON game_puzzle_collection(first_piece,played_day,game,ply);
CREATE INDEX game_puzzle_collection_piece_found
    ON game_puzzle_collection(first_piece,found,played_day,game,ply);
CREATE INDEX game_puzzle_collection_motif_piece
    ON game_puzzle_collection(verified_motif,first_piece,played_day,game,ply);
CREATE INDEX game_puzzle_collection_motif_piece_found
    ON game_puzzle_collection(verified_motif,first_piece,found,played_day,game,ply);
