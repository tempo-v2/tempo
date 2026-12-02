-- Keep Study heading reads off the raw WITHOUT ROWID primary tree. A seek
-- there can materialize overflow TEXT before comparing the addressed key.
CREATE INDEX study_repertoire_label
ON repertoire_choices(repertoire_id,color,example_line)
WHERE octet_length(repertoire_id)<=256
  AND color IN ('black','white')
  AND octet_length(example_line)<=4096;
