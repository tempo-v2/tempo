-- One sorted path per active authored line. A prefix range has the same
-- lookup cost for one continuation and for thousands sharing its first moves.
ALTER TABLE openings ADD COLUMN drill_root TEXT AS (json_extract(canonical_route,'$.fen'));
ALTER TABLE openings ADD COLUMN drill_path TEXT AS (json_extract(canonical_route,'$.moves'));
CREATE INDEX drill_authored_prefix ON openings(repertoire_id,color,drill_root,drill_path)
WHERE archived=0 AND alias_of IS NULL;

-- Learning's introduction sequence pins membership across a repetition.
-- Reviews update learning in place and never advance this sequence.
CREATE TABLE opening_introduction_order (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
 card TEXT NOT NULL UNIQUE REFERENCES learning(card_id) ON DELETE CASCADE,
 version TEXT NOT NULL,
 repertoire TEXT NOT NULL
) STRICT;
INSERT INTO opening_introduction_order(card,version,repertoire)
SELECT c.id,c.answer_version,c.repertoire_id FROM learning l JOIN cards c ON c.id=l.card_id
WHERE c.kind='opening' AND c.repertoire_id IS NOT NULL AND length(c.answer_version)>0;
CREATE TRIGGER record_opening_introduction AFTER INSERT ON learning
WHEN EXISTS(SELECT 1 FROM cards WHERE id=new.card_id AND kind='opening' AND repertoire_id IS NOT NULL AND length(answer_version)>0) BEGIN
 INSERT INTO opening_introduction_order(card,version,repertoire)
 SELECT id,answer_version,repertoire_id FROM cards WHERE id=new.card_id;
END;
CREATE TABLE opening_introduction_resets(repertoire TEXT PRIMARY KEY,revision INTEGER NOT NULL) STRICT;
CREATE TRIGGER record_opening_reset BEFORE DELETE ON learning
WHEN EXISTS(SELECT 1 FROM opening_introduction_order WHERE card=old.card_id) BEGIN
 INSERT INTO opening_introduction_resets SELECT repertoire,1 FROM opening_introduction_order WHERE card=old.card_id
 ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
