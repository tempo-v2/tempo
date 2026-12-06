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

-- Rebuild opening readiness and forecasts from the new publication contract.
-- The existing study_order_clock trigger fences any current order revision.
-- Committed work, issued passes, Learning and receipts remain unchanged.
UPDATE daily_clock SET openings=openings+1,authoring=authoring+1 WHERE singleton=1;
