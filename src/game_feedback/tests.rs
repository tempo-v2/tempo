mod legacy;

use super::*;

fn request(db: &mut Connection, pair: Pair, input: Request) -> Result<Status> {
    super::request(db, pair, input, &crate::jobs::Admission::Enabled)
}

use crate::{
    catalog::{OpeningInput, save_opening},
    db::Database,
    game_pipeline::seal_detector,
    games::{Acceptance, archive_game},
    review,
    study::{AnswerAction, AnswerIntentV1, Next},
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

fn route(fen: &str, moves: &[&str]) -> chess::Route {
    chess::Route {
        fen: fen.into(),
        moves: moves.iter().map(|s| (*s).into()).collect(),
    }
}

fn opening(db: &Connection, name: &str, color: &str, moves: &[&str]) -> Result<String> {
    save_opening(
        db,
        &OpeningInput {
            name: name.into(),
            color: color.into(),
            route: route("", moves),
            start_at: 0,
        },
        None,
    )
}

fn game(db: &Connection, body: &str) -> Result<String> {
    let pgn =
        format!("[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n\n{body} 1/2-1/2");
    let archived = archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
    match games::accept_game(db, &archived)? {
        Acceptance::Added(id) => Ok(id),
        _ => anyhow::bail!("game fixture already present"),
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

fn get(db: &mut Connection, pair: &Pair) -> Result<View> {
    let dataset = db::dataset(db)?;
    read(
        &db.transaction()?,
        &[],
        pair.clone(),
        ReadQuery {
            dataset,
            known_result: None,
        },
    )
}

fn start(db: &mut Connection, pair: &Pair) -> Result<i64> {
    let dataset = db::dataset(db)?;
    let view = get(db, pair)?.status;
    let accepted = request(
        db,
        pair.clone(),
        Request {
            dataset,
            revision: view.revision,
            generation: view.generation,
        },
    )?;
    assert_eq!(accepted.state, State::Queued);
    Ok(work(db, pair)?.unwrap().job)
}

fn seal(db: &mut Connection, pair: &Pair, job: i64, file: &str) -> Result<Vec<u8>> {
    assert_eq!(job_store::next(db, None, true)?.unwrap().id, job);
    let (version, _) = job_store::detector_checkpoint(db, job)?;
    let bytes = prepare(db, pair.clone(), version, deadline())?;
    crate::game_payload_store::stage_fixture(db, file, crate::game_payload_store::Kind::Comparison, &bytes)?;
    seal_detector(db, job, &pair.game, file)?;
    Ok(bytes)
}

fn make_batch(
    db: &mut Connection,
    job: i64,
    file: &str,
    before: usize,
    bytes: Vec<u8>,
) -> Result<Batch> {
    assert_eq!(job_store::next(db, None, true)?.unwrap().id, job);
    let (version, _) = job_store::detector_checkpoint(db, job)?;
    Batch::decode(db, job, claim(db, job)?, version, file.into(), before, bytes)
}

fn finish_batches(
    db: &mut Connection,
    job: i64,
    file: &str,
    mut before: usize,
    bytes: &[u8],
) -> Result<Batch> {
    loop {
        let batch = make_batch(db, job, file, before, bytes.to_vec())?;
        apply(db, &batch)?;
        if batch.finished() {
            return Ok(batch);
        }
        before = batch.through;
    }
}

pub(crate) fn complete(db: &mut Connection, pair: &Pair) -> Result<View> {
    let job = start(db, pair)?;
    let file = format!("fixture-{job}");
    let bytes = seal(db, pair, job, &file)?;
    let batch = finish_batches(db, job, &file, 0, &bytes)?;
    assert!(batch.finished());
    assert!(apply(db, &batch).is_err());
    get(db, pair)
}

#[test]
fn scores_occurrences_and_keeps_repertoires_separate() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("scores"))?;
    let game_id = game(&db, "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6")?;
    let book = opening(&db, "Italian", "white", &["e2e4", "e7e5", "f1c4"])?;
    let other = opening(&db, "Ruy", "white", &["e2e4", "e7e5", "g1f3"])?;
    let black = opening(&db, "Black", "black", &["e2e4", "e7e5"])?;
    let empty = opening(&db, "Other positions", "white", &["g1f3", "d7d5"])?;
    // Retiring the only reply leaves a retained choice but no authored answer.
    db.execute(
        "UPDATE cards SET opening_retired=1 WHERE repertoire_id=?1",
        [&empty],
    )?;
    let dataset = db::dataset(&db)?;
    let selection = choices(
        &mut db,
        game_id.clone(),
        ChoicesQuery {
            dataset,
            after: String::new(),
            selected: Some(black.clone()),
        },
    )?;
    assert_eq!(selection.choices.len(), 3);
    assert!(selection.selected.is_none());
    assert!(
        get(
            &mut db,
            &Pair {
                game: game_id.clone(),
                repertoire: black
            }
        )
        .is_err()
    );

    let pair = Pair {
        game: game_id.clone(),
        repertoire: book,
    };
    let view = complete(&mut db, &pair)?;
    assert!(view.status.current);
    let basis = db.query_row(
        "SELECT completed_generation,repertoire_revision,comparator_version FROM repertoire_feedback
         WHERE game_id=?1 AND repertoire_id=?2",
        (&pair.game, &pair.repertoire),
        |row| Ok(MissBasis {
            report_generation: row.get(0)?,
            repertoire_revision: row.get(1)?,
            comparator_version: row.get(2)?,
        }),
    )?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|ctx: AuthContext| match ctx.action {
        AuthAction::Read {
            table_name: "repertoire_choices",
            column_name: "example_line" | "name_revision",
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert!(
        catalog::repertoire(&db, &pair.repertoire, "white").is_err(),
        "The former repertoire label read fails under the acceptance permission check"
    );
    let validated = check_miss_basis(&db, &pair, basis);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(
        validated?, "white",
        "Accepting a Games miss does not need the repertoire name"
    );
    let report = view.report.unwrap();
    assert_eq!(
        (report.followed, report.differed, report.unassessed),
        (1, 1, 1)
    );
    assert_eq!(report.decisions[1].played.san, "Nf3");
    assert!(matches!(&report.decisions[1].outcome,
        RepertoireOutcome::Differed { expected, .. } if expected.san == "Bc4"));
    assert!(matches!(
        report.decisions[2].outcome,
        RepertoireOutcome::Unassessed {
            reason: scanner::Unassessed::NoReply
        }
    ));

    let other = complete(
        &mut db,
        &Pair {
            game: game_id.clone(),
            repertoire: other,
        },
    )?
    .report
    .unwrap();
    assert_eq!(
        (other.followed, other.differed, other.unassessed),
        (2, 0, 1)
    );
    let empty = complete(
        &mut db,
        &Pair {
            game: game_id,
            repertoire: empty,
        },
    )?
    .report
    .unwrap();
    assert_eq!(
        (empty.followed, empty.differed, empty.unassessed),
        (0, 0, 3)
    );
    Ok(())
}

#[test]
fn revisits_repeated_positions_and_later_transpositions() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("transposes"))?;
    let pair = Pair {
        game: game(&db, "1. Nf3 Nf6 2. Ng1 Ng8 3. Nf3 Nf6 4. Nc3 Nc6 5. g3")?,
        repertoire: opening(
            &db,
            "Transposition",
            "white",
            &["b1c3", "b8c6", "g1f3", "g8f6", "g2g3"],
        )?,
    };
    let report = complete(&mut db, &pair)?.report.unwrap();
    assert_eq!(
        (report.followed, report.differed, report.unassessed),
        (1, 2, 2)
    );
    assert_eq!(report.decisions[0].position, report.decisions[2].position);
    assert_eq!(report.decisions[0].ply, 0);
    assert_eq!(report.decisions[2].ply, 4);
    assert!(matches!(
        report.decisions[4].outcome,
        RepertoireOutcome::Followed { .. }
    ));
    assert_eq!(report.decisions[4].ply, 8);
    Ok(())
}

fn change_expected_move(db: &Connection, rep: &str, old: &str, new: &str) -> Result<()> {
    // An authoritative reply edit updates the same revision trigger used
    // by Openings' replacement. Keep the fixture on the storage boundary.
    let old_version = chess::id(&["answer-v1", old]);
    let changed = db.execute("UPDATE cards SET answers=?1,answer_version=?2 WHERE repertoire_id=?3 AND answer_version=?4",
        params![serde_json::to_string(&[new])?, chess::id(&["answer-v1", new]), rep, old_version],
    )?;
    assert_eq!(changed, 1);
    Ok(())
}

#[test]
fn snapshot_survives_edit_failed_replacement_and_recovery() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("restart");
    let mut db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let pair = Pair {
        game: game(&db, "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6")?,
        repertoire: opening(&db, "Early", "white", &["d2d4", "d7d5", "c2c4"])?,
    };
    save_opening(
        &db,
        &OpeningInput {
            name: "Second position".into(),
            color: "white".into(),
            start_at: 2,
            route: route("", &["e2e4", "e7e5", "g1f3"]),
        },
        Some(&pair.repertoire),
    )?;
    let original = get(&mut db, &pair)?.status;
    let job = start(&mut db, &pair)?;
    let duplicate = request(
        &mut db,
        pair.clone(),
        Request {
            dataset: dataset.clone(),
            revision: original.revision,
            generation: original.generation,
        },
    )?;
    assert_eq!(duplicate.generation, Some(1));

    // The revision read establishes a WAL snapshot. Edit through a second
    // connection as the comparator starts its addressed reply lookups.
    let changed = Arc::new(AtomicBool::new(false));
    let triggered = changed.clone();
    let writer_path = path.clone();
    let repertoire = pair.repertoire.clone();
    db.flush_prepared_statement_cache();
    db.authorizer(Some(move |event: AuthContext<'_>| {
        if matches!(
            event.action,
            AuthAction::Read {
                table_name: "cards",
                ..
            }
        ) && !triggered.swap(true, Relaxed)
        {
            let writer = Database::open(&writer_path).unwrap();
            change_expected_move(&writer, &repertoire, "d2d4", "e2e4").unwrap();
            change_expected_move(&writer, &repertoire, "g1f3", "f1c4").unwrap();
        }
        Authorization::Allow
    }));
    let bytes = seal(&mut db, &pair, job, "original")?;
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert!(changed.load(Relaxed));
    let stale_batch = make_batch(&mut db, job, "original", 0, bytes)?;
    apply(&mut db, &stale_batch)?;
    let old = get(&mut db, &pair)?;
    assert!(!old.status.current);
    let old_report = old.report.unwrap();
    assert_eq!(old_report.repertoire_revision, original.revision);
    assert_eq!((old_report.followed, old_report.differed), (1, 1));
    assert!(matches!(&old_report.decisions[0].outcome,
        RepertoireOutcome::Differed { expected, .. } if expected.san == "d4"));

    let retry_job = start(&mut db, &pair)?;
    assert_eq!(retry_job, job);
    let bytes = seal(&mut db, &pair, job, "replacement")?;
    let candidate = make_batch(&mut db, job, "replacement", 0, bytes.clone())?;
    assert!(apply(&mut db, &stale_batch).is_err());
    db.execute_batch(
        "CREATE TRIGGER fixture_write_failure BEFORE UPDATE OF report ON repertoire_feedback
                      BEGIN SELECT RAISE(ABORT,'failed replacement'); END;",
    )?;
    assert!(apply(&mut db, &candidate).is_err());
    assert!(
        job_store::next(
            &mut db,
            Some(&job_store::FailedTurn {
                job_id: job,
                message: "failed replacement".into(),
            }),
            true,
        )?
        .is_none()
    );
    let failed = get(&mut db, &pair)?;
    assert_eq!(failed.status.state, State::Failed);
    assert_eq!(failed.status.completed.unwrap().generation, 1);
    assert_eq!(
        failed.report.unwrap().repertoire_revision,
        original.revision
    );
    db.execute_batch("DROP TRIGGER fixture_write_failure")?;

    assert_eq!(start(&mut db, &pair)?, job);
    assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, job);
    drop(db);
    let mut db = Database::init(&path)?;
    assert_eq!(job_store::recover_running(&mut db)?, 1);
    let retry = make_batch(&mut db, job, "replacement", 0, bytes)?;
    assert_eq!(retry.claim.generation, 2);
    apply(&mut db, &retry)?;
    let current = get(&mut db, &pair)?;
    assert!(current.status.current);
    let report = current.report.unwrap();
    assert_eq!((report.followed, report.differed), (1, 1));
    assert!(matches!(&report.decisions[1].outcome,
        RepertoireOutcome::Differed { expected, .. } if expected.san == "Bc4"));
    let writes = db.total_changes();
    assert!(
        request(
            &mut db,
            pair.clone(),
            Request {
                dataset,
                revision: current.status.revision,
                generation: current.status.generation,
            }
        )?
        .current
    );
    assert_eq!(db.total_changes(), writes);
    db.execute(
        "UPDATE cards SET title='Renamed' WHERE repertoire_id=?1",
        [&pair.repertoire],
    )?;
    assert!(get(&mut db, &pair)?.status.current);
    Ok(())
}

#[test]
fn conflicted_unusable_and_legacy_observations_have_no_denominator() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("incomplete"))?;
    let pair = Pair {
        game: game(&db, "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6")?,
        repertoire: opening(&db, "Conflicted", "white", &["e2e4", "e7e5", "g1f3"])?,
    };
    db.execute(
        "UPDATE cards SET quarantined=1 WHERE repertoire_id=?1 AND answer_version=?2",
        params![pair.repertoire, chess::id(&["answer-v1", "e2e4"])],
    )?;
    db.execute(
        "UPDATE cards SET answers='[\"h1h8\"]' WHERE repertoire_id=?1 AND answer_version=?2",
        params![pair.repertoire, chess::id(&["answer-v1", "g1f3"])],
    )?;
    db.execute(
        "INSERT INTO mismatches VALUES (?1,0,'historical',?2,'answer','e2e4',1)",
        (&pair.game, &pair.repertoire),
    )?;
    let legacy = get(&mut db, &pair)?;
    assert_eq!(legacy.status.state, State::NotCompared);
    assert!(legacy.report.is_none());
    assert!(serde_json::to_value(&legacy)?.get("legacy_only").is_none());
    let report = complete(&mut db, &pair)?.report.unwrap();
    assert_eq!(
        (report.followed, report.differed, report.unassessed),
        (0, 0, 3)
    );
    assert!(matches!(
        report.decisions[0].outcome,
        RepertoireOutcome::Unassessed {
            reason: scanner::Unassessed::Conflict
        }
    ));
    assert!(matches!(
        report.decisions[1].outcome,
        RepertoireOutcome::Unassessed {
            reason: scanner::Unassessed::Unusable
        }
    ));
    Ok(())
}

#[test]
fn report_work_is_addressed_and_study_does_not_read_it() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bounded");
    let mut db = Database::init(&path)?;
    let pair = Pair {
        game: game(&db, "1. e4 e5 2. Nf3 Nc6")?,
        repertoire: opening(&db, "Book", "white", &["e2e4", "e7e5", "f1c4"])?,
    };
    complete(&mut db, &pair)?;
    let measure = |db: &mut Connection| -> Result<usize> {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        db.progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Relaxed);
                false
            }),
        );
        assert!(get(db, &pair)?.status.current);
        db.progress_handler(0, None::<fn() -> bool>);
        Ok(count.load(Relaxed))
    };
    let small = measure(&mut db)?;
    db.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5000)
         INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
         SELECT printf('extra-%05d',i),white,black,learner_color,game_ir,occurrence,outcome
         FROM games CROSS JOIN n WHERE id=?1",
        [&pair.game],
    )?;
    let large = measure(&mut db)?;
    assert!(
        large <= small + 12,
        "report VM steps grew from {small} to {large}"
    );

    change_expected_move(&db, &pair.repertoire, "f1c4", "g1f3")?;
    let job = start(&mut db, &pair)?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "games" | "jobs" | "repertoire_feedback" | "mismatches",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let reveal = |db: &mut Connection, view: &crate::study::Review| -> Result<Value> {
        let view_json = serde_json::to_value(view)?;
        if view_json["activity_mode"] == "opening_line" {
            let deliver = |db: &mut Connection, view: &Value, action: Value| {
                crate::review::opening_command_at(
                    db,
                    serde_json::from_value(json!({
                        "run":view["attempt"],"dataset":view["dataset"],
                        "revision":view["opening"]["revision"],"action":action
                    }))?,
                    chrono::Utc::now().timestamp(),
                )
            };
            let accepted = deliver(db, &view_json, json!({"kind":"reveal"}))?;
            let corrected = deliver(db, &accepted["view"], json!({"kind":"play","movement":accepted["view"]["opening"]["guide"]}))?;
            deliver(db, &corrected["view"], json!({"kind":"leave"}))?;
            Ok(accepted["view"]["opening"]["feedback"]["rating"].clone())
        } else {
            let accepted = review::answer(
                db,
                AnswerIntentV1 {
                    attempt: view.attempt,
                    dataset: view.dataset.clone(),
                    action: AnswerAction::Reveal,
                },
            )?;
            review::complete_test_correction(db, &view.dataset, view.attempt)?;
            Ok(serde_json::to_value(accepted)?["rating"].clone())
        }
    };
    let first = review::next(
        &mut db,
        Next {
            dataset: None,
            after: None,
        },
    )?
    .unwrap();
    assert_eq!(reveal(&mut db, &first)?, "Again");
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    db.execute(
        "UPDATE jobs SET status='failed',error='fixture' WHERE id=?1",
        [job],
    )?;
    // The missed opening is waiting for distinct completions, so publish
    // independent ordinary work for the second Next probe.
    let route = crate::chess::parse_gap_pgn("1. d4 *")?.main;
    let tactic = crate::catalog::apply_tactic(&db, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Independent Study tactic", route: &route, answers: &route.moves, source: None,
    })?)?;
    db.execute("INSERT INTO learning VALUES(?1,1.0,1.0,?2,?2)", (&tactic, chrono::Utc::now().timestamp()-60))?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    assert_eq!(db.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
         SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?1",
        [&tactic],
    )?, 1);
    crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "games" | "jobs" | "repertoire_feedback" | "mismatches",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    crate::daily_store::order::prepare_test(&mut db, chrono::Utc::now().timestamp())?;
    let after = matches!(first.activity, crate::study::Activity::SingleAnswer { .. })
        .then_some(first.attempt);
    let second = review::next(
        &mut db,
        Next {
            dataset: Some(first.dataset),
            after,
        },
    )?
    .unwrap();
    assert_eq!(reveal(&mut db, &second)?, "Again");
    Ok(())
}

#[test]
fn bounded_apply_restarts_without_publishing_a_partial_report() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("batches");
    let mut db = Database::init(&path)?;
    let movetext = (1..=52)
        .map(|turn| {
            format!(
                "{turn}. {}",
                if turn % 2 == 1 { "Nf3 Nf6" } else { "Ng1 Ng8" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let pair = Pair {
        game: game(&db, &movetext)?,
        repertoire: opening(&db, "Repetition", "white", &["d2d4"])?,
    };
    let job = start(&mut db, &pair)?;
    let bytes = seal(&mut db, &pair, job, "bounded")?;
    let mut batch = make_batch(&mut db, job, "bounded", 0, bytes.clone())?;
    assert!(!batch.finished());
    // Deliver an obsolete generation with the intact Job Store window identity.
    let generation = batch.claim.generation;
    batch.claim.generation = generation - 1;
    assert_eq!(
        apply(&mut db, &batch).unwrap_err().to_string(),
        "comparison checkpoint changed"
    );
    assert_eq!(
        db.query_row("SELECT window_offset FROM jobs WHERE id=?1", [job], |row| {
            row.get::<_, usize>(0)
        })?,
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM mismatches", [], |row| row.get::<_, usize>(0))?,
        0
    );
    batch.claim.generation = generation;
    apply(&mut db, &batch)?;
    assert!(get(&mut db, &pair)?.report.is_none());
    assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, job);
    assert!(
        job_store::next(
            &mut db,
            Some(&job_store::FailedTurn {
                job_id: job,
                message: "interrupted after first batch".into(),
            }),
            true,
        )?
        .is_none()
    );
    change_expected_move(&db, &pair.repertoire, "d2d4", "g1f3")?;
    assert_eq!(start(&mut db, &pair)?, job);
    assert_eq!(get(&mut db, &pair)?.status.generation, Some(1));
    drop(db);

    let mut db = Database::init(&path)?;
    assert_eq!(
        db.query_row("SELECT window_offset FROM jobs WHERE id=?1", [job], |row| {
            row.get::<_, usize>(0)
        })?,
        COMPARISON_APPLY_DECISIONS
    );
    let last = finish_batches(&mut db, job, "bounded", COMPARISON_APPLY_DECISIONS, &bytes)?;
    assert!(apply(&mut db, &batch).is_err());
    assert!(last.finished());
    assert!(apply(&mut db, &last).is_err());
    let finished = get(&mut db, &pair)?;
    assert_eq!(finished.status.completed.as_ref().unwrap().generation, 1);
    assert!(!finished.status.current);
    let report = finished.report.unwrap();
    assert_eq!(
        (report.followed, report.differed, report.unassessed),
        (0, 26, 26)
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM mismatches", [], |row| row
            .get::<_, usize>(0))?,
        26
    );
    assert_eq!(start(&mut db, &pair)?, job);
    assert_eq!(get(&mut db, &pair)?.status.generation, Some(2));
    let revised = seal(&mut db, &pair, job, "revised")?;
    let first = make_batch(&mut db, job, "revised", 0, revised.clone())?;
    assert!(!first.finished());
    apply(&mut db, &first)?;
    finish_batches(&mut db, job, "revised", COMPARISON_APPLY_DECISIONS, &revised)?;
    let refreshed = get(&mut db, &pair)?;
    assert!(refreshed.status.current);
    assert_eq!(refreshed.status.completed.unwrap().generation, 2);
    assert_eq!(refreshed.report.unwrap().followed, 26);
    assert_eq!(
        db.query_row("SELECT count(*) FROM mismatches", [], |row| row.get::<_, usize>(0))?,
        26,
    );
    Ok(())
}

#[test]
fn damaged_partial_comparison_retries_a_fresh_generation_after_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("damaged-comparison.sqlite3");
    let mut db = Database::init(&path)?;
    let movetext = (1..=52)
        .map(|turn| format!("{turn}. {}", if turn % 2 == 1 { "Nf3 Nf6" } else { "Ng1 Ng8" }))
        .collect::<Vec<_>>()
        .join(" ");
    let pair = Pair {
        game: game(&db, &movetext)?,
        repertoire: opening(&db, "Repetition", "white", &["g1f3"])?,
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
    let _enter = runtime.enter();
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let (writer, thread) = crate::writer::Writer::start_joinable(Database::open(&path)?, None, stop)?;
    let job = start(&mut db, &pair)?;
    let run = |db: &mut Connection| {
        let work = job_store::next(db, None, true)?.context("missing comparison turn")?;
        assert_eq!(work.id, job);
        crate::jobs::run_feedback_turn_for_test(&path, &writer, &work, deadline(), false)
    };
    for _ in 0..(1 + 52_usize.div_ceil(COMPARISON_APPLY_DECISIONS)) {
        run(&mut db)?;
    }
    let initial = get(&mut db, &pair)?;
    assert_eq!(initial.status.completed.as_ref().unwrap().generation, 1);
    assert!(initial.status.current);
    let initial_report = serde_json::to_vec(&initial.report.unwrap())?;
    writer.background_until(deadline(), |db| {
        assert!(crate::uploads::reclaim_payload(db, &[], 0)?);
        Ok(())
    })?;

    change_expected_move(&db, &pair.repertoire, "g1f3", "d2d4")?;
    assert_eq!(start(&mut db, &pair)?, job);
    run(&mut db)?;
    run(&mut db)?;
    let (payload, offset): (String, usize) = db.query_row(
        "SELECT game_payload_id,window_offset FROM jobs WHERE id=?1", [job],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(offset, COMPARISON_APPLY_DECISIONS);
    let observations = |db: &Connection| db.query_row(
        "SELECT count(*) FROM mismatches WHERE game_id=?1 AND repertoire_id=?2",
        (&pair.game, &pair.repertoire), |row| row.get::<_, usize>(0),
    );
    let accepted_observations = observations(&db)?;
    assert!(accepted_observations > 0);
    let interrupted = job_store::next(&mut db, None, true)?.context("missing partial comparison")?;
    let error = crate::jobs::run_feedback_turn_for_test(&path, &writer, &interrupted, deadline(), true)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    assert_eq!(db.query_row(
        "SELECT status,game_payload_id,window_offset FROM jobs WHERE id=?1", [job],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, usize>(2)?)),
    )?, ("running".into(), payload.clone(), offset));
    assert_eq!(get(&mut db, &pair)?.status.generation, Some(2));
    assert_eq!(job_store::recover_running(&mut db)?, 1);
    let mut changed = crate::game_payload_store::read_chunk(&db, &payload, 0)?;
    let original: Report = serde_json::from_slice(&changed)?;
    let field = b"\"repertoire_revision\":";
    let digit = changed.windows(field.len()).position(|window| window == field)
        .context("missing saved repertoire revision")? + field.len();
    changed[digit] = if changed[digit] == b'1' { b'2' } else { b'1' };
    assert_ne!(serde_json::from_slice::<Report>(&changed)?.repertoire_revision, original.repertoire_revision);
    assert_eq!(db.execute(
        "UPDATE game_payload_chunk SET bytes=?2 WHERE payload=?1 AND ordinal=0",
        params![payload, changed],
    )?, 1);
    change_expected_move(&db, &pair.repertoire, "d2d4", "g1f3")?;
    assert!(run(&mut db).unwrap_err().to_string().contains("Retry to recompute it"));
    writer.background_until(deadline(), |db| {
        assert!(crate::uploads::reclaim_payload(db, &[], 0)?);
        Ok(())
    })?;
    drop(db);

    let mut db = Database::init(&path)?;
    assert_eq!(job_store::recover_running(&mut db)?, 0);
    let failed = get(&mut db, &pair)?;
    assert_eq!(failed.status.state, State::Failed);
    assert_eq!(failed.status.generation, Some(2));
    assert_eq!(failed.status.completed.as_ref().unwrap().generation, 1);
    assert_eq!(serde_json::to_vec(&failed.report.unwrap())?, initial_report);
    assert_eq!(observations(&db)?, accepted_observations);

    assert_eq!(start(&mut db, &pair)?, job);
    assert_eq!(get(&mut db, &pair)?.status.generation, Some(3));
    let writes = db.total_changes();
    let dataset = db::dataset(&db)?;
    let replay = request(&mut db, pair.clone(), Request {
        dataset,
        revision: failed.status.revision,
        generation: Some(2),
    })?;
    assert_eq!(replay.generation, Some(3));
    assert_eq!(db.total_changes(), writes);
    for _ in 0..(1 + 52_usize.div_ceil(COMPARISON_APPLY_DECISIONS)) {
        run(&mut db)?;
    }
    let replacement = get(&mut db, &pair)?;
    assert!(replacement.status.current);
    assert_eq!(replacement.status.completed.unwrap().generation, 3);
    assert_eq!(replacement.report.unwrap().differed, 0);
    assert_eq!(observations(&db)?, accepted_observations);
    shutdown.send_replace(true);
    writer.close();
    thread.join().expect("fixture writer panicked")?;
    Ok(())
}

#[test]
fn retained_v2_report_applies_its_saved_codec_and_drill_projection() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("retained-comparison-codec.sqlite3");
    let mut db = Database::init(&path)?;
    let movetext = (1..=52)
        .map(|turn| {
            format!(
                "{turn}. {}",
                if turn % 2 == 1 { "Nf3 Nf6" } else { "Ng1 Ng8" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let pair = Pair {
        game: game(&db, &movetext)?,
        repertoire: opening(&db, "Repetition", "white", &["d2d4"])?,
    };
    let version = scanner::REPERTOIRE_V2;
    let tx = db.transaction()?;
    let job = job_store::enqueue_comparison(&tx, version)?.context("missing fixture job")?;
    tx.execute(
        "INSERT INTO repertoire_feedback(game_id,repertoire_id,job_id,generation) VALUES (?1,?2,?3,1)",
        params![pair.game, pair.repertoire, job],
    )?;
    tx.commit()?;
    let file = "retained-report-v2";
    let bytes = seal(&mut db, &pair, job, file)?;
    let mut wrong: Report = serde_json::from_slice(&bytes)?;
    wrong.comparator_version = version + 1;
    let claim = claim(&db, job)?;
    assert!(validate_report(&serde_json::to_vec(&wrong)?, &claim, version, 0).is_err());
    assert!(validate_report(&bytes, &claim, 1, 0).is_err());
    // Keep a predecessor-sized 40-decision offset on the original V2 seal.
    const PREDECESSOR_OFFSET: usize = 40;
    for before in (0..PREDECESSOR_OFFSET).step_by(COMPARISON_APPLY_DECISIONS) {
        let prefix = make_batch(&mut db, job, file, before, bytes.clone())?;
        assert!(!prefix.finished());
        apply(&mut db, &prefix)?;
    }
    assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, job);
    let failed = job_store::FailedTurn {
        job_id: job,
        message: "fixture retained failure".into(),
    };
    assert!(job_store::next(&mut db, Some(&failed), true)?.is_none());
    drop(db);

    let mut db = Database::open(&path)?;
    let failed = get(&mut db, &pair)?.status;
    assert_eq!((failed.state, failed.generation), (State::Failed, Some(1)));
    assert_eq!(start(&mut db, &pair)?, job);
    let retained = job_store::next(&mut db, None, true)?.context("missing retried comparison")?;
    assert_eq!(
        (retained.id, retained.window_offset),
        (job, PREDECESSOR_OFFSET as u64)
    );
    assert_eq!(
        job_store::detector_checkpoint(&db, job)?,
        (version, Some((pair.game.clone(), file.into())))
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let _enter = runtime.enter();
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let (writer, thread) =
        crate::writer::Writer::start_joinable(Database::open(&path)?, None, stop)?;
    let resumed = (|| -> Result<()> {
        crate::jobs::run_feedback_turn_for_test(&path, &writer, &retained, deadline(), false)?;
        for _ in 1..(52 - PREDECESSOR_OFFSET).div_ceil(COMPARISON_APPLY_DECISIONS) {
            let work = job_store::next(&mut db, None, true)?.context("missing retained comparison turn")?;
            crate::jobs::run_feedback_turn_for_test(&path, &writer, &work, deadline(), false)?;
        }
        Ok(())
    })();
    shutdown.send_replace(true);
    writer.close();
    thread.join().expect("fixture writer panicked")?;
    resumed?;

    let completed = get(&mut db, &pair)?.status;
    assert_eq!(
        (completed.state, completed.generation),
        (State::Complete, Some(1))
    );
    assert_eq!(completed.current, version == REPERTOIRE_VERSION);
    assert_eq!(completed.completed.unwrap().comparator_version, version);
    assert_eq!(job_store::detector_checkpoint(&db, job)?, (version, None));
    let (offset, report): (i64, Vec<u8>) = db.query_row(
        "SELECT j.window_offset,r.report FROM jobs j JOIN repertoire_feedback r ON r.job_id=j.id WHERE j.id=?1",
        [job], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((offset, report), (0, bytes));
    let occurrences: usize = db.query_row(
        "SELECT count(*) FROM mismatches WHERE game_id=?1 AND repertoire_id=?2 AND detector_version=?3",
        params![pair.game, pair.repertoire, version], |row| row.get(0),
    )?;
    assert_eq!(occurrences, 26);
    let observe_prefixes = |db: &Connection| -> Result<usize> {
        Ok(db.query_row(
            "SELECT coalesce(sum(games),0) FROM drill_game_misses WHERE repertoire=?1",
            [&pair.repertoire],
            |row| row.get(0),
        )?)
    };
    assert_eq!(observe_prefixes(&db)?, 25);
    db.execute_batch("DROP TABLE drill_game_misses")?;
    games::miss_counts::upgrade(&db)?;
    assert_eq!(observe_prefixes(&db)?, 25);

    assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
    change_expected_move(&db, &pair.repertoire, "d2d4", "g1f3")?;
    assert_eq!(start(&mut db, &pair)?, job);
    assert_eq!(get(&mut db, &pair)?.status.generation, Some(2));
    assert_eq!(
        job_store::detector_checkpoint(&db, job)?,
        (REPERTOIRE_VERSION, None)
    );
    Ok(())
}

#[test]
fn coalesces_before_admission_and_keeps_import_capacity_separate() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("capacity"))?;
    let dataset = db::dataset(&db)?;
    let game = game(&db, "1. e4 e5")?;
    let mut pairs = Vec::new();
    for index in 0..5 {
        pairs.push(Pair {
            game: game.clone(),
            repertoire: opening(&db, &format!("Book {index}"), "white", &["e2e4"])?,
        });
    }
    for pair in &pairs[..4] {
        start(&mut db, pair)?;
    }
    let joined = request(
        &mut db,
        pairs[0].clone(),
        Request {
            dataset: dataset.clone(),
            revision: 1,
            generation: Some(1),
        },
    )?;
    assert_eq!(joined.generation, Some(1));
    let new = get(&mut db, &pairs[4])?.status;
    let error = request(
        &mut db,
        pairs[4].clone(),
        Request {
            dataset,
            revision: new.revision,
            generation: new.generation,
        },
    )
    .err()
    .unwrap();
    assert!(error.is::<QueueFull>());
    assert!(work(&db, &pairs[4])?.is_none());
    job_store::start(
        &mut db,
        crate::jobs::NewJob::Command(crate::jobs::StartJob {
            provider: "archive".into(),
            operation: "scan".into(),
        }),
        &crate::jobs::Admission::Enabled,
    )?;
    Ok(())
}

#[test]
fn drill_signal_requires_exact_route_and_current_reply_including_backfill() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("drill"))?;
    let pair = Pair {
        game: game(&db, "1. Nf3 Nf6 2. g3 g6 3. d4")?,
        repertoire: opening(
            &db,
            "Flank",
            "white",
            &["g1f3", "g8f6", "g2g3", "g7g6", "f1g2"],
        )?,
    };
    let job = start(&mut db, &pair)?;
    let bytes = seal(&mut db, &pair, job, "prefix")?;
    let batch = make_batch(&mut db, job, "prefix", 0, bytes)?;
    // Controlled negative: attempt the former archive-payload read during aggregate apply.
    db.execute_batch(
        "CREATE TEMP TRIGGER probe_archive_access BEFORE INSERT ON drill_game_misses
        BEGIN SELECT game_ir FROM games LIMIT 1; END;",
    )?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "games",
            column_name: "game_ir",
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let error = apply(&mut db, &batch).unwrap_err();
    assert!(error.to_string().contains("prohibited"), "{error}");
    assert_eq!(
        db.query_row("SELECT count(*) FROM mismatches", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    db.execute_batch("DROP TRIGGER probe_archive_access")?;
    apply(&mut db, &batch)?;
    assert!(apply(&mut db, &batch).is_err());
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    db.execute(
        "INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE repertoire_id=?1",
        [&pair.repertoire],
    )?;
    let matching = ["g1f3", "g8f6", "g2g3"].map(String::from);
    let transposed = ["g2g3", "g8f6", "g1f3"].map(String::from);
    let count = |db: &Connection, prefix: &[String]| -> Result<u64> {
        use crate::drill_routes::{self, RootPage};
        let root = match drill_routes::root_page(db, &pair.repertoire, "white", None)? {
            RootPage::Done(Some(root)) => root,
            RootPage::Done(None) => return Ok(0),
            RootPage::More(_) => anyhow::bail!("expected one authored root"),
        };
        let choices = drill_routes::moves(db, &pair.repertoire, &root, &matching)?;
        let Some(reply) = choices.into_iter().find(|movement| movement.uci == "g7g6") else {
            return Ok(0);
        };
        crate::drill_signals::branches(db, &pair.repertoire, &root.fen, prefix, &[reply])?[0]
            .misses
            .context("fixture Games counts must be available")
    };
    assert_eq!(count(&db, &matching)?, 1);
    assert_eq!(count(&db, &transposed)?, 0);
    // Recompare this archived game after an independent edit of the repertoire.
    db.execute(
        "UPDATE cards SET answers=answers WHERE repertoire_id=?1",
        [&pair.repertoire],
    )?;
    complete(&mut db, &pair)?;
    assert_eq!(count(&db, &matching)?, 1);
    db.execute_batch("DROP TABLE drill_game_misses")?;
    games::miss_counts::upgrade(&db)?;
    assert_eq!(count(&db, &matching)?, 1);
    assert_eq!(count(&db, &transposed)?, 0);
    let version = chess::id(&["answer-v1", "f1g2"]);
    db.execute(
        "UPDATE cards SET opening_retired=1 WHERE repertoire_id=?1 AND answer_version=?2",
        (&pair.repertoire, &version),
    )?;
    assert_eq!(count(&db, &matching)?, 0);
    db.execute(
        "UPDATE cards SET opening_retired=0 WHERE repertoire_id=?1 AND answer_version=?2",
        (&pair.repertoire, &version),
    )?;
    assert_eq!(count(&db, &matching)?, 1);
    change_expected_move(&db, &pair.repertoire, "f1g2", "d2d4")?;
    assert_eq!(count(&db, &matching)?, 0);
    let root_fen = chess::fen(&chess::position("")?);
    let prefix = games::miss_counts::prefix_key(&root_fen, &matching);
    let new_version = chess::id(&["answer-v1", "d2d4"]);
    assert_eq!(
        games::miss_counts::count(&db, &pair.repertoire, &prefix, "g7g6", &new_version)?,
        0
    );
    assert_eq!(
        games::miss_counts::count(&db, &pair.repertoire, &prefix, "g7g6", &version)?,
        1
    );
    Ok(())
}
