CREATE TABLE game_archive_basis (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    basis BLOB NOT NULL CHECK(length(basis)=16)
) STRICT;

INSERT INTO game_archive_basis VALUES (1,randomblob(16));

CREATE TRIGGER game_archive_insert AFTER INSERT ON games BEGIN
    UPDATE game_archive_basis SET basis=randomblob(16) WHERE singleton=1;
END;

CREATE TRIGGER game_archive_update AFTER UPDATE OF id,white,black,learner_color,game_ir,source_url,played_on ON games
WHEN NEW.id IS NOT OLD.id OR NEW.white IS NOT OLD.white OR NEW.black IS NOT OLD.black
  OR NEW.learner_color IS NOT OLD.learner_color OR NEW.game_ir IS NOT OLD.game_ir
  OR NEW.source_url IS NOT OLD.source_url OR NEW.played_on IS NOT OLD.played_on
BEGIN
    UPDATE game_archive_basis SET basis=randomblob(16) WHERE singleton=1;
END;

CREATE TRIGGER game_archive_delete AFTER DELETE ON games BEGIN
    UPDATE game_archive_basis SET basis=randomblob(16) WHERE singleton=1;
END;
