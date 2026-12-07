CREATE TABLE game_upload_receipt (
    request TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    job INTEGER NOT NULL UNIQUE REFERENCES jobs(id)
) STRICT;
