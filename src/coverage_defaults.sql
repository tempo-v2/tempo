CREATE TABLE coverage_defaults (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  revision INTEGER NOT NULL CHECK(revision>=0),
  rules TEXT NOT NULL CHECK(octet_length(rules)<=65536 AND json_array_length(rules)<=32)
) STRICT;
INSERT INTO coverage_defaults VALUES(1,0,'[]');
