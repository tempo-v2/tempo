-- Preserve the immutable creation name (including named-root identity) when
-- an edit reuses an archived route. The line's published label is versioned.
CREATE TABLE opening_line_label (
    line TEXT NOT NULL REFERENCES openings(id),
    revision INTEGER NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY(line,revision)
) WITHOUT ROWID, STRICT;
CREATE VIEW saved_opening_versions AS
SELECT id,repertoire_id,
       coalesce((SELECT name FROM opening_line_label WHERE line=o.id ORDER BY revision DESC LIMIT 1),o.name) AS name,
       color,coalesce(canonical_route,route) AS route,start_at,archived
FROM openings o WHERE alias_of IS NULL;
DROP VIEW authored_openings;
CREATE VIEW authored_openings AS
SELECT id,repertoire_id,name,color,route,start_at
FROM saved_opening_versions WHERE archived=0;
