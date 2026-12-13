CREATE TABLE game_material_review_verdicts (
    game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    revision INTEGER NOT NULL CHECK(revision > 0),
    PRIMARY KEY(game_id, ply)
) STRICT, WITHOUT ROWID;
CREATE TABLE catalog_game_material_verdicts (
    game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    revision INTEGER NOT NULL CHECK(revision > 0),
    PRIMARY KEY(game_id, ply)
) STRICT, WITHOUT ROWID;
CREATE TABLE game_material_mate_facts (
    game_id TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    fen TEXT NOT NULL,
    played TEXT NOT NULL,
    PRIMARY KEY(game_id, ply, fen, played)
) STRICT, WITHOUT ROWID;
ALTER TABLE simple_game_tactic_work ADD COLUMN exchange_variations TEXT
    CHECK(exchange_variations IS NULL OR octet_length(exchange_variations) <= 32768);

-- Several archived occurrences can teach the same deduplicated mate.
ALTER TABLE game_puzzle_collection RENAME TO game_puzzle_collection_previous;
CREATE TABLE game_puzzle_collection (
    game TEXT NOT NULL,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    puzzle TEXT NOT NULL,
    version TEXT NOT NULL,
    played_day TEXT NOT NULL,
    found INTEGER NOT NULL CHECK(found IN (0,1)),
    motif TEXT NOT NULL,
    mate INTEGER NOT NULL CHECK(mate IN (0,1)),
    first_piece TEXT CHECK(first_piece IN ('pawn','knight','bishop','rook','queen','king')),
    verified_motif TEXT NOT NULL DEFAULT 'Unclassified' CHECK(length(verified_motif) BETWEEN 1 AND 80),
    PRIMARY KEY(game,ply),
    FOREIGN KEY(puzzle,version) REFERENCES lichess_versions(puzzle,version)
) STRICT, WITHOUT ROWID;
INSERT INTO game_puzzle_collection
    SELECT game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif
    FROM game_puzzle_collection_previous;
DROP TABLE game_puzzle_collection_previous;
CREATE INDEX game_puzzle_collection_day ON game_puzzle_collection(played_day,game,ply);
CREATE INDEX game_puzzle_collection_found ON game_puzzle_collection(found,played_day,game,ply);
CREATE INDEX game_puzzle_collection_exercise ON game_puzzle_collection(puzzle,version);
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
-- Two receipts for each of 88 probes, plus the Games review receipt.
ALTER TABLE simple_game_tactic_work ADD COLUMN exchange_step INTEGER NOT NULL DEFAULT 0
    CHECK(exchange_step BETWEEN 0 AND 177);
ALTER TABLE simple_game_tactic_work ADD COLUMN exchange_progress TEXT
    CHECK(exchange_progress IS NULL OR octet_length(exchange_progress) <= 131072);
CREATE TABLE game_tactic_demonstrations (
    puzzle TEXT NOT NULL,
    version TEXT NOT NULL,
    root TEXT NOT NULL,
    demonstration TEXT NOT NULL CHECK(octet_length(demonstration) <= 256),
    PRIMARY KEY(puzzle,version,root),
    FOREIGN KEY(puzzle,version) REFERENCES lichess_versions(puzzle,version)
) STRICT, WITHOUT ROWID;
CREATE TABLE game_tactic_reconciliation (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    game TEXT NOT NULL DEFAULT '',
    ply INTEGER NOT NULL DEFAULT -1
) STRICT;
CREATE TABLE archived_review_only_game_tactics AS SELECT * FROM missed_game_tactics WHERE 0;
CREATE TABLE archived_game_puzzle_membership AS SELECT * FROM game_puzzle_collection WHERE 0;
CREATE TABLE game_review_exercise (
    game TEXT NOT NULL,
    ply INTEGER NOT NULL,
    puzzle TEXT,
    version TEXT,
    material_gain INTEGER CHECK(material_gain IS NULL OR material_gain>0),
    CHECK((puzzle IS NULL) = (version IS NULL)),
    PRIMARY KEY(game,ply),
    FOREIGN KEY(game,ply) REFERENCES missed_game_tactics(game_id,ply) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
