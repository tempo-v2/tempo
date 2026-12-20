//! End-to-end regressions through the real Study and Captured consumers.
use anyhow::{Context, Result};
use chrono::Utc;
use crate::{capture_recall, chess, daily_store, db::Database, full_line, learning::Rating,
    queue_store, review, study::{Activity, AnswerAction, AnswerIntentV1, Next},
    study_store, tactic_capture, tactic_import};

#[test]
fn captured_introduction_requires_spaced_recall_through_both_consumers() -> Result<()> {
    for (captured_source, failure) in [(false, None), (true, None), (false, Some(false)), (true, Some(true))] {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("recall.sqlite3"))?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for id in ["other-a", "other-b", "other-c", "other-d", "other-e", "other-f"] {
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
        let next = if let Some(reveal) = failure {
            let Activity::FullLine { puzzle, .. } = next.activity else { anyhow::bail!("recall must use full line") };
            let failed = review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:0, played:if reveal { None } else { Some("a2a3".into()) } }, review::FullLineSurface::Study, now)?;
            assert!(matches!(failed.view.result.unwrap().rating, Rating::Again));
            assert!(crate::db::prior_review(&db, &card)?.is_none());
            let restarted = capture_recall::get(&db, &card)?.context("restart obligation")?;
            assert_ne!(restarted.generation, obligation.generation);
            db.execute("UPDATE capture_recall SET required=3 WHERE generation=?1", [restarted.generation])?;
            let restarted = capture_recall::get(&db, &card)?.unwrap();
            queue_store::sync_capture_recall(&db, &capture_recall::queue_availability(&restarted), true)?;
            let mut prior = next.attempt;
            for _ in 0..3 {
                daily_store::order::prepare_test(&mut db, now)?;
                daily_store::order::prepare_test_sources(&mut db, now)?;
                let other = review::next(&mut db, Next { after:Some(prior), dataset:Some(dataset.clone()) })?.context("other card after failed recall")?;
                assert_ne!(study_store::test_attempt_card(&db, other.attempt)?, card);
                review::answer(&mut db, AnswerIntentV1 { attempt:other.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
                prior = other.attempt;
            }
            daily_store::order::prepare_test(&mut db, now)?;
            daily_store::order::prepare_test_sources(&mut db, now)?;
            let request = Next { after:Some(prior), dataset:Some(dataset.clone()) };
            let again = if captured_source { review::next_requested(&mut db, (request,Some(queue_store::TacticSource::Captured)))? } else { review::next(&mut db, request)? }.context("restarted recall")?;
            assert_eq!(study_store::test_attempt_card(&db, again.attempt)?, card);
            again
        } else { next };
        let Activity::FullLine { puzzle, .. } = next.activity else { anyhow::bail!("recall must use full line") };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        if failure.is_none() && captured_source {
            db.execute("DELETE FROM queue_capture_recall WHERE card=?1", [&card])?;
        } else if failure.is_none() {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Update { table_name: "queue_capture_recall_window_state", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
            review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
        }
        if failure.is_none() {
            let changes = db.total_changes();
            review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:2, played:Some("h4h5".into()) }, review::FullLineSurface::Study, now)?;
            assert_eq!(db.total_changes(), changes, "accepted recall replay has no effects");
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            for _ in 0..8 {
                let tx = db.transaction()?;
                let turn = crate::capture_recall_backfill::turn(&tx)?;
                for work in turn.covered { queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&work), true)?; }
                for (card, version, generation) in turn.confirmed { queue_store::resume_confirmed_publication(&tx, &card, &version, generation)?; }
                tx.commit()?;
            }
            assert!(db.query_row("SELECT capture_base_enabled FROM prepared_queue WHERE card_id=?1", [&card], |r| r.get::<_,bool>(0))?);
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
    for state in ["unscanned", "enrolled", "confirmed_then_new_miss", "newer_intro_after_acceptance", "replaced_after_acceptance", "revealed"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("retained-{state}.sqlite3"));
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for n in 0..16 {
            let id = format!("retained-other-{n:02}");
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (&id,&fen))?;
            db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,?2,?3)", (&id,now-172800,now-86400))?;
        }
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
        if state == "unscanned" || state == "newer_intro_after_acceptance" || state == "replaced_after_acceptance" || state == "revealed" {
            db.execute("DELETE FROM capture_recall WHERE card=?1", [&card])?;
        } else if state == "confirmed_then_new_miss" {
            let confirmed = capture_recall::begin_confirmation(&db, &initial, 0, 3)?.unwrap();
            assert!(capture_recall::complete(&db, &confirmed)?);
            assert!(capture_recall::create_confirmation(&db, &card, &confirmed.version, 0, 3)?);
        }
        let before = capture_recall::get(&db, &card)?.map(|value| value.generation);
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
        drop(db);
        let mut db = Database::open(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        if state == "revealed" {
            let reply = review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:0, played:None }, review::FullLineSurface::Study, now)?;
            assert!(matches!(reply.view.result.unwrap().rating, Rating::Again));
        } else {
            for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
                let request = full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) };
                let reply = review::move_full_line_at(&mut db, request, review::FullLineSurface::Study, now)?;
                if step == 2 { assert!(matches!(reply.view.result.unwrap().rating, Rating::Good)); }
            }
        }
        assert!(crate::db::prior_review(&db, &card)?.is_none(), "{state}: retained answer cannot schedule FSRS");
        assert_eq!(capture_recall::get(&db, &card)?.map(|value| value.generation), before, "{state}: newer work survives");
        let replay = review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:if state == "revealed" {0} else {2}, played:if state == "revealed" {None} else {Some("h4h5".into())} }, review::FullLineSurface::Study, now)?;
        let replay_rating = replay.view.result.unwrap().rating;
        assert!(matches!(replay_rating, Rating::Good) || state == "revealed" && matches!(replay_rating, Rating::Again));
        assert!(crate::db::prior_review(&db, &card)?.is_none(), "{state}: replay cannot schedule");
        assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake WHERE card=?1", [&card], |row| row.get::<_,i64>(0))?, 1);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let mut previous = first.attempt;
        if state == "unscanned" {
            for _ in 0..3 {
                daily_store::order::prepare_test(&mut db, now)?;
                let next = review::next(&mut db, Next { after:Some(previous), dataset:Some(dataset.clone()) })?.context("pre-intake other card")?;
                assert_ne!(study_store::test_attempt_card(&db, next.attempt)?, card);
                review::answer(&mut db, AnswerIntentV1 { attempt:next.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
                previous = next.attempt;
            }
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                    if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        let newer_generation = if state == "newer_intro_after_acceptance" {
            assert!(capture_recall::create_introduction(&db, &card, &initial.version)?);
            Some(capture_recall::get(&db, &card)?.unwrap().generation)
        } else { None };
        if state == "replaced_after_acceptance" {
            let tx = db.transaction()?;
            tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) SELECT puzzle,'v2',fen,moves FROM lichess_versions WHERE (puzzle,version)=(SELECT puzzle,version FROM lichess_cards WHERE card=?1)", [&card])?;
            tx.execute("UPDATE lichess_cards SET version='v2' WHERE card=?1", [&card])?;
            capture_recall::require_publication_intake(&tx, &card)?;
            tx.commit()?;
        }
        let tx = db.transaction()?;
        let recovered = crate::capture_recall_backfill::turn(&tx)?;
        assert_eq!(recovered.examined, 1, "required intake survives the completed scan");
        if state == "replaced_after_acceptance" {
            assert!(capture_recall::get(&tx, &card)?.is_none());
            assert_eq!(tx.query_row("SELECT count(*) FROM capture_recall_required_intake WHERE card=?1", [&card], |r| r.get::<_,i64>(0))?, 0);
            let next = crate::capture_recall_backfill::turn(&tx)?;
            assert!(next.covered.iter().any(|value| value.card == card && value.version == "v2"));
        } else { assert!(recovered.covered.iter().any(|value| value.card == card)); }
        let work = capture_recall::get(&tx, &card)?.unwrap();
        if state == "unscanned" || state == "revealed" {
            assert_eq!(work.phase, capture_recall::Phase::Confirmation);
            assert!((3..=15).contains(&work.required));
            assert!(work.after_completion <= crate::opening_retry::completion_basis(&tx)?);
        } else if state != "replaced_after_acceptance" { assert_eq!(Some(work.generation), newer_generation.or(before)); }
        crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&work), true)?;
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        if state == "unscanned" {
            for _ in 3..work.required {
                daily_store::order::prepare_test(&mut db, now)?;
                daily_store::order::prepare_test_sources(&mut db, now)?;
                let next = review::next(&mut db, Next { after: Some(previous), dataset: Some(dataset.clone()) })?.context("other completion")?;
                assert_ne!(study_store::test_attempt_card(&db, next.attempt)?, card);
                review::answer(&mut db, AnswerIntentV1 { attempt:next.attempt, dataset:dataset.clone(), action:AnswerAction::Play("e2e4".into()) })?;
                previous = next.attempt;
            }
            daily_store::order::prepare_test_sources(&mut db, now)?;
            let next = review::next_requested(&mut db, (Next { after:Some(previous), dataset:Some(dataset.clone()) }, Some(queue_store::TacticSource::Captured)))?.context("retained spaced confirmation")?;
            assert_eq!(study_store::test_attempt_card(&db, next.attempt)?, card);
            let Activity::FullLine { puzzle, .. } = next.activity else { anyhow::bail!("confirmation board") };
            for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
                review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
            }
            assert!(crate::db::prior_review(&db, &card)?.is_some());
        }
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
            if matches!(table_name, "capture_recall" | "capture_recall_intake_scheduler" | "capture_recall_address" | "capture_recall_confirmed" | "capture_recall_confirmed_issued" | "capture_recall_issued" | "capture_recall_epoch" | "capture_recall_backfill_pending" | "capture_recall_backfill_state") => {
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

#[test]
fn retained_single_move_capture_accepts_without_optional_intake_and_recovers_after_scan() -> Result<()> {
    for state in ["unscanned", "newer_obligation"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("single-retained-{state}.sqlite3"));
        let mut db = Database::init(&path)?;
        let input = serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?;
        let plan = tactic_import::fixture(input)?;
        let tx = db.transaction()?;
        let puzzle = plan.publish_intake(&tx, crate::catalog::AuthoredTacticIntake::Capture)?;
        tactic_capture::bind_solution(&tx, &puzzle)?;
        tx.execute("INSERT INTO learning VALUES(?1,2.5,3.5,100,200)", [&puzzle.id])?;
        let version = crate::full_line_store::published_version(&tx, &puzzle.id)?.unwrap();
        if state == "newer_obligation" {
            capture_recall::create_confirmation(&tx, &puzzle.id, &version, 0, 3)?;
        }
        let before = capture_recall::get(&tx, &puzzle.id)?.map(|item| item.generation);
        let attempt: i64 = tx.query_row("INSERT INTO attempts(card_id,issued_answers) SELECT id,answers FROM cards WHERE id=?1 RETURNING id", [&puzzle.id], |r| r.get(0))?;
        tx.execute("UPDATE study SET active=?1", [attempt])?;
        tx.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
        tx.commit()?;
        let dataset = crate::db::dataset(&db)?;
        drop(db);
        let mut db = Database::open(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let command = || AnswerIntentV1 { dataset:dataset.clone(), attempt, action:AnswerAction::Play("h2h4".into()) };
        let first = review::answer(&mut db, command())?;
        let replay = review::answer(&mut db, command())?;
        assert_eq!(serde_json::to_value(first)?, serde_json::to_value(replay)?);
        let prior = crate::db::prior_review(&db, &puzzle.id)?.unwrap();
        assert_eq!(prior.last_at, 100, "{state}: legacy answer cannot change its schedule");
        assert_eq!(capture_recall::get(&db, &puzzle.id)?.map(|item| item.generation), before);
        assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake WHERE attempt=?1", [attempt], |row| row.get::<_,i64>(0))?, 1);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let tx = db.transaction()?;
        let intake = crate::capture_recall_backfill::turn(&tx)?;
        assert_eq!(intake.examined, 1);
        assert!(intake.covered.iter().any(|item| item.card == puzzle.id));
        assert!(capture_recall::get(&tx, &puzzle.id)?.is_some());
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn recapture_accepts_without_optional_backfill_and_recovers_after_scan() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("recapture-intake.sqlite3");
    let mut db = Database::init(&path)?;
    let now = Utc::now().timestamp();
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let dataset = crate::db::dataset(&db)?;
    let input = || serde_json::from_value::<tactic_import::Input>(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}));
    let first = tactic_capture::Command { dataset:dataset.clone(), request:"00000000-0000-4000-8000-000000000010".into(), input:input()? };
    let first_key = first.key("capture-pgn-v1")?;
    let first_plan = tactic_import::fixture(first.input)?;
    let first_reply = first_key.apply_with(&mut db, &first_plan, |tx, card| queue_store::prepend_capture(tx, card, now))?;
    let card = first_reply["id"].as_str().unwrap().to_owned();
    db.execute("DELETE FROM capture_recall WHERE card=?1", [&card])?;
    db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,100,200)", [&card])?;
    db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
    let command = tactic_capture::Command { dataset:dataset.clone(), request:"00000000-0000-4000-8000-000000000011".into(), input:input()? };
    let key = command.key("capture-pgn-v1")?;
    let plan = tactic_import::fixture(command.input)?;
    drop(db);
    let mut db = Database::open(&path)?;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let accepted = key.apply_with(&mut db, &plan, |tx, card| queue_store::prepend_capture(tx, card, now))?;
    let replay = key.apply_with(&mut db, &plan, |_, _| anyhow::bail!("replay must not reapply"))?;
    assert_eq!(accepted, replay);
    assert_eq!(crate::db::prior_review(&db, &card)?.unwrap().last_at, 100);
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_publication_intake WHERE card=?1", [&card], |r| r.get::<_,i64>(0))?, 1);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let tx = db.transaction()?;
    let intake = crate::capture_recall_backfill::turn(&tx)?;
    assert_eq!(intake.examined, 1);
    assert!(intake.covered.iter().any(|item| item.card == card));
    assert!(capture_recall::get(&tx, &card)?.is_some());
    tx.commit()?;
    Ok(())
}

#[test]
fn unrelated_tactic_import_does_not_access_capture_learning_or_backfill() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ordinary-import.sqlite3");
    drop(Database::init(&path)?);
    let input = serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?;
    let plan = tactic_import::fixture(input)?;
    let mut db = Database::open(&path)?;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "capture_recall" | "capture_recall_intake_scheduler" | "capture_recall_address" | "capture_recall_confirmed" | "capture_recall_confirmed_issued" | "capture_recall_issued" | "capture_recall_epoch" | "capture_recall_backfill_pending" | "capture_recall_backfill_state" | "capture_recall_required_intake" | "capture_recall_publication_intake") => {
                eprintln!("Forbidden {table_name} access via {:?}", context.accessor);
                Authorization::Deny
            },
        _ => Authorization::Allow,
    }));
    let puzzle = tactic_import::apply_authored(&mut db, &plan)?;
    assert_eq!(crate::catalog::capture_intake_fact(&db, &puzzle.id)?, crate::catalog::CaptureIntakeFact::Other);
    Ok(())
}

#[test]
fn unrelated_import_does_not_read_any_learning_card_child() -> Result<()> {
    let mut failed = Vec::new();
    for table in ["capture_recall", "capture_recall_epoch", "capture_recall_confirmed", "capture_recall_address", "capture_recall_intake_scheduler"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("isolate-{table}.sqlite3"));
        drop(Database::init(&path)?);
        let input = serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?;
        let plan = tactic_import::fixture(input)?;
        let mut db = Database::open(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if table_name == table => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        if let Err(error) = tactic_import::apply_authored(&mut db, &plan) {
            eprintln!("Denial of {table} blocked unrelated import: {error:#}");
            failed.push(table);
        }
    }
    assert!(failed.is_empty(), "unrelated import accessed Learning-private children: {failed:?}");
    Ok(())
}

#[test]
fn astra_unscanned_terminal_miss_spaces() -> Result<()> {
    for state in ["unscanned"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("retained-{state}.sqlite3"));
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for n in 0..16 {
            let id = format!("retained-other-{n:02}");
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (&id,&fen))?;
            db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,?2,?3)", (&id,now-172800,now-86400))?;
        }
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
        if state == "unscanned" || state == "newer_intro_after_acceptance" {
            db.execute("DELETE FROM capture_recall WHERE card=?1", [&card])?;
        } else if state == "confirmed_then_new_miss" {
            let confirmed = capture_recall::begin_confirmation(&db, &initial, 0, 3)?.unwrap();
            assert!(capture_recall::complete(&db, &confirmed)?);
            assert!(capture_recall::create_confirmation(&db, &card, &confirmed.version, 0, 3)?);
        }
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
        drop(db);
        let mut db = Database::open(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
            _ => Authorization::Allow,
        }));

        let reply=review::move_full_line_at(&mut db,full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:0, played:None },review::FullLineSurface::Study,now)?;
        assert!(matches!(reply.view.result.unwrap().rating,Rating::Again));
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        crate::capture_recall_backfill::turn(&db)?;
        assert_eq!(capture_recall::get(&db,&card)?.unwrap().phase,capture_recall::Phase::Confirmation);
    }
    Ok(())
}

#[test]
fn astra_completions_before_intake_count() -> Result<()> {
    for state in ["unscanned"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("retained-{state}.sqlite3"));
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for n in 0..16 {
            let id = format!("retained-other-{n:02}");
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (&id,&fen))?;
            db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,?2,?3)", (&id,now-172800,now-86400))?;
        }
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
        if state == "unscanned" || state == "newer_intro_after_acceptance" {
            db.execute("DELETE FROM capture_recall WHERE card=?1", [&card])?;
        } else if state == "confirmed_then_new_miss" {
            let confirmed = capture_recall::begin_confirmation(&db, &initial, 0, 3)?.unwrap();
            assert!(capture_recall::complete(&db, &confirmed)?);
            assert!(capture_recall::create_confirmation(&db, &card, &confirmed.version, 0, 3)?);
        }
        let before = capture_recall::get(&db, &card)?.map(|value| value.generation);
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
        drop(db);
        let mut db = Database::open(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "capture_recall_backfill_pending" | "capture_recall_backfill_state") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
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
        assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake WHERE card=?1", [&card], |row| row.get::<_,i64>(0))?, 1);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

        let before=crate::opening_retry::completion_basis(&db)?;
        let mut prior=first.attempt;
        for _ in 0..3 {
            daily_store::order::prepare_test(&mut db, now)?;
            let offered=review::next(&mut db,Next { after: Some(prior), dataset:Some(dataset.clone()) })?.context("ordinary")?;
            assert_ne!(study_store::test_attempt_card(&db, offered.attempt)?,card);
            review::answer(&mut db,AnswerIntentV1 { attempt:offered.attempt,dataset:dataset.clone(),action:AnswerAction::Play("e2e4".into()) })?;
            prior=offered.attempt;
        }
        assert_eq!(crate::opening_retry::completion_basis(&db)?-before,3);
    }
    Ok(())
}

#[test]
fn fourth_retained_tactic_lease_cannot_issue_a_new_unspaced_obligation() -> Result<()> {
    let dir=tempfile::tempdir()?;
    let mut db=Database::init(&dir.path().join("lease.sqlite"))?;
    let now=Utc::now().timestamp();
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db,now)?;
    let dataset=crate::db::dataset(&db)?;
    let command=tactic_capture::Command::<tactic_import::Input>{
        dataset:dataset.clone(),request:"00000000-0000-4000-8000-000000000001".into(),
        input:serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?};
    let key=command.key("capture-pgn-v1")?;
    let plan=tactic_import::fixture(command.input)?;
    let accepted=key.apply_with(&mut db,&plan,|tx,card|queue_store::prepend_capture(tx,card,now))?;
    let card=accepted["id"].as_str().unwrap().to_owned();
    daily_store::order::prepare_test(&mut db,now)?;
    daily_store::order::prepare_test_sources(&mut db,now)?;
    let lease=queue_store::select(&db,now)?.context("retained queue lease")?;
    assert_eq!(lease.card,card);
    assert!(study_store::state(&db)?.is_none());
    let initial=capture_recall::get(&db,&card)?.unwrap();
    let newer=capture_recall::begin_confirmation(&db,&initial,0,3)?.unwrap();
    queue_store::sync_capture_recall(&db,&capture_recall::queue_availability(&newer),true)?;
    assert!(crate::opening_retry::recent(&db)?.is_empty());
    if let Ok(Some(next))=review::next(&mut db, Next{after:None,dataset:Some(dataset.clone())}) {
        assert_ne!(study_store::test_attempt_card(&db, next.attempt)?, card, "stale lease cannot issue an unspaced card");
        if let Activity::FullLine {puzzle,..}=next.activity {
            for (step,played) in [(0,"h2h4"),(2,"h4h5")] {
                review::move_full_line_at(&mut db,full_line::Move{dataset:dataset.clone(),play:puzzle.play,step,played:Some(played.into())},review::FullLineSurface::Study,now)?;
            }
        }
    }
    assert!(crate::db::prior_review(&db,&card)?.is_none(),"stale retained lease allowed full solve and FSRS with zero distinct other cards");
    Ok(())
}

#[test]
fn active_capture_attempt_resumes_and_cannot_clear_newer_recall() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Database::init(&dir.path().join("active-lease.sqlite"))?;
    let now = Utc::now().timestamp();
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
    let card = accepted["id"].as_str().unwrap().to_owned();
    daily_store::order::prepare_test(&mut db, now)?;
    daily_store::order::prepare_test_sources(&mut db, now)?;
    let first = review::next(&mut db, Next { after: None, dataset: Some(dataset.clone()) })?.context("issued capture")?;
    let Activity::FullLine { puzzle, .. } = first.activity else { anyhow::bail!("capture board") };
    let old = capture_recall::get(&db, &card)?.unwrap();
    let newer = capture_recall::begin_confirmation(&db, &old, 0, 3)?.unwrap();
    queue_store::sync_capture_recall(&db, &capture_recall::queue_availability(&newer), true)?;
    let resumed = review::next(&mut db, Next { after: None, dataset: Some(dataset.clone()) })?.context("resume active capture")?;
    assert_eq!(resumed.attempt, first.attempt);
    for (step, played) in [(0,"h2h4"),(2,"h4h5")] {
        review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step, played:Some(played.into()) }, review::FullLineSurface::Study, now)?;
    }
    review::move_full_line_at(&mut db, full_line::Move { dataset:dataset.clone(), play:puzzle.play, step:2, played:Some("h4h5".into()) }, review::FullLineSurface::Study, now)?;
    assert_eq!(capture_recall::get(&db, &card)?.unwrap().generation, newer.generation);
    assert!(crate::db::prior_review(&db, &card)?.is_none());
    Ok(())
}
