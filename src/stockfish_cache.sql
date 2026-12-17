-- Disposable analysis. The writer retains at most the last 4096 admissions.
CREATE TABLE stockfish_cache (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    digest TEXT NOT NULL UNIQUE CHECK(length(digest)=64),
    frame TEXT NOT NULL CHECK(octet_length(frame)<=32768 AND json_valid(frame))
) STRICT;
