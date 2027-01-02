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

-- A variant's next epoch is invisible until the edit receipt commits.
ALTER TABLE opening_variant ADD COLUMN published_epoch INTEGER NOT NULL DEFAULT 0;
ALTER TABLE opening_variant ADD COLUMN staging_token TEXT;
ALTER TABLE opening_variant_line ADD COLUMN first_epoch INTEGER NOT NULL DEFAULT 0;
CREATE INDEX opening_variant_pending ON opening_variant_line(variant,first_epoch,id) WHERE archived=0;

CREATE TABLE opening_addition_retirement (
    generation INTEGER NOT NULL REFERENCES opening_addition(generation),
    card TEXT NOT NULL,
    PRIMARY KEY(generation,card)
) STRICT, WITHOUT ROWID;
ALTER TABLE opening_variant_line ADD COLUMN last_epoch INTEGER;
CREATE INDEX opening_variant_removing ON opening_variant_line(variant,last_epoch,id) WHERE last_epoch IS NOT NULL;
ALTER TABLE opening_variant_position ADD COLUMN first_epoch INTEGER NOT NULL DEFAULT 0;
CREATE INDEX opening_variant_position_epoch ON opening_variant_position(variant,position,first_epoch,line);
CREATE INDEX opening_variant_position_recovery ON opening_variant_position(variant,first_epoch);
ALTER TABLE opening_variant_position ADD COLUMN last_epoch INTEGER;
CREATE INDEX opening_variant_position_end ON opening_variant_position(variant,last_epoch,line,position);
CREATE INDEX opening_variant_position_by_line ON opening_variant_position(variant,line,last_epoch,position);
-- Legacy archived references cannot authorize coverage, including during a restore.
UPDATE opening_variant_position AS p SET last_epoch=0 WHERE EXISTS(
    SELECT 1 FROM opening_variant_line l WHERE (l.variant,l.id)=(p.variant,p.line) AND l.archived=1
);
