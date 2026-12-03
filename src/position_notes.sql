CREATE TABLE position_notes (
  game TEXT NOT NULL REFERENCES games(id),
  ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
  revision INTEGER NOT NULL CHECK(revision > 0),
  text TEXT NOT NULL CHECK(octet_length(text)<=4096),
  PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;

CREATE TABLE position_note_receipts (
  request TEXT PRIMARY KEY,
  game TEXT NOT NULL,
  ply INTEGER NOT NULL,
  revision INTEGER NOT NULL CHECK(revision > 0),
  text TEXT NOT NULL CHECK(octet_length(text)<=4096),
  FOREIGN KEY(game,ply) REFERENCES position_notes(game,ply)
) STRICT, WITHOUT ROWID;
