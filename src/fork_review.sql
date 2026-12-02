CREATE TABLE game_import_details (
 game_id TEXT PRIMARY KEY REFERENCES games(id),
 source TEXT CHECK(source IN ('pgn','chesscom','lichess')),
 learner_rating INTEGER CHECK(learner_rating BETWEEN 1 AND 3999),
 time_class TEXT CHECK(time_class IN ('bullet','blitz','rapid','classical')),
 time_control TEXT
) STRICT;

INSERT INTO game_import_details(game_id,source)
 SELECT first.game_id,j.provider
 FROM (
   SELECT jg.game_id,min(jg.job_id) AS job_id
   FROM job_games jg JOIN jobs j ON j.id=jg.job_id
   WHERE j.provider IN ('pgn','chesscom','lichess')
   GROUP BY jg.game_id
 ) first JOIN jobs j ON j.id=first.job_id;

ALTER TABLE fork_findings ADD COLUMN verified_move TEXT;
UPDATE fork_findings AS f
 SET verified_move=json_extract(f.evidence,'$.lines[0].first_move')
 WHERE f.outcome IN ('published','kept','played_best')
   AND EXISTS (
     SELECT 1 FROM json_each(f.roots) root
      WHERE root.value ->> '$.movement' = json_extract(f.evidence,'$.lines[0].first_move')
   );

-- Keep browse scans off the position, replay and qualification payloads.
CREATE INDEX fork_review_findings ON fork_findings(game_id,ply,verified_move,roots);
-- The longest recognized website prefix is 22 characters.
CREATE INDEX fork_review_games ON games(id,substr(played_on,1,32),substr(source_url,1,22));
