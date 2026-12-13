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
