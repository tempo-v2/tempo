-- Published readers use the canonical route prepared by Catalog. The original
-- column remains available to stopped historical migrations and archival work.
DROP VIEW saved_opening_versions;
DROP VIEW authored_openings;
DROP VIEW active_opening_routes;
DROP VIEW published_opening_payloads;

CREATE VIEW published_opening_payloads AS
SELECT o.id,o.repertoire_id,o.color,o.canonical_route,o.start_at,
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

CREATE VIEW active_opening_routes AS
SELECT m.line AS id,m.repertoire AS repertoire_id,m.color,
       o.canonical_route AS route,o.start_at
FROM opening_catalog_line m
JOIN opening_catalog_head h ON (h.repertoire,h.color,h.generation)=(m.repertoire,m.color,m.generation)
JOIN openings o ON o.id=m.line;

CREATE VIEW authored_openings AS
SELECT m.line AS id,m.repertoire AS repertoire_id,
       o.name,m.color,o.canonical_route AS route,o.start_at
FROM opening_catalog_line m
JOIN opening_catalog_head h ON (h.repertoire,h.color,h.generation)=(m.repertoire,m.color,m.generation)
JOIN published_opening_payloads o ON o.id=m.line;

CREATE VIEW saved_opening_versions AS
SELECT o.id,o.repertoire_id,o.name,o.color,o.canonical_route AS route,o.start_at,
       m.line IS NULL AS archived
FROM published_opening_payloads o
LEFT JOIN opening_catalog_head h ON (h.repertoire,h.color)=(o.repertoire_id,o.color)
LEFT JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,o.id);

-- Availability is part of the existing indexed path membership. This write
-- input is addressed by line ID when direct authoring changes visibility.
-- Keep the original path bytes on the immutable payload, even if unavailable.
CREATE VIEW IF NOT EXISTS opening_drill_path_input AS
SELECT id,repertoire_id,color,
       coalesce(octet_length(canonical_route)<=32768,0) AS available,
       CASE WHEN octet_length(canonical_route)<=32768 THEN drill_root END AS drill_root,
       CASE WHEN octet_length(canonical_route)<=32768 THEN drill_path END AS drill_path
FROM openings;

UPDATE opening_catalog_line AS m
SET drill_root=NULL,drill_path=NULL
WHERE (m.drill_root IS NOT NULL OR m.drill_path IS NOT NULL)
  AND EXISTS(SELECT 1 FROM openings o WHERE o.id=m.line
             AND (o.canonical_route IS NULL OR octet_length(o.canonical_route)>32768));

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
    SELECT h.repertoire,h.color,h.generation,p.id,p.drill_root,p.drill_path
    FROM opening_catalog_head h CROSS JOIN opening_drill_path_input p
    WHERE (h.repertoire,h.color,p.id)=(new.repertoire_id,new.color,new.id);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

DROP TRIGGER opening_line_activate;
CREATE TRIGGER opening_line_activate AFTER UPDATE OF archived ON openings
WHEN new.archived=0 AND new.alias_of IS NULL AND NOT EXISTS(
    SELECT 1 FROM authored_openings WHERE id=new.id
) BEGIN
    INSERT INTO opening_catalog_line
    SELECT h.repertoire,h.color,h.generation,p.id,p.drill_root,p.drill_path
    FROM opening_catalog_head h CROSS JOIN opening_drill_path_input p
    WHERE (h.repertoire,h.color,p.id)=(new.repertoire_id,new.color,new.id);
    INSERT INTO opening_line_revision VALUES(new.repertoire_id,1)
        ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1;
END;

-- Fence retained prepared and in-progress orders before the clock and
-- addressed Catalog revisions advance. These rows are disposable projections.
UPDATE study_order_state SET basis=NULL,captured_revision=NULL,revision=revision+1
WHERE singleton=1 AND (basis IS NOT NULL OR captured_revision IS NOT NULL);

UPDATE daily_clock SET openings=openings+1,authoring=authoring+1 WHERE singleton=1;

-- Fence evidence calculated from a predecessor fallback. Existing Catalog
-- triggers advance the related branch witness and preparation generations.
INSERT INTO opening_line_revision(repertoire,revision)
SELECT DISTINCT repertoire_id,1 FROM active_opening_routes
WHERE route IS NULL OR octet_length(route)>32768
ON CONFLICT(repertoire) DO UPDATE SET revision=opening_line_revision.revision+1;
