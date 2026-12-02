-- Verified facts are part of the existing verifier write. Applying or
-- declining a Learning effect does not modify them.
ALTER TABLE book_miss_item ADD COLUMN verified_book INTEGER;
ALTER TABLE book_miss_item ADD COLUMN verified_card TEXT;
ALTER TABLE book_miss_item ADD COLUMN verified_position TEXT;
ALTER TABLE book_miss_item ADD COLUMN verified_version TEXT;
ALTER TABLE book_miss_item ADD COLUMN verified_ply INTEGER;
ALTER TABLE book_miss_item ADD COLUMN verified_move TEXT;
ALTER TABLE book_miss_item ADD COLUMN verified_source_day TEXT;

CREATE INDEX verified_game_departure_latest ON book_miss_item
(verified_book,verified_card,verified_position,verified_version,verified_source_day DESC,
 game_id DESC,verified_ply DESC,verified_move)
WHERE verified_book IS NOT NULL;

CREATE VIEW verified_game_departure AS
SELECT verified_book AS book, verified_card AS card, verified_position AS position,
       verified_version AS version, verified_source_day AS day, game_id AS game, verified_ply AS ply, verified_move AS played
FROM book_miss_item WHERE verified_book IS NOT NULL;
