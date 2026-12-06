CREATE TABLE opening_study_focus (
    request TEXT PRIMARY KEY,
    day TEXT NOT NULL,
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL CHECK(color IN ('white','black')),
    line TEXT,
    active INTEGER NOT NULL CHECK(active IN (0,1))
) STRICT;
CREATE UNIQUE INDEX active_opening_study_focus ON opening_study_focus(active) WHERE active=1;
CREATE INDEX opening_reply_line_scope ON opening_reply_line(line,card);
ALTER TABLE study_add_new ADD COLUMN opening_focus TEXT;
