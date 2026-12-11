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

CREATE TABLE IF NOT EXISTS priority_gap_stage (
    sequence INTEGER PRIMARY KEY,
    generation TEXT NOT NULL UNIQUE,
    next_ordinal INTEGER NOT NULL DEFAULT 0,
    published INTEGER NOT NULL DEFAULT 0 CHECK(published IN(0,1))
) STRICT;

CREATE TABLE IF NOT EXISTS coverage_game_revision (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL
) STRICT;
INSERT OR IGNORE INTO coverage_game_revision VALUES(1,0);
CREATE TRIGGER IF NOT EXISTS coverage_game_insert AFTER INSERT ON games BEGIN
    UPDATE coverage_game_revision SET revision=revision+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS coverage_game_delete AFTER DELETE ON games BEGIN
    UPDATE coverage_game_revision SET revision=revision+1 WHERE singleton=1;
END;
CREATE TRIGGER IF NOT EXISTS coverage_game_update
AFTER UPDATE OF ordinal,id,learner_color,game_ir,played_on,occurrence ON games
WHEN NEW.ordinal IS NOT OLD.ordinal OR NEW.id IS NOT OLD.id
  OR NEW.learner_color IS NOT OLD.learner_color OR NEW.game_ir IS NOT OLD.game_ir
  OR CASE
       WHEN NEW.occurrence IS OLD.occurrence
         AND substr(NEW.played_on,1,64) IS substr(OLD.played_on,1,64) THEN 0
       WHEN json_valid(NEW.occurrence) AND json_valid(OLD.occurrence) THEN
         COALESCE(json_extract(NEW.occurrence,'$[0]'),json_extract(NEW.occurrence,'$[2]'),
                  substr(NEW.played_on,1,64))
           IS NOT COALESCE(json_extract(OLD.occurrence,'$[0]'),json_extract(OLD.occurrence,'$[2]'),
                          substr(OLD.played_on,1,64))
         OR (CASE WHEN json_extract(NEW.occurrence,'$[0]') IS NOT NULL
                  THEN json_extract(NEW.occurrence,'$[1]') END)
           IS NOT (CASE WHEN json_extract(OLD.occurrence,'$[0]') IS NOT NULL
                        THEN json_extract(OLD.occurrence,'$[1]') END)
       ELSE NEW.occurrence IS NOT OLD.occurrence
         OR substr(NEW.played_on,1,64) IS NOT substr(OLD.played_on,1,64)
     END
BEGIN
    UPDATE coverage_game_revision SET revision=revision+1 WHERE singleton=1;
END;
