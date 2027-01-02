-- A reserved generation is disposable until the receipt and the catalog head
-- commit. On interruption the cleanup worker can reclaim it without the PGN.
CREATE TABLE opening_addition (
    generation INTEGER PRIMARY KEY,
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    reclaim INTEGER NOT NULL,
    expires INTEGER NOT NULL,
    published INTEGER NOT NULL DEFAULT 0 CHECK(published IN (0,1))
) STRICT;
CREATE INDEX opening_addition_ready ON opening_addition(expires,generation);
CREATE TABLE opening_addition_reply (
    generation INTEGER NOT NULL REFERENCES opening_addition(generation),
    card TEXT NOT NULL,
    branch INTEGER NOT NULL,
    PRIMARY KEY(generation,card)
) STRICT, WITHOUT ROWID;
CREATE TABLE opening_addition_link (
    generation INTEGER NOT NULL REFERENCES opening_addition(generation),
    card TEXT NOT NULL,
    line TEXT NOT NULL,
    PRIMARY KEY(generation,card,line)
) STRICT, WITHOUT ROWID;

DROP VIEW opening_drill_path_input;
CREATE VIEW opening_drill_path_input AS
SELECT id,repertoire_id,color,canonical_route IS NOT NULL AS available,
       CASE WHEN canonical_route IS NOT NULL THEN drill_root END AS drill_root,
       CASE WHEN canonical_route IS NOT NULL THEN drill_path END AS drill_path
FROM openings;

-- Every staged writer claims its own membership. An ordinary authoring
-- checkpoint that adopts the same immutable pair makes it permanent.
CREATE INDEX opening_addition_claim ON opening_addition_link(card,line,generation);
ALTER TABLE opening_reply_line ADD COLUMN provisional INTEGER NOT NULL DEFAULT 0 CHECK(provisional IN (0,1));
