CREATE TABLE IF NOT EXISTS trend_head(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),revision INTEGER NOT NULL,redating INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT OR IGNORE INTO trend_head VALUES(1,0,0);
CREATE TABLE IF NOT EXISTS trend_game(
 game TEXT PRIMARY KEY REFERENCES games(id),day TEXT NOT NULL,
 mates INTEGER NOT NULL DEFAULT 0,material INTEGER NOT NULL DEFAULT 0,
 complete INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS trend_wait(
 game TEXT NOT NULL,ply INTEGER NOT NULL,PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS trend_redate(
 game TEXT PRIMARY KEY,day TEXT NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS trend_coverage(
 day TEXT PRIMARY KEY,games INTEGER NOT NULL,complete INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS trend_game_added AFTER INSERT ON trend_game BEGIN
 INSERT INTO trend_coverage VALUES(NEW.day,1,NEW.complete)
 ON CONFLICT(day) DO UPDATE SET games=games+1,complete=complete+NEW.complete;
 UPDATE trend_head SET revision=revision+1;
END;
CREATE TRIGGER IF NOT EXISTS trend_game_changed AFTER UPDATE ON trend_game
 WHEN OLD.day<>NEW.day OR OLD.complete<>NEW.complete BEGIN
 UPDATE trend_coverage SET games=games-1,complete=complete-OLD.complete WHERE day=OLD.day;
 INSERT INTO trend_coverage VALUES(NEW.day,1,NEW.complete)
 ON CONFLICT(day) DO UPDATE SET games=games+1,complete=complete+NEW.complete;
 UPDATE trend_head SET revision=revision+1;
END;
CREATE TABLE IF NOT EXISTS trend_fact(
 game TEXT NOT NULL REFERENCES games(id),ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
 revision INTEGER NOT NULL,played TEXT NOT NULL,motif TEXT NOT NULL,
 outcome TEXT NOT NULL CHECK(outcome IN ('','found','missed','equivalent')),
 solution TEXT NOT NULL,first INTEGER NOT NULL,day TEXT NOT NULL,
 PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS trend_all ON trend_fact(day,game,ply) WHERE first=1;
CREATE INDEX IF NOT EXISTS trend_motif ON trend_fact(motif,day,game,ply) WHERE first=1;
CREATE INDEX IF NOT EXISTS trend_outcome ON trend_fact(outcome,day,game,ply) WHERE first=1;
CREATE INDEX IF NOT EXISTS trend_both ON trend_fact(motif,outcome,day,game,ply) WHERE first=1;
CREATE TABLE IF NOT EXISTS trend_daily(
 day TEXT NOT NULL,motif TEXT NOT NULL,found INTEGER NOT NULL,missed INTEGER NOT NULL,
 equivalent INTEGER NOT NULL,PRIMARY KEY(day,motif)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS trend_add AFTER INSERT ON trend_fact WHEN NEW.first=1 BEGIN
 INSERT INTO trend_daily VALUES(NEW.day,NEW.motif,NEW.outcome='found',NEW.outcome='missed',NEW.outcome='equivalent')
 ON CONFLICT(day,motif) DO UPDATE SET found=found+excluded.found,missed=missed+excluded.missed,equivalent=equivalent+excluded.equivalent;
 UPDATE trend_head SET revision=revision+1;
END;
CREATE TRIGGER IF NOT EXISTS trend_remove AFTER DELETE ON trend_fact WHEN OLD.first=1 BEGIN
 UPDATE trend_daily SET found=found-(OLD.outcome='found'),missed=missed-(OLD.outcome='missed'),
 equivalent=equivalent-(OLD.outcome='equivalent') WHERE day=OLD.day AND motif=OLD.motif;
 UPDATE trend_head SET revision=revision+1;
END;

CREATE TRIGGER IF NOT EXISTS trend_date_dirty AFTER INSERT ON trend_redate BEGIN
 UPDATE trend_head SET redating=redating+1;
END;
CREATE TRIGGER IF NOT EXISTS trend_date_ready AFTER DELETE ON trend_redate BEGIN
 UPDATE trend_head SET redating=redating-1,revision=revision+1;
END;
-- Independent of the projection row, including its first failed insert.
CREATE TABLE IF NOT EXISTS trend_repair(game TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS trend_repair_dirty AFTER INSERT ON trend_repair BEGIN
 UPDATE trend_head SET redating=redating+1;
END;
CREATE TRIGGER IF NOT EXISTS trend_repair_ready AFTER DELETE ON trend_repair BEGIN
 UPDATE trend_head SET redating=redating-1,revision=revision+1;
END;

-- A failed projection retains the accepted result, including complete
-- negatives. Supersession is per occurrence, independently of date repair.
CREATE TABLE IF NOT EXISTS trend_pending(
 game TEXT NOT NULL,ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
 revision INTEGER NOT NULL,played TEXT NOT NULL,motif TEXT NOT NULL,
 outcome TEXT NOT NULL,solution TEXT NOT NULL,
 CHECK((outcome='' AND motif='' AND solution='') OR
       (outcome IN ('found','missed','equivalent') AND motif IN
        ('Mate','Fork','Pin','Skewer','Discovered attack','Discovered check',
         'Winning exchange','Hanging piece','Unclassified') AND solution<>'')),
 PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS trend_pending_dirty AFTER INSERT ON trend_pending BEGIN
 UPDATE trend_head SET redating=redating+1;
END;
CREATE TRIGGER IF NOT EXISTS trend_pending_ready AFTER DELETE ON trend_pending BEGIN
 UPDATE trend_head SET redating=redating-1,revision=revision+1;
END;
