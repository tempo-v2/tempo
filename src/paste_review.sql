CREATE TABLE paste_reviews(
 browser TEXT PRIMARY KEY, dataset TEXT NOT NULL, review TEXT NOT NULL,
 command TEXT NOT NULL, digest TEXT NOT NULL, generation INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('running','waiting','paused','failed','complete','cleared')),
 expires INTEGER NOT NULL, due INTEGER NOT NULL, turn INTEGER NOT NULL,
 payload TEXT NOT NULL CHECK(length(CAST(payload AS BLOB))<=524288)
) STRICT;
CREATE INDEX paste_expiry ON paste_reviews(expires);
CREATE INDEX paste_turn ON paste_reviews(turn) WHERE state IN ('running','waiting');
