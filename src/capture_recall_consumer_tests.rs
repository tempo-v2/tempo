//! End-to-end regressions through the real Study and Captured consumers.
use anyhow::{Context, Result};
use chrono::Utc;
use crate::{capture_recall, chess, daily_store, db::Database, full_line, learning::Rating,
    queue_store, review, study::{Activity, AnswerAction, AnswerIntentV1, Next},
    study_store, tactic_capture, tactic_import};

#[test]
fn captured_introduction_requires_spaced_recall_through_both_consumers() -> Result<()> {
    for captured_source in [false, true] {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("recall.sqlite3"))?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for id in ["other-a", "other-b", "other-c"] {
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (id, &fen))?;
            db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,?2,?3)", (id, now-172800, now-86400))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let dataset = crate::db::dataset(&db)?;
        let command = tactic_capture::Command::<tactic_import::Input> {
            dataset: dataset.clone(), request: "00000000-0000-4000-8000-000000000001".into(),
            input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
        };
        let key = command.key("capture-pgn-v1")?;
        let plan = tactic_import::fixture(command.input)?;
        let accepted = key.apply_with(&mut db, &plan, |tx, card| queue_store::prepend_capture(tx, card, now))?;
        let card = accepted["id"].as_str().context("captured card")?.to_owned();
        daily_store::order::prepare_test(&mut db, now)?;
        let first = review::next(&mut db, Next { after: None, dataset: None })?.context("capture introduction")?;
        assert_eq!(study_store::test_attempt_card(&db, first.attempt)?, card);
        let Activity::FullLine { puzzle, .. } = first.activity else { anyhow::bail!("capture must use full line") };
        for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
            let reply = review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
            if step == 2 { assert!(matches!(reply.view.result.unwrap().rating, Rating::Good)); }
        }
        assert!(crate::db::prior_review(&db, &card)?.is_none(), "introduction cannot start FSRS");
        let obligation = capture_recall::get(&db, &card)?.context("recall obligation")?;
        db.execute("UPDATE capture_recall SET required=3 WHERE generation=?1", [obligation.generation])?;
        let obligation = capture_recall::get(&db, &card)?.unwrap();
        queue_store::sync_capture_recall(&db, &capture_recall::queue_availability(&obligation), true)?;
        let mut previous = first.attempt;
        for _ in 0..3 {
            daily_store::order::prepare_test(&mut db, now)?;
            let next = review::next(&mut db, Next { after:Some(previous), dataset:Some(dataset.clone()) })?.context("other ready card")?;
            let target = study_store::test_attempt_card(&db, next.attempt)?;
            assert_ne!(target, card, "recall cannot issue before three other completions");
            review::answer(&mut db, AnswerIntentV1 { attempt:next.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
            previous = next.attempt;
        }
        daily_store::order::prepare_test(&mut db, now)?;
        let request = Next { after:Some(previous), dataset:Some(dataset.clone()) };
        let next = if captured_source { review::next_requested(&mut db, (request,Some(queue_store::TacticSource::Captured)))? } else { review::next(&mut db, request)? }.context("spaced recall must be offered")?;
        assert_eq!(study_store::test_attempt_card(&db, next.attempt)?, card);
        let Activity::FullLine { puzzle, .. } = next.activity else { anyhow::bail!("recall must use full line") };
        for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
            review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
        }
        assert!(capture_recall::get(&db, &card)?.is_none(), "exact successful recall clears obligation");
        assert!(crate::db::prior_review(&db, &card)?.is_some(), "only confirmed recall starts FSRS");
    }
    Ok(())
}
