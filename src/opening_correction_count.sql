-- Disposable Catalog evidence for the Queue's opening-correction count.
-- SQL NULL is an invalid route. JSON null is an incomplete proof that can retry.
CREATE TABLE IF NOT EXISTS opening_correction_route (
    goal INTEGER PRIMARY KEY,
    authoring INTEGER NOT NULL,
    retry_after INTEGER NOT NULL,
    replies TEXT CHECK (replies IS NULL OR (json_valid(replies) AND octet_length(replies)<=65536))
) STRICT;
