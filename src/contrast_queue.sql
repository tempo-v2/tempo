-- A comparison has its own schedule. IDs include both reply and reset versions.
CREATE TABLE contrast_learning(
 id TEXT PRIMARY KEY,
 stage INTEGER NOT NULL CHECK(stage BETWEEN 0 AND 5),
 due TEXT NOT NULL,
 after_completion INTEGER NOT NULL,
 spacing INTEGER NOT NULL CHECK(spacing=0 OR spacing BETWEEN 3 AND 15),
 evidence TEXT NOT NULL
) STRICT, WITHOUT ROWID;

-- Indexed priority updates to the prepared daily order. Staged and retired
-- with the exact publication generation. No answers or attempt state here.
CREATE TABLE contrast_slot(
 generation INTEGER NOT NULL, id TEXT NOT NULL, rank INTEGER NOT NULL,
 kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 3), due TEXT NOT NULL,
 PRIMARY KEY(generation,id),
 FOREIGN KEY(generation,id) REFERENCES contrast_pair(generation,id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX contrast_ready ON contrast_slot(generation,kind,due,rank);
CREATE INDEX contrast_delta ON contrast_slot(id);
CREATE TABLE contrast_pace(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 last_offer INTEGER NOT NULL, day TEXT NOT NULL, introduced INTEGER NOT NULL
) STRICT;
INSERT INTO contrast_pace VALUES(1,(SELECT value FROM study_completion_clock WHERE singleton=1),'',0);

-- At most one background-prepared addition to the daily order.
CREATE TABLE contrast_offer(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 generation INTEGER NOT NULL, id TEXT NOT NULL, day TEXT NOT NULL,
 is_new INTEGER NOT NULL,
 FOREIGN KEY(generation,id) REFERENCES contrast_pair(generation,id) ON DELETE CASCADE
) STRICT;

-- A first assessment commits this addressed invalidation. Background
-- projection repair never gates acceptance or command receipt recovery.
CREATE TABLE contrast_dirty(id TEXT PRIMARY KEY) STRICT;
