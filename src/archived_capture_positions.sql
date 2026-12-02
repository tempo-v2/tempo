-- Preserve missing-FEN predecessor findings byte for byte. Games owns this
-- archived completion of their original, addressed position.
CREATE TABLE archived_capture_positions (
 game_id TEXT NOT NULL, ply INTEGER NOT NULL, detector_version INTEGER NOT NULL,
 fen TEXT NOT NULL,
 PRIMARY KEY(game_id,ply,detector_version),
 FOREIGN KEY(game_id,ply,detector_version)
   REFERENCES missed_captures(game_id,ply,detector_version)
) STRICT, WITHOUT ROWID;
