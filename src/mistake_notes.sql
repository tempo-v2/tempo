CREATE TABLE mistake_notes (
 repertoire TEXT NOT NULL, color TEXT NOT NULL, position TEXT NOT NULL, movement TEXT NOT NULL,
 revision INTEGER NOT NULL, note TEXT NOT NULL,
 PRIMARY KEY(repertoire,color,position,movement)
) STRICT;

CREATE TABLE mistake_note_receipts (
 request TEXT PRIMARY KEY, command TEXT NOT NULL, revision INTEGER NOT NULL
) STRICT;
CREATE TABLE mistake_import_receipts (
 request TEXT PRIMARY KEY, command TEXT NOT NULL
) STRICT;
