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
        daily_store::order::prepare_test_sources(&mut db, now)?;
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
            daily_store::order::prepare_test_sources(&mut db, now)?;
            let next = review::next(&mut db, Next { after:Some(previous), dataset:Some(dataset.clone()) })?.context("other ready card")?;
            let target = study_store::test_attempt_card(&db, next.attempt)?;
            assert_ne!(target, card, "recall cannot issue before three other completions");
            review::answer(&mut db, AnswerIntentV1 { attempt:next.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
            previous = next.attempt;
        }
        daily_store::order::prepare_test(&mut db, now)?;
        daily_store::order::prepare_test_sources(&mut db, now)?;
        let request = Next { after:Some(previous), dataset:Some(dataset.clone()) };
        let next = if captured_source { review::next_requested(&mut db, (request,Some(queue_store::TacticSource::Captured)))? } else { review::next(&mut db, request)? }.context("spaced recall must be offered")?;
        assert_eq!(study_store::test_attempt_card(&db, next.attempt)?, card);
        let Activity::FullLine { puzzle, .. } = next.activity else { anyhow::bail!("recall must use full line") };
        for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
            review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
        }
        assert!(capture_recall::get(&db, &card)?.is_none(), "exact successful recall clears obligation");
        assert!(crate::db::prior_review(&db, &card)?.is_some(), "only confirmed recall starts FSRS");
        // A later normal review must bind the affirmative confirmation at
        // issuance and continue scheduling after an independent blind solve.
        let later = now + 30 * 86_400;
        daily_store::prepare_test_day(&mut db, later)?;
        let mut after = next.attempt;
        let mut reviewed = false;
        for _ in 0..10 {
            daily_store::order::prepare_test(&mut db, later)?;
            daily_store::order::prepare_test_sources(&mut db, later)?;
            let offered = review::next_at(&mut db, Next { after:Some(after), dataset:Some(dataset.clone()) }, later)?.context("later due review")?;
            let selected = study_store::test_attempt_card(&db, offered.attempt)?;
            after = offered.attempt;
            if selected == card {
                let Activity::FullLine { puzzle, .. } = offered.activity else { anyhow::bail!("captured review must use full line") };
                assert!(capture_recall::issued_confirmation_is_current(&db, offered.attempt, &card, &obligation.version)?);
                let before_later = crate::db::prior_review(&db, &card)?.unwrap().last_at;
                if captured_source {
                    let basis = crate::opening_retry::completion_basis(&db)?;
                    assert!(capture_recall::create_confirmation(&db, &card, &obligation.version, basis, 3)?);
                    let newer = capture_recall::get(&db, &card)?.unwrap();
                    queue_store::sync_capture_recall(&db, &capture_recall::queue_availability(&newer), true)?;
                }
                for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
                    review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, later)?;
                }
                if captured_source {
                    assert_eq!(crate::db::prior_review(&db, &card)?.unwrap().last_at, before_later, "an older issued review cannot advance a newer obligation");
                    assert!(capture_recall::get(&db, &card)?.is_some(), "newer obligation survives the older answer");
                } else {
                    assert_eq!(crate::db::prior_review(&db, &card)?.unwrap().last_at, later);
                }
                reviewed = true;
                break;
            }
            review::answer(&mut db, AnswerIntentV1 { attempt:offered.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
        }
        assert!(reviewed, "confirmed capture must return for its normal review");
    }
    Ok(())
}

#[test]
fn retained_unbound_captured_attempt_cannot_schedule_or_clear_newer_work() -> Result<()> {
    for state in ["unscanned", "enrolled", "confirmed_then_new_miss"] {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join(format!("retained-{state}.sqlite3")))?;
        let now = Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let dataset = crate::db::dataset(&db)?;
        let command = tactic_capture::Command::<tactic_import::Input> {
            dataset: dataset.clone(), request: "00000000-0000-4000-8000-000000000004".into(),
            input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
        };
        let key = command.key("capture-pgn-v1")?;
        let plan = tactic_import::fixture(command.input)?;
        let accepted = key.apply_with(&mut db, &plan, |tx, card| queue_store::prepend_capture(tx, card, now))?;
        let card = accepted["id"].as_str().context("captured card")?.to_owned();
        daily_store::order::prepare_test(&mut db, now)?;
        let first = review::next(&mut db, Next { after: None, dataset: None })?.context("retained attempt")?;
        let Activity::FullLine { puzzle, .. } = first.activity else { anyhow::bail!("capture must use full line") };
        // A predecessor attempt has no issued Learning token.
        db.execute("DELETE FROM capture_recall_issued WHERE attempt=?1", [first.attempt])?;
        let initial = capture_recall::get(&db, &card)?.unwrap();
        if state == "unscanned" {
            db.execute("DELETE FROM capture_recall WHERE card=?1", [&card])?;
        } else if state == "confirmed_then_new_miss" {
            let confirmed = capture_recall::begin_confirmation(&db, &initial, 0, 3)?.unwrap();
            assert!(capture_recall::complete(&db, &confirmed)?);
            assert!(capture_recall::create_confirmation(&db, &card, &confirmed.version, 0, 3)?);
        }
        let before = capture_recall::get(&db, &card)?.map(|value| value.generation);
        for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
            let request = full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) };
            let reply = review::move_full_line_at(&mut db, request, review::FullLineSurface::Study, now)?;
            if step == 2 { assert!(matches!(reply.view.result.unwrap().rating, Rating::Good)); }
        }
        assert!(crate::db::prior_review(&db, &card)?.is_none(), "{state}: retained answer cannot schedule FSRS");
        assert_eq!(capture_recall::get(&db, &card)?.map(|value| value.generation), before, "{state}: newer work survives");
        let replay = review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:2, played:Some("h4h5".into()) }, review::FullLineSurface::Study, now)?;
        assert!(matches!(replay.view.result.unwrap().rating, Rating::Good));
        assert!(crate::db::prior_review(&db, &card)?.is_none(), "{state}: replay cannot schedule");
    }
    Ok(())
}

#[test]
fn unrelated_unbound_imported_tactic_keeps_normal_grade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ordinary-full-line.sqlite3");
    let mut db = Database::init(&path)?;
    let now = Utc::now().timestamp();
    let input = serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?;
    let plan = tactic_import::fixture(input)?;
    let tx = db.transaction()?;
    let puzzle = plan.publish(&tx)?;
    tactic_capture::bind_solution(&tx, &puzzle)?;
    tx.commit()?;
    assert_eq!(crate::catalog::capture_intake_fact(&db, &puzzle.id)?, crate::catalog::CaptureIntakeFact::Other);
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    daily_store::order::prepare_test(&mut db, now)?;
    let dataset = crate::db::dataset(&db)?;
    // Fresh connection ensures preparation-time SQL authorization is applied.
    drop(db);
    let mut db = Database::open(&path)?;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "capture_recall" | "capture_recall_confirmed" | "capture_recall_confirmed_issued" | "capture_recall_issued" | "capture_recall_epoch" | "capture_recall_backfill_pending" | "capture_recall_backfill_state") => {
                eprintln!("Forbidden {table_name} access via {:?}", context.accessor);
                Authorization::Deny
            },
        _ => Authorization::Allow,
    }));
    eprintln!("denial probe: issuing ordinary puzzle");
    let issued = review::next(&mut db, Next { after:None, dataset:None })?.context("ordinary puzzle")?;
    assert_eq!(study_store::test_attempt_card(&db, issued.attempt)?, puzzle.id);
    let Activity::FullLine { puzzle: line, .. } = issued.activity else { anyhow::bail!("expected full line") };
    for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
        eprintln!("denial probe: accepting step {step}");
        review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:line.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
    }
    review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:line.play, step:2, played:Some("h4h5".into()) }, review::FullLineSurface::Study, now)?;
    assert!(crate::db::prior_review(&db, &puzzle.id)?.is_some(), "unrelated imported tactic keeps normal FSRS grading");
    Ok(())
}
