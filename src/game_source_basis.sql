CREATE TABLE game_source_basis (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL
) STRICT;
INSERT INTO game_source_basis VALUES (1,0);

CREATE TRIGGER game_source_insert AFTER INSERT ON game_import_details
WHEN NEW.source IS NOT NULL BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_update AFTER UPDATE OF source ON game_import_details
WHEN NEW.source IS NOT OLD.source BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_delete AFTER DELETE ON game_import_details
WHEN OLD.source IS NOT NULL BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;

CREATE TRIGGER game_source_chronology AFTER UPDATE OF occurrence ON games
WHEN NEW.occurrence IS NOT OLD.occurrence BEGIN
    UPDATE game_source_basis SET revision=revision+1 WHERE singleton=1;
END;
