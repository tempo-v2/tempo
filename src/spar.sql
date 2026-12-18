CREATE TABLE spar_lines (
 id TEXT PRIMARY KEY, color TEXT NOT NULL, payload TEXT NOT NULL
) STRICT;
CREATE INDEX spar_lines_color ON spar_lines(color,id);
CREATE TABLE spar_games (
 id TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL
) STRICT;
CREATE TABLE spar_receipts (
 request TEXT PRIMARY KEY, command TEXT NOT NULL, response TEXT NOT NULL
) STRICT;
CREATE TABLE spar_reports (
 game TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL,
 FOREIGN KEY(game) REFERENCES spar_games(id)
) STRICT;
CREATE TABLE spar_ply_evidence (
 game TEXT NOT NULL, ply INTEGER NOT NULL,
 position TEXT NOT NULL, played TEXT NOT NULL, algorithm TEXT NOT NULL, payload TEXT NOT NULL,
 PRIMARY KEY(game,ply,position,played,algorithm)
) STRICT;
