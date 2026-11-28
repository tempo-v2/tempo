CREATE TABLE book_miss_settings (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
) STRICT;
INSERT INTO book_miss_settings VALUES (1,0);

CREATE TABLE book_miss_preparations (run TEXT PRIMARY KEY) STRICT;

CREATE TABLE book_miss_run (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  run TEXT NOT NULL REFERENCES book_miss_preparations(run),
  phase TEXT NOT NULL CHECK(phase IN ('preparing','ready','applying','done','stale')),
  as_of INTEGER NOT NULL,
  first_day TEXT NOT NULL,
  last_day TEXT NOT NULL,
  authoring INTEGER NOT NULL,
  cutoff INTEGER NOT NULL,
  scan_after INTEGER NOT NULL DEFAULT 0,
  future_after INTEGER NOT NULL,
  scanned INTEGER NOT NULL DEFAULT 0,
  unknown_date INTEGER NOT NULL DEFAULT 0,
  outside_window INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE book_miss_item (
  run TEXT NOT NULL REFERENCES book_miss_preparations(run),
  cohort TEXT NOT NULL CHECK(cohort IN ('backfill','future')),
  ordinal INTEGER NOT NULL,
  game_id TEXT NOT NULL REFERENCES games(id),
  day TEXT NOT NULL,
  played_at INTEGER,
  result TEXT NOT NULL,
  preview TEXT,
  finalized TEXT,
  detail TEXT NOT NULL,
  PRIMARY KEY(run,cohort,ordinal)
) STRICT;
CREATE INDEX book_miss_pending ON book_miss_item(run,cohort,day,played_at,ordinal)
  WHERE result IN ('selected_again','selected_introduction');

CREATE TABLE book_miss_counts (
  run TEXT NOT NULL REFERENCES book_miss_preparations(run), cohort TEXT NOT NULL, result TEXT NOT NULL, count INTEGER NOT NULL,
  PRIMARY KEY(run,cohort,result)
) STRICT;
CREATE TRIGGER book_miss_count_new AFTER INSERT ON book_miss_item BEGIN
  INSERT INTO book_miss_counts VALUES(new.run,new.cohort,new.result,1)
    ON CONFLICT(run,cohort,result) DO UPDATE SET count=count+1;
END;
CREATE TRIGGER book_miss_count_result AFTER UPDATE OF result ON book_miss_item
WHEN old.result<>new.result BEGIN
  UPDATE book_miss_counts SET count=count-1
    WHERE run=old.run AND cohort=old.cohort AND result=old.result;
  INSERT INTO book_miss_counts VALUES(new.run,new.cohort,new.result,1)
    ON CONFLICT(run,cohort,result) DO UPDATE SET count=count+1;
END;

CREATE TABLE book_miss_chain (
  run TEXT NOT NULL REFERENCES book_miss_preparations(run),
  card TEXT NOT NULL,
  original_version INTEGER NOT NULL,
  accepted_version INTEGER NOT NULL,
  PRIMARY KEY(run,card,original_version)
) STRICT;
CREATE UNIQUE INDEX book_miss_status_page ON book_miss_item(run,ordinal);
