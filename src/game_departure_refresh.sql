ALTER TABLE book_miss_item ADD COLUMN evaluated INTEGER NOT NULL DEFAULT 0 CHECK(evaluated IN (0,1));

-- These are the terminal and pending results emitted only after Book::evaluate.
UPDATE book_miss_item SET evaluated=1
WHERE result IN (
    'no_book','opponent_departure','unavailable_reply','ambiguous_departure','followed_book',
    'selected_again','selected_introduction','already_processed','again','introduction_priority','needs_review'
);

CREATE TABLE game_departure_refresh (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    book INTEGER NOT NULL,
    after_row INTEGER NOT NULL
) STRICT;
INSERT INTO game_departure_refresh VALUES (1,-1,0);
