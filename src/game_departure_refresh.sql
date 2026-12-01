CREATE TABLE game_departure_refresh (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    book INTEGER NOT NULL,
    after_row INTEGER NOT NULL
) STRICT;
INSERT INTO game_departure_refresh VALUES (1,-1,0);
