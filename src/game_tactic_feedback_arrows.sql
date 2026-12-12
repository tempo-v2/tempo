ALTER TABLE game_tactic_feedback ADD COLUMN arrows TEXT CHECK (octet_length(arrows) <= 25);
