CREATE TABLE move_glyph_evidence (
    fen TEXT NOT NULL,
    rules INTEGER NOT NULL,
    engine TEXT NOT NULL,
    glyphs TEXT NOT NULL CHECK(octet_length(glyphs)<=16384 AND json_valid(glyphs)),
    scores TEXT CHECK(octet_length(scores)<=32768 AND json_valid(scores)),
    PRIMARY KEY(fen,rules)
) STRICT;

CREATE TABLE move_glyph_sacrifice (
    fen TEXT NOT NULL,
    rules INTEGER NOT NULL,
    movement TEXT NOT NULL,
    engine TEXT NOT NULL,
    proved INTEGER NOT NULL CHECK(proved IN (0,1)),
    PRIMARY KEY(fen,rules,movement)
) STRICT;

CREATE TABLE move_glyph_batch (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    source INTEGER NOT NULL,
    row_cursor INTEGER NOT NULL,
    ply INTEGER NOT NULL,
    next_sweep INTEGER NOT NULL
) STRICT;
INSERT INTO move_glyph_batch VALUES (1,0,0,0,0);

CREATE TABLE move_glyph_counts (
    source INTEGER PRIMARY KEY,
    examined INTEGER NOT NULL DEFAULT 0,
    calculated INTEGER NOT NULL DEFAULT 0,
    skipped INTEGER NOT NULL DEFAULT 0,
    unavailable INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO move_glyph_counts(source) VALUES (0),(1),(2),(3);
