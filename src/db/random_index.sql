CREATE TABLE game_puzzle_random_seed (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 game TEXT NOT NULL, ply INTEGER NOT NULL, ready INTEGER NOT NULL CHECK(ready IN (0,1))
) STRICT;

CREATE TABLE game_puzzle_random_members (
 game TEXT NOT NULL, ply INTEGER NOT NULL, puzzle TEXT NOT NULL,
 version TEXT NOT NULL, family TEXT NOT NULL, PRIMARY KEY(game,ply), UNIQUE(puzzle,version,family,game,ply)
) STRICT, WITHOUT ROWID;

CREATE TABLE game_puzzle_random_versions (
 puzzle TEXT NOT NULL, version TEXT NOT NULL, game TEXT NOT NULL, ply INTEGER NOT NULL,
 family TEXT NOT NULL, PRIMARY KEY(puzzle,family,version)
) STRICT, WITHOUT ROWID;

CREATE TABLE game_puzzle_random_slots (
 family TEXT NOT NULL, slot INTEGER NOT NULL CHECK(slot>0),
 game TEXT NOT NULL, ply INTEGER NOT NULL, puzzle TEXT NOT NULL, PRIMARY KEY(family,slot), UNIQUE(puzzle,family)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER random_close_gap AFTER DELETE ON game_puzzle_random_slots BEGIN
 UPDATE game_puzzle_random_slots SET slot=old.slot
 WHERE family=old.family AND slot=(
    SELECT slot FROM game_puzzle_random_slots WHERE family=old.family AND slot>old.slot
    ORDER BY slot DESC LIMIT 1);
END;

CREATE VIEW game_puzzle_random_refresh AS SELECT puzzle,version,family FROM game_puzzle_random_members;

CREATE TRIGGER random_recheck INSTEAD OF INSERT ON game_puzzle_random_refresh BEGIN
 DELETE FROM game_puzzle_random_versions WHERE puzzle=new.puzzle AND version=new.version AND family=new.family;
 INSERT INTO game_puzzle_random_versions
 SELECT m.puzzle,m.version,m.game,m.ply,m.family
 FROM game_puzzle_random_members m WHERE m.puzzle=new.puzzle AND m.version=new.version AND m.family=new.family
 AND NOT EXISTS(SELECT 1 FROM exchange_check WHERE primary_puzzle=new.puzzle
                AND primary_version=new.version AND status<>'verified')
 AND NOT EXISTS(SELECT 1 FROM exchange_check WHERE alias_puzzle=new.puzzle
                AND alias_version=new.version AND status<>'verified')
 ORDER BY m.game,m.ply LIMIT 1;
END;

CREATE VIEW game_puzzle_random_choose AS SELECT puzzle,family FROM game_puzzle_random_versions;

CREATE TRIGGER random_choose INSTEAD OF INSERT ON game_puzzle_random_choose BEGIN
 DELETE FROM game_puzzle_random_slots WHERE puzzle=new.puzzle AND family=new.family;
 INSERT INTO game_puzzle_random_slots
 SELECT v.family,1+coalesce((SELECT slot FROM game_puzzle_random_slots WHERE family=v.family
                             ORDER BY slot DESC LIMIT 1),0),v.game,v.ply,v.puzzle
 FROM game_puzzle_random_versions v WHERE v.puzzle=new.puzzle AND v.family=new.family ORDER BY v.version LIMIT 1;
END;

CREATE TRIGGER random_version_add AFTER INSERT ON game_puzzle_random_versions BEGIN
 INSERT INTO game_puzzle_random_choose VALUES(new.puzzle,new.family);
END;

CREATE TRIGGER random_version_remove AFTER DELETE ON game_puzzle_random_versions BEGIN
 INSERT INTO game_puzzle_random_choose VALUES(old.puzzle,old.family);
END;

CREATE TRIGGER random_member_add AFTER INSERT ON game_puzzle_random_members BEGIN
 INSERT INTO game_puzzle_random_refresh VALUES(new.puzzle,new.version,new.family);
END;

CREATE TRIGGER random_member_remove AFTER DELETE ON game_puzzle_random_members BEGIN
 INSERT INTO game_puzzle_random_refresh VALUES(old.puzzle,old.version,old.family);
END;

CREATE TRIGGER random_collect AFTER INSERT ON game_puzzle_collection BEGIN
 INSERT INTO game_puzzle_random_members VALUES(new.game,new.ply,new.puzzle,new.version,{family});
END;

CREATE TRIGGER random_withdraw AFTER DELETE ON game_puzzle_collection BEGIN
 DELETE FROM game_puzzle_random_members WHERE game=old.game AND ply=old.ply;
END;

CREATE TRIGGER random_revise AFTER UPDATE OF game,ply,puzzle,version,verified_motif ON game_puzzle_collection
 WHEN (old.game,old.ply,old.puzzle,old.version,old.verified_motif)
 IS NOT (new.game,new.ply,new.puzzle,new.version,new.verified_motif) BEGIN
 DELETE FROM game_puzzle_random_members WHERE game=old.game AND ply=old.ply;
 INSERT INTO game_puzzle_random_members VALUES(new.game,new.ply,new.puzzle,new.version,{family});
END;

CREATE VIEW game_puzzle_random_qualify AS SELECT puzzle,version FROM game_puzzle_random_members;

CREATE TRIGGER random_qualify INSTEAD OF INSERT ON game_puzzle_random_qualify BEGIN
 INSERT INTO game_puzzle_random_refresh
 SELECT new.puzzle,new.version,f.column1 FROM (VALUES {families}) AS f
 WHERE EXISTS(SELECT 1 FROM game_puzzle_random_members m
              WHERE m.puzzle=new.puzzle AND m.version=new.version AND m.family=f.column1);
END;

CREATE TRIGGER random_hold AFTER INSERT ON exchange_check WHEN new.status<>'verified' BEGIN
 INSERT INTO game_puzzle_random_qualify VALUES(new.primary_puzzle,new.primary_version),(new.alias_puzzle,new.alias_version);
END;

CREATE TRIGGER random_release AFTER DELETE ON exchange_check WHEN old.status<>'verified' BEGIN
 INSERT INTO game_puzzle_random_qualify VALUES(old.primary_puzzle,old.primary_version),(old.alias_puzzle,old.alias_version);
END;

CREATE TRIGGER random_requalify AFTER UPDATE OF status,primary_puzzle,primary_version,alias_puzzle,alias_version ON exchange_check
 WHEN (old.status='verified',old.primary_puzzle,old.primary_version,old.alias_puzzle,old.alias_version)
 IS NOT (new.status='verified',new.primary_puzzle,new.primary_version,new.alias_puzzle,new.alias_version) BEGIN
 INSERT INTO game_puzzle_random_qualify VALUES(old.primary_puzzle,old.primary_version),(old.alias_puzzle,old.alias_version),
    (new.primary_puzzle,new.primary_version),(new.alias_puzzle,new.alias_version);
END;
