// Coordinate the accepted answer across Study, Chess, Learning and Queue.
use crate::{
    chess, daily_store, db, full_line, full_line_store,
    learning::{self, Rating},
    opening_line, opening_retry, queue_store,
    study::{
        AcceptedView, AnswerAction, AnswerIntentV1, AnswerState, Conflict, Next, NextState,
        RepeatDisposition, Review,
    },
    study_store,
};
use anyhow::Result;
use chrono::Utc;
use rusqlite::{Connection, Transaction, TransactionBehavior::Immediate};

pub use crate::queue::Preparing;

pub fn counts(db: &mut Connection) -> Result<Option<serde_json::Value>> {
    let snapshot = db.transaction()?;
    queue_store::counts(&snapshot, Utc::now().timestamp())
}

fn completed_card(db: &Connection, card: &str) -> Result<()> {
    if opening_retry::completed(db, card)? {
        queue_store::invalidate_opening_retry_order(db)?;
    }
    Ok(())
}

pub fn answer(db: &mut Connection, input: AnswerIntentV1) -> Result<AcceptedView> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let issued = match study_store::begin_answer(&tx, &input)? {
        AnswerState::Replayed(view) => return Ok(view),
        AnswerState::Pending(issued) => issued,
    };
    let rating = if chess::answer_matches(&issued.answers, issued.action.played()) {
        Rating::Good
    } else {
        Rating::Again
    };
    let now = Utc::now().timestamp();
    // A single-answer attempt was issued without a full-line binding. As
    // with a superseded full-line play, settle that attempt and its lease
    // without grading the replacement publication or its recall obligation.
    let repeat = if full_line_store::published_version(&tx, &issued.card)?.is_none() {
        record_rating(&tx, &issued.card, input.attempt, None, rating, now)?.0
    } else {
        RepeatDisposition::None
    };
    finish_attempt(&tx, input.attempt, now)?;
    completed_card(&tx, &issued.card)?;
    let accepted = study_store::accept_answer(&tx, &input, issued, rating, repeat)?;
    tx.commit()?;
    Ok(accepted)
}

/// Route the addressed ungraded command through Study's active identity or the
/// full-line play's surface. The correction store receives only that address.
pub(crate) fn correct_tactic(
    db: &mut Connection, input: crate::tactic_correction::Command, kind: &str, study: bool,
) -> Result<crate::study::CorrectionView> {
    let tx = db.transaction_with_behavior(Immediate)?;
    crate::study::check_dataset(Some(&input.dataset), &db::dataset(&tx)?)?;
    if kind == "puzzle" {
        full_line_store::check_surface(&tx, input.activity,
            if study { full_line::Surface::Study } else { full_line::Surface::Tactics })?;
    }
    if let Some(reply) = crate::tactic_correction::replay(&tx, kind, &input)? { return Ok(reply); }
    if study {
        let attempt = if kind == "answer" { input.activity }
            else { full_line_store::review_for_play(&tx, input.activity)?.ok_or(Conflict::Attempt)? };
        anyhow::ensure!(study_store::state(&tx)? == Some(attempt), Conflict::Attempt);
    }
    let reply = crate::tactic_correction::advance(&tx, kind, &input)?;
    tx.commit()?;
    Ok(reply)
}

#[cfg(test)]
pub(crate) fn complete_test_correction(db: &mut Connection, dataset: &str, attempt: i64) -> Result<()> {
    let (kind, activity) = match full_line_store::for_review(db, attempt)? {
        Some(play) => ("puzzle", play),
        None => ("answer", attempt),
    };
    let Some(mut cursor) = crate::tactic_correction::view(db, kind, activity, false)? else { return Ok(()); };
    while let Some(played) = cursor.guide {
        cursor = correct_tactic(db, crate::tactic_correction::Command {
            dataset: dataset.into(), activity, step: cursor.step, played,
        }, kind, true)?;
    }
    Ok(())
}

pub enum FullLineSurface {
    Study,
    Tactics {
        first_card: fn(&str) -> full_line::InitialCard,
    },
}

pub fn move_full_line(
    db: &mut Connection,
    input: full_line::Move,
    surface: FullLineSurface,
) -> Result<full_line::MoveReply> {
    move_full_line_at(db, input, surface, Utc::now().timestamp())
}

pub(crate) fn move_full_line_at(
    db: &mut Connection,
    input: full_line::Move,
    surface: FullLineSurface,
    now: i64,
) -> Result<full_line::MoveReply> {
    let tx = db.transaction_with_behavior(Immediate)?;
    full_line_store::check_dataset(&tx, &input.dataset)?;
    full_line_store::check_surface(
        &tx,
        input.play,
        match surface {
            FullLineSurface::Study => full_line::Surface::Study,
            FullLineSurface::Tactics { .. } => full_line::Surface::Tactics,
        },
    )?;
    let action = input
        .played
        .clone()
        .map_or(AnswerAction::Reveal, AnswerAction::Play);
    let encoded = serde_json::to_string(&action)?;
    if let Some(reply) = full_line_store::replay_move(&tx, input.play, input.step, &encoded)? {
        return Ok(reply);
    }

    let issued = full_line_store::load(&tx, input.play)?;
    anyhow::ensure!(
        issued.result.is_none() && issued.ply as i64 == input.step,
        Conflict::Attempt
    );
    if matches!(surface, FullLineSurface::Study) {
        let active = study_store::state(&tx)?;
        anyhow::ensure!(issued.review == active, Conflict::Attempt);
    }
    let before_fen = chess::fen(&chess::board_at(&issued.route, issued.ply)?);
    let step = full_line::advance(
        &issued.route,
        &issued.branches,
        issued.branch.as_deref(),
        issued.ply,
        &action,
    )?;
    let result = if let Some(rating) = step.rating {
        let mut outcome = crate::study::FullLineOutcome {
            rating,
            repeat: RepeatDisposition::None,
            due_day: None,
            game_study: None,
        };
        if issued.mode == "practice" {
            if matches!(surface, FullLineSurface::Tactics { .. })
                && full_line_store::game_study_intent(&tx, input.play)?
            {
                settle_game_puzzle(&tx, input.play, &issued, rating, now, &mut outcome)?;
            }
        } else {
            let first = issued.mode == "first";
            let (card, attempt) = if first {
                let FullLineSurface::Tactics { first_card } = surface else {
                    return Err(Conflict::Attempt.into());
                };
                full_line_store::admit(&tx, input.play, &issued, first_card(&issued.puzzle))?
            } else {
                let attempt = issued.review.ok_or(Conflict::Attempt)?;
                (full_line_store::reviewed_card(&tx, attempt)?, attempt)
            };
            let study = matches!(surface, FullLineSurface::Study);
            // Complete the issued board and its receipt even when a card has
            // since been withdrawn or rebound to a different publication.
            if !study || (crate::catalog::study_available(&tx, &card)?
                && full_line_store::card_binding_matches(&tx, &card, &issued.puzzle, &issued.version)?)
            {
                (outcome.repeat, outcome.due_day) =
                    record_rating(&tx, &card, attempt, None, rating, now)?;
            }
            if study {
                completed_card(&tx, &card)?;
                finish_attempt(&tx, attempt, now)?;
            }
        }
        Some(outcome)
    } else {
        None
    };
    let view = full_line_store::commit_move(&tx, &input, &encoded, step, result)?;
    tx.commit()?;
    Ok(full_line::MoveReply { view, before_fen })
}

fn settle_game_puzzle(
    tx: &Transaction<'_>,
    play: i64,
    issued: &full_line_store::Play,
    rating: Rating,
    now: i64,
    outcome: &mut crate::study::FullLineOutcome,
) -> Result<()> {
    use crate::study::GamePuzzleStudyEffect;
    // Catalog resolves the exact target before Queue can check its hold.
    tx.execute_batch("SAVEPOINT game_puzzle_enrollment")?;
    let card = match crate::game_puzzles::enroll_issued(tx, &issued.puzzle, &issued.version)? {
        Some(card) if !queue_store::permanently_held(tx, &card)? => card,
        _ => {
            tx.execute_batch("ROLLBACK TO game_puzzle_enrollment; RELEASE game_puzzle_enrollment")?;
            outcome.game_study = Some(GamePuzzleStudyEffect::Unavailable);
            return Ok(());
        }
    };
    tx.execute_batch("RELEASE game_puzzle_enrollment")?;
    let day = learning::day_at(now)?;
    let first_grade = crate::game_puzzles::record_tactics_grade(tx, &card, &day, play)?;
    let missed = matches!(rating, Rating::Again);
    if !first_grade && !missed {
        outcome.game_study = Some(GamePuzzleStudyEffect::AlreadyCounted);
        return Ok(());
    }

    if first_grade && crate::capture_recall::needs_confirmation(tx, &card)? {
        crate::capture_recall::restart(tx, &card, opening_retry::completion_basis(tx)?)?;
        queue_store::enqueue_capture_recall(tx, &card, now)?;
        outcome.game_study = Some(GamePuzzleStudyEffect::ReviewQueued);
        return Ok(());
    }
    if first_grade {
        let (day, _) = save_rating(tx, &card, rating, now)?;
        queue_store::cancel_capture_introduction(tx, &card)?;
        outcome.due_day = day;
    }
    outcome.game_study = Some(if missed {
        let miss = queue_store::GamePuzzleMiss::for_play(play)?;
        if queue_store::admit_game_puzzle_miss(tx, &card, miss, now)? {
            GamePuzzleStudyEffect::ReviewQueued
        } else {
            GamePuzzleStudyEffect::Unavailable
        }
    } else {
        GamePuzzleStudyEffect::Scheduled
    });
    Ok(())
}

/// The application coordinates Learning and Queue; neither owner calls Study.
pub fn record_rating(
    db: &Connection,
    card: &str,
    attempt: i64,
    _previous: Option<&str>,
    rating: Rating,
    now: i64,
) -> Result<(RepeatDisposition, Option<String>)> {
    if crate::capture_recall::needs_confirmation(db, card)? {
        if !crate::capture_recall::granted(db, card, attempt)? {
            queue_store::restore_capture_recall(db, card, now)?;
            return Ok((RepeatDisposition::None, None));
        }
        if crate::capture_recall::defer_rating(db, card, rating, opening_retry::completion_basis(db)?,
            !crate::capture_recall::waiting(db, card)?)? {
            queue_store::enqueue_capture_recall(db, card, now)?;
            return Ok((RepeatDisposition::Deferred, None));
        }
        queue_store::complete_capture_recall(db, card)?;
    }
    let (repeat, day) = apply_rating(db, card, attempt, None, rating, now, None)?;
    Ok((repeat_view(repeat), day))
}

fn repeat_view(repeat: queue_store::RepeatOutcome) -> RepeatDisposition {
    match repeat {
        queue_store::RepeatOutcome::None => RepeatDisposition::None,
        queue_store::RepeatOutcome::Deferred { .. }
        | queue_store::RepeatOutcome::AlreadyPending { .. } => RepeatDisposition::Deferred,
    }
}

pub fn external_again(
    db: &Connection,
    card: &str,
    attempt: i64,
    _previous: Option<&str>,
    now: i64,
    write_budget: u64,
) -> Result<queue_store::RepeatOutcome> {
    Ok(apply_rating(
        db,
        card,
        attempt,
        None,
        Rating::Again,
        now,
        Some(write_budget),
    )?
    .0)
}

#[allow(clippy::too_many_arguments)]
fn apply_rating(
    db: &Connection,
    card: &str,
    attempt: i64,
    opening_work: Option<i64>,
    rating: Rating,
    now: i64,
    _write_budget: Option<u64>,
) -> Result<(queue_store::RepeatOutcome, Option<String>)> {
    let (day, _) = save_rating(db, card, rating, now)?;
    let repeat = if matches!(rating, Rating::Again) {
        match opening_work {
            Some(work) => queue_store::admit_opening_repeat(db, card, attempt, work, now)?,
            None => queue_store::admit_repeat(db, card, attempt, now)?,
        }
    } else {
        queue_store::RepeatOutcome::None
    };
    Ok((repeat, day))
}

/// The automatic miss owns a prepared urgent obligation. Save the same
/// Learning transition without scheduling a second, normally spaced repeat.
pub(crate) fn game_opening_again(db: &Connection, card: &str, now: i64) -> Result<()> {
    save_rating(db, card, Rating::Again, now)?;
    Ok(())
}

fn save_rating(
    db: &Connection,
    card: &str,
    rating: Rating,
    now: i64,
) -> Result<(Option<String>, i64)> {
    let prior = db::prior_review(db, card)?;
    let first_review = prior.is_none();
    let schedule = learning::schedule(rating, prior, now, crate::learning_store::retention(db)?)?;
    let day = Some(learning::day_at(schedule.due_at)?);
    let due_at = schedule.due_at;
    db::save_review(db, card, now, schedule)?;
    if first_review {
        daily_store::refresh_parent(db, card, now)?;
    }
    Ok((day, due_at))
}

fn finish_attempt(db: &Connection, attempt: i64, now: i64) -> Result<()> {
    if let Some(work) = study_store::work(db, attempt)? {
        queue_store::finish(db, work, true, now)?;
    }
    Ok(())
}

fn opening_assessment(
    db: &Connection,
    assessment: &opening_line::Assessment,
    now: i64,
) -> Result<RepeatDisposition> {
    anyhow::ensure!(
        db.query_row(
            "SELECT answer_version=?2 FROM cards WHERE id=?1",
            (&assessment.card, &assessment.version),
            |row| row.get::<_, bool>(0),
        )?,
        Conflict::Attempt
    );
    if assessment.work.is_some() {
        completed_card(db, &assessment.card)?;
    }
    let repeat = if let (Rating::Again, Some(route)) = (assessment.rating, &assessment.route) {
        save_rating(db, &assessment.card, assessment.rating, now)?;
        opening_retry::record(
            db, route, &assessment.card, &assessment.version, assessment.epoch,
            assessment.attempt, assessment.checkpoint, opening_retry::completion_basis(db)?,
        )?;
        queue_store::invalidate_opening_retry_order(db)?;
        RepeatDisposition::Deferred
    } else {
        let (repeat, _) = apply_rating(
            db, &assessment.card, assessment.attempt, assessment.work, assessment.rating, now, None,
        )?;
        repeat_view(repeat)
    };
    match assessment.rating {
        Rating::Again => {
            let (due, day) = learning::next_study_day(now)?;
            db.execute(
                "INSERT INTO opening_next_study_day(card,version,due_day,due_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(card) DO UPDATE SET version=excluded.version,due_day=excluded.due_day,due_at=excluded.due_at",
                (&assessment.card,&assessment.version,day,due),
            )?;
        }
        Rating::Good => {
            if let Some((route, checkpoint)) = assessment.route.as_ref().zip(assessment.checkpoint)
                && let Some(work) = assessment.work
                && opening_retry::accept_correct(db, route, &assessment.card, &assessment.version, checkpoint)?
            {
                queue_store::finish_opening_retry(db, work)?;
            }
            db.execute(
                "DELETE FROM opening_next_study_day WHERE card=?1 AND version=?2 AND due_day<=?3",
                (&assessment.card, &assessment.version, &assessment.day),
            )?;
        }
    }
    Ok(repeat)
}

pub fn opening_command(
    db: &mut Connection,
    input: opening_line::Command,
) -> Result<serde_json::Value> {
    opening_command_at(db, input, Utc::now().timestamp())
}

pub fn opening_command_at(
    db: &mut Connection,
    input: opening_line::Command,
    now: i64,
) -> Result<serde_json::Value> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let next_work = if let Some(card) = opening_line::next_target(&tx, &input, now)? {
        Some(queue_store::advance_opening_pass(&tx, &card, now)?)
    } else {
        None
    };
    let reply = match opening_line::apply(&tx, input, now, next_work)? {
        opening_line::Transition::Replay(reply) => reply,
        opening_line::Transition::Pending(pending) => {
            let repeat = pending
                .assessment
                .as_ref()
                .map(|assessment| opening_assessment(&tx, assessment, now))
                .transpose()?;
            let applied = opening_line::finalize(&tx, pending, repeat)?;
            if let Some((work, completed)) = applied.finished {
                queue_store::finish(&tx, work, completed, now)?;
            }
            applied.reply
        }
    };
    tx.commit()?;
    Ok(reply)
}

pub(crate) fn contrast_command(
    db: &mut Connection,
    (input, practice): (serde_json::Value, bool),
) -> Result<serde_json::Value> {
    use crate::{contrast, contrast_queue, study_disclosure};
    let tx = db.transaction_with_behavior(Immediate)?;
    let reply = if practice {
        match contrast::practice(
            &tx,
            input,
            study_disclosure::withheld_opening_positions(&tx),
        )? {
            contrast::Practice::Resume(value) => value,
            contrast::Practice::Start(start) => {
                let pair = crate::repertoire_consistency::practice(&tx, &start.address)?;
                contrast::start(&tx, start, &pair)?
            }
        }
    } else {
        let withheld = if contrast::needs_disclosure(&tx, &input)? {
            study_disclosure::withheld_opening_positions(&tx)
        } else {
            Ok(vec![])
        };
        let (reply, assessment) = contrast::command(&tx, input, withheld)?;
        if let Some((id, evidence, passed)) = assessment {
            let day = learning::day_at(Utc::now().timestamp())?;
            crate::contrast_learning::assess(
                &tx,
                &id,
                &evidence,
                passed,
                &day,
                opening_retry::completion_basis(&tx)?,
            )?;
            contrast_queue::invalidate(&tx, &id)?;
        }
        reply
    };
    tx.commit()?;
    Ok(reply)
}

pub fn next_requested(
    db: &mut Connection,
    (input, source): (Next, Option<queue_store::TacticSource>),
) -> Result<Option<Review>> {
    match source {
        Some(source) => next_with_source(db, input, Utc::now().timestamp(), Some(source)),
        None => next(db, input),
    }
}

pub fn next(db: &mut Connection, input: Next) -> Result<Option<Review>> {
    next_at(db, input, Utc::now().timestamp())
}

pub fn next_at(db: &mut Connection, input: Next, now: i64) -> Result<Option<Review>> {
    next_with_source(db, input, now, None)
}

fn next_with_source(
    db: &mut Connection,
    input: Next,
    now: i64,
    source: Option<queue_store::TacticSource>,
) -> Result<Option<Review>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    if let Some(view) = crate::contrast::current(&tx)? {
        if input.after.is_some() || input.dataset.is_some() {
            crate::study::check_dataset(input.dataset.as_deref(), &db::dataset(&tx)?)?;
        }
        return study_store::comparison(&tx,view,now).map(Some);
    }
    if opening_line::has_current(&tx)? {
        if input.after.is_some() || input.dataset.is_some() {
            crate::study::check_dataset(input.dataset.as_deref(), &db::dataset(&tx)?)?;
        }
        return opening_line::current_at(&tx, now);
    }
    let NextState::Select = study_store::begin_next(&tx, &input)? else {
        return study_store::current(&tx);
    };
    // Only unscoped Next can consume a prepared comparison. Optional
    // publication failure leaves the ordinary prepared head untouched.
    if source.is_none()
        && let Ok(Some(offer)) = crate::contrast_queue::prepared(&tx, now)
        && let Ok(Some(pair)) = crate::contrast_discovery::load(&tx, &offer.id)
    {
        tx.execute_batch("SAVEPOINT contrast_issue")?;
        let issued = (|| -> Result<Review> {
            study_store::issue(&tx, None)?;
            crate::contrast_queue::lease(&tx, offer)?;
            let view = crate::contrast::issue(&tx, &pair)?;
            crate::contrast_discovery::bind(&tx, &pair)?;
            study_store::comparison(&tx, view, now)
        })();
        match issued {
            Ok(view) => {
                tx.execute_batch("RELEASE contrast_issue")?;
                tx.commit()?;
                return Ok(Some(view));
            }
            Err(_) => tx.execute_batch("ROLLBACK TO contrast_issue; RELEASE contrast_issue")?,
        }
    }
    let mut singleton = None::<String>;
    loop {
        tx.execute_batch("SAVEPOINT hydrate_selection")?;
        let selection = match (singleton.as_deref(), source) {
            (Some(card), _) => queue_store::select_without_group(&tx, now, card),
            (None, Some(source)) => queue_store::select_tactic(&tx, now, source),
            (None, None) => queue_store::select(&tx, now),
        };
        let selected = match selection {
            Err(error) if error.is::<queue_store::DiscardedOptionalOffer>() => {
                tx.execute_batch("RELEASE hydrate_selection")?;
                singleton = None;
                continue;
            }
            Err(error) if error.is::<queue_store::RecoveredQueueSelection>() => {
                tx.execute_batch("RELEASE hydrate_selection")?;
                tx.commit()?;
                return Err(Preparing.into());
            }
            result => result?,
        };
        let view = match selected {
            Some(target) if target.kind == "opening" => {
                study_store::issue(&tx, None)?;
                let pass = target.opening_pass.ok_or(Preparing)?;
                let grouped = pass.targets.len() > 1;
                let content = opening_line::PassContent {
                    line: pass.line,
                    version: pass.version,
                    targets: pass.targets,
                    prepared: pass.prepared,
                };
                match opening_line::start_pass(&tx, &target.card, target.work, now, Some(content)) {
                    Ok(view) => Some(view),
                    Err(error) if error.is::<opening_line::ContextUnavailable>() => {
                        tx.execute_batch("ROLLBACK TO hydrate_selection; RELEASE hydrate_selection")?;
                        if grouped && singleton.is_none() {
                            singleton = Some(target.card);
                            continue;
                        }
                        if queue_store::recover_opening_lease(&tx, target.work, now)? {
                            tx.commit()?;
                            return Err(Preparing.into());
                        }
                        match queue_store::defer_opening_head(&tx, &target.card, now)? {
                            queue_store::DeferredHead::RetrySelection => {
                                // The optional offer was discarded. Its
                                // singleton retry no longer owns the head.
                                singleton = None;
                                continue;
                            }
                            queue_store::DeferredHead::Preparing => {
                                tx.commit()?;
                                return Err(Preparing.into());
                            }
                            queue_store::DeferredHead::Missing => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Some(target) => {
                study_store::issue(&tx, Some((&target.card, &target.kind)))?;
                let attempt = study_store::bind_work(&tx, target.work)?;
                crate::capture_recall::grant(&tx, &target.card, attempt)?;
                study_store::current(&tx)?
            }
            None if singleton.is_some() => return Err(opening_line::ContextUnavailable.into()),
            None => {
                study_store::issue(&tx, None)?;
                None
            }
        };
        tx.execute_batch("RELEASE hydrate_selection")?;
        tx.commit()?;
        return Ok(view);
    }
}

#[cfg(test)]
#[path = "review/prepared_opening_tests.rs"]
mod prepared_opening_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn unavailable_group_member_keeps_the_first_opening_issuable() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("group.sqlite3"))?;
        let now = Utc::now().timestamp();
        let plan = crate::catalog::prepare_opening(&crate::catalog::OpeningInput {
            name: "Two scheduled opening moves".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: ["e2e4", "e7e5", "g1f3"].map(str::to_owned).to_vec(),
            },
        })?;
        crate::catalog::apply_opening(&db, &plan, None, false)?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,?1,?1+CASE WHEN json_extract(answers,'$[0]')='e2e4' THEN 0 ELSE 1 END FROM cards",
            [now - 86_400],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let day = daily_store::day_at(now)?;
        let head = daily_store::order::head(&db, &day)?.expect("prepared opening");
        let pass: crate::daily_store::opening_pass::Pass =
            serde_json::from_str(head.opening_pass.as_deref().context("missing authored pass")?)?;
        assert_eq!(pass.members.len(), 2, "fixture must issue a grouped opening initially");
        db.execute("UPDATE cards SET fen='invalid' WHERE id=?1", [&pass.members[1].card])?;

        let view = next_at(&mut db, Next { after: None, dataset: None }, now)?
            .context("the independently valid first opening can issue")?;
        assert_eq!(view.kind, "opening");
        assert_eq!(study_store::test_attempt_card(&db, view.attempt)?, head.card);
        assert_eq!(db.query_row("SELECT count(*) FROM queue_issued", [], |row| row.get::<_, u32>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM study_order_route_defer", [], |row| row.get::<_, u32>(0))?, 0);
        Ok(())
    }

    #[test]
    fn next_recovers_from_stale_game_and_failed_single_opening() -> Result<()> {
        next_after_stale_game_and_failed_opening(false)
    }

    #[test]
    fn next_recovers_from_stale_game_and_failed_grouped_opening() -> Result<()> {
        next_after_stale_game_and_failed_opening(true)
    }

    fn next_after_stale_game_and_failed_opening(grouped: bool) -> Result<()> {
        use crate::{catalog, daily_store::{game_openings, opening_pass, order}, opening_catalog};
        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("next-opening-recovery.sqlite3"))?;
        let now = Utc::now().timestamp();
        let ordinary_pgn = if grouped { "1. e4 e5 2. Nf3 *" } else { "1. e4 *" };
        for (name, pgn) in [("Ordinary opening", ordinary_pgn), ("Game opening", "1. d4 *")] {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at: 0,
                route: chess::parse_gap_pgn(pgn)?.main,
            }, None)?;
        }
        let root = chess::position("")?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('tactic','tactic','Independent tactic','white',?1,'tactic',json_array('c2c4'),1)",
            [chess::fen(&root)],
        )?;
        let game_card: String = db.query_row(
            "SELECT id FROM cards WHERE kind='opening' AND answers=json_array('d2d4')", [], |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?2,?2+(answers<>json_array('e2e4'))
             FROM active_cards WHERE kind='opening' AND id<>?1",
            (&game_card, now - 86_400),
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_required_test_day(&mut db, now)?;
        db.execute("UPDATE daily_day SET mix_balance=-1000000", [])?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        order::prepare_test(&mut db, now)?;

        let day = daily_store::day_at(now)?;
        let ordinary = order::head(&db, &day)?.context("prepared ordinary opening")?;
        let pass: opening_pass::Pass = serde_json::from_str(ordinary.opening_pass.as_deref().context("authored pass")?)?;
        assert_eq!(pass.members.len(), if grouped { 2 } else { 1 });
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_order_entry WHERE generation=?1 AND ordinal>?2 AND card='tactic')",
            (ordinary.generation, ordinary.ordinal), |r| r.get::<_, bool>(0),
        )?);
        let epoch = opening_catalog::reply_epoch(&db, &game_card)?.context("game target reply epoch")?;
        let route = opening_catalog::MissRoute {
            line: db.query_row("SELECT id FROM openings WHERE name='Game opening'", [], |r| r.get(0))?,
            root: chess::position_id(&root), moves: vec!["d2d4".into()],
        };
        let (goal, true) = game_openings::accept(&db, &game_card, epoch, &route)? else {
            anyhow::bail!("fixture Game goal was not created");
        };
        game_openings::prepare_test(&mut db, now)?;
        let optional = order::head(&db, &day)?.context("published Game offer")?;
        assert_eq!((optional.generation, optional.ordinal, optional.card), (ordinary.generation, order::GAME_ORDINAL, game_card.clone()));
        assert_eq!(game_openings::accept(&db, &game_card, epoch, &route)?, (goal, false));

        // Preserve the published order while making its ordinary witness fail hydration.
        for member in &pass.members {
            db.execute("UPDATE cards SET fen='invalid' WHERE id=?1", [&member.card])?;
        }
        let next = || Next { after: None, dataset: None };
        let result = next_at(&mut db, next(), now);
        assert!(matches!(&result, Err(error) if error.is::<Preparing>()), "expected addressed recovery, got {}",
            result.as_ref().err().map_or_else(|| "a Study view".into(), |error| format!("{error:#}")));
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_order_route_defer WHERE (day,card,availability,schedule)=(?1,?2,?3,?4))",
            (&day, &ordinary.card, ordinary.availability, ordinary.schedule), |r| r.get::<_, bool>(0),
        )?, "Next returned preparing without deferring the failed opening");
        assert_eq!(db.query_row("SELECT count(*) FROM study_order_entry WHERE generation=?1 AND ordinal=-1", [ordinary.generation], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM queue_issued", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT selected FROM queue_state", [], |r| r.get::<_, i64>(0))?, 0);

        order::prepare_test(&mut db, now)?;
        let tactic = next_at(&mut db, next(), now)?.context("independent tactic after rebuilding order")?;
        assert_eq!(tactic.kind, "tactic");
        assert_eq!(study_store::test_attempt_card(&db, tactic.attempt)?, "tactic");
        assert_eq!(db.query_row(
            "SELECT state,game_generation FROM opening_priority WHERE id=?1", [goal],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?, ("preparing".into(), 2));
        Ok(())
    }

    #[test]
    fn issued_branch_finishes_only_at_its_payoff_and_replays() -> Result<()> {
        use crate::full_line::{Branch, PublishedExercise};
        use rusqlite::hooks::{AuthContext, Authorization};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("branches.sqlite3");
        let mut db = db::Database::predecessor(&path, 57)?;
        db::Database::add_card_action_fixture(&db)?;
        let branches = vec![
            Branch {
                moves: vec!["d8d4".into()],
                endings: vec![],
                checkmate_finish: false,
            },
            Branch {
                moves: vec!["d8h4".into(), "g2g3".into(), "h4d4".into()],
                endings: vec![],
                checkmate_finish: false,
            },
        ];
        let exercise = PublishedExercise::from_source(
            "fixture",
            "branch",
            "1".into(),
            chess::Route {
                fen: "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15".into(),
                moves: branches[0].moves.clone(),
            },
        )?
        .with_branches(branches)?;
        let tx = db.transaction_with_behavior(Immediate)?;
        full_line_store::publish(&tx, &exercise)?;
        let card = full_line_store::register_card(&tx, &exercise, "Fixture")?;
        tx.commit()?;
        deny_game_tactic_origins(&db);
        study_store::issue(&db, Some((&card, "tactic")))?;
        let review = study_store::current(&db)?.unwrap();
        let crate::study::Activity::FullLine { puzzle, .. } = review.activity else {
            panic!("expected full-line exercise");
        };
        assert!(puzzle.solution.is_none() && puzzle.payoff.is_none());
        let blind_wire = serde_json::to_value(&puzzle)?;
        assert!(blind_wire.get("payoff").is_none());
        assert_eq!(blind_wire["solution"], serde_json::Value::Null);
        let move_at = |step, played: &str| full_line::Move {
            dataset: review.dataset.clone(),
            play: puzzle.play,
            step,
            played: Some(played.into()),
        };
        let first = move_full_line(&mut db, move_at(0, "d8h4"), FullLineSurface::Study)?;
        assert_eq!(first.view.step, 2);
        assert_eq!(first.view.last_move.as_deref(), Some("g2g3"));
        assert!(first.view.result.is_none() && first.view.solution.is_none());
        assert!(db.query_row("SELECT result IS NULL FROM attempts WHERE id=?1",
            [review.attempt], |row| row.get::<_, bool>(0))?);
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
            0
        );
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db::Database::remove_card_action_fixture(&db)?;
        drop(db);
        db::Database::migrate_games(&path)?;
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        deny_game_tactic_origins(&db);
        let final_move = move_full_line(&mut db, move_at(2, "h4d4"), FullLineSurface::Study)?;
        assert!(matches!(
            final_move.view.result.as_ref().unwrap().rating,
            Rating::Good
        ));
        assert_eq!(final_move.view.payoff, Some(true));
        assert_eq!(
            db.query_row("SELECT result FROM attempts WHERE id=?1", [review.attempt],
                |row| row.get::<_, String>(0))?,
            serde_json::to_string(&final_move.view)?,
        );
        assert_eq!(
            final_move.view.solution.as_ref().unwrap().moves,
            ["d8h4", "g2g3", "h4d4"]
        );
        let before = db.total_changes();
        let analysis=crate::study_store::analysis_decision(&db,review.attempt)?;
        assert_eq!(analysis.ply,2);
        assert_eq!(analysis.route,final_move.view.solution.clone().unwrap());
        let replay = move_full_line(&mut db, move_at(2, "h4d4"), FullLineSurface::Study)?;
        assert_eq!(
            serde_json::to_value(replay)?,
            serde_json::to_value(final_move)?
        );
        assert_eq!(before, db.total_changes());
        Ok(())
    }

    fn deny_game_tactic_origins(db: &Connection) {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "tactics" | "fork_findings" | "games" | "position_notes",
                ..
            }
            | AuthAction::Read { table_name: "lichess_plays", column_name: "game_study" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
    }

    fn test_day(db: &mut Connection) -> Result<()> {
        while !queue_store::seed_batch(db)? {}
        daily_store::prepare_test_day(db, Utc::now().timestamp())
    }

    #[test]
    fn next_consumes_the_published_target_without_reading_mix_inputs() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("prepared.sqlite3"))?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for card in ["a", "b"] {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
                (card, &fen),
            )?;
            db.execute("INSERT INTO learning VALUES(?1,1,1,?2,?2)", (card, now - 1))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let generation: i64 = db.query_row(
            "SELECT head FROM study_order_state WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let targets = db
            .prepare("SELECT card FROM study_order_entry WHERE generation=?1 ORDER BY ordinal")?
            .query_map([generation], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(targets.len(), 2);
        // Publish the opposite valid order for these equally due tactics.
        db.execute(
            "UPDATE study_order_entry SET ordinal=ordinal+2 WHERE generation=?1",
            [generation],
        )?;
        db.execute(
            "UPDATE study_order_entry SET ordinal=3-ordinal WHERE generation=?1",
            [generation],
        )?;

        let guard = |context: AuthContext<'_>| {
            use AuthAction::*;
            use Authorization::{Allow, Deny};

            if let Some(allowed) = crate::capture_recall::candidate_projection_access(context) {
                return if allowed { Allow } else { Deny };
            }
            // Schema maintenance is part of the addressed write capability.
            // Permit only the trigger relations and columns used by issuance.
            if let Some(trigger) = context.accessor.filter(|name| *name != "study_order_entry") {
                let allowed = match trigger {
                    "capture_grant_eligible" => matches!(context.action,
                        Select | Read { table_name: "capture_recall_eligible" | "capture_recall" | "learning", column_name: "card_id" }),
                    "capture_recall_eligible" => matches!(context.action,
                        Select | Read { table_name: "cards", column_name: "id" | "kind" | "tactic_captured" }),
                    "capture_recall_waiting" => matches!(
                        context.action,
                        Select
                            | Function { function_name: "count" }
                            | Read { table_name: "capture_recall", column_name: "card_id" | "after_completion" }
                            | Read { table_name: "study_recent_completion", column_name: "card" | "completed" }
                    ),
                    "queue_issued_release" | "queue_issued_reserve" | "queue_pending_release" => {
                        match context.action {
                            Read {
                                table_name: "prepared_queue" | "queue_issued" | "queue_pending",
                                column_name: "card_id",
                                ..
                            }
                            | Update {
                                table_name: "prepared_queue",
                                column_name: "reserved",
                            }
                            | Select => true,
                            _ => false,
                        }
                    }
                    "daily_due_removed" => match context.action {
                        Read {
                            table_name: "daily_day",
                            column_name: "day",
                            ..
                        }
                        | Read {
                            table_name: "daily_due",
                            column_name: "day" | "generation",
                            ..
                        }
                        | Read {
                            table_name: "daily_due_size",
                            column_name: "day" | "generation" | "remaining",
                            ..
                        }
                        | Update {
                            table_name: "daily_due_size",
                            column_name: "remaining",
                        }
                        | Delete {
                            table_name: "daily_due_size",
                        } => true,
                        _ => false,
                    },
                    "daily_new_commit" => match context.action {
                        Read {
                            table_name,
                            column_name,
                            ..
                        } => match table_name {
                            "daily_day" => {
                                matches!(column_name, "day" | "opening_charged" | "tactic_charged")
                            }
                            "daily_new" => matches!(
                                column_name,
                                "committed" | "day" | "generation" | "kind" | "waiting"
                            ),
                            "daily_new_size" => matches!(
                                column_name,
                                "day" | "generation" | "kind" | "ready" | "total"
                            ),
                            _ => false,
                        },
                        Update {
                            table_name: "daily_day",
                            column_name: "opening_charged" | "tactic_charged",
                        }
                        | Update {
                            table_name: "daily_new_size",
                            column_name: "ready" | "total",
                        } => true,
                        _ => false,
                    },
                    "study_order_due_removed"
                    | "study_order_pending_delete"
                    | "study_order_slot" => match context.action {
                        Read {
                            table_name,
                            column_name,
                            ..
                        } => match table_name {
                            "daily_clock" => column_name == "current_day",
                            "daily_day" => matches!(
                                column_name,
                                "day" | "due_head" | "opening_new_head" | "tactic_new_head"
                            ),
                            "daily_due" => matches!(column_name, "day" | "generation"),
                            "daily_new" => matches!(
                                column_name,
                                "committed" | "day" | "generation" | "kind" | "waiting"
                            ),
                            "study_order_state" => matches!(
                                column_name,
                                "basis" | "captured_revision" | "revision" | "singleton"
                            ),
                            _ => false,
                        },
                        Update {
                            table_name: "study_order_state",
                            column_name: "revision",
                        }
                        | Select => true,
                        _ => false,
                    },
                    _ => false,
                };
                return if allowed { Allow } else { Deny };
            }
            let allowed = match context.action {
                Read {
                    table_name,
                    column_name,
                    ..
                } => match table_name {
                    "daily_due" => matches!(column_name, "card_id" | "day" | "generation"),
                    "daily_new" => matches!(
                        column_name,
                        "card_id" | "day" | "generation" | "kind" | "committed"
                    ),
                    "daily_day" => matches!(
                        column_name,
                        "day"
                            | "due_head"
                            | "opening_new_head"
                            | "tactic_new_head"
                            | "commitments"
                            | "mix_balance"
                    ),
                    "daily_clock" => column_name == "due_generation",
                    "capture_grant_eligible" => column_name == "card_id" && context.accessor.is_none(),
                    "capture_recall_waiting" => column_name == "card_id" && context.accessor.is_none(),
                    "prepared_queue" => matches!(
                        column_name,
                        "card_id" | "kind" | "active" | "availability_version" | "schedule_version"
                    ),
                    "queue_state" => matches!(column_name, "singleton" | "selected" | "last_kind"),
                    // SQLite checks these foreign keys when preparing the issued
                    // attempt and the optional full-line play inserts.
                    "study_answer_archive" => column_name == "attempt",
                    "opening_miss_receipts" | "opening_route_miss" => column_name == "assessment",
                    "lichess_starts" | "lichess_moves" => column_name == "play",
                    "metadata"
                    | "study"
                    | "attempts"
                    | "study_work"
                    | "cards"
                    | "opening_session_current"
                    | "opening_session_run"
                    | "lichess_cards"
                    | "lichess_plays"
                    | "lichess_versions"
                    | "queue_issued"
                    | "queue_pending"
                    | "prepared_queue_state"
                    | "study_order_state"
                    | "study_order_entry"
                    | "sqlite_master" => true,
                    _ => false,
                },
                Insert { table_name } => matches!(
                    table_name,
                    "attempts" | "lichess_plays" | "study_work" | "queue_issued"
                ),
                Delete { table_name } => {
                    matches!(table_name, "daily_due" | "queue_pending" | "queue_issued")
                }
                Update { table_name, .. } => matches!(
                    table_name,
                    "daily_new" | "daily_day" | "study" | "queue_state" | "study_order_state"
                ),
                _ => true,
            };
            if allowed {
                Allow
            } else {
                eprintln!("Denied Next access: {:?}", context.action);
                Deny
            }
        };
        let input = || Next {
            after: None,
            dataset: None,
        };
        // Inject unauthorized policy reads into the real lookup on this
        // connection only. Each rejected attempt must preserve the head.
        for query in [
            "SELECT count(*) FROM main.daily_due_size",
            "SELECT max(ordinal) FROM main.daily_due",
            "SELECT max(after_completion) FROM main.opening_route_miss",
            "SELECT max(after_completion) FROM main.capture_recall",
            "SELECT card_id FROM main.capture_grant_eligible LIMIT 1",
            "SELECT max(attempt) FROM main.capture_grant",
            "SELECT max(completed) FROM main.study_recent_completion",
            "SELECT card_id FROM main.capture_recall_waiting LIMIT 1",
        ] {
            db.execute_batch(&format!(
                "CREATE TEMP VIEW study_order_entry AS
                 SELECT * FROM main.study_order_entry WHERE coalesce(({query}),0)>=0;"
            ))?;
            db.flush_prepared_statement_cache();
            db.authorizer(Some(guard));
            let rejected = next_at(&mut db, input(), now)
                .err()
                .expect("forbidden read");
            assert!(
                matches!(
                    rejected.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::SqliteFailure(error, _))
                        if error.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
                ),
                "{rejected:#}"
            );
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            db.execute_batch("DROP VIEW temp.study_order_entry")?;
        }
        db.execute_batch(
            "CREATE TEMP TRIGGER forbidden_issue_policy AFTER INSERT ON main.queue_issued
             BEGIN SELECT count(*) FROM main.daily_due_size; END;",
        )?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(guard));
        assert!(next_at(&mut db, input(), now).is_err());
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute_batch("DROP TRIGGER temp.forbidden_issue_policy")?;
        db.flush_prepared_statement_cache();
        let display_reads = Arc::new(AtomicUsize::new(0));
        let observed_reads = display_reads.clone();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name: "prepared_queue",
                column_name: "due_at" | "tactic_source",
            } = context.action
            {
                observed_reads.fetch_add(1, Ordering::Relaxed);
            }
            guard(context)
        }));
        let issued = next_at(&mut db, input(), now)?.expect("published target");
        assert_eq!(
            display_reads.load(Ordering::Relaxed),
            0,
            "Study must never request queue display metadata"
        );
        assert_eq!(
            study_store::test_attempt_card(&db, issued.attempt)?,
            targets[1]
        );
        Ok(())
    }

    fn pending(db: &Connection, card: &str, order: i64) -> Result<()> {
        db.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT card_id,kind,availability_version,0,?2,NULL FROM prepared_queue WHERE card_id=?1",
            (card,order),
        )?;
        Ok(())
    }

    #[test]
    fn full_line_and_ordinary_publication_keep_distinct_cards_in_both_orders() -> Result<()> {
        use crate::catalog::{self, TacticInput};

        for full_line_first in [false, true] {
            let files = tempfile::tempdir()?;
            let mut db = db::Database::init(&files.path().join("cards.sqlite3"))?;
            let route = chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
            };
            let exercise = |version: &str, route: chess::Route| {
                full_line::PublishedExercise::from_source(
                    "publisher",
                    "shared",
                    version.into(),
                    route,
                )
            };
            let first = exercise("1", route.clone())?;
            let register_full_line = |db: &mut Connection| -> Result<String> {
                let tx = db.transaction_with_behavior(Immediate)?;
                full_line_store::publish(&tx, &first)?;
                let id = full_line_store::register_card(&tx, &first, "First title")?;
                tx.commit()?;
                Ok(id)
            };
            let early_card = if full_line_first {
                Some(register_full_line(&mut db)?)
            } else {
                None
            };
            let ordinary = catalog::apply_tactic(
                &db,
                &catalog::prepare_tactic(TacticInput {
                    name: "Single-answer card",
                    route: &route,
                    answers: &route.moves[..1],
                    source: None,
                })?,
            )?;
            test_day(&mut db)?;
            pending(&db, &ordinary, 0)?;
            daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
            let issued = next(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
            )?
            .unwrap();
            assert!(matches!(
                issued.activity,
                crate::study::Activity::SingleAnswer { .. }
            ));
            let intent = || AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset.clone(),
                action: AnswerAction::Play("e2e4".into()),
            };
            let accepted = serde_json::to_value(answer(&mut db, intent())?)?;
            let card = match early_card {
                Some(id) => id,
                None => register_full_line(&mut db)?,
            };
            assert_ne!(card, ordinary);

            let tx = db.transaction_with_behavior(Immediate)?;
            let updated = exercise("2", route.clone())?;
            full_line_store::publish(&tx, &updated)?;
            let changes = tx.total_changes();
            assert_eq!(
                full_line_store::register_card(&tx, &first, "Replay title")?,
                card
            );
            assert!(full_line_store::register_card(&tx, &updated, "New revision").is_err());
            let conflicting_route = exercise(
                "1",
                chess::Route {
                    fen: route.fen.clone(),
                    moves: vec!["a2a3".into()],
                },
            )?;
            assert!(
                full_line_store::register_card(&tx, &conflicting_route, "Different content")
                    .is_err()
            );
            let legacy =
                full_line::PublishedExercise::from_legacy_pack("00000".into(), "1".into(), route)?;
            assert!(full_line_store::register_card(&tx, &legacy, "Bypass first play").is_err());
            assert_eq!(tx.total_changes(), changes);
            let title: String =
                tx.query_row("SELECT title FROM cards WHERE id=?1", [&card], |r| r.get(0))?;
            assert_eq!(title, "First title");
            tx.commit()?;

            assert!(matches!(
                study_store::current(&db)?.unwrap().activity,
                crate::study::Activity::SingleAnswer {
                    result: Some(_),
                    ..
                }
            ));
            let changes = db.total_changes();
            assert_eq!(serde_json::to_value(answer(&mut db, intent())?)?, accepted);
            assert_eq!(db.total_changes(), changes);

            test_day(&mut db)?;
            pending(&db, &card, 0)?;
            daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
            let full = next(
                &mut db,
                Next {
                    after: Some(issued.attempt),
                    dataset: Some(issued.dataset.clone()),
                },
            )?
            .unwrap();
            let crate::study::Activity::FullLine { puzzle, .. } = full.activity else {
                panic!("Independent card must issue as a full line");
            };
            move_full_line(
                &mut db,
                full_line::Move {
                    dataset: full.dataset,
                    play: puzzle.play,
                    step: 0,
                    played: None,
                },
                FullLineSurface::Study,
            )?;
            assert_eq!(
                db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
                2
            );
        }
        Ok(())
    }

    #[test]
    fn issued_full_line_from_another_source_survives_catalog_failure() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        for (first_move, solves) in [("e2e4", true), ("d2d4", false)] {
            let directory = tempfile::tempdir()?;
            let mut db = db::Database::init(&directory.path().join("study.sqlite3"))?;
            let route = chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: if solves {
                    vec![first_move.into(), "e7e5".into(), "g1f3".into()]
                } else {
                    vec![first_move.into(), "d7d5".into(), "c2c4".into()]
                },
            };
            let tx = db.transaction_with_behavior(Immediate)?;
            let published = |route| {
                full_line::PublishedExercise::from_source("fixture", "exercise", "1".into(), route)
            };
            let invalid = chess::Route {
                fen: route.fen.clone(),
                moves: vec!["a2a5".into()],
            };
            assert!(published(invalid).is_err());
            let castle = |played: &str| chess::Route {
                fen: "4k3/8/8/8/8/8/8/4K2R w K - 0 1".into(),
                moves: vec![played.into()],
            };
            assert!(published(castle("e1h1")).is_err());
            assert!(published(castle("e1g1")).is_ok());

            let exercise = published(chess::Route {
                fen: String::new(),
                moves: route.moves.clone(),
            })?;
            assert_eq!(exercise.route().fen, route.fen);
            full_line_store::publish(&tx, &exercise)?;
            full_line_store::publish(&tx, &exercise)?;
            let other_route = chess::Route {
                fen: route.fen.clone(),
                moves: vec!["a2a3".into()],
            };
            assert!(full_line_store::publish(&tx, &published(other_route)?).is_err());
            full_line_store::register_card(&tx, &exercise, "Imported exercise")?;
            tx.commit()?;
            test_day(&mut db)?;
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "lichess_catalog" | "lichess_packs" | "lichess_members",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));

            let issued = next(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
            )?
            .unwrap();
            let crate::study::Activity::FullLine { puzzle, .. } = issued.activity else {
                panic!("Published version must issue as a full line");
            };
            assert_eq!(puzzle.puzzle, "fixture:exercise");
            assert_eq!(puzzle.fen, route.fen);
            assert!(puzzle.solution.is_none());
            assert_eq!(
                serde_json::to_value(study_store::current(&db)?.unwrap().activity)?["puzzle"],
                serde_json::to_value(&puzzle)?,
            );
            assert!(matches!(
                answer(
                    &mut db,
                    AnswerIntentV1 {
                        attempt: issued.attempt,
                        dataset: issued.dataset.clone(),
                        action: AnswerAction::Reveal,
                    }
                )
                .err()
                .and_then(|e| e.downcast::<Conflict>().ok()),
                Some(Conflict::FullSolution)
            ));

            let movement = |step, played: Option<&str>| full_line::Move {
                dataset: issued.dataset.clone(),
                play: puzzle.play,
                step,
                played: played.map(str::to_owned),
            };
            let first = move_full_line(&mut db, movement(0, Some("e2e4")), FullLineSurface::Study)?;
            let finish = if solves {
                assert_eq!(first.view.step, 2);
                assert!(first.view.result.is_none());
                let learned: i64 =
                    db.query_row("SELECT count(*) FROM learning", [], |r| r.get(0))?;
                assert_eq!(learned, 0);
                move_full_line(&mut db, movement(2, None), FullLineSurface::Study)?
            } else {
                assert_eq!(first.view.step, 0);
                move_full_line(&mut db, movement(0, Some("e2e4")), FullLineSurface::Study)?
            };
            assert!(matches!(
                finish.view.result.as_ref().unwrap().rating,
                Rating::Again
            ));
            assert!(matches!(
                finish.view.result.as_ref().unwrap().repeat,
                RepeatDisposition::Deferred
            ));
            let mut correction = finish.view.correction.clone().expect("miss requires correction");
            assert_eq!(next(&mut db, Next { after: Some(issued.attempt), dataset: Some(issued.dataset.clone()) })?.unwrap().attempt, issued.attempt);
            while let Some(played) = correction.guide.clone() {
                correction = correct_tactic(&mut db, crate::tactic_correction::Command {
                    dataset: issued.dataset.clone(), activity: finish.view.play, step: correction.step, played,
                }, "puzzle", true)?;
            }
            daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
            let next_issued = next(
                &mut db,
                Next {
                    after: Some(issued.attempt),
                    dataset: Some(issued.dataset.clone()),
                },
            )?
            .unwrap();
            assert_ne!(next_issued.attempt, issued.attempt);
            let changes = db.total_changes();
            let replay =
                move_full_line(&mut db, movement(0, Some("e2e4")), FullLineSurface::Study)?;
            assert_eq!(serde_json::to_value(replay)?, serde_json::to_value(first)?);
            assert_eq!(db.total_changes(), changes);
            assert_eq!(
                db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM lichess_moves", [], |r| r
                    .get::<_, i64>(0))?,
                if solves { 2 } else { 1 }
            );
        }
        Ok(())
    }

    #[test]
    fn first_answer_uses_addressed_queue_membership_amid_unpublished_slots() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        fn measure(noise: usize, predecessor: Option<i32>) -> Result<usize> {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("answer.sqlite3");
            let mut db = if let Some(version) = predecessor {
                db::Database::predecessor(&path, version)?
            } else {
                db::Database::init(&path)?
            };
            let fen = chess::fen(&chess::position("")?);
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('issued','tactic','Issued','white',?1,'issued',json_array('e2e4'))",
                [&fen],
            )?;
            if predecessor.is_some() {
                db::Database::add_card_action_fixture(&db)?;
                // This test uses the current issuer to seed an older on-disk fixture.
                db.execute_batch(
                    "ALTER TABLE opening_session_run ADD COLUMN issued_repertoire_label TEXT;",
                )?;
            }
            test_day(&mut db)?;
            let issued = next(
                &mut db,
                Next {
                    dataset: None,
                    after: None,
                },
            )?
            .unwrap();
            if predecessor.is_some() {
                db.execute_batch(
                    "ALTER TABLE opening_session_run DROP COLUMN issued_repertoire_label;",
                )?;
                db::Database::remove_card_action_fixture(&db)?;
            }
            let day: String = db.query_row(
                "SELECT current_day FROM daily_clock WHERE singleton=1",
                [],
                |row| row.get(0),
            )?;
            // An unpublished generation may be partially staged while Study accepts
            // its already-issued grade. These slots cannot affect that command.
            let tx = db.transaction()?;
            tx.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 WHERE ?1>0 UNION ALL SELECT i+1 FROM n WHERE i<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 SELECT printf('unpublished%05d',i),'opening','Unpublished','white',?2,
                        printf('unpublished%05d',i),json_array('e2e4') FROM n",
                (noise, fen),
            )?;
            tx.execute(
                "INSERT INTO daily_new_stage(generation,day,kind,expires) VALUES(100,?1,'opening',NULL)",
                [&day],
            )?;
            tx.execute(
                "INSERT INTO daily_new(day,card_id,kind,ordinal,availability_version,parents,waiting,committed,generation)
                 SELECT ?1,card_id,kind,row_number() OVER(ORDER BY card_id),availability_version,'[]',0,0,100
                 FROM prepared_queue WHERE kind='opening'",
                [&day],
            )?;
            tx.commit()?;
            if predecessor.is_some() {
                drop(db);
                db::Database::migrate_games(&path)?;
                db = db::Database::init(&path)?;
                assert_eq!(study_store::current(&db)?.unwrap().attempt, issued.attempt);
            }

            assert_eq!(db::Database::version(&db)?, db::SCHEMA);
            let steps = Arc::new(AtomicUsize::new(0));
            let measured = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    measured.fetch_add(1, Relaxed);
                    false
                }),
            );
            let command = || AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset.clone(),
                action: AnswerAction::Play("e2e4".into()),
            };
            let accepted = answer(&mut db, command())?;
            db.progress_handler(0, None::<fn() -> bool>);
            let changes = db.total_changes();
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM daily_new WHERE generation=100",
                    [],
                    |row| row.get::<_, usize>(0)
                )?,
                noise,
            );
            assert_eq!(serde_json::to_value(&accepted)?["rating"], "Good");
            assert_eq!(
                serde_json::to_value(answer(&mut db, command())?)?,
                serde_json::to_value(accepted)?
            );
            assert_eq!(db.total_changes(), changes);
            assert_eq!(
                db.query_row("SELECT count(*) FROM learning", [], |r| r
                    .get::<_, usize>(0))?,
                1
            );
            Ok(steps.load(Relaxed))
        }

        for (predecessor, schema) in [
            (None, "fresh"),
            (Some(50), "schema-50 predecessor"),
            (Some(51), "schema-51 predecessor"),
        ] {
            let small = measure(0, predecessor)?;
            let large = measure(10_000, predecessor)?;
            eprintln!(
                "{schema} first Answer VM steps with 0 and 10,000 unpublished slots: {small}, {large}"
            );
            assert!(
                large <= small + 64,
                "{schema} Answer VM steps grew from {small} to {large}"
            );
        }
        Ok(())
    }

    #[test]
    fn pending_next_and_again_work_stays_bounded_as_catalog_grows() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        fn measure(noise: usize, first: &str) -> Result<(String, usize, usize)> {
            let files = tempfile::tempdir()?;
            let mut db = crate::db::Database::init(&files.path().join("tempo.sqlite3"))?;
            db.execute_batch("UPDATE metadata SET dataset='fixture'")?;
            let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
            for id in ["a", "b"] {
                db.execute(
                    r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                     VALUES (?1,'tactic',?1,'white',?2,?1,'["e2e4"]')"#,
                    (id, fen),
                )?;
            }
            db.execute_batch(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,quarantined,repertoire_id)
                 VALUES ('quarantined','opening','','white','unused','unused','[]',1,'fixture');
                 UPDATE prepared_queue_state SET ready=1;",
            )?;
            test_day(&mut db)?;
            pending(&db, first, 0)?;
            pending(&db, if first == "a" { "b" } else { "a" }, 1)?;
            db.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 WHERE ?1>0 UNION ALL SELECT i+1 FROM n WHERE i<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers,quarantined,repertoire_id)
                 SELECT printf('unrelated%06d',i),'opening','','white','unused','unused','[]',1,'fixture' FROM n",
                [noise],
            )?;
            daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
            let steps = Arc::new(AtomicUsize::new(0));
            let count = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Relaxed);
                    false
                }),
            );
            let review = next(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
            )?
            .unwrap();
            let next_steps = steps.swap(0, Relaxed);
            answer(
                &mut db,
                AnswerIntentV1 {
                    attempt: review.attempt,
                    dataset: review.dataset,
                    action: crate::study::AnswerAction::Reveal,
                },
            )?;
            let answer_steps = steps.load(Relaxed);
            Ok((
                study_store::test_attempt_card(&db, review.attempt)?,
                next_steps,
                answer_steps,
            ))
        }

        let small = measure(0, "a")?;
        let large = measure(100_000, "a")?;
        assert_eq!(small.0, "a");
        assert_eq!(large.0, "a");
        assert!(
            large.1 <= small.1 + 50,
            "Next steps grew from {} to {}",
            small.1,
            large.1
        );
        assert!(
            large.2 <= small.2 + 50,
            "Again steps grew from {} to {}",
            small.2,
            large.2
        );
        assert_eq!(measure(0, "b")?.0, "b");
        Ok(())
    }

    #[test]
    fn studied_commands_do_not_read_games_or_live_rank() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("tempo.sqlite3"))?;
        db.execute("UPDATE metadata SET dataset='fixture'", [])?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2500)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,quarantined,repertoire_id)
             SELECT printf('unavailable%04d',i),'opening','', 'white','unused','unused','[]',1,'fixture' FROM n",
        )?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
            VALUES ('a','tactic','Title','white',?1,'a','[\"e2e4\"]')",
            ["rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"],
        )?;
        test_day(&mut db)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name:
                    "games"
                    | "jobs"
                    | "mismatches"
                    | "missed_captures"
                    | "capture_qualification"
                    | "opening_order",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let review = next(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
        )?
        .unwrap();
        assert_eq!(study_store::test_attempt_card(&db, review.attempt)?, "a");
        let accepted = answer(
            &mut db,
            AnswerIntentV1 {
                attempt: review.attempt,
                dataset: review.dataset,
                action: crate::study::AnswerAction::Play("e2e4".into()),
            },
        )?;
        assert_eq!(serde_json::to_value(accepted)?["rating"], "Good");
        Ok(())
    }

    #[test]
    fn direct_tactic_again_preserves_an_overlapping_study_attempt() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("tempo.sqlite3"))?;
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        db.execute(
            r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
               VALUES ('study','tactic','Study','white',?1,'study','["e2e4"]')"#,
            [fen],
        )?;
        study_store::issue(&db, Some(("study", "tactic")))?;
        let study = study_store::current(&db)?.unwrap();
        let exercise = full_line::PublishedExercise::from_source(
            "fixture",
            "direct",
            "1".into(),
            chess::Route {
                fen: fen.into(),
                moves: vec!["e2e4".into()],
            },
        )?;
        let tx = db.transaction()?;
        full_line_store::publish(&tx, &exercise)?;
        let first = full_line_store::start_published(
            &tx,
            "start",
            exercise.key(),
            exercise.version(),
            false,
            "fixture",
        )?;
        tx.commit()?;
        let deliver = |db: &mut Connection| {
            move_full_line(
                db,
                full_line::Move {
                    dataset: first.dataset.clone(),
                    play: first.play,
                    step: 0,
                    played: None,
                },
                FullLineSurface::Tactics {
                    first_card: |_| full_line::InitialCard {
                        id: "direct".into(),
                        title: "Puzzle".into(),
                    },
                },
            )
        };
        let accepted = serde_json::to_value(deliver(&mut db)?.view.result)?;
        assert_eq!(accepted["rating"], "Again");
        let (card, draw) = db.query_row(
            "SELECT card_id,available_after-(SELECT selected FROM queue_state) FROM queue_pending",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, u8>(1)?)),
        )?;
        assert_eq!(card, "direct");
        assert!((5..=20).contains(&draw));
        let changes = db.total_changes();
        assert_eq!(
            serde_json::to_value(deliver(&mut db)?.view.result)?,
            accepted
        );
        assert_eq!(db.total_changes(), changes);
        assert_eq!(study_store::current(&db)?.unwrap().attempt, study.attempt);
        assert_eq!(study_store::unanswered_card(&db)?.as_deref(), Some("study"));
        Ok(())
    }

    #[test]
    fn pending_order_resumes_one_issued_target_and_survives_daily_rebuild() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("tempo.sqlite3"))?;
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        db.execute(
            r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES
               ('a','tactic','First','white',?1,'a','["e2e4"]'),
               ('b','tactic','Second','white',?1,'b','["e2e4"]')"#,
            [fen],
        )?;
        test_day(&mut db)?;
        pending(&db, "a", 0)?;
        pending(&db, "b", 1)?;
        daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
        let open = || Next {
            after: None,
            dataset: None,
        };
        let first = next(&mut db, open())?.expect("pending target");
        assert_eq!(study_store::test_attempt_card(&db, first.attempt)?, "a");
        assert_eq!(next(&mut db, open())?.unwrap().attempt, first.attempt);
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_issued", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        test_day(&mut db)?;
        assert_eq!(next(&mut db, open())?.unwrap().attempt, first.attempt);
        answer(
            &mut db,
            AnswerIntentV1 {
                attempt: first.attempt,
                dataset: first.dataset.clone(),
                action: AnswerAction::Play("e2e4".into()),
            },
        )?;
        let second = next(
            &mut db,
            Next {
                after: Some(first.attempt),
                dataset: Some(first.dataset),
            },
        )?
        .expect("second pending target");
        assert_eq!(study_store::test_attempt_card(&db, second.attempt)?, "b");
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn accepted_again_survives_a_missing_daily_plan_and_places_once() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("tempo.sqlite3"))?;
        db.execute("UPDATE metadata SET dataset='fixture'", [])?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES ('a','tactic','First','white',?1,'a','[\"e2e4\"]')",
            ["rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        study_store::issue(&db, Some(("a", "tactic")))?;
        let review = next(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
        )?
        .unwrap();
        let answer_command = || AnswerIntentV1 {
            attempt: review.attempt,
            dataset: "fixture".into(),
            action: crate::study::AnswerAction::Reveal,
        };
        let first = serde_json::to_value(answer(&mut db, answer_command())?)?;
        assert_eq!(first["rating"], "Again");
        let draw: u8 = db.query_row(
            "SELECT available_after-(SELECT selected FROM queue_state) FROM queue_pending",
            [],
            |row| row.get(0),
        )?;
        let continuation = || Next {
            after: Some(review.attempt),
            dataset: Some("fixture".into()),
        };
        assert_eq!(next(&mut db, continuation())?.unwrap().attempt, review.attempt);
        let correction = || crate::tactic_correction::Command { dataset: "fixture".into(), activity: review.attempt, step: 0, played: "e2e4".into() };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name, .. } if !matches!(table_name, "metadata" | "study" | "tactic_correction" | "tactic_correction_receipt") => Authorization::Deny,
            AuthAction::Insert { table_name } | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if !matches!(table_name, "tactic_correction" | "tactic_correction_receipt") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        // Controlled negative probe: the guard detects an unrelated Learning dependency.
        assert!(db.query_row("SELECT count(*) FROM learning", [], |row| row.get::<_,i64>(0)).is_err());
        let mut wrong = correction();
        wrong.played = "d2d4".into();
        let changes = db.total_changes();
        assert!(correct_tactic(&mut db, wrong, "answer", true).is_err());
        assert_eq!(db.total_changes(), changes);
        let changes = db.total_changes();
        let fixed = correct_tactic(&mut db, correction(), "answer", true)?;
        assert!(fixed.guide.is_none());
        assert_eq!(db.total_changes(), changes + 2);
        let changes = db.total_changes();
        correct_tactic(&mut db, correction(), "answer", true)?;
        assert_eq!(db.total_changes(), changes);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert!(matches!(next(&mut db, continuation()), Err(error) if error.is::<Preparing>()));
        assert_eq!(
            serde_json::to_value(answer(&mut db, answer_command())?)?,
            first
        );
        assert_eq!(
            db.query_row(
                "SELECT available_after-(SELECT selected FROM queue_state) FROM queue_pending",
                [],
                |row| row.get::<_, u8>(0)
            )?,
            draw
        );
        test_day(&mut db)?;
        let next_attempt = next(&mut db, continuation())?.unwrap().attempt;
        assert_ne!(next_attempt, review.attempt);
        assert_eq!(
            next(&mut db, continuation())?.unwrap().attempt,
            next_attempt
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |row| row
                .get::<_, u32>(0))?,
            0
        );
        assert_eq!(
            serde_json::to_value(answer(&mut db, answer_command())?)?,
            first
        );
        Ok(())
    }

    #[test]
    fn tactical_answer_replay_owns_the_cutover_reply() -> Result<()> {
        for version in [39, 40, 41] {
            check_tactical_answer_cutover(version)?;
        }
        Ok(())
    }

    fn check_tactical_answer_cutover(version: i32) -> Result<()> {
        use crate::study::{AnswerAction, AnswerReceipt, AnswerResultV1, Conflict};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering::Relaxed},
        };

        let files = tempfile::tempdir()?;
        let path = files.path().join("study-upgrade.sqlite3");
        let old = db::Database::predecessor(&path, version)?;
        old.execute("UPDATE metadata SET dataset='fixture'", [])?;
        let fen = chess::fen(&chess::position("")?);
        old.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,played_move)
             VALUES ('a','tactic','First','white',?1,'a','[\"e2e4\"]','d2d4')",
            [&fen],
        )?;
        let v1 = serde_json::to_string(&AnswerReceipt::Versioned {
            v1: AnswerResultV1 {
                feedback_title: None,
                action: AnswerAction::Play("e2e4".into()),
                rating: Rating::Good,
                repeat: RepeatDisposition::None,
                answers: vec!["e2e4".into()],
            },
        })?;
        let legacy = json!({"rating":"Good","repeat_after":null,
                            "answers":["e2e4"],"played_in_game":"g1f3"});
        old.execute(
            "INSERT INTO attempts(id,card_id,submission,result)
             VALUES (1,'a',NULL,?1),(2,'a','\"e2e4\"',?2),(3,'a',NULL,NULL),(4,'a',NULL,NULL)",
            (v1, legacy.to_string()),
        )?;
        old.execute("UPDATE study SET active=3", [])?;
        old.execute("UPDATE opening_playback SET delay_ms=350", [])?;
        drop(old);

        db::Database::migrate_games(&path)?;
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::open(&path)?;
        assert_eq!(
            db.query_row("SELECT delay_ms FROM opening_playback", [], |r| r
                .get::<_, i64>(0))?,
            350
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM study_answer_archive", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(study_store::state(&db)?, Some(3));
        assert_eq!(
            db.query_row(
                "SELECT id,issued_answers FROM attempts WHERE issued_answers IS NOT NULL",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )?,
            (3, "[\"e2e4\"]".into())
        );
        db.execute(
            "UPDATE cards SET played_move='c2c4',answers='[\"d2d4\"]' WHERE id='a'",
            [],
        )?;
        db.execute("UPDATE study SET active=1", [])?;
        db.flush_prepared_statement_cache();
        let replay = Arc::new(AtomicBool::new(true));
        let replay_guard = Arc::clone(&replay);
        let issuing = Arc::new(AtomicBool::new(false));
        let issuing_guard = Arc::clone(&issuing);
        db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "cards",
                column_name: "answers",
            } if !issuing_guard.load(Relaxed) => Authorization::Deny,
            AuthAction::Read {
                table_name: "attempts",
                column_name: "issued_answers",
            } if replay_guard.load(Relaxed) => Authorization::Deny,
            AuthAction::Read {
                table_name: "cards",
                column_name: "played_move",
            }
            | AuthAction::Read {
                table_name: "games" | "mismatches" | "missed_captures",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));

        let intent = |attempt, played: &str| AnswerIntentV1 {
            attempt,
            dataset: "fixture".into(),
            action: AnswerAction::Play(played.into()),
        };
        let changes = db.total_changes();
        let expected = json!({"rating":"Good","repeat_after":null,"answers":["e2e4"],
                              "display_move":"e2e4","played_in_game":"d2d4"});
        assert_eq!(
            serde_json::to_value(answer(&mut db, intent(1, "e2e4"))?)?,
            expected
        );
        assert_eq!(
            serde_json::to_value(study_store::current(&db)?)?["result"],
            expected
        );
        assert_eq!(
            serde_json::to_value(answer(&mut db, intent(2, "e2e4"))?)?["played_in_game"],
            "g1f3"
        );
        assert!(
            matches!(answer(&mut db, intent(1,"d2d4")), Err(error) if matches!(error.downcast_ref::<Conflict>(), Some(Conflict::Submission)))
        );
        assert_eq!(db.total_changes(), changes);
        replay.store(false, Relaxed);
        db.flush_prepared_statement_cache();
        db.execute("UPDATE study SET active=3", [])?;
        let predecessor = db
            .prepare(
                "SELECT a.card_id,coalesce(a.issued_answers,c.answers) FROM attempts a
             JOIN cards c ON c.id=a.card_id WHERE a.id=?1 AND c.kind='tactic'",
            )
            .err();
        assert!(
            matches!(predecessor, Some(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("cards.answers") && message.contains("prohibited"))
        );
        let retained = serde_json::to_value(answer(&mut db, intent(3, "e2e4"))?)?;
        assert_eq!(retained["rating"], "Good");
        assert_eq!(retained["played_in_game"], serde_json::Value::Null);
        db.execute("UPDATE study SET active=4", [])?;
        let changes = db.total_changes();
        assert!(
            matches!(answer(&mut db, intent(4,"d2d4")), Err(error) if matches!(error.downcast_ref::<Conflict>(), Some(Conflict::Attempt)))
        );
        assert_eq!(db.total_changes(), changes);
        issuing.store(true, Relaxed);
        db.flush_prepared_statement_cache();
        study_store::issue(&db, Some(("a", "tactic")))?;
        issuing.store(false, Relaxed);
        db.flush_prepared_statement_cache();
        let active = study_store::state(&db)?.unwrap();
        let fresh = serde_json::to_value(answer(&mut db, intent(active, "d2d4"))?)?;
        assert_eq!(fresh["rating"], "Good");
        assert_eq!(fresh["played_in_game"], serde_json::Value::Null);
        replay.store(true, Relaxed);
        db.flush_prepared_statement_cache();
        let changes = db.total_changes();
        assert_eq!(
            serde_json::to_value(answer(&mut db, intent(active, "d2d4"))?)?,
            fresh
        );
        assert_eq!(db.total_changes(), changes);

        drop(db);
        let mut reopened = db::Database::open(&path)?;
        let changes = reopened.total_changes();
        assert_eq!(
            serde_json::to_value(answer(&mut reopened, intent(active, "d2d4"))?)?,
            fresh
        );
        assert_eq!(reopened.total_changes(), changes);
        Ok(())
    }

    #[tokio::test]
    async fn opening_handoff_requires_the_exact_leave_and_reports_only_a_successor() -> Result<()> {
        use crate::catalog;
        use serde_json::json;

        let files = tempfile::tempdir()?;
        let path = files.path().join("handoff.sqlite3");
        let mut db = db::Database::init(&path)?;
        catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name": "Fixture", "color": "white", "route": {"fen": "", "moves": ["e2e4"]}
            }))?,
            None,
        )?;
        test_day(&mut db)?;
        let next_command = || Next {
            after: None,
            dataset: None,
        };
        let view = serde_json::to_value(next(&mut db, next_command())?.unwrap())?;
        let dataset = view["dataset"].as_str().unwrap().to_string();
        let run = view["opening"]["run"].as_i64().unwrap();
        let revision = view["opening"]["revision"].as_i64().unwrap();
        let step = |revision| opening_line::StepQuery {
            dataset: dataset.clone(),
            run,
            revision,
        };
        let status = db::interactive::study::opening_handoff(path);
        assert!(status.execute(step(revision)).await.is_err());
        let leave = opening_line::Command {
            dataset: dataset.clone(),
            run,
            revision,
            action: json!({"kind":"leave"}),
        };
        let reply = opening_command(&mut db, leave)?;
        assert!(reply["view"].is_null());
        assert!(status.execute(step(revision + 1)).await.is_err());
        assert_eq!(status.execute(step(revision)).await?, b"false");
        daily_store::order::prepare_test(&mut db, Utc::now().timestamp())?;
        let successor = serde_json::to_value(next(&mut db, next_command())?.unwrap())?;
        assert_eq!(status.execute(step(revision)).await?, b"true");
        opening_command(
            &mut db,
            opening_line::Command {
                dataset: dataset.clone(),
                run: successor["opening"]["run"].as_i64().unwrap(),
                revision: successor["opening"]["revision"].as_i64().unwrap(),
                action: json!({"kind":"leave"}),
            },
        )?;

        // An independent practice request cannot settle a Daily handoff.
        use crate::contrast_content::{Board, Pair};
        let board = |fen: &str, answer: &str| Board {
            position: crate::chess::position_id(&crate::chess::position(fen).unwrap()),
            fen: fen.into(),
            answer: answer.into(),
            version: "v1".into(),
            repertoire: "book".into(),
            confused: false,
            epoch: 1,
            reset: 1,
        };
        let pair = Pair {
            id: "pair".into(),
            evidence: String::new(),
            color: "white".into(),
            boards: [
                board(
                    "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
                    "g1f3",
                ),
                board(
                    "rnbqkb1r/pppppppp/5n2/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 2",
                    "b1c3",
                ),
            ],
        };
        let request = json!({"dataset":dataset,"request":"00000000-0000-4000-8000-000000000001","address":{}});
        let crate::contrast::Practice::Start(start) =
            crate::contrast::practice(&db, request, Ok(vec![]))?
        else {
            unreachable!()
        };
        crate::contrast::start(&db, start, &pair)?;
        assert_eq!(status.execute(step(revision)).await?, b"false");
        crate::contrast::issue(&db, &pair)?;
        assert_eq!(status.execute(step(revision)).await?, b"true");
        Ok(())
    }

    #[test]
    fn next_uses_the_same_contextual_exercise_for_fresh_retained_and_retry_targets() -> Result<()> {
        use crate::catalog;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use serde_json::{Value, json};
        for source in ["fresh", "retained", "retry"] {
            let files = tempfile::tempdir()?;
            let mut db = db::Database::init(&files.path().join("origin.sqlite3"))?;
            let now = Utc::now().timestamp();
            let route = chess::Route {
                fen: String::new(),
                moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            };
            let repertoire = catalog::apply_opening(
                &db,
                &catalog::prepare_opening(&catalog::OpeningInput {
                    name: "Giuoco Piano".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: route.clone(),
                })?,
                None,
                false,
            )?;
            let mut cards = Vec::new();
            for ply in [0, 2, 4, 6] {
                let position = chess::position_id(&chess::board_at(&route, ply)?);
                let card: String = db.query_row(
                    "SELECT id FROM cards WHERE repertoire_id=?1 AND position_id=?2",
                    (&repertoire, position),
                    |r| r.get(0),
                )?;
                db.execute(
                    "INSERT INTO learning VALUES(?1,3.0,5.0,?2,?3)",
                    (
                        &card,
                        now - 172_800,
                        if ply == 6 { now - 60 } else { now + 86_400 },
                    ),
                )?;
                cards.push(card);
            }
            test_day(&mut db)?;
            match source {
                "retained" => pending(&db, &cards[3], 0)?,
                "retry" => {
                    db.execute(
                        "INSERT INTO attempts(card_id,result) VALUES(?1,?2)",
                        (&cards[3], r#"{"rating":"Again","answers":["c2c3"]}"#),
                    )?;
                    queue_store::admit_repeat(
                        &db,
                        &cards[3],
                        db.last_insert_rowid(),
                        now - 86_400,
                    )?;
                }
                _ => (),
            }
            daily_store::order::prepare_test(&mut db, now)?;
            let mut view = serde_json::to_value(
                next_at(
                    &mut db,
                    Next {
                        after: None,
                        dataset: None,
                    },
                    now,
                )?
                .unwrap(),
            )?;
            assert_eq!(view["activity_mode"], "opening_line", "{source}");
            assert_eq!(view["opening"]["prompts"], 4, "{source}");
            assert_eq!(view["opening"]["role"], "recall", "{source}");
            assert_eq!(view["fen"], chess::fen(&chess::position("")?), "{source}");
            assert_eq!(
                db.query_row("SELECT count(*) FROM opening_session_coverage", [], |r| r
                    .get::<_, i64>(
                    0
                ))?,
                0
            );
            let initial_updates: Vec<(String, i64, i64)> = db
                .prepare("SELECT card_id,last_at,due_at FROM learning ORDER BY card_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let command = |view: &Value, action: Value| -> Result<opening_line::Command> {
                Ok(serde_json::from_value(
                    json!({"dataset":view["dataset"],"run":view["opening"]["run"],
                    "revision":view["opening"]["revision"],"action":action}),
                )?)
            };
            // After selection, correct context progression has no permission to
            // read any selection/generation table through the real application.
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name, .. }
                    if table_name.starts_with("daily_")
                        || table_name.starts_with("prepared_")
                        || table_name.starts_with("queue_")
                        || table_name.starts_with("repeat_")
                        || table_name == "deck" =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }));
            for movement in ["e2e4", "g1f3", "f1c4"] {
                assert_eq!(view["opening"]["role"], "recall", "{source}");
                let accepted = opening_command_at(
                    &mut db,
                    command(&view, json!({"kind":"play","movement":movement}))?,
                    now,
                )?;
                assert!(accepted["view"]["opening"]["assessment"].is_null());
                assert!(accepted["view"]["opening"]["feedback"]["rating"].is_null());
                view = opening_command_at(
                    &mut db,
                    command(&accepted["view"], json!({"kind":"advance"}))?,
                    now,
                )?["view"]
                    .clone();
            }
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            assert_eq!(view["opening"]["role"], "scheduled", "{source}");
            let unchanged: Vec<(String, i64, i64)> = db
                .prepare("SELECT card_id,last_at,due_at FROM learning ORDER BY card_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(
                initial_updates, unchanged,
                "context success has no schedule effect ({source})"
            );
            let complete = opening_command_at(
                &mut db,
                command(&view, json!({"kind":"play","movement":"c2c3"}))?,
                now,
            )?;
            assert_eq!(complete["view"]["opening"]["phase"], "complete");
            assert_eq!(
                complete["view"]["opening"]["feedback"]["moves"],
                json!(["c2c3"])
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_issued", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            let changes = db.total_changes();
            let repeated = opening_command_at(
                &mut db,
                command(&view, json!({"kind":"play","movement":"c2c3"}))?,
                now,
            )?;
            assert_eq!(repeated, complete);
            assert_eq!(changes, db.total_changes());
        }
        Ok(())
    }

    #[test]
    fn tactic_then_opening_leave_selects_new_work_without_reviving_the_old_tactic() -> Result<()> {
        use crate::catalog;
        use serde_json::{Value, json};
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("handoff.sqlite3"))?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES
            ('first','tactic','First tactic','white',?1,'first','["e2e4"]'),
            ('last','tactic','Last tactic','white',?1,'last','["d2d4"]')"#,
            [fen],
        )?;
        let repertoire = catalog::apply_opening(
            &db,
            &catalog::prepare_opening(&catalog::OpeningInput {
                name: "Opening".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
            })?,
            None,
            false,
        )?;
        let opening: String = db.query_row(
            "SELECT id FROM cards WHERE repertoire_id=?1",
            [repertoire],
            |r| r.get(0),
        )?;
        test_day(&mut db)?;
        pending(&db, "first", 0)?;
        pending(&db, &opening, 1)?;
        pending(&db, "last", 2)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let first = next_at(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
            now,
        )?
        .unwrap();
        assert_eq!(study_store::test_attempt_card(&db, first.attempt)?, "first");
        let answer_intent = || AnswerIntentV1 {
            attempt: first.attempt,
            dataset: first.dataset.clone(),
            action: AnswerAction::Play("e2e4".into()),
        };
        let accepted = serde_json::to_value(answer(&mut db, answer_intent())?)?;
        let opening = serde_json::to_value(
            next_at(
                &mut db,
                Next {
                    after: Some(first.attempt),
                    dataset: Some(first.dataset.clone()),
                },
                now,
            )?
            .unwrap(),
        )?;
        assert_eq!(opening["activity_mode"], "opening_line");
        let command = |view: &Value, action: Value| -> Result<opening_line::Command> {
            Ok(serde_json::from_value(
                json!({"dataset":view["dataset"],"run":view["opening"]["run"],
                "revision":view["opening"]["revision"],"action":action}),
            )?)
        };
        let complete = opening_command_at(
            &mut db,
            command(&opening, json!({"kind":"play","movement":"e2e4"}))?,
            now,
        )?;
        assert_eq!(complete["view"]["opening"]["phase"], "complete");
        let left = opening_command_at(
            &mut db,
            command(&complete["view"], json!({"kind":"leave"}))?,
            now,
        )?;
        assert!(left["view"].is_null());
        let last = next_at(
            &mut db,
            Next {
                after: None,
                dataset: Some(first.dataset.clone()),
            },
            now,
        )?
        .unwrap();
        assert_eq!(study_store::test_attempt_card(&db, last.attempt)?, "last");
        assert_ne!(last.attempt, first.attempt);
        let writes = db.total_changes();
        assert_eq!(
            serde_json::to_value(answer(&mut db, answer_intent())?)?,
            accepted
        );
        assert_eq!(writes, db.total_changes());
        assert_eq!(study_store::current(&db)?.unwrap().attempt, last.attempt);
        Ok(())
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ItalianFixture {
        Standard,
        Alternate,
        PoisonedContext,
        PendingTail,
        SavedContinuation,
        Schema73,
    }

    #[derive(Clone, Copy)]
    enum EvansPrefix {
        Exact,
        DifferentRoot,
        Transposed,
    }

    const EVANS_CONTEXT: &[(&str, &str)] =
        &[("recall", "e7e5"), ("recall", "b8c6"), ("recall", "f8c5")];

    #[test]
    fn evans_gambit_introductions_share_the_saved_prefix_and_continuation() -> Result<()> {
        for (prefix, context, grouped) in [
            (EvansPrefix::Exact, EVANS_CONTEXT, true),
            (EvansPrefix::DifferentRoot, &[][..], false),
            (
                EvansPrefix::Transposed,
                &[("show", "b8c6"), ("show", "e7e5"), ("recall", "f8c5")],
                false,
            ),
        ] {
            let fixture = tempfile::tempdir()?;
            let mut db = db::Database::init(&fixture.path().join("evans-gambit.sqlite3"))?;
            let now = Utc::now().timestamp();
            prepare_evans(&mut db, now, prefix)?;
            let view = evans_next(&mut db, now)?;
            let teach = evans_prefix(&mut db, now, view, context)?;
            finish_evans(&mut db, now, &teach, grouped)?;
        }
        Ok(())
    }

    fn prepare_evans(db: &mut Connection, now: i64, prefix: EvansPrefix) -> Result<()> {
        let complete = chess::parse_gap_pgn(
            "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. b4 Bxb4 5. c3 Ba5 6. Qb3 Qe7 *",
        )?
        .main;
        let save = |moves: usize, start_at: usize, parent: Option<&str>| {
            let mut route = complete.clone();
            route.moves.truncate(moves);
            crate::catalog::save_opening(
                db,
                &crate::catalog::OpeningInput {
                    name: "Evans Gambit".into(),
                    color: "black".into(),
                    route,
                    start_at,
                },
                parent,
            )
        };
        let root = save(6, 0, None)?;
        if let EvansPrefix::Exact = prefix {
            save(8, 7, Some(&root))?;
        } else {
            let route = match prefix {
                EvansPrefix::DifferentRoot => chess::Route {
                    fen: chess::fen(&chess::board_at(&complete, 7)?),
                    moves: vec!["c5b4".into()],
                },
                EvansPrefix::Transposed => {
                    let route =
                        chess::parse_gap_pgn("1. Nf3 Nc6 2. e4 e5 3. Bc4 Bc5 4. b4 Bxb4 *")?.main;
                    assert_eq!(route.fen, complete.fen);
                    assert_eq!(
                        chess::position_id(&chess::board_at(&route, 7)?),
                        chess::position_id(&chess::board_at(&complete, 7)?)
                    );
                    route
                }
                EvansPrefix::Exact => unreachable!(),
            };
            let start_at = route.moves.len() - 1;
            crate::catalog::save_opening(
                db,
                &crate::catalog::OpeningInput {
                    name: "Evans Gambit alternative prefix".into(),
                    color: "black".into(),
                    route,
                    start_at,
                },
                Some(&root),
            )?;
        }
        save(12, 9, Some(&root))?;

        // These learned replies are contextual recall, with real future
        // schedules under either the predecessor or current retention target.
        let due = crate::learning::due_at(5.0, now, crate::learning_store::retention(db)?)?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards
             WHERE json_extract(answers,'$[0]') IN ('e7e5','b8c6','f8c5')",
            (now, due),
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=2", [])?;
        while !queue_store::seed_batch(db)? {}
        daily_store::prepare_test_day(db, now)?;
        assert_eq!(
            db.query_row(
                "SELECT n.waiting FROM daily_new n JOIN daily_day d
                     ON (n.day,n.generation)=(d.day,d.opening_new_head)
                 JOIN cards c ON c.id=n.card_id
                 WHERE c.answers=json_array('b4a5') AND n.committed=0",
                [],
                |r| r.get::<_, i64>(0),
            )?,
            1,
            "Ba5 is planned today and waiting for Bxb4"
        );
        Ok(())
    }

    fn evans_next(db: &mut Connection, now: i64) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(
            next_at(
                db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?
            .expect("Evans opening pass"),
        )?)
    }

    fn evans_command(
        view: &serde_json::Value,
        action: serde_json::Value,
    ) -> Result<opening_line::Command> {
        Ok(serde_json::from_value(serde_json::json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }))?)
    }

    fn evans_prefix(
        db: &mut Connection,
        now: i64,
        mut view: serde_json::Value,
        context: &[(&str, &str)],
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        let run = view["opening"]["run"].clone();
        for &(role, movement) in context {
            assert_eq!(view["opening"]["run"], run);
            assert_eq!(view["opening"]["role"], role, "{movement}");
            let action = if role == "show" {
                assert_eq!(view["opening"]["guide"], movement);
                json!({"kind":"replay"})
            } else {
                json!({"kind":"play","movement":movement})
            };
            let result = opening_command_at(db, evans_command(&view, action)?, now)?;
            assert_eq!(result["view"]["opening"]["phase"], "accepted", "{movement}");
            assert_eq!(result["view"]["opening"]["feedback"]["moves"][0], movement);
            view = opening_command_at(
                db,
                evans_command(&result["view"], json!({"kind":"advance"}))?,
                now,
            )?["view"]
                .clone();
        }
        assert_eq!(view["opening"]["run"], run);
        assert_eq!(view["opening"]["role"], "teach", "{view}");
        assert_eq!(view["opening"]["guide"], "c5b4");
        Ok(view)
    }

    fn finish_evans(
        db: &mut Connection,
        now: i64,
        teach: &serde_json::Value,
        follow_child: bool,
    ) -> Result<()> {
        use serde_json::json;
        let result = opening_command_at(
            db,
            evans_command(teach, json!({"kind":"play","movement":"c5b4"}))?,
            now,
        )?;
        assert_eq!(result["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(result["view"]["opening"]["phase"], "complete");
        if follow_child {
            opening_command_at(
                db,
                evans_command(&result["view"], json!({"kind":"leave"}))?,
                now,
            )?;
            daily_store::order::prepare_test(db, now)?;
            let mut next = evans_next(db, now)?;
            assert_ne!(next["opening"]["run"], teach["opening"]["run"]);
            for movement in ["e7e5", "b8c6", "f8c5", "c5b4"] {
                assert_eq!(next["opening"]["role"], "replay");
                let replay = opening_command_at(db, evans_command(&next, json!({"kind":"replay"}))?, now)?;
                assert_eq!(replay["view"]["opening"]["feedback"]["moves"][0], movement);
                next = opening_command_at(
                    db, evans_command(&replay["view"], json!({"kind":"advance"}))?, now,
                )?["view"].clone();
            }
            assert_eq!(next["opening"]["role"], "teach");
            assert_eq!(next["opening"]["guide"], "b4a5");
            let result = opening_command_at(
                db,
                evans_command(&next, json!({"kind":"play","movement":"b4a5"}))?,
                now,
            )?;
            assert_eq!(result["view"]["opening"]["feedback"]["rating"], "Good");
            assert_eq!(result["view"]["opening"]["phase"], "complete");
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            if follow_child { 2 } else { 1 }
        );
        Ok(())
    }

    #[test]
    fn missing_authored_witness_does_not_issue_legacy_context_or_block_tactics() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let mut db = db::Database::init(&fixture.path().join("missing-witness.sqlite3"))?;
        let route = chess::parse_gap_pgn("1. e4 *")?.main;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Single authored reply".into(),
                color: "white".into(),
                start_at: 0,
                route,
            },
            None,
        )?;
        let now = Utc::now().timestamp();
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('tactic','tactic','Tactic','white',?1,'tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1 FROM active_cards",
            [now - 86_400],
        )?;
        test_day(&mut db)?;
        let (card, authored): (String, bool) = db.query_row(
            "SELECT card,opening_pass IS NOT NULL FROM study_order_entry
             WHERE generation=(SELECT head FROM study_order_state) AND kind='opening'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        db.execute("UPDATE openings SET archived=1", [])?;
        let has_legacy_context: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM active_cards WHERE id=?1 AND json_valid(context))",
            [&card],
            |row| row.get(0),
        )?;
        assert!(has_legacy_context);
        test_day(&mut db)?;
        let published: (i64, bool) = db.query_row(
            "SELECT head,opening_unavailable FROM study_order_state WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let unsupported: usize = db.query_row(
            "SELECT count(*) FROM study_order_entry WHERE generation=?1 AND kind='opening'",
            [published.0],
            |row| row.get(0),
        )?;
        assert_eq!(unsupported, 0, "a missing witness published an opening offer");
        assert!(published.1);
        assert!(authored, "a canonical singleton has an authored witness");
        let tactic = next_at(&mut db, Next { after: None, dataset: None }, now)
            .map_err(|error| anyhow::anyhow!("Next after withdrawal: {error:#}"))?
            .unwrap();
        assert_eq!(tactic.kind, "tactic");
        Ok(())
    }

    #[test]
    fn grouped_study_requires_the_canonical_route_but_replays_accepted_commands() -> Result<()> {
        use serde_json::json;
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("grouped-study-route.sqlite3");
        let mut db = db::Database::predecessor(&path, 76)?;
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        let now = Utc::now().timestamp();
        prepare_evans(&mut db, now, EvansPrefix::Exact)?;
        let first = evans_next(&mut db, now)?;
        let action = json!({"kind":"play","movement":"e7e5"});
        let receipt = opening_command_at(&mut db, evans_command(&first, action.clone())?, now)?;
        let retained = evans_next(&mut db, now)?;
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        assert_eq!(evans_next(&mut db, now)?, retained);
        // Only the canonical payload is available to the Catalog reader.
        // Keep the raw archival route to prove it cannot revive the exercise.
        db.execute("UPDATE openings SET canonical_route=NULL", [])?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM openings WHERE route IS NOT NULL AND canonical_route IS NULL)",
            [], |row| row.get::<_, bool>(0),
        )?);
        let before = db.total_changes();
        assert_eq!(evans_next(&mut db, now)?["opening"]["phase"], "changed");
        assert_eq!(
            opening_command_at(&mut db, evans_command(&first, action.clone())?, now)?,
            receipt
        );
        assert_eq!(db.total_changes(), before);

        // Restoring the canonical payload restores the read-only view, but
        // withdrawing current membership makes the retained version unavailable.
        db.execute("UPDATE openings SET canonical_route=route", [])?;
        assert_eq!(evans_next(&mut db, now)?, retained);
        db.execute(
            "DELETE FROM opening_catalog_line WHERE (repertoire,color,generation) IN
                (SELECT repertoire,color,generation FROM opening_catalog_head)", [],
        )?;
        let before = db.total_changes();
        assert_eq!(evans_next(&mut db, now)?["opening"]["phase"], "changed");
        assert_eq!(
            opening_command_at(&mut db, evans_command(&first, action)?, now)?,
            receipt
        );
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn schema_80_rejects_unhydratable_witnesses_without_gating_tactics_or_replay() -> Result<()> {
        use serde_json::json;
        let oversized = "x".repeat(64 * 1024);
        for (fen, issued) in [("invalid", false), (oversized.as_str(), false), ("invalid", true)] {
            let fixture = tempfile::tempdir()?;
            let path = fixture.path().join("unhydratable-schema-80.sqlite3");
            let mut db = db::Database::predecessor(&path, 80)?;
            db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
            let now = Utc::now().timestamp();
            let valid_fen = chess::fen(&chess::position("")?);
            crate::catalog::save_opening(
                &db,
                &crate::catalog::OpeningInput {
                    name: "Retained opening".into(),
                    color: "white".into(),
                    route: chess::parse_gap_pgn("1. e4 *")?.main,
                    start_at: 0,
                },
                None,
            )?;
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('tactic','tactic','Tactic','white',?1,'tactic',json_array('e2e4'))",
                [&valid_fen],
            )?;
            // Both targets must remain genuinely due under the predecessor
            // schedule and the migrated 97% policy, independently of witness hydration.
            let last = now - 7 * 86_400;
            let due = crate::learning::due_at(5.0, last, crate::learning_store::retention(&db)?)?;
            assert!(due < now);
            db.execute(
                "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards",
                (last, due),
            )?;
            db.execute("UPDATE queue_state SET last_kind='tactic' WHERE singleton=1", [])?;
            test_day(&mut db)?;
            let card: String = db.query_row(
                "SELECT card FROM study_order_entry WHERE generation=(SELECT head FROM study_order_state)
                 AND kind='opening' AND opening_pass IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            let retained = if issued {
                let view = evans_next(&mut db, now)?;
                let action = json!({"kind":"play","movement":"e2e4"});
                let receipt = opening_command_at(&mut db, evans_command(&view, action.clone())?, now)?;
                Some((view, action, receipt))
            } else {
                None
            };
            db.execute("UPDATE cards SET fen=?1 WHERE id=?2", (fen, &card))?;
            db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
            drop(db);

            db::Database::migrate_games(&path)?;
            let mut db = db::Database::init(&path)?;
            if let Some((view, action, receipt)) = retained {
                let before = db.total_changes();
                assert!(opening_line::has_current(&db)?);
                assert_eq!(opening_command_at(&mut db, evans_command(&view, action)?, now)?, receipt);
                assert_eq!(db.total_changes(), before);
                continue;
            }

            assert!(matches!(
                next_at(&mut db, Next { after: None, dataset: None }, now),
                Err(error) if error.is::<Preparing>(),
            ));
            // The migration dirties due membership as well as order. Let the
            // ordinary worker rebuild both before checking witness isolation.
            daily_store::prepare_test_day(&mut db, now)?;
            let tactic = next_at(&mut db, Next { after: None, dataset: None }, now)?.unwrap();
            assert_eq!(tactic.kind, "tactic");
            answer(
                &mut db,
                AnswerIntentV1 {
                    attempt: tactic.attempt,
                    dataset: tactic.dataset.clone(),
                    action: AnswerAction::Play("e2e4".into()),
                },
            )?;
            db.execute("UPDATE cards SET fen=?1 WHERE id=?2", (&valid_fen, &card))?;
            daily_store::order::prepare_test(&mut db, now)?;
            let repaired = next_at(&mut db, Next {
                after: Some(tactic.attempt), dataset: Some(tactic.dataset),
            }, now)?.unwrap();
            assert_eq!(repaired.kind, "opening");
        }
        Ok(())
    }

    #[test]
    fn retained_orphan_opening_lease_is_released_for_a_witnessed_retry() -> Result<()> {
        use anyhow::Context;
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("orphan-opening-lease.sqlite3");
        let mut db = db::Database::predecessor(&path, 76)?;
        let now = Utc::now().timestamp();
        prepare_evans(&mut db, now, EvansPrefix::Exact)?;
        db.execute(
            "UPDATE study_order_entry SET opening_pass=NULL
             WHERE generation=(SELECT head FROM study_order_state) AND ordinal=(SELECT cursor FROM study_order_state)",
            [],
        )?;
        let issued = queue_store::issue_predecessor_opening(&db, now)
            .context("Issue the predecessor's witness-less lease")?;
        drop(db);

        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        assert!(!opening_line::has_current(&db)?);
        let count = |db: &Connection, name: &str| -> Result<i64> {
            Ok(db.query_row(&format!("SELECT count(*) FROM {name}"), [], |row| row.get(0))?)
        };
        let assessments = count(&db, "attempts")?;
        assert!(matches!(
            next_at(&mut db, Next { after: None, dataset: None }, now),
            Err(error) if error.is::<Preparing>(),
        ));
        assert_eq!(count(&db, "queue_issued")?, 0);
        assert_eq!(count(&db, "attempts")?, assessments);
        let retained: (String, bool) = db.query_row(
            "SELECT q.card_id,q.availability=p.availability_version AND p.reserved=1
             FROM queue_pending q CROSS JOIN prepared_queue p ON p.card_id=q.card_id",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(retained, (issued.card, true));
        daily_store::prepare_test_day(&mut db, now)
            .context("Rebuild the migrated day's membership and order")?;
        let view = evans_next(&mut db, now).context("Recover the orphan as a new witnessed attempt")?;
        assert!(view["opening"]["run"].is_number());
        let active_work: i64 = db.query_row("SELECT work FROM queue_issued", [], |row| row.get(0))?;
        assert_ne!(active_work, issued.work);
        assert!(opening_line::has_current(&db)?);
        Ok(())
    }

    #[test]
    fn schema_59_evans_prepared_order_rebuilds_and_issued_run_stays_pinned() -> Result<()> {
        use serde_json::json;
        for issue_before_migration in [false, true] {
            let fixture = tempfile::tempdir()?;
            let path = fixture.path().join("evans-predecessor.sqlite3");
            let mut db = db::Database::predecessor(&path, 59)?;
            // The predecessor's card triggers populate this fresh fixture.
            // Borrow the addressed-order flag only while constructing its plan.
            db.execute("UPDATE prepared_queue_state SET ready=1", [])?;
            db.execute_batch(include_str!("authored_prefix_order.sql"))?;
            let now = Utc::now().timestamp();
            let day = daily_store::day_at(now)?;
            db::Database::add_legacy_tactic_order_fixture(&db)?;
            prepare_evans(&mut db, now, EvansPrefix::Exact)?;
            // Reproduce the old planner output while retaining the actual day, offers and versions.
            assert!(
                db.execute(
                    "UPDATE study_order_entry SET opening_pass=NULL
                     WHERE generation=(SELECT head FROM study_order_state) AND opening_pass IS NOT NULL",
                    [],
                )? >= 1
            );
            let issued = if issue_before_migration {
                let tx = db.transaction_with_behavior(Immediate)?;
                let selected = queue_store::issue_predecessor_opening(&tx, now)?;
                opening_line::start_pass(
                    &tx,
                    &selected.card,
                    selected.work,
                    now,
                    None,
                )?;
                tx.commit()?;
                let first = evans_next(&mut db, now)?;
                assert_eq!(first["opening"]["prompts"], 4);
                let action = json!({"kind":"play","movement":"e7e5"});
                let receipt = db::Database::with_opening_receipt_fixture(&mut db, |db| {
                    opening_command_at(db, evans_command(&first, action.clone())?, now)
                })?;
                Some((first, action, receipt, evans_next(&mut db, now)?))
            } else {
                None
            };
            db::Database::remove_legacy_tactic_order_fixture(&db)?;
            db.execute_batch("ALTER TABLE study_order_state DROP COLUMN authored_prefix_ready;")?;
            let read_order = |db: &Connection| {
                db.query_row(
                    "SELECT head,generation,basis,revision,cursor,size,grouped_ready,captured_revision
                     FROM study_order_state",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?,
                        r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?, r.get::<_, Option<i64>>(7)?)),
                )
            };
            let old_order = read_order(&db)?;
            if !issue_before_migration {
                assert_eq!(
                    old_order.2,
                    Some(old_order.3),
                    "predecessor plan must have a coherent basis"
                );
            }
            assert_eq!(old_order.6, 1);
            drop(db);

            db::Database::migrate_games(&path)?;
            let mut db = db::Database::init(&path)?;
            assert_eq!(
                read_order(&db)?,
                (
                    old_order.0,
                    old_order.1,
                    None,
                    // The old witness fence and the schema-108 schedule fence each advance revision.
                    old_order.3 + 2,
                    old_order.4,
                    old_order.5,
                    old_order.6,
                    None
                )
            );
            assert!(matches!(daily_store::order::head(&db, &day),
                Err(error) if error.is::<crate::queue::Preparing>()));
            if let Some((first, action, receipt, retained_view)) = issued {
                let before = db.total_changes();
                assert_eq!(evans_next(&mut db, now)?, retained_view);
                assert_eq!(
                    opening_command_at(&mut db, evans_command(&first, action)?, now)?,
                    receipt
                );
                assert_eq!(db.total_changes(), before);
                let next = opening_command_at(
                    &mut db,
                    evans_command(&receipt["view"], json!({"kind":"advance"}))?,
                    now,
                )?;
                let teach = evans_prefix(&mut db, now, next["view"].clone(), &EVANS_CONTEXT[1..])?;
                finish_evans(&mut db, now, &teach, false)?;
            } else {
                assert_eq!(daily_store::counts(&db, now)?.unwrap()["preparing"], true);
                let before = db.total_changes();
                assert!(matches!(
                    next_at(&mut db, Next { after: None, dataset: None }, now),
                    Err(error) if error.is::<crate::queue::Preparing>()
                ));
                assert_eq!(db.total_changes(), before);
                // Schema migration also fenced the day's opening lane. The worker
                // publishes that lane before building a new prepared order.
                daily_store::prepare_test_day(&mut db, now)?;
                assert_ne!(
                    daily_store::order::head(&db, &day)?.unwrap().generation,
                    old_order.0
                );
                assert_eq!(daily_store::counts(&db, now)?.unwrap()["preparing"], false);
                let view = evans_next(&mut db, now)?;
                let teach = evans_prefix(&mut db, now, view, EVANS_CONTEXT)?;
                finish_evans(&mut db, now, &teach, true)?;
            }
        }
        Ok(())
    }

    #[test]
    fn study_recovers_a_pass_that_references_an_already_consumed_retry() -> Result<()> {
        use serde_json::{Value, json};
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("stale-pass.sqlite3"))?;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Two retries".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('tactic','tactic','Tactic','white',?1,'tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        let now = Utc::now().timestamp();
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards WHERE kind='opening'",
            (now - 172800, now + 86400),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        db.execute(
            "UPDATE prepared_queue SET tactic_source='captured' WHERE card_id='tactic'",
            [],
        )?;
        daily_store::prepare_test_day(&mut db, now)?;
        db.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT p.card_id,p.kind,p.availability_version,0,
                    CASE c.answers WHEN json_array('e2e4') THEN ?1-1 ELSE ?1 END,NULL
             FROM prepared_queue p JOIN cards c ON c.id=p.card_id WHERE p.kind='opening'",
            [now],
        )?;
        daily_store::order::prepare_test(&mut db, now)?;
        let day = daily_store::day_at(now)?;
        let mut legacy: Value = serde_json::from_str(
            &daily_store::order::head(&db, &day)?
                .unwrap()
                .opening_pass
                .unwrap(),
        )?;
        // The current planner leaves retries independent. Construct the old
        // grouped record from the two exact retained singleton identities.
        let old_second: String = db.query_row(
            "SELECT e.opening_pass FROM study_order_state s JOIN study_order_entry e
             ON e.generation=s.head AND e.ordinal=1",
            [],
            |row| row.get(0),
        )?;
        let mut old_second: Value = serde_json::from_str(&old_second)?;
        old_second["members"][0]["pending_after"] = json!(2);
        legacy["route"] = old_second["route"].take();
        legacy["members"].as_array_mut().unwrap().push(old_second["members"][0].take());
        legacy["balances"].as_array_mut().unwrap().push(Value::Null);
        db.execute(
            "UPDATE queue_pending SET available_after=2 WHERE accepted_at=?1",
            [now],
        )?;
        daily_store::order::prepare_test(&mut db, now)?;
        let tail: Option<String> = db.query_row(
            "SELECT e.opening_pass FROM study_order_state s JOIN study_order_entry e
               ON e.generation=s.head AND e.ordinal=2",
            [],
            |row| row.get(0),
        )?;
        let tail: Value = serde_json::from_str(tail.as_deref().unwrap())?;
        assert_eq!(
            tail["members"].as_array().unwrap().len(),
            1,
            "the canonical single target must exclude the earlier reserved retry"
        );
        // Model a retained order produced by the old grouping rule.
        db.execute(
            "UPDATE study_order_entry SET opening_pass=?1
             WHERE generation=(SELECT head FROM study_order_state) AND ordinal=2",
            [serde_json::to_string(&legacy)?],
        )?;
        let opening = evans_next(&mut db, now)?;
        let completed = opening_command_at(
            &mut db,
            evans_command(&opening, json!({"kind":"play","movement":"e2e4"}))?,
            now,
        )?;
        assert_eq!(completed["view"]["opening"]["phase"], "complete");
        opening_command_at(
            &mut db,
            evans_command(&completed["view"], json!({"kind":"leave"}))?,
            now,
        )?;
        let tactic = evans_next(&mut db, now)?;
        let answer_intent = || AnswerIntentV1 {
            dataset: tactic["dataset"].as_str().unwrap().into(),
            attempt: tactic["attempt"].as_i64().unwrap(),
            action: AnswerAction::Play("e2e4".into()),
        };
        answer(&mut db, answer_intent())?;
        let next_input = || Next {
            dataset: Some(answer_intent().dataset),
            after: Some(answer_intent().attempt),
        };
        let before = db.total_changes();
        assert!(
            matches!(next_at(&mut db, next_input(), now), Err(error) if error.is::<Preparing>())
        );
        assert_eq!(
            db.total_changes() - before,
            1,
            "only the dirty marker commits"
        );
        let before = db.total_changes();
        answer(&mut db, answer_intent())?;
        assert_eq!(
            db.total_changes(),
            before,
            "receipt replay never applies effects"
        );
        daily_store::order::prepare_test(&mut db, now)?;
        let next = serde_json::to_value(next_at(&mut db, next_input(), now)?)?;
        assert_eq!(next["activity_mode"], "opening_line");
        Ok(())
    }

    #[test]
    fn schema_74_fences_prepared_order_and_resumes_issued_pass() -> Result<()> {
        italian_pass("c2c3", false, ItalianFixture::Schema73)
    }

    #[test]
    fn italian_reviews_and_introduction_share_one_authored_pass() -> Result<()> {
        use ItalianFixture::*;
        for (anchor, chain, fixture) in [
            ("c2c3", false, Standard),
            ("b2b4", false, Standard),
            ("f3g5", false, Standard),
            ("c2c3", true, Standard),
            ("c2c3", false, Alternate),
            ("b2b4", false, Alternate),
            ("c2c3", false, PoisonedContext),
            ("c2c3", false, PendingTail),
            ("b2b4", false, SavedContinuation),
            ("c2c3", false, SavedContinuation),
        ] {
            italian_pass(anchor, chain, fixture)?;
        }
        Ok(())
    }

    #[test]
    fn ready_tactic_next_survives_opening_route_preparation_denial() -> Result<()> {
        for pending_tactic in [false, true] {
            tactic_with_unavailable_openings(pending_tactic, false)?;
        }
        Ok(())
    }

    #[test]
    fn ready_tactic_next_survives_oversized_waiting_opening_prerequisites() -> Result<()> {
        tactic_with_unavailable_openings(false, true)
    }

    fn tactic_with_unavailable_openings(
        pending_tactic: bool,
        oversized_parents: bool,
    ) -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("openings-unavailable.sqlite3"))?;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Unavailable openings".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('tactic','tactic','Tactic','white',?1,'tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        if pending_tactic {
            for n in 0..70 {
                crate::catalog::save_opening(
                    &db,
                    &crate::catalog::OpeningInput {
                        name: format!("Repertoire {n}"),
                        color: "white".into(),
                        route: chess::parse_gap_pgn("1. d4 *")?.main,
                        start_at: 0,
                    },
                    None,
                )?;
            }
        }
        let now = Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        if pending_tactic {
            db.execute("INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
                SELECT card_id,kind,availability_version,0,CASE kind WHEN 'tactic' THEN 1 ELSE 0 END,NULL
                FROM prepared_queue", [])?;
        }
        daily_store::prepare_test_day(&mut db, now)?;
        let original_parents = if oversized_parents {
            let slot: (String, String, i64, String, i64) = db.query_row(
                "SELECT n.card_id,n.day,n.generation,n.parents,n.waiting
                 FROM daily_new n JOIN cards c ON c.id=n.card_id
                 JOIN daily_day d ON d.day=n.day AND d.opening_new_head=n.generation
                 WHERE c.answers=json_array('g1f3')",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )?;
            assert_eq!(slot.4, 1);
            // This JSON is valid. Its whitespace alone exhausts the shared
            // planning capture limit before the parent list can be decoded.
            assert_eq!(
                db.execute(
                    "UPDATE daily_new SET parents=printf('%*s',33554433,'')||parents
                 WHERE card_id=?1 AND day=?2 AND generation=?3",
                    (&slot.0, &slot.1, slot.2),
                )?,
                1
            );
            Some(slot)
        } else {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|event: AuthContext| match event.action {
                AuthAction::Read {
                    table_name: "openings",
                    column_name: "canonical_route",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            None
        };
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        let begin = |db: &mut Connection| {
            next_at(db, Next { after: None, dataset: None }, now)
        };
        let first = begin(&mut db)?.unwrap();
        let next = if let Some((card, day, generation, parents, waiting)) = original_parents {
            // The oversized child is waiting and therefore optional grouping
            // cannot block its ready parent or the independent tactic.
            assert_eq!(first.kind, "opening");
            let first = serde_json::to_value(first)?;
            let left = opening_command_at(
                &mut db,
                serde_json::from_value(serde_json::json!({
                    "dataset":first["dataset"], "run":first["opening"]["run"],
                    "revision":first["opening"]["revision"], "action":{"kind":"leave"}
                }))?,
                now,
            )?;
            assert!(left["view"].is_null());
            daily_store::order::prepare_test(&mut db, now)?;
            let next = begin(&mut db)?.unwrap();
            assert_eq!(next.kind, "tactic");
            assert_eq!(
                db.query_row(
                    "SELECT waiting FROM daily_new WHERE card_id=?1 AND day=?2 AND generation=?3",
                    (&card, &day, generation),
                    |r| r.get::<_, i64>(0),
                )?,
                waiting,
                "the tactic must issue while the oversized child still waits",
            );
            answer(
                &mut db,
                AnswerIntentV1 {
                    attempt: next.attempt,
                    dataset: next.dataset.clone(),
                    action: AnswerAction::Play("e2e4".into()),
                },
            )?;
            assert_eq!(
                db.execute(
                    "UPDATE daily_new SET parents=?4 WHERE card_id=?1 AND day=?2 AND generation=?3",
                    (card, day, generation, parents),
                )?,
                1
            );
            daily_store::order::prepare_test(&mut db, now)?;
            assert_eq!(
                next_at(&mut db, Next { after: Some(next.attempt), dataset: Some(next.dataset.clone()) }, now)?
                    .unwrap().kind,
                "opening"
            );
            next
        } else {
            assert_eq!(
                db.query_row("SELECT complete FROM study_order_state", [], |r| r.get::<_, i64>(0))?,
                0,
            );
            first
        };
        assert_eq!(next.kind, "tactic");
        Ok(())
    }

    #[test]
    fn schema_58_opening_prompt_and_accepted_receipt_survive_grouping_migration() -> Result<()> {
        use serde_json::{Value, json};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("predecessor.sqlite3");
        let mut db = db::Database::predecessor(&path, 58)?;
        db.execute_batch(db::STUDY_SUMMARY_BUCKET)?;
        let now = Utc::now().timestamp();
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "One move".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        // The schema 58 Catalog insert trigger already staged its only card.
        db.execute("UPDATE prepared_queue_state SET ready=1", [])?;
        let tx = db.transaction()?;
        let card = tx.query_row("SELECT id FROM active_cards", [], |r| r.get::<_, String>(0))?;
        let work = tx.query_row(
            "INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at)
             SELECT card_id,kind,availability_version,schedule_version,?2
             FROM prepared_queue WHERE card_id=?1 RETURNING work",
            (&card, now),
            |r| r.get::<_, i64>(0),
        )?;
        let issued = serde_json::to_value(opening_line::start(&tx, &card, work, now)?)?;
        tx.commit()?;
        let answer = json!({"dataset":issued["dataset"], "run":issued["opening"]["run"],
            "revision":issued["opening"]["revision"], "action":{"kind":"play","movement":"e2e4"}});
        let seen = db::Database::with_opening_receipt_fixture(&mut db, |db| {
            opening_command_at(db, serde_json::from_value(answer.clone())?, now)
        })?;
        assert_eq!(seen["view"]["opening"]["feedback"]["rating"], "Good");
        let day = daily_store::day_at(now)?;
        db.execute(
            "UPDATE study_order_state SET head=5,generation=5,basis=revision,
             captured_revision=revision,day=?1,complete=1",
            [&day],
        )?;
        let old_order = |db: &Connection| -> Result<(i64, Option<i64>, Option<i64>, i64)> {
            Ok(db.query_row(
                "SELECT head,basis,captured_revision,revision FROM study_order_state",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        };
        let retained_order = old_order(&db)?;
        let accepted_memory = db::learning_snapshot(&db, &card)?.expect("accepted Learning");
        assert_eq!(retained_order.1, Some(retained_order.3));
        assert_eq!(retained_order.2, Some(retained_order.3));
        db.execute_batch("ALTER TABLE attempts DROP COLUMN summary_bucket;")?;
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        assert_eq!(
            old_order(&db)?,
            // Historical grouping fence plus schema-108 retention schedule fence.
            (retained_order.0, None, None, retained_order.3 + 2)
        );
        assert!(
            daily_store::order::head(&db, &day)
                .unwrap_err()
                .is::<crate::queue::Preparing>()
        );
        assert_eq!(db::learning_snapshot(&db, &card)?,
            Some(accepted_memory.with_retention(crate::learning_store::retention(&db)?)?));
        let before = db.total_changes();
        assert_eq!(
            opening_command_at(&mut db, serde_json::from_value(answer)?, now)?,
            seen
        );
        let current: Value = serde_json::to_value(opening_line::current_at(&db, now)?)?;
        assert_eq!(current["opening"]["phase"], "complete");
        assert_eq!(db.total_changes(), before);
        daily_store::prepare_test_day(&mut db, now)?;
        assert!(daily_store::order::head(&db, &day)?.is_none());
        Ok(())
    }

    fn italian_pass(anchor: &str, chain: bool, fixture: ItalianFixture) -> Result<()> {
        use serde_json::{Value, json};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("grouped.sqlite3");
        let mut db = if fixture == ItalianFixture::Schema73 {
            let predecessor = db::Database::predecessor(&path, 73)?;
            db::Database::add_opening_focus_fixture(&predecessor)?;
            db::Database::add_game_study_queue_fixture(&predecessor)?;
            predecessor
        } else {
            db::Database::init(&path)?
        };
        let pgn = chess::parse_gap_pgn(
            "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 (3... Nf6 4. Ng5) 4. c3 Nf6 5. d4 exd4 6. b4 *",
        )?;
        let mut main = pgn.main.clone();
        let authored_suffix = fixture == ItalianFixture::SavedContinuation;
        if authored_suffix {
            main.moves.truncate(7);
        }
        let root = crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                route: main,
                start_at: 0,
            },
            None,
        )?;
        for route in pgn.variations {
            crate::catalog::save_opening(
                &db,
                &crate::catalog::OpeningInput {
                    name: "Two Knights".into(),
                    color: "white".into(),
                    route,
                    start_at: 0,
                },
                Some(&root),
            )?;
        }
        if authored_suffix {
            crate::catalog::save_opening(
                &db,
                &crate::catalog::OpeningInput {
                    name: "Italian continuation".into(),
                    color: "white".into(),
                    route: pgn.main,
                    start_at: 8,
                },
                Some(&root),
            )?;
        }
        let c3: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('c2c3')",
            [],
            |r| r.get(0),
        )?;
        let b4: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('b2b4')",
            [],
            |r| r.get(0),
        )?;
        if fixture == ItalianFixture::Alternate {
            assert_eq!(db.execute(
                "UPDATE cards SET answers=json_array('d2d3','c2c3'),answer_version='two-replies'
                 WHERE id=?1",
                [&c3],
            )?, 1);
        }
        let now = Utc::now().timestamp();
        // The retained schema-73 fixture needs genuine due and future FSRS
        // memory because the migration recalculates due dates from last_at.
        // Preserve the other fixtures' exact staged membership arrangement.
        if fixture == ItalianFixture::Schema73 {
            let old_target = crate::learning_store::retention(&db)?;
            let due_last = now - 7 * 86_400;
            let due = crate::learning::due_at(5.0, due_last, old_target)?;
            let future = crate::learning::due_at(5.0, now, old_target)?;
            db.execute(
                "INSERT INTO learning SELECT id,5,3,
                CASE WHEN id=?6 OR json_extract(answers,'$[0]')='f3g5' THEN ?1 ELSE ?2 END,
                CASE WHEN id=?6 OR json_extract(answers,'$[0]')='f3g5' THEN ?3 ELSE ?4 END
                FROM active_cards WHERE json_extract(answers,'$[0]')<>'b2b4'
                  AND (NOT ?5 OR json_extract(answers,'$[0]')<>'d2d4')",
                (due_last, now, due, future, chain, &c3),
            )?;
        } else {
            db.execute(
                "INSERT INTO learning SELECT id,5,3,?1,
                CASE WHEN id=?5 OR json_extract(answers,'$[0]')='f3g5' THEN ?2 ELSE ?3 END
                FROM active_cards WHERE json_extract(answers,'$[0]')<>'b2b4'
                  AND (NOT ?4 OR json_extract(answers,'$[0]')<>'d2d4')",
                (now - 172800, now - 86400, now + 86400, chain, &c3),
            )?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        if fixture == ItalianFixture::PendingTail {
            assert_eq!(db.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
                 SELECT p.card_id,p.kind,p.availability_version,s.selected+1,?2,NULL
                 FROM prepared_queue p CROSS JOIN queue_state s
                 WHERE p.card_id=?1 AND s.singleton=1",
                (&b4, now),
            )?, 1);
        }
        db.execute("UPDATE daily_due SET ordinal=ordinal+100", [])?;
        db.execute(
            "UPDATE daily_due SET ordinal=0 WHERE card_id=(SELECT id FROM active_cards
                WHERE EXISTS(SELECT 1 FROM json_each(answers) WHERE value=?1))",
            [anchor],
        )?;
        db.execute(
            "UPDATE daily_day SET mix_balance=?1",
            [if anchor == "b2b4" {
                1_000_000
            } else {
                -50_000
            }],
        )?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        assert_eq!(
            db.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM json_each(e.opening_pass,'$.members') member
                   JOIN cards c ON c.id=json_extract(member.value,'$.card')
                   JOIN json_each(c.answers) reply ON reply.value=?1
                 ) FROM study_order_state s
                 JOIN study_order_entry e ON (e.generation,e.ordinal)=(s.head,s.cursor)",
                [anchor],
                |r| r.get::<_, bool>(0)
            )?,
            true
        );
        if fixture == ItalianFixture::PoisonedContext {
            db.execute(
                "UPDATE cards SET context='malformed-representative' WHERE id=?1",
                [&b4],
            )?;
            db.execute(
                "UPDATE opening_catalog_reply SET context='malformed-representative' WHERE card=?1",
                [&b4],
            )?;
            assert_eq!(
                db.query_row("SELECT context FROM active_cards WHERE id=?1", [&b4], |r| r
                    .get::<_, String>(0))?,
                "malformed-representative"
            );
        }
        fn without_planner_reads<T>(
            db: &mut Connection,
            run: impl FnOnce(&mut Connection) -> Result<T>,
        ) -> Result<T> {
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };

            let read_count = Arc::new(AtomicUsize::new(0));
            let observed_reads = read_count.clone();
            db.flush_prepared_statement_cache();
            db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                // Queue checks due_at to validate the addressed opening slot.
                // It has no reason to ask for tactic_source on this path.
                AuthAction::Read {
                    table_name: "prepared_queue",
                    column_name: "tactic_source",
                    ..
                } => {
                    observed_reads.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                }
                AuthAction::Read {
                    table_name: "daily_new",
                    column_name: "parents",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let result = run(db);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            assert_eq!(
                read_count.load(Ordering::Relaxed),
                0,
                "opening Study read queue display metadata"
            );
            result
        }

        let open = |db: &mut Connection| -> Result<Value> {
            Ok(serde_json::to_value(next_at(
                db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?)?)
        };
        let act = |db: &mut Connection, view: &Value, action: Value| -> Result<Value> {
            Ok(opening_command_at(
                db,
                serde_json::from_value(json!({
                    "dataset":view["dataset"], "run":view["opening"]["run"],
                    "revision":view["opening"]["revision"], "action":action
                }))?,
                now,
            )?["view"]
                .clone())
        };
        use std::collections::BTreeSet;
        let mut seen = BTreeSet::new();
        let mut assessed = BTreeSet::new();
        let mut expected_assessments = BTreeSet::from(["c2c3".to_owned(), "f3g5".to_owned(), "b2b4".to_owned()]);
        if chain {
            expected_assessments.insert("d2d4".to_owned());
        }
        let mut grouped_ready_main = false;
        for _ in 0..expected_assessments.len() {
            let mut view = without_planner_reads(&mut db, open)?;
            let run = view["opening"]["run"].clone();
            assert!(!run.is_null(), "expected all authored assessments");
            let plan: String = db.query_row(
                "SELECT plan FROM queue_opening_pass WHERE singleton=1", [], |r| r.get(0),
            )?;
            let plan: crate::daily_store::opening_pass::Pass = serde_json::from_str(&plan)?;
            let scheduled: BTreeSet<_> = plan.members.iter().map(|member| member.ply).collect();
            let main = ["e2e4", "g1f3", "f1c4", "c2c3", "d2d4", "b2b4"];
            let two_knights = ["e2e4", "g1f3", "f1c4", "f3g5"];
            let learner_moves: Vec<_> = plan.route.moves.iter().step_by(2).map(String::as_str).collect();
            assert!(main.starts_with(&learner_moves) || two_knights.starts_with(&learner_moves), "{learner_moves:?}");
            assert_eq!(view["opening"]["prompts"], learner_moves.len(), "{view}");
            grouped_ready_main |= scheduled.contains(&6) && scheduled.contains(&10);
            for (index, movement) in learner_moves.into_iter().enumerate() {
                let role = if scheduled.contains(&(2 * index)) {
                    if movement == "b2b4" || chain && movement == "d2d4" { "teach" } else { "scheduled" }
                } else if seen.contains(movement) {
                    "replay"
                } else {
                    "recall"
                };
                assert_eq!(view["opening"]["run"], run);
                assert_eq!(view["opening"]["role"], role, "{view}");
                assert_eq!(
                    view["opening"]["guide"],
                    if role == "teach" { json!(movement) } else { Value::Null },
                );
                let action = if role == "replay" {
                    json!({"kind":"replay"})
                } else {
                    json!({"kind":"play","movement":movement})
                };
                let reply = act(&mut db, &view, action.clone())?;
                if fixture == ItalianFixture::Schema73 && role == "scheduled" && movement == "c2c3" {
                    db::Database::remove_opening_focus_fixture(&db)?;
                    db::Database::remove_game_study_queue_fixture(&db)?;
                    db.execute("UPDATE study_order_state SET basis=revision", [])?;
                    drop(db);
                    db::Database::migrate_games(&path)?;
                    db = db::Database::init(&path)?;
                    assert!(db.query_row(
                        "SELECT basis IS NULL AND captured_revision IS NULL FROM study_order_state",
                        [],
                        |row| row.get::<_, bool>(0),
                    )?);
                    let resumed = open(&mut db)?;
                    for key in ["run", "revision", "phase", "assessment"] {
                        assert_eq!(resumed["opening"][key], reply["opening"][key], "{key}");
                    }
                    assert_eq!(resumed["fen"], reply["fen"]);
                    daily_store::prepare_test_day(&mut db, now)?;
                }
                if role == "scheduled" || role == "teach" {
                    assert_eq!(reply["opening"]["feedback"]["rating"], "Good");
                    assert!(assessed.insert(movement.to_owned()));
                    let writes = db.total_changes();
                    assert_eq!(act(&mut db, &view, action)?, reply);
                    assert_eq!(db.total_changes(), writes);
                }
                seen.insert(movement.to_owned());
                view = reply;
                if view["opening"]["phase"] == "complete" {
                    break;
                }
                view = without_planner_reads(&mut db, |db| act(db, &view, json!({"kind":"advance"})))?;
                if view["opening"]["phase"] == "complete" {
                    break;
                }
            }
            assert_eq!(view["opening"]["phase"], "complete");
            assert!(act(&mut db, &view, json!({"kind":"leave"}))?.is_null());
            daily_store::order::prepare_test(&mut db, now)?;
            if assessed == expected_assessments {
                break;
            }
        }
        assert_eq!(assessed, expected_assessments);
        if fixture == ItalianFixture::Standard && !chain && anchor == "c2c3" {
            assert!(grouped_ready_main, "ready adjacent review and introduction must share the same authored route");
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
                [],
                |r| r.get::<_, usize>(0),
            )?,
            expected_assessments.len()
        );
        Ok(())
    }

    #[test]
    fn opening_queue_failure_rolls_back_accepted_assessment_and_receipt() -> Result<()> {
        use serde_json::json;

        let files = tempfile::tempdir()?;
        let path = files.path().join("opening-rollback.sqlite3");
        let mut store = db::Database::init(&path)?;
        crate::catalog::save_opening(
            &store,
            &crate::catalog::OpeningInput {
                name: "One move".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let now = Utc::now().timestamp();
        test_day(&mut store)?;
        let issued = next_at(&mut store, Next { after: None, dataset: None }, now)?.unwrap();
        let command = || {
            serde_json::from_value(json!({
                "dataset": issued.dataset,
                "run": issued.attempt,
                "revision": 0,
                "action": {"kind": "play", "movement": "e2e4"},
            }))
        };
        let effects = |db: &Connection| -> Result<[i64; 5]> {
            Ok(db.query_row(
                "SELECT (SELECT count(*) FROM learning),
                        (SELECT count(*) FROM attempts WHERE result IS NOT NULL),
                        (SELECT count(*) FROM opening_session_coverage),
                        (SELECT count(*) FROM opening_session_receipt),
                        (SELECT count(*) FROM queue_issued)",
                [],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?]),
            )?)
        };
        assert_eq!(effects(&store)?, [0, 0, 0, 0, 1]);
        // Each trigger checks that the command reached the intended boundary
        // before failing. The same exact command must remain eligible to retry.
        for (boundary, timing) in [
            (
                "after_learning",
                "AFTER INSERT ON learning WHEN EXISTS (SELECT 1 FROM learning)",
            ),
            (
                "before_receipt",
                "BEFORE INSERT ON opening_session_receipt
                 WHEN EXISTS (SELECT 1 FROM learning)
                  AND EXISTS (SELECT 1 FROM attempts WHERE result IS NOT NULL)
                  AND EXISTS (SELECT 1 FROM opening_session_coverage)",
            ),
            (
                "after_queue",
                "AFTER DELETE ON queue_issued
                 WHEN NOT EXISTS (SELECT 1 FROM queue_issued)
                  AND EXISTS (SELECT 1 FROM learning)
                  AND EXISTS (SELECT 1 FROM attempts WHERE result IS NOT NULL)
                  AND EXISTS (SELECT 1 FROM opening_session_coverage)
                  AND EXISTS (SELECT 1 FROM opening_session_receipt)",
            ),
        ] {
            store.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_command {timing}
                 BEGIN SELECT RAISE(ABORT, '{boundary}'); END;",
            ))?;
            let error = opening_command_at(&mut store, command()?, now).unwrap_err();
            assert!(error.to_string().contains(boundary), "{error:#}");
            assert_eq!(effects(&store)?, [0, 0, 0, 0, 1], "{boundary}");
            store.execute_batch("DROP TRIGGER reject_command")?;
        }

        let accepted = opening_command_at(&mut store, command()?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(effects(&store)?, [1, 1, 1, 1, 0]);
        drop(store);
        let mut reopened = db::Database::init(&path)?;
        let writes = reopened.total_changes();
        assert_eq!(opening_command_at(&mut reopened, command()?, now)?, accepted);
        assert_eq!(reopened.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn opening_acceptance_ignores_legacy_summary_bucket_and_replays_receipt() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let files = tempfile::tempdir()?;
        let mut store = db::Database::init(&files.path().join("opening-summary.sqlite3"))?;
        crate::catalog::save_opening(
            &store,
            &crate::catalog::OpeningInput {
                name: "One move".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let now = Utc::now().timestamp();
        test_day(&mut store)?;
        let issued = next_at(
            &mut store,
            Next {
                after: None,
                dataset: None,
            },
            now,
        )?
        .unwrap();
        store.execute(
            "UPDATE attempts SET summary_bucket='new' WHERE id=?1",
            [issued.attempt],
        )?;
        let command = || {
            serde_json::from_value(json!({
                "dataset": issued.dataset,
                "run": issued.attempt,
                "revision": 0,
                "action": {"kind": "play", "movement": "e2e4"},
            }))
        };
        let legacy_reads = Arc::new(AtomicUsize::new(0));
        let observed_reads = legacy_reads.clone();
        store.flush_prepared_statement_cache();
        store.authorizer(Some(move |event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "attempts",
                column_name: "summary_bucket",
                ..
            } => {
                observed_reads.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let current = serde_json::to_value(opening_line::current_at(&store, now)?)?;
        assert!(current.get("summary_bucket").is_none());
        let accepted = opening_command_at(&mut store, command()?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        assert!(accepted["view"].get("summary_bucket").is_none());
        store.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(
            legacy_reads.load(Ordering::Relaxed),
            0,
            "Study read retired attempt display metadata"
        );
        assert_eq!(
            store.query_row("SELECT count(*) FROM learning", [], |row| row
                .get::<_, i64>(0))?,
            1,
        );
        // Predecessor receipts may already contain the retired presentation field.
        let mut legacy = accepted;
        legacy["view"]["summary_bucket"] = json!("new");
        let legacy_bytes = serde_json::to_string(&legacy)?;
        let command = command()?;
        assert_eq!(
            store.execute(
                "UPDATE opening_session_receipt SET reply=?1 WHERE run=?2 AND revision=?3",
                (&legacy_bytes, command.run, command.revision),
            )?,
            1
        );
        let writes = store.total_changes();
        assert_eq!(opening_command_at(&mut store, command, now)?, legacy);
        assert_eq!(store.total_changes(), writes);
        assert_eq!(
            store.query_row("SELECT reply FROM opening_session_receipt", [], |row| {
                row.get::<_, String>(0)
            })?,
            legacy_bytes
        );
        Ok(())
    }

    #[test]
    fn schema_70_retained_study_attempt_resumes_without_a_summary_bucket() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("study-summary.sqlite3");
        let mut predecessor = db::Database::predecessor(&path, 70)?;
        predecessor.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('retained','tactic','Tactic','white',?1,'retained',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        study_store::issue(&predecessor, Some(("retained", "tactic")))?;
        let attempt = study_store::state(&predecessor)?.unwrap();
        let dataset = db::dataset(&predecessor)?;
        let answer_intent = || AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt,
            action: AnswerAction::Play("e2e4".into()),
        };
        let accepted = serde_json::to_value(answer(&mut predecessor, answer_intent())?)?;
        drop(predecessor);

        db::Database::migrate_games(&path)?;
        db::Database::migrate_games(&path)?;
        let mut store = db::Database::init(&path)?;
        let before = store.total_changes();
        let current = study_store::current(&store)?.unwrap();
        assert_eq!(
            (current.attempt, current.dataset.as_str()),
            (attempt, dataset.as_str())
        );
        assert!(
            serde_json::to_value(current)?
                .get("summary_bucket")
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(answer(&mut store, answer_intent())?)?,
            accepted
        );
        assert_eq!(store.total_changes(), before);
        Ok(())
    }

    #[test]
    fn same_day_opening_success_keeps_tomorrow_obligation_until_a_later_day() -> Result<()> {
        use serde_json::{Value, json};
        fn command(db: &mut Connection, view: &Value, action: Value, now: i64) -> Result<Value> {
            Ok(opening_command_at(
                db,
                serde_json::from_value(json!({
                    "dataset":view["dataset"],"run":view["opening"]["run"],
                    "revision":view["opening"]["revision"],"action":action
                }))?,
                now,
            )?["view"]
                .clone())
        }
        fn open(db: &mut Connection, now: i64) -> Result<Value> {
            Ok(serde_json::to_value(
                next_at(
                    db,
                    Next {
                        after: None,
                        dataset: None,
                    },
                    now,
                )?
                .unwrap(),
            )?)
        }
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("next-day.sqlite3"))?;
        let route = chess::parse_gap_pgn("1. e4 *")?.main;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Next day".into(),
                color: "white".into(),
                route,
                start_at: 0,
            },
            None,
        )?;
        let now = Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        let mut intervening = std::collections::BTreeMap::from([
            ("other-a", "d2d4"),
            ("other-b", "c2c4"),
            ("other-c", "g1f3"),
        ]);
        // Seed ordinary due work before the day's schedule basis is frozen.
        for (card, movement) in &intervening {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES(?1,'tactic',?1,'white',?2,?1,json_array(?3))",
                (card, &fen, movement),
            )?;
        }
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM cards",
            (now - 86400, now - 1),
        )?;
        test_day(&mut db)?;
        let first = open(&mut db, now)?;
        let correction = command(&mut db, &first, json!({"kind":"reveal"}), now)?;
        assert_eq!(correction["opening"]["feedback"]["rating"], "Again");
        // This fixture has three due tactics so the retry can be solved on the
        // same day. The prepared-order test exercises both spacing endpoints.
        db.execute("UPDATE opening_route_miss SET required_completions=3", [])?;
        let obligation: (String, i64) = db.query_row(
            "SELECT due_day,due_at FROM opening_next_study_day",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let complete = command(
            &mut db,
            &correction,
            json!({"kind":"play","movement":"e2e4"}),
            now,
        )?;
        command(&mut db, &complete, json!({"kind":"leave"}), now)?;
        let mut next = Next {
            after: None,
            dataset: None,
        };
        for _ in 0..intervening.len() {
            daily_store::order::prepare_test(&mut db, now)?;
            let tactic = next_at(&mut db, next, now)?.expect("intervening due card");
            assert_eq!(tactic.kind, "tactic", "the missed route must still be withheld");
            let card = study_store::test_attempt_card(&db, tactic.attempt)?;
            let movement = intervening.remove(card.as_str()).expect("a distinct other card");
            let accepted = answer(
                &mut db,
                AnswerIntentV1 {
                    attempt: tactic.attempt,
                    dataset: tactic.dataset.clone(),
                    action: AnswerAction::Play(movement.into()),
                },
            )?;
            assert_eq!(serde_json::to_value(accepted)?["rating"], "Good");
            next = Next {
                after: Some(tactic.attempt),
                dataset: Some(tactic.dataset),
            };
        }
        daily_store::order::prepare_test(&mut db, now)?;
        let retry = serde_json::to_value(
            next_at(&mut db, next, now)?.expect("opening retry after three completions"),
        )?;
        let success = command(
            &mut db,
            &retry,
            json!({"kind":"play","movement":"e2e4"}),
            now,
        )?;
        assert_eq!(success["opening"]["feedback"]["rating"], "Good");
        assert_eq!(
            db.query_row(
                "SELECT due_day,due_at FROM opening_next_study_day",
                [],
                |r| Ok((r.get(0)?, r.get(1)?))
            )?,
            obligation
        );
        command(&mut db, &success, json!({"kind":"leave"}), now)?;
        let tomorrow = obligation.1 + 3600;
        daily_store::prepare_test_day(&mut db, tomorrow)?;
        let next_day = open(&mut db, tomorrow)?;
        assert_eq!(next_day["opening"]["role"], "scheduled");
        let accepted = command(
            &mut db,
            &next_day,
            json!({"kind":"play","movement":"e2e4"}),
            tomorrow,
        )?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        assert_eq!(
            db.query_row("SELECT count(*) FROM opening_next_study_day", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        let changes = db.total_changes();
        command(&mut db, &first, json!({"kind":"reveal"}), tomorrow)?;
        assert_eq!(db.total_changes(), changes);
        assert_eq!(
            db.query_row("SELECT count(*) FROM opening_next_study_day", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }
}
