-- Disposable analysis. A two-byte digest prefix selects one of 4096 slots.
CREATE TABLE stockfish_cache (
    slot INTEGER PRIMARY KEY CHECK(slot BETWEEN 0 AND 4095),
    digest TEXT NOT NULL CHECK(length(digest)=64),
    frame TEXT NOT NULL CHECK(octet_length(frame)<=32768 AND json_valid(frame))
) STRICT;
