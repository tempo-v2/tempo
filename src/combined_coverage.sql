CREATE TABLE IF NOT EXISTS coverage_exclusion (
    color TEXT NOT NULL CHECK(color IN ('white','black')),
    position TEXT NOT NULL,
    movement TEXT NOT NULL,
    target TEXT NOT NULL,
    route TEXT NOT NULL,
    version INTEGER NOT NULL CHECK(version>0),
    excluded INTEGER NOT NULL CHECK(excluded IN (0,1)),
    PRIMARY KEY(color,position,movement,target)
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS coverage_exclusion_marked
    ON coverage_exclusion(color,position,movement,target) WHERE excluded=1;

CREATE TABLE IF NOT EXISTS coverage_exclusion_receipt (
    command TEXT PRIMARY KEY,
    receipt TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS coverage_exclusion_revision (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL
) STRICT;
INSERT OR IGNORE INTO coverage_exclusion_revision VALUES(1,0);

CREATE TABLE IF NOT EXISTS coverage_variant_revision (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL
) STRICT;
INSERT OR IGNORE INTO coverage_variant_revision VALUES(1,0);
CREATE TRIGGER IF NOT EXISTS coverage_variant_insert AFTER INSERT ON opening_variant BEGIN
    UPDATE coverage_variant_revision SET revision=revision+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS coverage_variant_change AFTER UPDATE OF revision ON opening_variant
WHEN OLD.revision IS NOT NEW.revision BEGIN
    UPDATE coverage_variant_revision SET revision=revision+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS coverage_variant_delete AFTER DELETE ON opening_variant BEGIN
    UPDATE coverage_variant_revision SET revision=revision+1 WHERE singleton=1;
END;

CREATE TABLE IF NOT EXISTS coverage_nightly (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    day TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('preparing','ready','unavailable'))
) STRICT;

-- Raw local reply addresses owned by the variant publication. Active
-- membership is checked against the immutable line address at lookup.
CREATE TABLE IF NOT EXISTS opening_variant_position (
    variant TEXT NOT NULL,
    position TEXT NOT NULL,
    line TEXT NOT NULL,
    PRIMARY KEY(variant,position,line)
) STRICT, WITHOUT ROWID;
