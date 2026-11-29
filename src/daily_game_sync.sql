CREATE TABLE game_sync_settings (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
) STRICT;
INSERT INTO game_sync_settings VALUES (1,0);

CREATE TABLE daily_game_sync (
  provider TEXT NOT NULL,
  username TEXT NOT NULL,
  study_day TEXT NOT NULL,
  job_id INTEGER NOT NULL REFERENCES jobs(id),
  PRIMARY KEY(provider,username)
) STRICT;
