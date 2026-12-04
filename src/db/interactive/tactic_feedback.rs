//! Join a Study-owned disclosure decision to one immutable Catalog projection.
use super::Query;
use crate::{db, game_tactic_feedback, optional_read::Reader, study::Conflict, study_store};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize)]
pub(crate) struct Request {
    pub dataset: String,
}

pub(crate) fn query(database: PathBuf) -> Query<(String, i64), Option<game_tactic_feedback::View>> {
    Query {
        database,
        slot: Reader::TacticFeedback,
        read,
    }
}

fn read(
    db: &mut Connection,
    (dataset, attempt): (String, i64),
) -> Result<Option<game_tactic_feedback::View>> {
    let tx = db.transaction()?;
    ensure!(db::dataset(&tx)? == dataset, Conflict::Dataset);
    let Some(miss) = study_store::missed_tactic_root(&tx, attempt)? else {
        return Ok(None);
    };
    game_tactic_feedback::read(
        &tx,
        &miss.card,
        &miss.fen,
        &miss.best,
        &miss.version,
        &miss.tried,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capture_publication::test_support::publish_fixture,
        chess,
        db::Database,
        games, review,
        study::{AnswerAction, AnswerIntentV1},
    };
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use rusqlite::params;
    use serde_json::json;

    #[test]
    fn accepted_misses_disclose_only_saved_scores() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let fen = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
        let played = "e1e2";
        let best = "a1a5";
        let tried = "d1d5";
        let pgn =
            format!("[White \"Learner\"]\n[Black \"Other\"]\n[FEN \"{fen}\"]\n\n1. Ke2 1/2-1/2");
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        db.execute(
            "INSERT INTO missed_captures VALUES (?1,0,?2,?3,?4,?5,1)",
            params![
                game.game.id,
                chess::position_id(&chess::position(fen)?),
                played,
                json!([best, tried]).to_string(),
                fen
            ],
        )?;
        publish_fixture(&mut db)?;
        let card = crate::catalog::tactics(&db, "")?.remove(0).id;
        let dataset = db::dataset(&db)?;
        let mut reader = Database::read_with_busy_timeout(&path, std::time::Duration::ZERO)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name, .. }
                if ![
                    "metadata",
                    "attempts",
                    "cards",
                    "lichess_plays",
                    "game_tactic_feedback",
                    "feedback_fixture",
                ]
                .contains(&table_name) =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. } => {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let mut first_miss = None;
        for (action, expected) in [
            (AnswerAction::Play(tried.into()), Some(tried)),
            (AnswerAction::Play(played.into()), Some(played)),
            (AnswerAction::Reveal, None),
            (AnswerAction::Play(best.into()), None),
        ] {
            study_store::issue(&db, Some((&card, "tactic")))?;
            let attempt = study_store::state(&db)?.unwrap();
            let key = || (dataset.clone(), attempt);
            assert!(read(&mut reader, key())?.is_none());
            let intent = || AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt,
                action: action.clone(),
            };
            let accepted = serde_json::to_value(review::answer(&mut db, intent())?)?;
            let feedback = serde_json::to_value(read(&mut reader, key())?)?;
            if let Some(move_) = expected {
                first_miss.get_or_insert(attempt);
                assert_eq!(feedback["best"], best);
                assert_eq!(feedback["game"]["first_move"], played);
                assert_eq!(feedback["best_score"]["white"], 31);
                if move_ != played {
                    assert_eq!(feedback["tried"]["first_move"], tried);
                } else {
                    assert!(feedback["tried"].is_null());
                }
            } else {
                assert!(feedback.is_null());
            }
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, intent())?)?,
                accepted
            );
        }
        let missed = || (dataset.clone(), first_miss.unwrap());
        let before = serde_json::to_value(read(&mut reader, missed())?)?;
        // Replace the projection with an equivalent view that reads Games.
        // The consumer must reject the dependency even if the scores match.
        db.execute_batch(
            "ALTER TABLE game_tactic_feedback RENAME TO feedback_fixture;
             CREATE VIEW game_tactic_feedback AS
             SELECT card,fen,best,version,played,depth,
                    CASE WHEN EXISTS(SELECT id FROM games) THEN scores END AS scores,targets
             FROM feedback_fixture;",
        )?;
        let error = read(&mut reader, missed())
            .err()
            .expect("Games read must be denied");
        assert!(
            error.to_string().contains("games") && error.to_string().contains("prohibited"),
            "{error}"
        );
        db.execute_batch(
            "DROP VIEW game_tactic_feedback;
             ALTER TABLE feedback_fixture RENAME TO game_tactic_feedback;",
        )?;
        assert_eq!(serde_json::to_value(read(&mut reader, missed())?)?, before);
        Ok(())
    }
}
