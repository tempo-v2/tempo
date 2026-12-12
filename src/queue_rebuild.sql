CREATE TABLE queue_rebuild (
    request TEXT PRIMARY KEY,
    day TEXT NOT NULL,
    expires INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('preparing','publishing','rebuilt','expired','unavailable'))
) STRICT;
CREATE UNIQUE INDEX queue_rebuild_active ON queue_rebuild((1))
    WHERE state IN ('preparing','publishing');
CREATE INDEX queue_rebuild_recent ON queue_rebuild(day, expires DESC, request DESC);
