-- Immutable accepted predecessor commands survive the removal of their
-- controllers. This archive is never interpreted as executable session state.
CREATE TABLE opening_command_archive (
  run INTEGER NOT NULL,
  revision INTEGER NOT NULL,
  action TEXT NOT NULL,
  reply TEXT NOT NULL,
  PRIMARY KEY(run,revision)
) STRICT;
INSERT INTO opening_command_archive SELECT run,revision,action,reply FROM opening_line_receipt;

CREATE TABLE opening_session_run (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  work INTEGER NOT NULL,
  target TEXT NOT NULL REFERENCES cards(id),
  attempt INTEGER NOT NULL REFERENCES attempts(id),
  day TEXT NOT NULL,
  exercise TEXT NOT NULL CHECK(json_valid(exercise) AND length(CAST(exercise AS BLOB))<=1048576),
  state TEXT NOT NULL CHECK(json_valid(state) AND length(CAST(state AS BLOB))<=32768),
  assessment INTEGER REFERENCES attempts(id),
  settled INTEGER NOT NULL DEFAULT 0 CHECK(settled IN(0,1))
) STRICT;
-- A predecessor command can never address a newly issued session.
INSERT INTO sqlite_sequence(name,seq)
SELECT 'opening_session_run',coalesce(max(id),0) FROM opening_line_run;

CREATE TABLE opening_session_current (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  run INTEGER NOT NULL UNIQUE REFERENCES opening_session_run(id)
) STRICT;

CREATE TABLE opening_session_receipt (
  run INTEGER NOT NULL REFERENCES opening_session_run(id),
  revision INTEGER NOT NULL,
  action TEXT NOT NULL,
  reply TEXT NOT NULL CHECK(length(CAST(reply AS BLOB))<=32768),
  PRIMARY KEY(run,revision)
) STRICT;

CREATE TABLE opening_session_coverage (
  day TEXT NOT NULL,
  repertoire TEXT NOT NULL,
  position TEXT NOT NULL,
  version TEXT NOT NULL,
  movement TEXT NOT NULL,
  PRIMARY KEY(day,repertoire,position,version,movement)
) STRICT;

