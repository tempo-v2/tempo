CREATE TABLE mistake_notes (
 repertoire TEXT NOT NULL, color TEXT NOT NULL, position TEXT NOT NULL, movement TEXT NOT NULL,
 revision INTEGER NOT NULL, note TEXT NOT NULL,
 PRIMARY KEY(repertoire,color,position,movement)
) STRICT;
