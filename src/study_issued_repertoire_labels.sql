ALTER TABLE opening_session_run ADD COLUMN issued_repertoire_label TEXT
    CHECK (issued_repertoire_label IS NULL OR octet_length(issued_repertoire_label) <= 4096);

-- Only the active issued run needs a presentation value. The archived
-- exercise, receipt, and attempt bytes are preserved.
UPDATE opening_session_run AS run
SET issued_repertoire_label = (
    SELECT study_label
    FROM opening_catalog_head
    WHERE repertoire = json_extract(run.exercise, '$.repertoire')
      AND color = json_extract(run.exercise, '$.color')
)
WHERE run.id = (SELECT run FROM opening_session_current WHERE singleton = 1);
