-- Opening Patterns observes the archived mainline, learner side, opponent
-- label, chronology and import source through the Games owner.
CREATE TABLE game_source_basis (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL
) STRICT;
INSERT INTO game_source_basis VALUES (1,0);

CREATE TRIGGER game_source_insert AFTER INSERT ON game_import_details
WHEN NEW.source IS NOT NULL BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_update AFTER UPDATE OF game_id,source ON game_import_details
WHEN NEW.source IS NOT OLD.source
  OR (NEW.game_id IS NOT OLD.game_id AND NEW.source IS NOT NULL) BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_delete AFTER DELETE ON game_import_details
WHEN OLD.source IS NOT NULL BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_archive_insert AFTER INSERT ON games BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_archive_delete AFTER DELETE ON games BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_archive_update
AFTER UPDATE OF ordinal,id,learner_color,white,black,game_ir,played_on,occurrence ON games
WHEN NEW.ordinal IS NOT OLD.ordinal OR NEW.id IS NOT OLD.id
  OR NEW.learner_color IS NOT OLD.learner_color OR NEW.game_ir IS NOT OLD.game_ir
  OR substr(CASE NEW.learner_color WHEN 'white' THEN NEW.black ELSE NEW.white END,1,80)
     IS NOT substr(CASE OLD.learner_color WHEN 'white' THEN OLD.black ELSE OLD.white END,1,80)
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
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;
