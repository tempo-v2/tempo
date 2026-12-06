//! Finite policy recheck of committed missed-capture findings.
use super::{
    Candidate, Evidence, GameTacticQualification, InvalidEvidence, PreparedMaterial, catalog,
    checked_position, chess, fork_reports_mate, game_mates, games, params,
    publish_capture_feedback, tactic_qualification,
};
use crate::{db::Database, writer::Unavailable};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use std::time::Instant;

pub(super) fn available(db: &Connection) -> Result<bool> {
    Ok(Database::version(db)? >= 71)
}

pub(super) fn state(db: &Connection, game: &str, ply: usize) -> Result<Option<Option<String>>> {
    if !available(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT outcome FROM capture_answer_recheck WHERE game_id=?1 AND ply=?2",
            params![game, ply],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn saved_evidence(db: &Connection, candidate: &Candidate) -> Result<Option<Evidence>> {
    if !candidate.capture_answer_recheck {
        return Ok(None);
    }
    let encoded: Option<String> = db
        .query_row(
            "SELECT evidence FROM capture_qualification WHERE game_id=?1 AND ply=?2
         AND octet_length(evidence)<=65536",
            params![candidate.work.game, candidate.work.ply],
            |row| row.get(0),
        )
        .optional()?;
    let Some(evidence) = encoded.and_then(|value| serde_json::from_str(&value).ok()) else {
        return Ok(None);
    };
    let board = checked_position(&candidate.work.fen, &candidate.position, &candidate.played)?;
    let legal = chess::legal(&board);
    Ok(
        tactic_qualification::validated_roots(&board, &legal, candidate.work.depth, &evidence)
            .is_ok()
            .then_some(evidence),
    )
}

pub(super) fn prepare(
    candidate: &Candidate,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<PreparedMaterial> {
    let board = checked_position(&candidate.work.fen, &candidate.position, &candidate.played)?;
    let (_, mut answers) = tactic_qualification::qualify_capture(
        &board,
        &candidate.roots,
        &candidate.played,
        evidence,
    )
    .map_err(InvalidEvidence)?;
    if answers.is_some()
        && chess::mates::prove(&board, deadline)
            .map_err(|_| Unavailable)?
            .is_some()
    {
        answers = None;
    }
    Ok(PreparedMaterial::CaptureAnswerRecheck(answers))
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    answers: Option<&[String]>,
    admit: &mut impl FnMut(&Transaction<'_>) -> Result<()>,
) -> Result<String> {
    let before = tx.total_changes();
    let work = &candidate.work;
    let outcome = match answers {
        Some(answers)
            if game_mates::material_claim(tx, &work.game, work.ply)?
                == game_mates::MaterialClaim::Open
                && !fork_reports_mate(tx, &work.game, work.ply)? =>
        {
            apply_qualified(tx, candidate, evidence, answers, admit)?
        }
        _ => "kept",
    };
    tx.execute(
        "UPDATE capture_answer_recheck SET outcome=?3,last_error=NULL
         WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
        params![work.game, work.ply, outcome],
    )?;
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        "Capture answer recheck exceeds its transaction row budget"
    );
    Ok(outcome.to_owned())
}

fn apply_qualified(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    answers: &[String],
    admit: &mut impl FnMut(&Transaction<'_>) -> Result<()>,
) -> Result<&'static str> {
    let work = &candidate.work;
    let target = catalog::retained_capture_recheck_target(tx, &work.game, work.ply)?;
    let predecessor_equivalent: bool = tx.query_row(
        "SELECT outcome='equivalent' FROM capture_qualification WHERE game_id=?1 AND ply=?2",
        params![work.game, work.ply],
        |row| row.get(0),
    )?;
    if target
        .as_ref()
        .is_some_and(|target| target.fork || (target.retired && !predecessor_equivalent))
        || (target.is_none() && !predecessor_equivalent)
    {
        return Ok("kept");
    }

    admit(tx)?;
    let outcome = catalog::qualify_game_tactic(
        tx,
        &work.game,
        work.ply,
        &work.fen,
        &candidate.played,
        Some(answers),
    )?;
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    let reactivated = if let Some(target) = target.filter(|target| target.retired) {
        catalog::release_retained_game_tactic(tx, &target.card)?;
        true
    } else {
        false
    };
    let label = match outcome {
        GameTacticQualification::Published => "published",
        GameTacticQualification::Revised | GameTacticQualification::Narrowed => "revised",
        GameTacticQualification::Kept if reactivated => "revised",
        GameTacticQualification::Kept => return Ok("kept"),
        _ => anyhow::bail!("Unexpected missed-capture recheck settlement"),
    };
    publish_capture_feedback(tx, &card, &work.fen, answers, &candidate.played, evidence)?;
    catalog::publish_game_puzzle_day(tx, &card, games::archived_source_day(tx, &work.game)?)?;
    Ok(label)
}

pub(super) fn status(db: &Connection) -> Result<Option<Value>> {
    if !available(db)? {
        return Ok(None);
    }
    Ok(Some(db.query_row(
        "SELECT unresolved,kept,revised,published FROM capture_answer_recheck_status WHERE singleton=1",
        [],
        |row| Ok(json!({
            "unresolved":row.get::<_,u64>(0)?,
            "kept":row.get::<_,u64>(1)?,
            "revised":row.get::<_,u64>(2)?,
            "published":row.get::<_,u64>(3)?,
        })),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capture_publication::{self, submit_with_admission, worker_offer},
        catalog::TacticInput,
        queue_store, review,
        study::{AnswerAction, AnswerIntentV1},
        study_store,
        tactic_worker_protocol::{Failure, Root, Score, Work},
    };
    use std::time::Duration;

    const FEN: &str = "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28";
    const BEST: &str = "f1h3";
    const OTHER: &str = "d3h3";
    const PLAYED: &str = "d2d1";

    #[test]
    fn schema_70_recheck_preserves_receipts_and_permanent_study_holds() -> Result<()> {
        for hold in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("db");
            let mut db = Database::predecessor(&path, 70)?;
            let pgn = format!(
                "[White \"Learner\"]\n[Black \"Other\"]\n[Date \"2026.12.06\"]\n[FEN \"{FEN}\"]\n\n28. Kd1 0-1"
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let game = game.game.id;
            let board = chess::position(FEN)?;
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,?3,?4,?5,1)",
                params![
                    game,
                    chess::position_id(&board),
                    PLAYED,
                    json!([BEST, OTHER]).to_string(),
                    FEN
                ],
            )?;
            let original = capture_publication::next(&db, 0)?.unwrap();
            let mut lines: Vec<_> = chess::legal(&board)
                .into_iter()
                .map(|first_move| {
                    let white = match first_move.as_str() {
                        BEST => 652,
                        OTHER => 573,
                        _ => -600,
                    };
                    Root {
                        first_move,
                        score: Score::Centipawns { white },
                    }
                })
                .collect();
            lines.sort_by_key(|root| {
                std::cmp::Reverse(root.score.order(crate::tactic_worker_protocol::Side::White))
            });
            let evidence = Evidence::Evaluated {
                engine: "Stockfish 19".into(),
                depth: original.depth,
                lines,
            };
            let encoded = serde_json::to_string(&evidence)?;
            let saved = if hold { "null" } else { &encoded };
            db.execute(
                "UPDATE capture_qualification SET outcome='narrowed',evidence=?2 WHERE game_id=?1 AND ply=0",
                params![game, saved],
            )?;
            let plan = catalog::prepare_tactic(TacticInput {
                name: "Missed capture",
                route: &chess::Route {
                    fen: FEN.into(),
                    moves: vec![BEST.into()],
                },
                answers: &[BEST.into()],
                source: Some((&game, 0, PLAYED)),
            })?;
            catalog::apply_tactic(&db, &plan)?;
            let card = chess::id(&["game-puzzle-v1", &game, "0"]);
            study_store::issue(&db, Some((&card, "tactic")))?;
            let dataset = crate::db::dataset(&db)?;
            let attempt = study_store::state(&db)?.unwrap();
            let old = || AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt,
                action: AnswerAction::Play(OTHER.into()),
            };
            let receipt = serde_json::to_value(review::answer(&mut db, old())?)?;
            assert_eq!(receipt["rating"], "Again");
            if hold {
                queue_store::hold_card(&db, &card, "tactic", None)?;
                queue_store::cancel(&db, &card)?;
            }
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            let deadline = || Instant::now() + Duration::from_secs(5);
            let offered = worker_offer(&db, 0)?;
            let recheck: Work = serde_json::from_value(offered["work"].clone())?;
            assert_ne!(recheck.token, original.token);
            if hold {
                assert!(offered.get("evidence").is_none());
                capture_publication::retry(&mut db, &recheck, Failure::Busy, 0, deadline())?;
                assert!(worker_offer(&db, 0)?["work"].is_null());
                assert_eq!(worker_offer(&db, 60)?["work"]["token"], recheck.token);
            } else {
                assert_eq!(offered["evidence"], serde_json::to_value(&evidence)?);
            }

            assert_eq!(
                capture_publication::submit(&mut db, &original, &evidence, deadline())?,
                "narrowed"
            );
            let prepared =
                capture_publication::prepare_submission(&db, &recheck, &evidence, &[], deadline())?;
            let rejected =
                submit_with_admission(&mut db, &recheck, &evidence, prepared, deadline(), |_| {
                    anyhow::bail!("Publication admission failed")
                });
            assert!(rejected.is_err());
            assert_eq!(status(&db)?.unwrap()["unresolved"], 1);
            let addresses = || {
                db.query_row("SELECT answers FROM cards WHERE id=?1", [&card], |row| {
                    row.get::<_, String>(0)
                })
            };
            assert_eq!(serde_json::from_str::<Value>(&addresses()?)?, json!([BEST]));

            assert_eq!(
                capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                "revised"
            );
            assert_eq!(
                capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                "revised"
            );
            assert_eq!(status(&db)?.unwrap()["revised"], 1);
            assert!(worker_offer(&db, 60)?["work"].is_null());
            assert_eq!(
                db.query_row(
                    "SELECT evidence FROM capture_qualification WHERE game_id=?1",
                    [&game],
                    |row| row.get::<_, String>(0)
                )?,
                saved
            );
            let answers: String =
                db.query_row("SELECT answers FROM cards WHERE id=?1", [&card], |row| {
                    row.get(0)
                })?;
            assert_eq!(
                serde_json::from_str::<Value>(&answers)?,
                json!([BEST, OTHER])
            );
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, old())?)?,
                receipt
            );
            if hold {
                assert!(matches!(
                    queue_store::admit_repeat(&db, &card, attempt, chrono::Utc::now().timestamp())?,
                    queue_store::RepeatOutcome::None
                ));
                assert!(db.query_row(
                    "SELECT until_day IS NULL FROM study_card_holds WHERE card=?1",
                    [&card],
                    |row| row.get::<_, bool>(0)
                )?);
            }
        }
        Ok(())
    }
}
