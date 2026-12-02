-- Immutable route and card payloads are published through the current catalog
-- generation. Copy predecessor visibility without modifying retained rows.
CREATE TABLE opening_catalog_sequence (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    value INTEGER NOT NULL
) STRICT;
INSERT INTO opening_catalog_sequence VALUES (1,0);

CREATE TABLE opening_catalog_head (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    generation INTEGER NOT NULL,
    PRIMARY KEY(repertoire,color)
) WITHOUT ROWID, STRICT;
INSERT INTO opening_catalog_head
SELECT repertoire_id,color,0 FROM openings
UNION
SELECT coalesce(repertoire_id,''),color,0 FROM cards WHERE kind='opening';

-- Staged payloads may be reused by an ordinary save. A draft's immutable
-- creation name does not establish publication or an authorized archive label.
ALTER TABLE openings ADD COLUMN draft_payload INTEGER NOT NULL DEFAULT 0
CHECK(draft_payload IN (0,1));
CREATE TABLE opening_catalog_publication (
    generation INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL
) STRICT;
CREATE TABLE opening_catalog_route_label (
    generation INTEGER NOT NULL,
    line TEXT NOT NULL REFERENCES openings(id),
    name TEXT NOT NULL,
    PRIMARY KEY(generation,line)
) WITHOUT ROWID, STRICT;
CREATE INDEX opening_catalog_route_label_address ON opening_catalog_route_label(line,generation);
CREATE VIEW published_opening_payloads AS
SELECT o.id,o.repertoire_id,o.color,o.canonical_route,o.route,o.start_at,
       coalesce((SELECT name FROM (
           SELECT * FROM (
               SELECT name,revision FROM opening_line_label
               WHERE line=o.id ORDER BY revision DESC LIMIT 1
           )
           UNION ALL
           SELECT * FROM (
               SELECT l.name,p.revision FROM opening_catalog_route_label l
               JOIN opening_catalog_publication p ON p.generation=l.generation
               WHERE l.line=o.id ORDER BY l.generation DESC LIMIT 1
           )
       ) ORDER BY revision DESC LIMIT 1),o.name) AS name
FROM openings o WHERE o.alias_of IS NULL AND (
    o.draft_payload=0 OR EXISTS(SELECT 1 FROM opening_line_label WHERE line=o.id)
    OR EXISTS(SELECT 1 FROM opening_catalog_route_label l
              JOIN opening_catalog_publication p ON p.generation=l.generation WHERE l.line=o.id)
);

CREATE TABLE opening_catalog_line (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    generation INTEGER NOT NULL,
    line TEXT NOT NULL REFERENCES openings(id),
    drill_root TEXT,
    drill_path TEXT,
    PRIMARY KEY(repertoire,color,generation,line)
) WITHOUT ROWID, STRICT;
INSERT INTO opening_catalog_line
SELECT repertoire_id,color,0,id,drill_root,drill_path FROM authored_openings o
CROSS JOIN openings p USING(id,repertoire_id,color);
CREATE INDEX opening_catalog_line_address ON opening_catalog_line(line);
CREATE INDEX opening_catalog_drill ON opening_catalog_line(repertoire,color,generation,drill_root,drill_path);

CREATE TABLE opening_catalog_reply (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    generation INTEGER NOT NULL,
    card TEXT NOT NULL REFERENCES cards(id),
    position TEXT NOT NULL,
    quarantined INTEGER NOT NULL,
    epoch INTEGER NOT NULL,
    context TEXT,
    title TEXT,
    PRIMARY KEY(repertoire,color,generation,card)
) WITHOUT ROWID, STRICT;
INSERT INTO opening_catalog_reply
SELECT coalesce(repertoire_id,''),color,0,id,position_id,quarantined,0,NULL,NULL FROM cards
WHERE kind='opening' AND opening_retired=0;
CREATE INDEX opening_catalog_reply_address ON opening_catalog_reply(card);
CREATE UNIQUE INDEX opening_catalog_reply_position
ON opening_catalog_reply(repertoire,color,generation,position)
WHERE quarantined=0 AND repertoire<>'';

CREATE VIEW active_opening_routes AS
SELECT m.line AS id,m.repertoire AS repertoire_id,m.color,
       coalesce(o.canonical_route,o.route) AS route,o.start_at
FROM opening_catalog_line m
JOIN opening_catalog_head h ON (h.repertoire,h.color,h.generation)=(m.repertoire,m.color,m.generation)
JOIN openings o ON o.id=m.line;

DROP VIEW authored_openings;
CREATE VIEW authored_openings AS
SELECT m.line AS id,m.repertoire AS repertoire_id,
       o.name,m.color,coalesce(o.canonical_route,o.route) AS route,o.start_at
FROM opening_catalog_line m
JOIN opening_catalog_head h ON (h.repertoire,h.color,h.generation)=(m.repertoire,m.color,m.generation)
JOIN published_opening_payloads o ON o.id=m.line;

DROP VIEW saved_opening_versions;
CREATE VIEW saved_opening_versions AS
SELECT o.id,o.repertoire_id,
       o.name,
       o.color,coalesce(o.canonical_route,o.route) AS route,o.start_at,m.line IS NULL AS archived
FROM published_opening_payloads o
LEFT JOIN opening_catalog_head h ON (h.repertoire,h.color)=(o.repertoire_id,o.color)
LEFT JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,o.id);

CREATE VIEW current_opening_catalog_reply AS
SELECT c.id AS card,m.epoch FROM cards c
CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
CROSS JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
WHERE c.kind='opening' AND m.quarantined=0;

CREATE VIEW active_opening_position AS
SELECT h.repertoire AS repertoire_id,h.color,m.position AS position_id,m.card AS id,c.answer_version,c.answers
FROM opening_catalog_head h
CROSS JOIN opening_catalog_reply m INDEXED BY opening_catalog_reply_position
ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
CROSS JOIN cards c ON c.id=m.card
WHERE m.quarantined=0 AND m.repertoire<>'';

CREATE VIEW catalog_visible_cards AS
SELECT c.id,c.kind,coalesce(m.title,c.title) AS title,c.color,c.fen,c.position_id,c.answers,c.repertoire_id,c.answer_version,
       c.played_move,coalesce(m.context,c.context) AS context,c.source_game_id,c.source_ply,coalesce(m.quarantined,c.quarantined) AS quarantined,
       0 AS opening_retired,c.capture_order,c.retired,c.title_after_answer
FROM cards c
LEFT JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
LEFT JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
WHERE c.kind='tactic' OR m.card IS NOT NULL;

DROP VIEW active_cards;
CREATE VIEW active_cards AS
SELECT * FROM catalog_visible_cards WHERE quarantined=0 AND retired=0;
CREATE VIEW current_opening_cards AS
SELECT * FROM catalog_visible_cards WHERE kind='opening';

-- Predecessor payload flags no longer constrain catalog visibility. Ordinary
-- Catalog writes address the current membership through these write triggers.
DROP INDEX active_opening_response;
DROP INDEX active_opening_lines;
DROP INDEX active_openings_by_id;
DROP INDEX drill_authored_prefix;

DROP TRIGGER opening_line_insert;
DROP TRIGGER opening_line_archive;
DROP TRIGGER opening_repertoire_choice;
CREATE TRIGGER opening_repertoire_choice AFTER INSERT ON openings
WHEN new.archived=0 BEGIN
    INSERT OR IGNORE INTO repertoire_choices(repertoire_id,color,example_line)
    VALUES(new.repertoire_id,new.color,new.name);
END;
CREATE TRIGGER opening_line_insert AFTER INSERT ON openings
WHEN new.archived=0 AND new.alias_of IS NULL BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation) VALUES(new.repertoire_id,new.color,0);
    INSERT INTO opening_catalog_line
    SELECT new.repertoire_id,new.color,generation,new.id,new.drill_root,new.drill_path
    FROM opening_catalog_head WHERE (repertoire,color)=(new.repertoire_id,new.color);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_line_activate AFTER UPDATE OF archived ON openings
WHEN new.archived=0 AND new.alias_of IS NULL AND NOT EXISTS(
    SELECT 1 FROM authored_openings WHERE id=new.id
) BEGIN
    INSERT INTO opening_catalog_line
    SELECT new.repertoire_id,new.color,generation,new.id,new.drill_root,new.drill_path
    FROM opening_catalog_head WHERE (repertoire,color)=(new.repertoire_id,new.color);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_line_archive AFTER UPDATE OF archived ON openings
WHEN new.archived=1 AND EXISTS(SELECT 1 FROM authored_openings WHERE id=new.id) BEGIN
    DELETE FROM opening_catalog_line
    WHERE (repertoire,color,generation,line)=(
        SELECT repertoire,color,generation,new.id FROM opening_catalog_head
        WHERE (repertoire,color)=(new.repertoire_id,new.color)
    );
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

DROP TRIGGER prepare_card;
DROP TRIGGER prepare_card_availability;
DROP TRIGGER coverage_card_insert;
DROP TRIGGER opening_reply_retirement;
CREATE TRIGGER prepare_card AFTER INSERT ON cards
WHEN new.kind<>'opening' OR new.opening_retired=0 BEGIN
    INSERT INTO prepared_queue(card_id,kind,active,due_at,rank,reserved)
    VALUES (new.id,new.kind,NOT new.quarantined,NULL,NULL,0);
END;
CREATE TRIGGER opening_catalog_card_insert AFTER INSERT ON cards
WHEN new.kind='opening' AND new.opening_retired=0 BEGIN
    INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation) VALUES(coalesce(new.repertoire_id,''),new.color,0);
    INSERT INTO opening_catalog_reply
    SELECT repertoire,color,generation,new.id,new.position_id,new.quarantined,0,NULL,NULL
    FROM opening_catalog_head WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color);
    INSERT INTO coverage_revision SELECT new.repertoire_id,1 WHERE new.repertoire_id IS NOT NULL
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_catalog_card_restore AFTER UPDATE OF opening_retired ON cards
WHEN new.kind='opening' AND new.opening_retired=0
 AND NOT EXISTS(SELECT 1 FROM current_opening_cards WHERE id=new.id) BEGIN
    UPDATE opening_catalog_sequence SET value=value+1 WHERE singleton=1;
    INSERT INTO opening_catalog_reply
    SELECT repertoire,color,generation,new.id,new.position_id,new.quarantined,value,NULL,NULL
    FROM opening_catalog_head CROSS JOIN opening_catalog_sequence
    WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color);
    UPDATE prepared_queue SET active=NOT new.quarantined WHERE card_id=new.id AND active=0;
    INSERT INTO coverage_revision SELECT new.repertoire_id,1 WHERE new.repertoire_id IS NOT NULL
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_reply_retirement AFTER UPDATE OF opening_retired ON cards
WHEN new.kind='opening' AND new.opening_retired=1
 AND EXISTS(SELECT 1 FROM current_opening_cards WHERE id=new.id) BEGIN
    DELETE FROM opening_catalog_reply
    WHERE (repertoire,color,generation,card)=(
        SELECT repertoire,color,generation,new.id FROM opening_catalog_head
        WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color)
    );
    UPDATE prepared_queue SET active=0 WHERE card_id=new.id AND active=1;
    INSERT INTO coverage_revision SELECT new.repertoire_id,1 WHERE new.repertoire_id IS NOT NULL
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER prepare_tactic_availability AFTER UPDATE OF retired ON cards
WHEN new.kind='tactic' BEGIN
    UPDATE prepared_queue SET active=NOT new.retired WHERE card_id=new.id;
END;
CREATE TRIGGER prepare_opening_quarantine AFTER UPDATE OF quarantined ON cards
WHEN new.kind='opening' BEGIN
    UPDATE opening_catalog_reply SET quarantined=new.quarantined
    WHERE card=new.id AND quarantined<>new.quarantined AND (repertoire,color,generation)=(
        SELECT repertoire,color,generation FROM opening_catalog_head
        WHERE (repertoire,color)=(coalesce(new.repertoire_id,''),new.color)
    );
    UPDATE prepared_queue SET active=EXISTS(SELECT 1 FROM active_cards WHERE id=new.id) WHERE card_id=new.id;
END;
