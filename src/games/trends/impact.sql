CREATE TABLE trend_impact(
    game TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    revision INTEGER NOT NULL,
    played TEXT NOT NULL,
    solution TEXT NOT NULL,
    rules INTEGER NOT NULL,
    engine TEXT CHECK(length(engine) BETWEEN 1 AND 128),
    depth INTEGER,
    swing REAL CHECK(swing BETWEEN 0 AND 100),
    retry_at INTEGER NOT NULL,
    failures INTEGER NOT NULL CHECK(failures BETWEEN 0 AND 10),
    CHECK((swing IS NULL AND engine IS NULL AND depth IS NULL AND failures>0)
       OR (swing IS NOT NULL AND engine IS NOT NULL AND depth IS NOT NULL AND failures=0)),
    PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;
