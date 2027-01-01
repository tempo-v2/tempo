-- Preserve historical run bytes. Names now have one read path via repertoire_choices.
DROP TRIGGER opening_catalog_choice_insert;
DROP TRIGGER opening_catalog_choice_rename;
DROP TRIGGER opening_line_insert;
DROP TRIGGER opening_catalog_card_insert;
DROP VIEW opening_catalog_study_name;
DROP VIEW current_opening_catalog_reply;

CREATE TRIGGER opening_line_insert AFTER INSERT ON openings
WHEN new.archived=0 AND new.alias_of IS NULL BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation)
    SELECT new.repertoire_id,new.color,0 WHERE NOT EXISTS(
        SELECT 1 FROM opening_catalog_head WHERE (repertoire,color)=(new.repertoire_id,new.color)
    );
    INSERT INTO opening_catalog_line
    SELECT h.repertoire,h.color,h.generation,p.id,p.drill_root,p.drill_path
    FROM opening_catalog_head h CROSS JOIN opening_drill_path_input p
    WHERE (h.repertoire,h.color,p.id)=(new.repertoire_id,new.color,new.id);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

CREATE TRIGGER opening_catalog_card_insert AFTER INSERT ON cards
WHEN new.kind='opening' AND new.opening_retired=0 BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation)
    SELECT coalesce(new.repertoire_id,''),new.color,0 WHERE NOT EXISTS(
        SELECT 1 FROM opening_catalog_head WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color)
    );
    INSERT INTO opening_catalog_reply
    SELECT repertoire,color,generation,new.id,new.position_id,new.quarantined,0,NULL,NULL
    FROM opening_catalog_head WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color);
    INSERT INTO coverage_revision SELECT new.repertoire_id,1 WHERE new.repertoire_id IS NOT NULL
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

CREATE VIEW current_opening_catalog_reply AS
SELECT c.id AS card,m.epoch FROM cards c
CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
CROSS JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
WHERE c.kind='opening' AND m.quarantined=0;
