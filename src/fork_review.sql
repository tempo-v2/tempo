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
UPDATE fork_findings SET verified_move=json_extract(evidence,'$.lines[0].first_move')
 WHERE outcome IN ('published','kept');
