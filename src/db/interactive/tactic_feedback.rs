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
    let Some((fen, feedback)) = saved_feedback(&tx, &dataset, attempt)? else {
        return Ok(None);
    };
    crate::study_disclosure::check_tactic_root(&tx, &fen)?;
    Ok(Some(feedback))
}

fn saved_feedback(
    tx: &Connection,
    dataset: &str,
    attempt: i64,
) -> Result<Option<(String, game_tactic_feedback::View)>> {
    ensure!(db::dataset(tx)? == dataset, Conflict::Dataset);
    let Some(miss) = study_store::settled_tactic_root(tx, attempt)? else {
        return Ok(None);
    };
    let feedback = game_tactic_feedback::read(
        tx,
        &miss.card,
        &miss.fen,
        &miss.best,
        &miss.version,
        miss.tried.as_deref(),
    )?;
    Ok(feedback.map(|view| (miss.fen, view)))
}

pub(crate) struct Demonstration(pub(crate) PathBuf);

impl Demonstration {
    pub(crate) async fn execute(&self, key: (String, i64)) -> Result<Vec<u8>> {
        crate::optional_read::read_until(Reader::TacticDemonstration, self.0.clone(), move |db, stopped| {
            demonstration(db, key, stopped)
        }).await
    }
}

fn demonstration(
    db: &mut Connection,
    (dataset, play): (String, i64),
    stopped: &dyn Fn() -> bool,
) -> Result<Option<crate::game_tactic_feedback::Demonstration>> {
    let tx = db.transaction()?;
    ensure!(db::dataset(&tx)? == dataset, Conflict::Dataset);
    let Some((puzzle, version, root, fen)) = crate::full_line_store::settled_feedback_address(&tx, play)? else {
        return Ok(None);
    };
    let proof = game_tactic_feedback::read_demonstration(&tx, &puzzle, &version, &root)?;
    if let Some(proof) = &proof {
        ensure!(proof.moves.len() <= crate::chess::exchanges::MAX_PLIES, Conflict::Attempt);
        crate::study_disclosure::check_tactic_route(
            &tx, &crate::chess::Route { fen, moves: proof.moves.clone() }, stopped,
        )?;
    }
    Ok(proof)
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
        let mut db = Database::predecessor(&path, 97)?;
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
        let mut scores: Vec<crate::tactic_qualification::Root> =
            serde_json::from_str(&db.query_row(
                "SELECT scores FROM game_tactic_feedback WHERE card=?1",
                [&card],
                |row| row.get::<_, String>(0),
            )?)?;
        for root in &mut scores {
            if root.first_move == played || root.first_move == tried {
                root.score = crate::tactic_qualification::Score::Centipawns { white: -700 };
            }
        }
        db.execute(
            "UPDATE game_tactic_feedback SET scores=?1, targets='x', arrows='x' WHERE card=?2",
            params![serde_json::to_string(&scores)?, card],
        )?;
        let dataset = db::dataset(&db)?;
        let mut reader = Database::read_with_busy_timeout(&path, std::time::Duration::ZERO)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "game_tactic_feedback" | "feedback_fixture",
                column_name: "targets" | "arrows", .. } => Authorization::Deny,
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
        // Guard the addressed projection separately from the disclosure
        // resolver. Neither operation gets the other's storage capabilities.
        let saved = |reader: &mut Connection, (dataset, attempt): (String, i64)| {
            saved_feedback(reader, &dataset, attempt).map(|result| result.map(|(_, view)| view))
        };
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
            assert!(saved(&mut reader, key())?.is_none());
            let intent = || AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt,
                action: action.clone(),
            };
            let accepted = serde_json::to_value(review::answer(&mut db, intent())?)?;
            let feedback = serde_json::to_value(saved(&mut reader, key())?)?;
            assert_eq!(feedback["best"], best);
            assert_eq!(feedback["game"]["first_move"], played);
            assert_eq!(feedback["best_score"]["white"], 31);
            assert_eq!(feedback["game_glyphs"][0], "blunder");
            assert_eq!(feedback["submitted_is_game"], expected == Some(played));
            if let Some(move_) = expected {
                first_miss.get_or_insert(attempt);
                if move_ != played {
                    assert_eq!(feedback["tried"]["first_move"], tried);
                } else {
                    assert!(feedback["tried"].is_null());
                }
            } else {
                assert!(feedback["tried"].is_null());
                assert!(feedback.get("targets").is_none() && feedback.get("arrows").is_none());
            }
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, intent())?)?,
                accepted
            );
        }
        let missed = || (dataset.clone(), first_miss.unwrap());
        let before = serde_json::to_value(saved(&mut reader, missed())?)?;
        // Positive control. Indirect reads of retired markup must also fail.
        db.execute_batch(
            "ALTER TABLE game_tactic_feedback RENAME TO feedback_fixture;
             CREATE VIEW game_tactic_feedback AS
             SELECT card,fen,best,version,played,depth,
                    CASE WHEN length(arrows)>0 THEN scores END AS scores
             FROM feedback_fixture;",
        )?;
        let error = saved(&mut reader, missed()).err().expect("markup must be denied");
        assert!(error.to_string().contains("arrows") && error.to_string().contains("prohibited"), "{error}");
        db.execute_batch(
            "DROP VIEW game_tactic_feedback;
             ALTER TABLE feedback_fixture RENAME TO game_tactic_feedback;",
        )?;
        assert_eq!(serde_json::to_value(saved(&mut reader, missed())?)?, before);
        // Replace the projection with an equivalent view that reads Games.
        // The consumer must reject the dependency even if the scores match.
        db.execute_batch(
            "ALTER TABLE game_tactic_feedback RENAME TO feedback_fixture;
             CREATE VIEW game_tactic_feedback AS
             SELECT card,fen,best,version,played,depth,
                    CASE WHEN EXISTS(SELECT id FROM games) THEN scores END AS scores
             FROM feedback_fixture;",
        )?;
        let error = saved(&mut reader, missed())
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
        assert_eq!(serde_json::to_value(saved(&mut reader, missed())?)?, before);
        Ok(())
    }
    #[test]
    fn settled_full_line_compares_its_published_root_after_a_later_miss() -> Result<()> {
        use crate::{
            full_line::{Move, PublishedExercise},
            full_line_store,
            tactic_qualification::{Evidence, Root, Score},
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let fen = chess::fen(&chess::position("")?);
        let exercise = PublishedExercise::from_source(
            "comparison",
            "line",
            "issued".into(),
            chess::Route {
                fen: fen.clone(),
                moves: vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
            },
        )?;
        let tx = db.transaction()?;
        full_line_store::publish(&tx, &exercise)?;
        let card = full_line_store::register_card(&tx, &exercise, "Line")?;
        game_tactic_feedback::publish(
            &tx,
            &card,
            &fen,
            "e2e4",
            "issued",
            "f2f3",
            &Evidence::Evaluated {
                depth: 10,
                engine: "test".into(),
                lines: vec![
                    Root {
                        first_move: "e2e4".into(),
                        score: Score::Centipawns { white: 300 },
                    },
                    Root {
                        first_move: "f2f3".into(),
                        score: Score::Centipawns { white: 200 },
                    },
                ],
            },
        )?;
        tx.commit()?;
        let dataset = db::dataset(&db)?;
        let mut reader = Database::read_with_busy_timeout(&path, std::time::Duration::ZERO)?;
        for (played, expected) in [(Some("f2f3"), true), (Some("g1f3"), false), (None, false)] {
            study_store::issue(&db, Some((&card, "tactic")))?;
            let attempt = study_store::state(&db)?.unwrap();
            let play = full_line_store::for_review(&db, attempt)?.unwrap();
            let key = || (dataset.clone(), attempt);
            let deliver = |db: &mut Connection, step, played: Option<&str>| {
                review::move_full_line(
                    db,
                    Move {
                        dataset: dataset.clone(),
                        play,
                        step,
                        played: played.map(str::to_owned),
                    },
                    review::FullLineSurface::Study,
                )
            };
            assert!(read(&mut reader, key())?.is_none());
            if expected {
                deliver(&mut db, 0, played)?;
            } else {
                deliver(&mut db, 0, Some("e2e4"))?;
                assert!(read(&mut reader, key())?.is_none());
                deliver(&mut db, 2, played)?;
            }
            let feedback = serde_json::to_value(read(&mut reader, key())?)?;
            assert_eq!(feedback["game"]["first_move"], "f2f3");
            assert_eq!(feedback["game_glyphs"][0], "white_better");
            assert_eq!(feedback["submitted_is_game"], expected);
            assert!(feedback.get("targets").is_none() && feedback.get("arrows").is_none());
        }
        study_store::issue(&db, Some((&card, "tactic")))?;
        let attempt = study_store::state(&db)?.unwrap();
        let play = full_line_store::for_review(&db, attempt)?.unwrap();
        let key = || (dataset.clone(), attempt);
        review::move_full_line(
            &mut db,
            Move {
                dataset: dataset.clone(),
                play,
                step: 0,
                played: Some("e2e4".into()),
            },
            review::FullLineSurface::Study,
        )?;
        assert!(read(&mut reader, key())?.is_none());
        review::move_full_line(
            &mut db,
            Move {
                dataset: dataset.clone(),
                play,
                step: 2,
                played: Some("f2f3".into()),
            },
            review::FullLineSurface::Study,
        )?;
        let feedback = serde_json::to_value(read(&mut reader, key())?)?;
        assert_eq!(feedback["game_glyphs"][0], "white_better");
        assert_eq!(
            feedback["submitted_is_game"], false,
            "same UCI on a later ply is a different move"
        );
        assert!(feedback.get("targets").is_none() && feedback.get("arrows").is_none());
        Ok(())
    }
}

#[cfg(test)]
mod retained;
