use crate::{chess, learning::Rating, study::*};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) fn comparison(db: &Connection, contrast: serde_json::Value, now: i64) -> Result<Review> {
    Ok(Review {
        attempt: contrast["id"].as_i64().ok_or(Conflict::Attempt)?,
        dataset: crate::db::dataset(db)?,
        kind: "contrast".into(),
        title: "Compare positions".into(),
        color: contrast["color"]
            .as_str()
            .ok_or(Conflict::Attempt)?
            .to_owned(),
        fen: String::new(),
        legal: vec![],
        editable: false,
        study_day: crate::learning::day_at(now)?,
        activity: Activity::Contrast { contrast },
    })
}

pub fn current(db: &Connection) -> Result<Option<Review>> {
    if let Some(view) = crate::contrast::current(db)? {
        return comparison(db, view, chrono::Utc::now().timestamp()).map(Some);
    }
    if let Some(opening) = crate::opening_line::current(db)? {
        return Ok(Some(opening));
    }
    let row = db
        .query_row(
            "SELECT a.id,c.kind,c.color,c.fen,a.result,a.submission,c.personal_editable
         FROM study s JOIN attempts a ON a.id=s.active JOIN cards c ON c.id=a.card_id",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, bool>(6)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(attempt, kind, color, fen, result, submission, editable)| {
            // Openings have exactly one consumer: the contextual opening exercise.
            ensure!(kind == "tactic", Conflict::Attempt);
            let activity = if let Some(play) = crate::full_line_store::for_review(db, attempt)? {
                Activity::FullLine {
                    result: (),
                    puzzle: crate::full_line_store::resume(db, play)?,
                }
            } else {
                Activity::SingleAnswer {
                    result: result
                        .as_deref()
                        .map(|saved| {
                            let mut view = accepted_view(
                                db,
                                attempt,
                                serde_json::from_str(saved)?,
                                &fen,
                                submission.as_deref(),
                            )?;
                            if view.missed() { view.correction = crate::tactic_correction::view(db, "answer", attempt, false)?; }
                            Ok::<_, anyhow::Error>(view)
                        })
                        .transpose()?,
                }
            };
            Ok(Review {
                attempt,
                dataset: crate::db::dataset(db)?,
                kind,
                title: String::new(),
                color,
                legal: chess::legal(&chess::position(&fen)?),
                fen,
                activity,
                editable,
                study_day: crate::learning::day_at(chrono::Utc::now().timestamp())?,
            })
        },
    )
    .transpose()
}

/// Project only the catalog address of an accepted ordinary tactic review.
pub(crate) fn answered_tactic(db: &Connection, attempt: i64) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT a.card_id FROM attempts a JOIN cards c ON c.id=a.card_id
         WHERE a.id=?1 AND a.assessment_kind='review' AND a.result IS NOT NULL AND c.kind='tactic'",
            [attempt],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn settled_tactic_root(
    db: &Connection,
    attempt: i64,
) -> Result<Option<SettledTacticRoot>> {
    let row = db
        .query_row(
            "SELECT a.card_id,c.fen,a.result FROM attempts a JOIN cards c ON c.id=a.card_id
         WHERE a.id=?1 AND a.assessment_kind='review' AND c.kind='tactic' AND a.result IS NOT NULL",
            [attempt],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((card, fen, result)) = row else {
        return Ok(None);
    };
    if let Some(play) = crate::full_line_store::for_review(db, attempt)? {
        return crate::full_line_store::settled_tactic_root(db, play, card);
    }
    let AnswerReceipt::Versioned { v1 } = serde_json::from_str(&result)? else {
        return Ok(None);
    };
    let Some(best) = v1.answers.first() else {
        return Ok(None);
    };
    let tried = match (v1.rating, v1.action) {
        (Rating::Again, AnswerAction::Play(tried)) if !v1.answers.contains(&tried) => Some(tried),
        _ => None,
    };
    Ok(Some(SettledTacticRoot {
        card,
        fen,
        best: best.clone(),
        version: crate::card_revision::capture_feedback_version(&v1.answers)?,
        tried,
    }))
}

#[cfg(test)]
pub(crate) fn test_attempt_card(db: &Connection, attempt: i64) -> Result<String> {
    Ok(db.query_row(
        "SELECT card_id FROM attempts WHERE id=?1",
        [attempt],
        |row| row.get(0),
    )?)
}

/// Only a Daily successor occupies the singleton. Independent practice
/// requests never acknowledge a pending opening handoff.
pub(crate) fn has_successor(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT active IS NOT NULL OR comparison IS NOT NULL FROM study WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn state(db: &Connection) -> Result<Option<i64>> {
    Ok(db.query_row("SELECT active FROM study", [], |r| r.get(0))?)
}

pub(crate) fn mark_address(
    db: &Connection,
    attempt: i64,
    play: Option<i64>,
    step: Option<i64>,
) -> Result<Option<(String, String)>> {
    let row = db.query_row(
        "SELECT a.card_id,a.issued_answers FROM attempts a WHERE a.id=?1 AND a.assessment_kind='review'
         AND (EXISTS(SELECT 1 FROM study_work WHERE attempt=a.id) OR EXISTS(SELECT 1 FROM study WHERE active=a.id))",
        [attempt], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    ).optional()?;
    let Some((card, answers)) = row else {
        return Ok(None);
    };
    let progress = crate::full_line_store::review_progress(db, attempt)?;
    let version = match (progress, play, step) {
        (Some(progress), Some(play), Some(step))
            if play == progress.play && (0..=progress.step).contains(&step) =>
        {
            crate::card_revision::tactic_version(Some(&progress.version), "")
        }
        (None, None, None) => {
            crate::card_revision::tactic_version(None, answers.as_deref().unwrap_or(""))
        }
        _ => return Ok(None),
    };
    Ok(Some((card, version)))
}

pub(crate) fn targets_card(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM study s JOIN attempts a ON a.id=s.active WHERE a.card_id=?1)",
        [card],
        |row| row.get(0),
    )?)
}

pub(crate) fn card_controls(db: &Connection) -> Result<Option<crate::study::IssuedCard>> {
    use crate::card_revision::tactic_version;
    use crate::study::{ActivityAddress, IssuedCard};
    let row = db
        .query_row(
            "SELECT a.id,a.card_id,a.result IS NOT NULL,a.issued_answers
         FROM study s JOIN attempts a ON a.id=s.active",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((attempt, card, accepted, answers)) = row else {
        return Ok(None);
    };
    let progress = crate::full_line_store::review_progress(db, attempt)?;
    let shown = accepted || progress.as_ref().is_some_and(|progress| progress.finished);
    Ok(Some(IssuedCard {
        address: ActivityAddress::Tactic {
            attempt,
            play: progress.as_ref().map(|p| p.play),
            step: progress.as_ref().map(|p| p.step),
            answered: shown,
        },
        card,
        version: tactic_version(
            progress.as_ref().map(|p| p.version.as_str()),
            answers.as_deref().unwrap_or(""),
        ),
        kind: "tactic",
        shown,
        work: work(db, attempt)?,
        opening_day: None,
    }))
}

pub(crate) fn blind_position(db: &Connection) -> Result<Option<(ActivityAddress, String)>> {
    use crate::full_line_store::{ReviewDisclosure, blind_review_position};

    let Some(attempt) = state(db)? else {
        return Ok(None);
    };
    let answered = db
        .query_row(
            "SELECT result IS NOT NULL FROM attempts WHERE id=?1",
            [attempt],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .ok_or(Conflict::Attempt)?;
    if answered {
        return Ok(None);
    }

    let (play, step, fen) = match blind_review_position(db, attempt)? {
        ReviewDisclosure::Finished => return Ok(None),
        ReviewDisclosure::Blind { play, step, fen } => (Some(play), Some(step), fen),
        ReviewDisclosure::Ordinary => {
            let fen = db
                .query_row(
                    "SELECT CASE WHEN octet_length(c.fen)<=512 THEN c.fen END
                     FROM attempts a JOIN cards c ON c.id=a.card_id WHERE a.id=?1 AND c.kind='tactic'",
                    [attempt],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .ok_or(Conflict::Attempt)?;
            (None, None, fen)
        }
    };
    let position = chess::position_id(&chess::position(&fen)?);
    Ok(Some((
        ActivityAddress::Tactic {
            attempt,
            play,
            step,
            answered: false,
        },
        position,
    )))
}

pub(crate) fn close_card_controls(db: &Connection, attempt: i64) -> Result<()> {
    ensure!(!correction_pending(db, attempt)?, Conflict::Attempt);
    ensure!(
        db.execute("UPDATE study SET active=NULL WHERE active=?1", [attempt])? == 1,
        Conflict::Attempt
    );
    Ok(())
}

#[cfg(test)]
pub fn unanswered_card(db: &Connection) -> Result<Option<String>> {
    if let Some(card) = crate::opening_line::unanswered_card(db)? {
        return Ok(Some(card));
    }
    ordinary_unanswered_card(db)
}

#[cfg(test)]
fn ordinary_unanswered_card(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT a.card_id FROM study s JOIN attempts a ON a.id=s.active WHERE a.result IS NULL",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn migrate_active_correction(db: &Connection) -> Result<()> {
    let Some(attempt) = state(db)? else { return Ok(()); };
    if let Some(play) = crate::full_line_store::for_review(db, attempt)? {
        return crate::full_line_store::migrate_active_correction(db, play);
    }
    let row: Option<(String, String)> = db.query_row(
        "SELECT c.fen,a.result FROM attempts a JOIN cards c ON c.id=a.card_id
         WHERE a.id=?1 AND c.kind='tactic' AND a.result IS NOT NULL", [attempt],
        |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
    if let Some((fen, result)) = row {
        let receipt: AnswerReceipt = serde_json::from_str(&result)?;
        let answers = match receipt {
            AnswerReceipt::Versioned { v1 } if matches!(v1.rating, Rating::Again) => v1.answers,
            AnswerReceipt::Legacy(result) if result.rating == "Again" => result.answers,
            _ => return Ok(()),
        };
        ensure!(!answers.is_empty(), Conflict::Attempt);
        crate::tactic_correction::retain_legacy_answer(db, attempt, &fen, &answers[..1])?;
    }
    Ok(())
}

fn correction_pending(db: &Connection, attempt: i64) -> Result<bool> {
    if let Some(play) = crate::full_line_store::for_review(db, attempt)? {
        crate::tactic_correction::pending(db, "puzzle", play)
    } else {
        crate::tactic_correction::pending(db, "answer", attempt)
    }
}

pub fn begin_next(db: &Connection, input: &Next) -> Result<NextState> {
    let dataset = crate::db::dataset(db)?;
    if input.after.is_some() || input.dataset.is_some() {
        check_dataset(input.dataset.as_deref(), &dataset)?;
    }
    let active = state(db)?;
    let accepted = if let Some(active) = active {
        db.query_row(
            "SELECT result IS NOT NULL FROM attempts WHERE id=?1",
            [active],
            |r| r.get(0),
        )?
    } else {
        false
    };
    if !should_select(active, accepted, input.after) {
        return Ok(NextState::Current);
    }
    if let Some(active) = active {
        if correction_pending(db, active)? { return Ok(NextState::Current); }
    }
    Ok(NextState::Select)
}

pub fn issue(db: &Connection, card: Option<(&str, &str)>) -> Result<()> {
    if let Some((id, kind)) = card {
        ensure!(kind == "tactic", Conflict::Attempt);
        // Read the addressed answers in the issuing transaction. A single
        // VALUES insert without RETURNING avoids preparing SQLite child-key
        // probes into unrelated receipts (including Drill) for every attempt.
        let answers: String = db
            .query_row(
                "SELECT answers FROM cards WHERE id=?1 AND kind='tactic'",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Conflict::Attempt)?;
        let attempt = db
            .prepare("INSERT INTO attempts(card_id,issued_answers) VALUES(?1,?2)")?
            .insert(params![id, answers])?;
        crate::full_line_store::issue_review(db, id, attempt)?;
        db.execute("UPDATE study SET active=?1", [attempt])?;
    } else {
        db.execute("UPDATE study SET active=NULL", [])?;
    }
    Ok(())
}

/// Bind an opaque work ticket; Study never interprets its selection history.
pub fn bind_work(db: &Connection, work: i64) -> Result<i64> {
    Ok(db.query_row(
        "INSERT INTO study_work(attempt,work) SELECT active,?1 FROM study
         WHERE active IS NOT NULL RETURNING attempt",
        [work], |row| row.get(0),
    )?)
}

pub fn work(db: &Connection, attempt: i64) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT work FROM study_work WHERE attempt=?1",
            [attempt],
            |row| row.get(0),
        )
        .optional()?)
}

fn reject_external_assessment(db: &Connection, attempt: i64) -> Result<()> {
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE id=?1 AND assessment_kind='external_opening_miss')",
            [attempt],
            |r| r.get::<_, bool>(0),
        )?,
        Conflict::ExternalAssessment
    );
    Ok(())
}

pub fn begin_answer(db: &Connection, input: &AnswerIntentV1) -> Result<AnswerState> {
    check_dataset(Some(&input.dataset), &crate::db::dataset(db)?)?;
    if crate::full_line_store::for_review(db, input.attempt)?.is_some() {
        ensure!(state(db)? == Some(input.attempt), Conflict::Attempt);
        return Err(Conflict::FullSolution.into());
    }
    reject_external_assessment(db, input.attempt)?;
    let (submission, accepted, fen): (Option<String>, Option<String>, String) = db
        .query_row(
            "SELECT a.submission,a.result,c.fen
             FROM attempts a JOIN cards c ON c.id=a.card_id WHERE a.id=?1",
            [input.attempt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Conflict::Attempt)?;
    if let Some(saved) = accepted {
        let receipt: AnswerReceipt = serde_json::from_str(&saved)?;
        receipt.verify(&fen, submission.as_deref(), &input.action)?;
        return Ok(AnswerState::Replayed(AnswerReplay {
            attempt: input.attempt, receipt, fen, submission,
        }));
    }
    ensure!(state(db)? == Some(input.attempt), Conflict::Attempt);
    let action = input.action.canonical(&fen)?;
    let (card, answers): (String, String) = db
        .query_row(
            "SELECT a.card_id,a.issued_answers
             FROM attempts a
             JOIN cards c ON c.id=a.card_id
             WHERE a.id=?1 AND c.kind='tactic' AND a.issued_answers IS NOT NULL",
            [input.attempt],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(Conflict::Attempt)?;
    let answers: Vec<String> = serde_json::from_str(&answers)?;
    Ok(AnswerState::Pending(IssuedAnswer {
        card,
        fen,
        answers,
        action,
    }))
}

pub fn accept_answer(
    db: &Connection,
    input: &AnswerIntentV1,
    issued: IssuedAnswer,
    rating: Rating,
    repeat: RepeatDisposition,
) -> Result<AcceptedView> {
    if matches!(rating, Rating::Again) {
        crate::tactic_correction::start(db, "answer", input.attempt, &issued.fen, &issued.answers[..1], false)?;
    }
    let receipt = AnswerReceipt::Versioned {
        v1: AnswerResultV1 {
            action: issued.action,
            rating,
            repeat,
            answers: issued.answers,
            feedback_title: None,
        },
    };
    db.execute(
        "UPDATE attempts SET result=?1 WHERE id=?2",
        params![serde_json::to_string(&receipt)?, input.attempt],
    )?;
    let mut view = receipt.view(&issued.fen, None, None)?;
    if view.missed() { view.correction = crate::tactic_correction::view(db, "answer", input.attempt, true)?; }
    Ok(view)
}

pub(crate) fn retained_answer(db: &Connection, replay: AnswerReplay) -> Result<AcceptedView> {
    accepted_view(db, replay.attempt, replay.receipt, &replay.fen, replay.submission.as_deref())
}

fn accepted_view(
    db: &Connection,
    attempt: i64,
    receipt: AnswerReceipt,
    fen: &str,
    submission: Option<&str>,
) -> Result<AcceptedView> {
    let archived = if matches!(receipt, AnswerReceipt::Versioned { .. }) {
        db.query_row(
            "SELECT played_in_game FROM study_answer_archive WHERE attempt=?1",
            [attempt],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    let mut view = receipt.view(fen, submission, archived)?;
    if view.missed() { view.correction = crate::tactic_correction::view(db, "answer", attempt, true)?; }
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, review};

    #[test]
    fn next_requires_a_new_attempt_before_binding_selected_work() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("tempo.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for card in ["previous", "selected"] {
            db.execute(
                r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                   VALUES(?1,'tactic',?1,'white',?2,?1,'["e2e4"]')"#,
                (card, &fen),
            )?;
        }

        issue(&db, Some(("previous", "tactic")))?;
        let previous = state(&db)?.expect("previous Study attempt");
        let dataset = db::dataset(&db)?;
        let answer = || AnswerIntentV1 {
            attempt: previous,
            dataset: dataset.clone(),
            action: AnswerAction::Play("e2e4".into()),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(accepted["rating"], "Good");

        // Model a retained lease whose projected kind no longer matches the
        // addressed content. Its rowid overlaps the previous Study attempt.
        assert_eq!(
            db.execute(
                "INSERT INTO queue_issued(work,card_id,kind,availability,schedule,issued_at)
                 SELECT ?1,card_id,kind,availability_version,schedule_version,?2
                 FROM prepared_queue WHERE card_id='selected' AND active=1",
                (previous, now),
            )?,
            1
        );
        db.execute("UPDATE cards SET kind='opening' WHERE id='selected'", [])?;
        assert_eq!(db.last_insert_rowid(), previous);

        let next = || Next {
            after: Some(previous),
            dataset: Some(dataset.clone()),
        };
        let changes = db.total_changes();
        let conflict = review::next_at(&mut db, next(), now)
            .err()
            .expect("selection without an inserted attempt must fail");
        assert!(matches!(
            conflict.downcast_ref::<Conflict>(),
            Some(Conflict::Attempt)
        ));
        assert_eq!(db.total_changes(), changes);
        assert_eq!(state(&db)?, Some(previous));
        assert_eq!(work(&db, previous)?, None);
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            accepted
        );
        assert_eq!(db.total_changes(), changes);

        db.execute("UPDATE cards SET kind='tactic' WHERE id='selected'", [])?;
        let issued = review::next_at(&mut db, next(), now)?.expect("new Study attempt");
        assert_ne!(issued.attempt, previous);
        assert_eq!(test_attempt_card(&db, issued.attempt)?, "selected");
        assert_eq!(state(&db)?, Some(issued.attempt));
        assert_eq!(work(&db, issued.attempt)?, Some(previous));
        assert_eq!(work(&db, previous)?, None);
        Ok(())
    }
}

/// The receipt, rather than the current answer set, determines disclosure.
pub(crate) fn glyph_move(
    db: &Connection,
    attempt: i64,
) -> Result<Option<crate::chess::MoveContext>> {
    let row = db
        .query_row(
            "SELECT c.fen,a.result FROM attempts a JOIN cards c ON c.id=a.card_id
         WHERE a.id=?1 AND a.assessment_kind='review' AND c.kind='tactic'
         AND a.result IS NOT NULL",
            [attempt],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((fen, receipt)) = row else {
        return Ok(None);
    };
    let AnswerReceipt::Versioned { v1 } = serde_json::from_str(&receipt)? else {
        return Ok(None);
    };
    let played = v1.action.played().map(str::to_owned);
    let movement = played
        .as_ref()
        .filter(|played| matches!(v1.rating, Rating::Good) && v1.answers.contains(played))
        .or_else(|| v1.answers.first())
        .cloned();
    Ok(movement.map(|movement| crate::chess::MoveContext {
        fen,
        movement,
        played,
    }))
}

pub(crate) fn analysis_decision(db: &Connection, attempt: i64) -> Result<AnalysisDecision> {
    let (card,fen,color,result,submission,issued): (String,String,String,String,Option<String>,Option<String>)=db.query_row(
        "SELECT a.card_id,c.fen,c.color,a.result,a.submission,a.issued_answers FROM attempts a JOIN cards c ON c.id=a.card_id
        WHERE a.id=?1 AND a.assessment_kind='review' AND c.kind='tactic' AND a.result IS NOT NULL",
        [attempt],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?.ok_or(Conflict::Attempt)?;
    let (route, ply, version) =
        if let Some(progress) = crate::full_line_store::review_progress(db, attempt)? {
            ensure!(progress.finished, Conflict::Attempt);
            let puzzle: FullLineView = serde_json::from_str(&result)?;
            ensure!(puzzle.play == progress.play, Conflict::Attempt);
            let outcome = puzzle.result.ok_or(Conflict::Attempt)?;
            let step = usize::try_from(puzzle.step)?;
            let ply = if matches!(outcome.rating, Rating::Again) {
                step
            } else {
                step.checked_sub(1).ok_or(Conflict::Attempt)? / 2 * 2
            };
            (
                puzzle.solution.ok_or(Conflict::Attempt)?,
                ply,
                crate::card_revision::tactic_version(Some(&progress.version), ""),
            )
        } else {
            let solution = serde_json::from_str::<AnswerReceipt>(&result)?
                .solution(&fen, submission.as_deref())?
                .ok_or(Conflict::Attempt)?;
            (
                chess::Route {
                    fen,
                    moves: vec![solution],
                },
                0,
                crate::card_revision::tactic_version(None, issued.as_deref().unwrap_or("")),
            )
        };
    ensure!(ply < route.moves.len(), Conflict::Attempt);
    Ok(AnalysisDecision {
        route,
        ply,
        color,
        target: Some((card, version)),
        repertoire: None,
    })
}

/// Authorize only the active, accepted single-answer decision. The caller
/// verifies that no full-line play owns the attempt. No current Catalog read.
pub(crate) fn disclosed_answer_miss(db: &Connection, attempt: i64) -> Result<Option<(String, Option<String>)>> {
    let saved: Option<(String, Option<String>)> = db.query_row(
        "SELECT a.result, CASE WHEN octet_length(a.submission)<=64 THEN a.submission END
         FROM study s JOIN attempts a ON a.id=s.active
         WHERE s.singleton=1 AND s.active=?1 AND a.assessment_kind='review'
         AND octet_length(a.result) BETWEEN 1 AND 16384",
        [attempt], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((receipt, original)) = saved else { return Ok(None); };
    let (answers, tried) = match serde_json::from_str::<AnswerReceipt>(&receipt)? {
        AnswerReceipt::Versioned { v1 } if matches!(v1.rating, Rating::Again) => {
            (v1.answers, v1.action.played().map(str::to_owned))
        }
        AnswerReceipt::Legacy(result) if result.rating == "Again" => {
            (result.answers, original.and_then(|s| serde_json::from_str::<Option<String>>(&s).ok().flatten()))
        }
        _ => return Ok(None),
    };
    let trial = tried.filter(|movement| !answers.contains(movement));
    Ok(answers.into_iter().next().map(|answer| (answer, trial)))
}
