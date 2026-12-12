-- Disposable Catalog evidence for the Queue's opening-correction count.
-- NULL replies records a checked, invalid route for this authoring revision.
CREATE TABLE IF NOT EXISTS opening_correction_route (
    goal INTEGER PRIMARY KEY,
    authoring INTEGER NOT NULL,
    replies TEXT CHECK (replies IS NULL OR (json_valid(replies) AND octet_length(replies)<=65536))
) STRICT;
