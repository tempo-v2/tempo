CREATE TABLE spar_review_runs (
 game TEXT NOT NULL REFERENCES spar_games(id), profile TEXT NOT NULL, revision INTEGER NOT NULL,
 generation INTEGER NOT NULL, process TEXT NOT NULL, status TEXT NOT NULL
 CHECK(status IN ('pending','complete','partial','failed')), PRIMARY KEY(game,profile)
) STRICT;
CREATE TABLE spar_review_observations (
 game TEXT NOT NULL REFERENCES spar_games(id), ply INTEGER NOT NULL,
 profile TEXT NOT NULL, position TEXT NOT NULL, played TEXT NOT NULL,
 payload TEXT NOT NULL, complete INTEGER NOT NULL CHECK(complete IN (0,1)), PRIMARY KEY(game,ply,profile)
) STRICT;
