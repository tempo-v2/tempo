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

-- Freeze the one retained single-answer decision if it predates issued answers.
UPDATE attempts AS a SET issued_answers=c.answers
FROM cards AS c
WHERE a.id=(SELECT active FROM study WHERE singleton=1)
  AND a.card_id=c.id AND c.kind='tactic'
  AND a.assessment_kind='review' AND a.result IS NULL AND a.issued_answers IS NULL
  AND NOT EXISTS(SELECT 1 FROM lichess_plays WHERE review=a.id);
