//! Finite policy recheck of committed missed-capture findings.
use super::{
    Candidate, Evidence, GameTacticQualification, InvalidEvidence, PreparedMaterial, PublicationPermit, catalog,
    checked_position, chess, game_mates, games, params,
    publish_capture_feedback, scores_report_mate, supersede_fork_recheck,
    tactic_qualification,
};
use crate::{
    db::{CAPTURE_ANSWER_SCHEMA, Database},
    queue_store,
    writer::Unavailable,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use std::time::Instant;

pub(super) fn available(db: &Connection) -> Result<bool> {
    Ok(Database::version(db)? >= CAPTURE_ANSWER_SCHEMA)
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

#[cfg(test)]
fn reports_mate(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    if !available(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_answer_recheck
          WHERE game_id=?1 AND ply=?2 AND outcome='mate_precedence')",
        params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) enum RecheckDecision {
    Answers(Vec<String>, Option<games::trends::Motif>),
    Unchanged,
    LearnerMate,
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
    db: &Connection,
    candidate: &Candidate,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<Option<PreparedMaterial>> {
    let board = checked_position(&candidate.work.fen, &candidate.position, &candidate.played)?;
    let saved = saved_evidence(db, candidate)?;
    if let Some(saved) = &saved {
        ensure!(
            serde_json::to_vec(saved)? == serde_json::to_vec(evidence)?,
            InvalidEvidence(anyhow::anyhow!("Saved capture evidence changed"))
        );
    }
    let (_, answers) = tactic_qualification::qualify_capture(
        &board,
        &candidate.roots,
        &candidate.played,
        evidence,
    )
    .map_err(InvalidEvidence)?;
    let learner_mate = scores_report_mate(&board, evidence)
        || ((saved.is_none() || answers.is_some())
            && chess::mates::prove(&board, deadline)
                .map_err(|_| Unavailable)?
                .is_some());
    let decision = if learner_mate {
        RecheckDecision::LearnerMate
    } else if catalog::material_verdict_revision(db, &candidate.work.game, candidate.work.ply)? > 0 {
        return Ok(super::replaced_capture(&board, answers.as_deref(), deadline));
    } else {
        match answers {
            Some(answers) if super::safe_answers(&board, &answers, deadline)? => {
                let opportunity = answers.first()
                    .and_then(|root| super::optional_opportunity(&board, root, deadline));
                RecheckDecision::Answers(answers, opportunity)
            }
            _ => RecheckDecision::Unchanged,
        }
    };
    Ok(Some(PreparedMaterial::CaptureAnswerRecheck(decision)))
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    decision: &RecheckDecision,
    permit: PublicationPermit,
) -> Result<String> {
    let before = tx.total_changes();
    let work = &candidate.work;
    let (outcome, withdrawn, mate_evidence) = match decision {
        RecheckDecision::LearnerMate => (
            "mate_precedence",
            apply_learner_mate(tx, candidate, permit)?,
            Some(serde_json::to_string(evidence)?),
        ),
        RecheckDecision::Answers(answers, _) => (
            match game_mates::material_claim(tx, &work.game, work.ply)? {
                game_mates::MaterialClaim::AwaitingMateAudit
                | game_mates::MaterialClaim::AwaitingCapture => {
                    return Err(super::PendingMateAudit.into());
                }
                game_mates::MaterialClaim::Open => {
                    if game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &candidate.played)? {
                        "kept"
                    } else {
                        apply_qualified(tx, candidate, evidence, answers, permit)?
                    }
                }
                _ => "kept",
            },
            false,
            None,
        ),
        RecheckDecision::Unchanged => ("kept", false, None),
    };
    tx.execute(
        "UPDATE capture_answer_recheck SET outcome=?3,withdrawn=?4,mate_evidence=?5,last_error=NULL
         WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
        params![work.game, work.ply, outcome, withdrawn, mate_evidence],
    )?;
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        "Capture answer recheck exceeds its transaction row budget"
    );
    Ok(outcome.to_owned())
}

fn apply_learner_mate(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    permit: PublicationPermit,
) -> Result<bool> {
    const WITHDRAWAL_WRITES: usize = 16;
    let work = &candidate.work;
    let claim = game_mates::material_claim(tx, &work.game, work.ply)?;
    if claim == game_mates::MaterialClaim::Held {
        return Ok(false);
    }
    let target = catalog::retained_capture_recheck_target(tx, &work.game, work.ply)?;
    let mut withdrawn = false;
    if let Some(target) = target {
        if !target.retired || claim != game_mates::MaterialClaim::Open {
            let budget = catalog::ONLINE_WRITE_LIMIT - WITHDRAWAL_WRITES;
            let cancellation = queue_store::cancellation_write_cost(tx, &target.card, budget)?;
            ensure!(cancellation <= budget, Unavailable);
            if !target.retired
                || (cancellation != 0 && queue_store::cancel_changes_order(tx, &target.card)?)
            {
                permit.require()?;
            }
            if !target.retired {
                withdrawn = catalog::withdraw_game_material_at(tx, &work.game, work.ply)?;
            }
            if cancellation != 0 {
                queue_store::cancel(tx, &target.card)?;
            }
        }
        if claim != game_mates::MaterialClaim::Open {
            game_mates::settle_material_audit(tx, &target.card, "withdrawn")?;
        }
    }
    supersede_fork_recheck(tx, &work.game, work.ply)?;
    Ok(withdrawn)
}

fn apply_qualified(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    answers: &[String],
    permit: PublicationPermit,
) -> Result<&'static str> {
    let work = &candidate.work;
    let target = catalog::retained_capture_recheck_target(tx, &work.game, work.ply)?;
    let predecessor_equivalent: bool = tx.query_row(
        "SELECT outcome='equivalent' FROM capture_qualification WHERE game_id=?1 AND ply=?2",
        params![work.game, work.ply],
        |row| row.get(0),
    )?;
    match &target {
        Some(target) if target.fork => return Ok("kept"),
        Some(target)
            if target.retired
                && !predecessor_equivalent
                && !game_mates::material_audit_withdrew(tx, &target.card)? =>
        {
            return Ok("kept");
        }
        None if !predecessor_equivalent => return Ok("kept"),
        _ => {}
    }

    let reactivating = target.as_ref().is_some_and(|target| target.retired);
    if !reactivating
        && matches!(
            catalog::capture_queue_impact(tx, &work.game, work.ply, Some(answers))?,
            catalog::CaptureQueueImpact::None
        )
    {
        return Ok("kept");
    }
    permit.require()?;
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
        "SELECT unresolved,kept,revised,published,mate_precedence,withdrawn FROM capture_answer_recheck_status WHERE singleton=1",
        [],
        |row| Ok(json!({
            "unresolved":row.get::<_,u64>(0)?,
            "kept":row.get::<_,u64>(1)?,
            "revised":row.get::<_,u64>(2)?,
            "published":row.get::<_,u64>(3)?,
            "mate_precedence":row.get::<_,u64>(4)?,
            "withdrawn":row.get::<_,u64>(5)?,
        })),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tactic_worker_protocol::FindingKind;
    use crate::{
        capture_publication::{self, submit_with_permit, worker_retained_offer},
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
    fn fallback_mate_receipt_withdraws_material_and_governs_later_fork() -> Result<()> {
        const POSITION: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        const GAME_MOVE: &str = "e8e6";
        const CAPTURE: &str = "d8d4";
        let deadline = || capture_publication::test_support::test_deadline();
        let offer = |db: &Connection| -> Result<Work> {
            Ok(serde_json::from_value(
                worker_retained_offer(db, 0)?["work"].clone(),
            )?)
        };
        for (publish_material, pending_mate_audit) in [(true, false), (true, true), (false, false)]
        {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("db");
            let mut db = Database::predecessor(&path, 71)?;
            games::test_puzzle_game(&db, "game", Some("2026-12-06"))?;
            let board = chess::position(POSITION)?;
            let position = chess::position_id(&board);
            db.execute(
                "INSERT INTO missed_captures VALUES ('game',0,?1,?2,json_array(?3),?4,1)",
                params![position, GAME_MOVE, CAPTURE, POSITION],
            )?;
            let predecessor = offer(&db)?;
            let verdict = if publish_material {
                "narrowed"
            } else {
                "equivalent"
            };
            db.execute(
                "UPDATE capture_qualification SET outcome=?1,evidence='null'",
                [verdict],
            )?;
            let card = chess::id(&["game-puzzle-v1", "game", "0"]);
            let old_receipt = if publish_material {
                let tx = db.transaction()?;
                catalog::qualify_game_tactic(
                    &tx,
                    "game",
                    0,
                    POSITION,
                    GAME_MOVE,
                    Some(&[CAPTURE.into()]),
                )?;
                tx.commit()?;
                study_store::issue(&db, Some((&card, "tactic")))?;
                let dataset = crate::db::dataset(&db)?;
                let attempt = study_store::state(&db)?.unwrap();
                let intent = AnswerIntentV1 {
                    dataset: dataset.clone(),
                    attempt,
                    action: AnswerAction::Play(GAME_MOVE.into()),
                };
                let mut receipt = serde_json::to_value(review::answer(&mut db, intent)?)?;
                // The predecessor never projected the correction extension.
                receipt.as_object_mut().unwrap().remove("correction");
                assert_eq!(receipt["rating"], "Again");
                assert!(queue_store::cancel_changes_order(&db, &card)?);
                if pending_mate_audit {
                    catalog::retire_unverified_game_tactic(&db, &card)?;
                    db.execute("INSERT INTO game_mate_audit(card) VALUES (?1)", [&card])?;
                }
                Some((dataset, attempt, receipt))
            } else {
                None
            };
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            let released = publish_material && !pending_mate_audit;
            let recheck = offer(&db)?;
            assert!(
                !worker_retained_offer(&db, 0)?
                    .as_object()
                    .unwrap()
                    .contains_key("evidence")
            );
            let mut evidence =
                capture_publication::test_support::fixture_evidence(&recheck, CAPTURE)?;
            let Evidence::Evaluated { lines, .. } = &mut evidence else {
                unreachable!()
            };
            lines[0].score = Score::Mate {
                winner: crate::tactic_worker_protocol::Side::Black,
                moves: 4,
            };
            if released {
                let prepared = capture_publication::prepare_submission(
                    &db,
                    &recheck,
                    &evidence,
                    &[],
                    deadline(),
                )?;
                let failure = submit_with_permit(
                    &mut db,
                    &recheck,
                    &evidence,
                    prepared,
                    deadline(),
                    PublicationPermit::Probe,
                );
                assert!(failure.is_err());
                assert!(!reports_mate(&db, "game", 0)?);
                assert!(!catalog::retired_game_tactic(&db, &card)?);
            }
            assert_eq!(
                capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                "mate_precedence"
            );
            assert_eq!(status(&db)?.unwrap()["mate_precedence"], 1);
            assert_eq!(status(&db)?.unwrap()["withdrawn"], u64::from(released));
            let total_changes = db.total_changes();
            assert_eq!(
                capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                "mate_precedence"
            );
            assert_eq!(
                capture_publication::submit(&mut db, &predecessor, &evidence, deadline())?,
                verdict
            );
            assert_eq!(db.total_changes(), total_changes);
            let saved: String =
                db.query_row("SELECT evidence FROM capture_qualification", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(saved, "null");
            let saved_mate: String = db.query_row(
                "SELECT mate_evidence FROM capture_answer_recheck",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<Value>(&saved_mate)?,
                serde_json::to_value(&evidence)?
            );
            if let Some((dataset, attempt, receipt)) = old_receipt {
                assert!(catalog::retired_game_tactic(&db, &card)?);
                assert!(!queue_store::cancel_changes_order(&db, &card)?);
                let intent = AnswerIntentV1 {
                    dataset,
                    attempt,
                    action: AnswerAction::Play(GAME_MOVE.into()),
                };
                assert_eq!(
                    serde_json::to_value(review::answer(&mut db, intent)?)?,
                    receipt
                );
            }
            if pending_mate_audit {
                assert!(game_mates::material_audit_withdrew(&db, &card)?);
            }

            let roots = chess::forks::roots(&board, deadline())?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES('game',0,1,?1,?2,?3,?4)",
                params![position, GAME_MOVE, POSITION, serde_json::to_string(&roots)?],
            )?;
            let fork = offer(&db)?;
            assert_eq!(fork.kind, FindingKind::Fork);
            let fork_evidence = capture_publication::test_support::fixture_evidence(&fork, "d8h4")?;
            assert_eq!(
                capture_publication::submit(&mut db, &fork, &fork_evidence, deadline())?,
                "best_outside_candidates"
            );
            assert!(catalog::tactics(&db, "")?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn fallback_local_mate_leaves_an_already_published_mate_eligible() -> Result<()> {
        const POSITION: &str = "6k1/5ppp/8/8/n7/8/8/R3R1K1 w - - 0 1";
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let db = Database::predecessor(&path, 71)?;
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[FEN \"{POSITION}\"]\n\n1. Kf2 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let game = game.game.id;
        let board = chess::position(POSITION)?;
        db.execute(
            "INSERT INTO missed_captures VALUES (?1,0,?2,'g1f2',json_array('a1a4'),?3,1)",
            params![game, chess::position_id(&board), POSITION],
        )?;
        db.execute(
            "UPDATE capture_qualification SET outcome='equivalent',evidence='null'",
            [],
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','mate_audit','queued')", [])?;
        let scan = db.last_insert_rowid();
        crate::game_pipeline::tests::run_mate_scan(&mut db, &game, scan)?;
        assert_eq!(catalog::tactics(&db, "")?[0].route.moves, ["e1e8"]);
        let offered = worker_retained_offer(&db, 0)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        assert!(offered.get("evidence").is_none());
        let input = capture_publication::test_support::fixture_evidence(&work, "a1a4")?;
        assert!(!scores_report_mate(&board, &input));
        assert_eq!(
            capture_publication::submit(
                &mut db,
                &work,
                &input,
                capture_publication::test_support::test_deadline()
            )?,
            "mate_precedence"
        );
        assert!(reports_mate(&db, &game, 0)?);
        assert_eq!(status(&db)?.unwrap()["withdrawn"], 0);
        let cards = catalog::tactics(&db, "")?;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].route.moves, ["e1e8"]);
        Ok(())
    }

    #[test]
    fn schema_71_recheck_preserves_receipts_and_permanent_study_holds() -> Result<()> {
        for (hold, mate_first, recheck_first, already_current, saved_fork_mate) in [
            (false, false, false, false, false),
            (true, false, false, false, false),
            (false, true, false, false, false),
            (false, false, true, false, false),
            (false, false, false, true, false),
            (false, true, false, false, true),
            (false, false, true, false, true),
        ] {
            let missing_evidence = hold || (mate_first || recheck_first) && !saved_fork_mate;
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("db");
            let mut db = Database::predecessor(&path, 71)?;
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
            let saved = if missing_evidence { "null" } else { &encoded };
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
            let mut receipt = serde_json::to_value(review::answer(&mut db, old())?)?;
            // The predecessor never projected the correction extension.
            receipt.as_object_mut().unwrap().remove("correction");
            assert_eq!(receipt["rating"], "Again");
            if hold {
                queue_store::hold_card(&db, &card, "tactic", None)?;
                queue_store::cancel(&db, &card)?;
            }
            if mate_first || recheck_first {
                catalog::retire_unverified_game_tactic(&db, &card)?;
                db.execute("INSERT INTO game_mate_audit(card) VALUES (?1)", [&card])?;
            }
            if saved_fork_mate {
                let mut fork_evidence: Evidence = serde_json::from_str(&encoded)?;
                let Evidence::Evaluated { lines, .. } = &mut fork_evidence else {
                    unreachable!()
                };
                lines[0].score = Score::Mate {
                    winner: crate::tactic_worker_protocol::Side::White,
                    moves: 3,
                };
                let fork_roots = [chess::forks::ForkRoot {
                    movement: "c3b5".into(),
                    piece: chess::forks::ForkPiece::Knight,
                    targets: ["a7".into(), "c7".into()],
                }];
                db.execute(
                    "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,evidence,learner_mate)
                     VALUES(?1,0,1,?2,?3,?4,?5,'best_outside_candidates',?6,0)",
                    params![game, chess::position_id(&board), PLAYED, FEN, serde_json::to_string(&fork_roots)?, serde_json::to_string(&fork_evidence)?],
                )?;
            }
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            let deadline = || Instant::now() + Duration::from_secs(5);
            let offered = worker_retained_offer(&db, 0)?;
            let recheck: Work = serde_json::from_value(offered["work"].clone())?;
            assert_ne!(recheck.token, original.token);
            if missing_evidence {
                assert!(offered.get("evidence").is_none());
                capture_publication::retry(&mut db, &recheck, Failure::Busy, 0, deadline())?;
                assert!(worker_retained_offer(&db, 0)?["work"].is_null());
                assert_eq!(worker_retained_offer(&db, 60)?["work"]["token"], recheck.token);
            } else {
                assert_eq!(offered["evidence"], serde_json::to_value(&evidence)?);
            }

            assert_eq!(
                capture_publication::submit(&mut db, &original, &evidence, deadline())?,
                "narrowed"
            );
            let settle_mate_audit = |db: &mut Connection| -> Result<()> {
                let tx = db.transaction()?;
                let safety = capture_publication::prepare_material_audit_safety(
                    &tx, &game, 0, Instant::now() + std::time::Duration::from_secs(5),
                )?;
                capture_publication::finish_material_audit(&tx, &game, 0, None, safety.as_ref())?;
                tx.commit()?;
                assert!(game_mates::material_audit_withdrew(db, &card)?);
                Ok(())
            };
            if recheck_first {
                let error = capture_publication::submit(&mut db, &recheck, &evidence, deadline())
                    .expect_err("pending mate audit must not finish the recheck");
                assert!(error.is::<super::super::PendingMateAudit>());
                assert_eq!(status(&db)?.unwrap()["unresolved"], 1);
            }
            if mate_first || recheck_first {
                settle_mate_audit(&mut db)?;
            }
            if saved_fork_mate {
                assert_eq!(
                    capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                    "kept"
                );
                assert_eq!(status(&db)?.unwrap()["kept"], 1);
                assert!(catalog::retired_game_tactic(&db, &card)?);
            } else if already_current {
                let tx = db.transaction()?;
                let answers = [BEST.to_owned(), OTHER.to_owned()];
                assert!(matches!(
                    catalog::qualify_game_tactic(&tx, &game, 0, FEN, PLAYED, Some(&answers))?,
                    GameTacticQualification::Revised
                ));
                publish_capture_feedback(&tx, &card, FEN, &answers, PLAYED, &evidence)?;
                tx.commit()?;
                let prepared = capture_publication::prepare_submission(
                    &db,
                    &recheck,
                    &evidence,
                    &[],
                    deadline(),
                )?;
                assert_eq!(
                    submit_with_permit(
                        &mut db,
                        &recheck,
                        &evidence,
                        prepared,
                        deadline(),
                        PublicationPermit::Probe
                    )?,
                    "kept"
                );
                assert_eq!(status(&db)?.unwrap()["kept"], 1);
            } else {
                let prepared = capture_publication::prepare_submission(
                    &db,
                    &recheck,
                    &evidence,
                    &[],
                    deadline(),
                )?;
                let rejected = submit_with_permit(
                    &mut db,
                    &recheck,
                    &evidence,
                    prepared,
                    deadline(),
                    PublicationPermit::Probe,
                );
                assert!(rejected.is_err());
                assert_eq!(status(&db)?.unwrap()["unresolved"], 1);
                let before: String =
                    db.query_row("SELECT answers FROM cards WHERE id=?1", [&card], |row| {
                        row.get(0)
                    })?;
                assert_eq!(serde_json::from_str::<Value>(&before)?, json!([BEST]));

                assert_eq!(
                    capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                    "revised"
                );
                assert_eq!(
                    capture_publication::submit(&mut db, &recheck, &evidence, deadline())?,
                    "revised"
                );
                assert_eq!(status(&db)?.unwrap()["revised"], 1);
                assert!(!catalog::retired_game_tactic(&db, &card)?);
            }
            assert!(worker_retained_offer(&db, 60)?["work"].is_null());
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
            let expected = if saved_fork_mate {
                json!([BEST])
            } else {
                json!([BEST, OTHER])
            };
            assert_eq!(serde_json::from_str::<Value>(&answers)?, expected);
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
