-- Retain the optional field previously returned by accepted v1 Answers.
-- The live Catalog field is never read by Study after this stopped migration.
CREATE TABLE study_answer_archive (
  attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
  played_in_game TEXT NOT NULL
) STRICT;
INSERT INTO study_answer_archive
SELECT a.id,c.played_move FROM attempts a JOIN cards c ON c.id=a.card_id
WHERE c.kind='tactic' AND c.played_move IS NOT NULL
  AND json_type(CASE WHEN json_valid(a.result) THEN a.result END,'$.v1')='object';
