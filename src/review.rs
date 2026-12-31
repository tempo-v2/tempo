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

/// Authentication ends on the writer. Only the addressed reader may
/// reconstruct an authenticated historical result.
pub(crate) enum Acceptance<T, R = ()> {
    Fresh(T),
    Replay(R),
}

#[cfg(test)]
pub fn answer(db: &mut Connection, input: AnswerIntentV1) -> Result<AcceptedView> {
    match accept_answer(db, input)? {
        Acceptance::Fresh(view) => Ok(view),
        Acceptance::Replay(receipt) => study_store::retained_answer(db, receipt),
    }
}

pub(crate) fn accept_answer(
    db: &mut Connection, input: AnswerIntentV1,
) -> Result<Acceptance<AcceptedView, crate::study::AnswerReplay>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let issued = match study_store::begin_answer(&tx, &input)? {
        AnswerState::Replayed(receipt) => return Ok(Acceptance::Replay(receipt)),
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
    Ok(Acceptance::Fresh(accepted))
}

#[cfg(test)]
pub(crate) fn correct_tactic(
    db: &mut Connection, input: crate::tactic_correction::Command, kind: &str, study: bool,
) -> Result<crate::study::CorrectionView> {
    let (activity, step) = (input.activity, input.step);
    match accept_correction(db, input, kind, study)? {
        Acceptance::Fresh(view) => Ok(view),
        Acceptance::Replay(()) => crate::tactic_correction::retained(db, kind, activity, step),
    }
}

/// Route the addressed ungraded command through Study's active identity or the
/// full-line play's surface. The correction store receives only that address.
pub(crate) fn accept_correction(
    db: &mut Connection, input: crate::tactic_correction::Command, kind: &str, study: bool,
) -> Result<Acceptance<crate::study::CorrectionView>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    crate::study::check_dataset(Some(&input.dataset), &db::dataset(&tx)?)?;
    if kind == "puzzle" {
        full_line_store::check_surface(&tx, input.activity,
            if study { full_line::Surface::Study } else { full_line::Surface::Tactics })?;
    }
    if crate::tactic_correction::replay(&tx, kind, &input)? { return Ok(Acceptance::Replay(())); }
    if study {
        let attempt = if kind == "answer" { input.activity }
            else { full_line_store::review_for_play(&tx, input.activity)?.ok_or(Conflict::Attempt)? };
        anyhow::ensure!(study_store::state(&tx)? == Some(attempt), Conflict::Attempt);
    }
    let reply = crate::tactic_correction::advance(&tx, kind, &input)?;
    tx.commit()?;
    Ok(Acceptance::Fresh(reply))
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

#[cfg(test)]
pub fn move_full_line(
    db: &mut Connection,
    input: full_line::Move,
    surface: FullLineSurface,
) -> Result<full_line::MoveReply> {
    move_full_line_at(db, input, surface, Utc::now().timestamp())
}

#[cfg(test)]
pub(crate) fn move_full_line_at(
    db: &mut Connection,
    input: full_line::Move,
    surface: FullLineSurface,
    now: i64,
) -> Result<full_line::MoveReply> {
    let (play, step) = (input.play, input.step);
    match accept_move(db, input, surface, now)? {
        Acceptance::Fresh(view) => Ok(view),
        Acceptance::Replay(()) => full_line_store::retained_move(db, play, step),
    }
}

pub(crate) fn accept_move(
    db: &mut Connection, input: full_line::Move, surface: FullLineSurface, now: i64,
) -> Result<Acceptance<full_line::MoveReply>> {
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
    if full_line_store::replay_move(&tx, input.play, input.step, &encoded)? {
        return Ok(Acceptance::Replay(()));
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
        use crate::practice::Purpose;
        let purpose = match issued.mode.as_str() {
            "practice" => Purpose::Practice,
            "first" | "study" => Purpose::Learning,
            _ => return Err(Conflict::Attempt.into()),
        };
        if purpose.grades(matches!(rating, Rating::Good)) {
            if purpose == Purpose::Practice {
                let FullLineSurface::Tactics { .. } = surface else {
                    return Err(Conflict::Attempt.into());
                };
                settle_practice_miss(&tx, input.play, &issued, now, &mut outcome)?;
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
        }
        Some(outcome)
    } else {
        None
    };
    let view = full_line_store::commit_move(&tx, &input, &encoded, step, result)?;
    tx.commit()?;
    Ok(Acceptance::Fresh(full_line::MoveReply { view, before_fen }))
}

fn settle_practice_miss(
    tx: &Transaction<'_>,
    play: i64,
    issued: &full_line_store::Play,
    now: i64,
    outcome: &mut crate::study::FullLineOutcome,
) -> Result<()> {
    use crate::study::GamePuzzleStudyEffect;
    // Resolve the issued publication only on failure. Pack repeats must
    // already have an exact binding and cannot enroll a replacement.
    tx.execute_batch("SAVEPOINT practice_enrollment")?;
    let target = if full_line_store::is_game_practice(tx, play)? {
        crate::game_puzzles::enroll_issued(tx, &issued.puzzle, &issued.version)?
    } else {
        full_line_store::practice_card(tx, &issued.puzzle, &issued.version)?
    };
    let card = match target {
        Some(card) if queue_store::can_repeat(tx, &card)? && !queue_store::permanently_held(tx, &card)? => card,
        _ => {
            tx.execute_batch("ROLLBACK TO practice_enrollment; RELEASE practice_enrollment")?;
            outcome.game_study = Some(GamePuzzleStudyEffect::Unavailable);
            return Ok(());
        }
    };
    tx.execute_batch("RELEASE practice_enrollment")?;
    let day = learning::day_at(now)?;
    let first_grade = full_line_store::record_tactics_grade(tx, &card, &day, play)?;
    if first_grade && crate::capture_recall::needs_confirmation(tx, &card)? {
        crate::capture_recall::restart(tx, &card, opening_retry::completion_basis(tx)?)?;
        queue_store::enqueue_capture_recall(tx, &card, now)?;
    } else {
        if first_grade {
            outcome.due_day = save_rating(tx, &card, Rating::Again, now)?.0;
            queue_store::cancel_capture_introduction(tx, &card)?;
        }
        let miss = queue_store::PracticeMiss::for_play(play)?;
        anyhow::ensure!(queue_store::admit_practice_miss(tx, &card, miss, now)?, Conflict::Attempt);
    }
    outcome.game_study = Some(GamePuzzleStudyEffect::ReviewQueued);
    Ok(())
}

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

fn next_opening_review(db: &Connection, card: &str, version: &str, now: i64) -> Result<()> {
    let (due, day) = learning::next_study_day(now)?;
    db.execute(
        "INSERT INTO opening_next_study_day(card,version,due_day,due_at) VALUES(?1,?2,?3,?4)
         ON CONFLICT(card) DO UPDATE SET version=excluded.version,due_day=excluded.due_day,due_at=excluded.due_at",
        (card, version, day, due),
    )?;
    Ok(())
}

pub(crate) fn practice_opening_again(
    db: &Connection, route: &opening_retry::Address, card: &str, version: &str,
    epoch: i64, assessment: i64, now: i64,
) -> Result<()> {
    save_rating(db, card, Rating::Again, now)?;
    queue_store::admit_drill_miss(db, route, card, version, epoch, assessment, now)?;
    next_opening_review(db, card, version, now)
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
            next_opening_review(db, &assessment.card, &assessment.version, now)?;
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

#[cfg(test)]
pub fn opening_command(
    db: &mut Connection,
    input: opening_line::Command,
) -> Result<serde_json::Value> {
    opening_command_at(db, input, Utc::now().timestamp())
}

#[cfg(test)]
pub fn opening_command_at(
    db: &mut Connection,
    input: opening_line::Command,
    now: i64,
) -> Result<serde_json::Value> {
    match accept_opening(db, input, now)? {
        OpeningAcceptance::Fresh(reply) => Ok(reply),
        OpeningAcceptance::Replay(command) => opening_line::retained_reply(db, &command),
    }
}

pub(crate) enum OpeningAcceptance {
    Fresh(serde_json::Value),
    Replay(opening_line::Command),
}

/// The writer authenticates the immutable command before the delivery layer
/// can ask for an optional historical board.
pub(crate) fn accept_opening(
    db: &mut Connection,
    input: opening_line::Command,
    now: i64,
) -> Result<OpeningAcceptance> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let next_work = if let Some(card) = opening_line::next_target(&tx, &input, now)? {
        Some(queue_store::advance_opening_pass(&tx, &card, now)?)
    } else {
        None
    };
    let acceptance = match opening_line::apply(&tx, input, now, next_work)? {
        opening_line::Transition::Replay(command) => OpeningAcceptance::Replay(command),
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
            OpeningAcceptance::Fresh(applied.reply)
        }
    };
    tx.commit()?;
    Ok(acceptance)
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

pub(crate) type Selection = (
    Next,
    Option<queue_store::TacticSource>,
    Option<daily_store::focus::Handoff>,
);

pub(crate) fn select_next(db: &mut Connection, selection: Selection) -> Result<Option<Review>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    select_in(tx, selection, Utc::now().timestamp())
}

#[cfg(test)]
pub fn next_requested(
    db: &mut Connection,
    (input, source): (Next, Option<queue_store::TacticSource>),
) -> Result<Option<Review>> {
    select_next(db, (input, source, None))
}

#[cfg(test)]
pub fn next(db: &mut Connection, input: Next) -> Result<Option<Review>> {
    next_at(db, input, Utc::now().timestamp())
}

#[cfg(test)]
pub fn next_at(db: &mut Connection, input: Next, now: i64) -> Result<Option<Review>> {
    select_in(db.transaction_with_behavior(Immediate)?, (input, None, None), now)
}

fn select_in(
    tx: Transaction<'_>,
    (input, source, handoff): Selection,
    now: i64,
) -> Result<Option<Review>> {
    if let Some(handoff) = handoff {
        db::check_dataset(&tx, input.dataset.as_deref().unwrap_or_default())?;
        anyhow::ensure!(source.is_none() && input.after.is_none(), daily_store::focus::SelectionChanged);
        handoff.check(&tx, now)?;
    }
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
mod tests;
