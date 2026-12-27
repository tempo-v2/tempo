-- Rebuildable personal evidence. Staged rows are invisible without a day head.
CREATE TABLE daily_encounter (
    day TEXT NOT NULL,
    position TEXT NOT NULL,
    score REAL NOT NULL,
    PRIMARY KEY(day,position)
) STRICT;
CREATE TABLE daily_encounter_head (
    day TEXT PRIMARY KEY,
    authoring INTEGER NOT NULL,
    revision INTEGER NOT NULL
) STRICT;
