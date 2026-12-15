-- Catalog pins membership identity when it stages an authored line. Continuing
-- membership copies its identity across head switches. Re-activation receives
-- the next already-governed authoring revision for that repertoire.
CREATE TABLE opening_catalog_line_epoch (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    generation INTEGER NOT NULL,
    line TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    PRIMARY KEY(repertoire,color,generation,line),
    FOREIGN KEY(repertoire,color,generation,line)
        REFERENCES opening_catalog_line(repertoire,color,generation,line) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE TRIGGER opening_catalog_line_epoch_insert AFTER INSERT ON opening_catalog_line
BEGIN
    INSERT INTO opening_catalog_line_epoch
    SELECT new.repertoire,new.color,new.generation,new.line,coalesce(
      (SELECT coalesce(e.epoch,0)
       FROM opening_catalog_head h
       CROSS JOIN opening_catalog_line m
          ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,new.line)
       LEFT JOIN opening_catalog_line_epoch e
          ON (e.repertoire,e.color,e.generation,e.line)=(m.repertoire,m.color,m.generation,m.line)
       WHERE (h.repertoire,h.color)=(new.repertoire,new.color) AND m.generation<>new.generation),
      coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=new.repertoire),0)+1
    );
END;

CREATE VIEW active_opening_route_identity AS
SELECT o.id,coalesce(e.epoch,0) AS epoch
FROM openings o
CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(o.repertoire_id,o.color)
CROSS JOIN opening_catalog_line m
  ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,o.id)
LEFT JOIN opening_catalog_line_epoch e
  ON (e.repertoire,e.color,e.generation,e.line)=(m.repertoire,m.color,m.generation,m.line);
