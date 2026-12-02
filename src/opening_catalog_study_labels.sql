-- The published head already participates in opening hydration. Its bounded
-- display field is rebuilt from the authoritative repertoire choice.
ALTER TABLE opening_catalog_head ADD COLUMN study_label TEXT
CHECK(study_label IS NULL OR octet_length(study_label)<=4096);

CREATE VIEW opening_catalog_study_name AS
SELECT repertoire_id AS repertoire,color,example_line AS label
FROM repertoire_choices INDEXED BY study_repertoire_label
WHERE octet_length(repertoire_id)<=256 AND color IN ('black','white')
  AND octet_length(example_line)<=4096;

UPDATE opening_catalog_head AS h SET study_label=(
    SELECT label FROM opening_catalog_study_name
    WHERE (repertoire,color)=(h.repertoire,h.color)
);

-- Choices and heads can arrive in either order. If the choice already exists,
-- initialize the field as part of the head INSERT (no extra row mutation).
DROP TRIGGER opening_line_insert;
CREATE TRIGGER opening_line_insert AFTER INSERT ON openings
WHEN new.archived=0 AND new.alias_of IS NULL BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation,study_label)
    SELECT new.repertoire_id,new.color,0,(
        SELECT label FROM opening_catalog_study_name
        WHERE (repertoire,color)=(new.repertoire_id,new.color)
    ) WHERE NOT EXISTS(
        SELECT 1 FROM opening_catalog_head WHERE (repertoire,color)=(new.repertoire_id,new.color)
    );
    INSERT INTO opening_catalog_line
    SELECT new.repertoire_id,new.color,generation,new.id,new.drill_root,new.drill_path
    FROM opening_catalog_head WHERE (repertoire,color)=(new.repertoire_id,new.color);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

DROP TRIGGER opening_catalog_card_insert;
CREATE TRIGGER opening_catalog_card_insert AFTER INSERT ON cards
WHEN new.kind='opening' AND new.opening_retired=0 BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation,study_label)
    SELECT coalesce(new.repertoire_id,''),new.color,0,(
        SELECT label FROM opening_catalog_study_name
        WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color)
    ) WHERE NOT EXISTS(
        SELECT 1 FROM opening_catalog_head WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color)
    );
    INSERT INTO opening_catalog_reply
    SELECT repertoire,color,generation,new.id,new.position_id,new.quarantined,0,NULL,NULL
    FROM opening_catalog_head WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color);
    INSERT INTO coverage_revision SELECT new.repertoire_id,1 WHERE new.repertoire_id IS NOT NULL
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

CREATE TRIGGER opening_catalog_choice_insert AFTER INSERT ON repertoire_choices BEGIN
    UPDATE opening_catalog_head SET study_label=(
        SELECT label FROM opening_catalog_study_name
        WHERE (repertoire,color)=(new.repertoire_id,new.color)
    ) WHERE (repertoire,color)=(new.repertoire_id,new.color);
END;

CREATE TRIGGER opening_catalog_choice_rename AFTER UPDATE OF example_line ON repertoire_choices BEGIN
    UPDATE opening_catalog_head SET study_label=(
        SELECT label FROM opening_catalog_study_name
        WHERE (repertoire,color)=(new.repertoire_id,new.color)
    ) WHERE (repertoire,color)=(new.repertoire_id,new.color);
END;

DROP VIEW current_opening_catalog_reply;
CREATE VIEW current_opening_catalog_reply AS
SELECT c.id AS card,m.epoch,h.study_label FROM cards c
CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
CROSS JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
WHERE c.kind='opening' AND m.quarantined=0;
