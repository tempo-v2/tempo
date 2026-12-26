ALTER TABLE study ADD COLUMN comparison INTEGER CHECK(comparison IS NULL OR (active IS NULL AND comparison>0));
-- One outstanding daily attempt. Independent manual requests never displace it.
CREATE TABLE contrast_attempt (
    id INTEGER PRIMARY KEY CHECK(id BETWEEN 1 AND 9007199254740991),
    request TEXT UNIQUE,
    address TEXT,
    issued TEXT NOT NULL CHECK(json_valid(issued) AND length(CAST(issued AS BLOB)) <= 8192),
    revision INTEGER NOT NULL DEFAULT 0 CHECK(revision BETWEEN 0 AND 5),
    progress TEXT NOT NULL CHECK(json_valid(progress) AND length(CAST(progress AS BLOB)) <= 512),
    closed INTEGER NOT NULL DEFAULT 0 CHECK(closed IN (0,1)),
    CHECK((request IS NULL AND address IS NULL) OR
          (request IS NOT NULL AND length(request)=36 AND address IS NOT NULL AND
           length(CAST(address AS BLOB))<=4096))
) STRICT;
CREATE UNIQUE INDEX contrast_current ON contrast_attempt(closed)
    WHERE request IS NULL AND closed=0;

CREATE TABLE contrast_receipt (
    attempt INTEGER NOT NULL REFERENCES contrast_attempt(id),
    revision INTEGER NOT NULL CHECK(revision BETWEEN 0 AND 4),
    command TEXT NOT NULL CHECK(length(CAST(command AS BLOB))<=1024),
    reply TEXT NOT NULL CHECK(length(CAST(reply AS BLOB))<=8192),
    practice_disclosure TEXT CHECK(practice_disclosure IS NULL OR length(practice_disclosure)<=256),
    PRIMARY KEY(attempt,revision)
) STRICT, WITHOUT ROWID;
