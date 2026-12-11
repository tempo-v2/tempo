CREATE TABLE IF NOT EXISTS priority_gap_head (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    generation TEXT NOT NULL,
    basis TEXT NOT NULL,
    summary TEXT NOT NULL,
    row_count INTEGER NOT NULL CHECK(row_count>=0)
) STRICT;

CREATE TABLE IF NOT EXISTS priority_gap_row (
    generation TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal>=0),
    payload TEXT NOT NULL,
    PRIMARY KEY(generation,ordinal)
) STRICT, WITHOUT ROWID;
