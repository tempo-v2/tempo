pub(crate) mod interactive;

use crate::{chess, learning::Rating, study::*};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

// Preserve the historical result encoding. The stored kind owns surface checks.
pub(crate) const EXTERNAL_OPENING_MISS_V1_RESULT: &str =
    r#"{"surface":"external_opening_miss_v1"}"#;

pub fn current(db: &Connection) -> Result<Option<Review>> {
    if let Some(opening) = crate::opening_line::current(db)? {
        return Ok(Some(opening));
    }
    let row = db
        .query_row(
            "SELECT a.id,c.kind,c.title,c.color,c.fen,a.result,a.submission,
                CASE WHEN setup.attempt IS NULL THEN c.context ELSE setup.route END,c.played_move,
                CASE WHEN c.kind='opening' AND a.result IS NULL
                    AND NOT EXISTS (SELECT 1 FROM learning WHERE card_id=a.card_id)
                    THEN coalesce(a.issued_answers,c.answers) END
        FROM study s JOIN attempts a ON a.id=s.active JOIN cards c ON c.id=a.card_id
         LEFT JOIN study_opening_setup setup ON setup.attempt=a.id",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(
            attempt,
            kind,
            title,
            color,
            fen,
            result,
            submission,
            context,
            played_in_game,
            introduction,
        )| {
            let legal = chess::legal(&chess::position(&fen)?);
            let activity = if let Some(play) = crate::full_line_store::for_review(db, attempt)? {
                Activity::FullLine {
                    result: (),
                    puzzle: crate::full_line_store::resume(db, play)?,
                }
            } else {
                let result = result
                    .as_deref()
                    .map(|saved| {
                        serde_json::from_str::<AnswerReceipt>(saved)?.view(
                            &fen,
                            submission.as_deref(),
                            played_in_game,
                        )
                    })
                    .transpose()?;
                let introduction_move = introduction
                    .and_then(|answers| serde_json::from_str::<[String; 1]>(&answers).ok())
                    .map(|[move_]| move_)
                    .filter(|move_| legal.contains(move_));
                Activity::SingleAnswer {
                    result,
                    introduction_move,
                }
            };
            // Opening context contains only authored moves before this issued decision.
            let lead_in = if kind == "opening" {
                context.and_then(|route| serde_json::from_str(&route).ok())
            } else {
                None
            };
            Ok(Review {
                attempt,
                dataset: crate::db::dataset(db)?,
                kind,
                title,
                color,
                fen,
                legal,
                lead_in,
                activity,
            })
        },
    )
    .transpose()
}

pub(crate) fn state(db: &Connection) -> Result<(Option<i64>, Option<String>)> {
    Ok(db.query_row("SELECT active,last_kind FROM study", [], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?)
}

pub fn unanswered_card(db: &Connection) -> Result<Option<String>> {
    if let Some(card) = crate::opening_line::unanswered_card(db)? {
        return Ok(Some(card));
    }
    ordinary_unanswered_card(db)
}

pub fn ordinary_unanswered_card(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT a.card_id FROM study s JOIN attempts a ON a.id=s.active WHERE a.result IS NULL",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn begin_next(db: &Connection, input: &Next) -> Result<NextState> {
    let dataset = crate::db::dataset(db)?;
    if input.after.is_some() || input.dataset.is_some() {
        check_dataset(input.dataset.as_deref(), &dataset)?;
    }
    let (active, previous_kind) = state(db)?;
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
    Ok(NextState::Select { previous_kind })
}

#[cfg(test)]
pub fn issue(db: &Connection, card: Option<(&str, &str)>) -> Result<()> {
    issue_at(db, card, chrono::Utc::now().timestamp())
}

pub fn issue_at(db: &Connection, card: Option<(&str, &str)>, now: i64) -> Result<()> {
    if let Some((id, kind)) = card {
        db.execute("INSERT INTO attempts(card_id) VALUES (?1)", [id])?;
        let attempt = db.last_insert_rowid();
        crate::full_line_store::issue_review(db, id, attempt)?;
        if kind == "opening" {
            let day = crate::daily_store::day_at(now)?;
            crate::opening_review_store::setup(db, attempt, id, &day, now)?;
        }
        db.execute(
            "UPDATE study SET active=?1,last_kind=?2",
            params![attempt, kind],
        )?;
    } else {
        db.execute("UPDATE study SET active=NULL", [])?;
    }
    Ok(())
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

/// Assign an external assessment identity in the caller's acceptance transaction.
pub(crate) fn record_external_opening_miss_assessment(db: &Connection, card: &str) -> Result<i64> {
    Ok(db.query_row(
        "INSERT INTO attempts(card_id,result,assessment_kind)
         VALUES (?1,?2,'external_opening_miss') RETURNING id",
        params![card, EXTERNAL_OPENING_MISS_V1_RESULT],
        |row| row.get(0),
    )?)
}

pub fn begin_answer(db: &Connection, input: &AnswerIntentV1) -> Result<AnswerState> {
    check_dataset(Some(&input.dataset), &crate::db::dataset(db)?)?;
    ensure!(
        crate::full_line_store::for_review(db, input.attempt)?.is_none(),
        Conflict::FullSolution
    );
    reject_external_assessment(db, input.attempt)?;
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_line_assessment WHERE attempt=?1)",
            [input.attempt],
            |r| r.get::<_, bool>(0),
        )?,
        Conflict::Attempt
    );
    type IssuedRow = (
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
    );
    let (card, submission, accepted, fen, answers, played_in_game): IssuedRow = db
        .query_row(
            "SELECT a.card_id,a.submission,a.result,c.fen,coalesce(a.issued_answers,c.answers),c.played_move
             FROM attempts a JOIN cards c ON c.id=a.card_id WHERE a.id=?1",
            [input.attempt],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?
        .ok_or(Conflict::Attempt)?;
    if let Some(saved) = accepted {
        let receipt: AnswerReceipt = serde_json::from_str(&saved)?;
        receipt.verify(&fen, submission.as_deref(), &input.action)?;
        return Ok(AnswerState::Replayed(receipt.view(
            &fen,
            submission.as_deref(),
            played_in_game,
        )?));
    }
    let (active, previous_kind) = state(db)?;
    ensure!(active == Some(input.attempt), Conflict::Attempt);
    let action = input.action.canonical(&fen)?;
    let answers: Vec<String> = serde_json::from_str(&answers)?;
    Ok(AnswerState::Pending(IssuedAnswer {
        card,
        fen,
        answers,
        played_in_game,
        previous_kind,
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
    let receipt = AnswerReceipt::Versioned {
        v1: AnswerResultV1 {
            action: issued.action,
            rating,
            repeat,
            answers: issued.answers,
        },
    };
    db.execute(
        "UPDATE attempts SET result=?1 WHERE id=?2",
        params![serde_json::to_string(&receipt)?, input.attempt],
    )?;
    receipt.view(&issued.fen, None, issued.played_in_game)
}

/// Read only the source identity of the issued card. Its answer remains private.
pub fn game_anchor(db: &Connection, attempt: i64) -> Result<Option<GameAnchor>> {
    Ok(db
        .query_row(
            "SELECT c.source_game_id,c.source_ply,c.fen
         FROM attempts a JOIN cards c ON c.id=a.card_id
         WHERE a.id=?1 AND c.source_game_id IS NOT NULL AND c.source_ply>0",
            [attempt],
            |r| {
                Ok(GameAnchor {
                    game_id: r.get(0)?,
                    ply: r.get(1)?,
                    fen: r.get(2)?,
                })
            },
        )
        .optional()?)
}

type ContextRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<usize>,
);

pub fn context_source(db: &Connection, attempt: i64) -> Result<ContextSource> {
    reject_external_assessment(db, attempt)?;
    let row: ContextRow = db.query_row(
        "SELECT c.position_id,c.repertoire_id,c.answer_version,
            CASE WHEN setup.attempt IS NULL THEN c.context ELSE setup.route END,c.source_game_id,c.source_ply
            FROM attempts a JOIN cards c ON c.id=a.card_id
            LEFT JOIN study_opening_setup setup ON setup.attempt=a.id
            WHERE a.id=?1 AND a.result IS NOT NULL",
        [attempt],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let (position_id, repertoire_id, answer_version, route, game_id, ply) = row;
    Ok(ContextSource {
        position_id,
        repertoire_id,
        answer_version,
        context: CardContext {
            game_id,
            ply,
            played: None,
            lead_in: route.as_deref().map(serde_json::from_str).transpose()?,
        },
    })
}

/// The accepted, currently displayed opening decision, independent of its label.
pub(crate) struct CompletedOpening {
    pub card: String,
    pub repertoire: String,
    pub position: String,
    pub version: String,
    pub color: String,
    pub fen: String,
    pub movement: String,
}

pub(crate) fn completed_opening(db: &Connection, attempt: i64) -> Result<Option<CompletedOpening>> {
    opening_decision(db, attempt, true)
}

/// Only used to revalidate an already accepted repertoire edit.
pub(crate) fn retained_completed_opening(
    db: &Connection,
    attempt: i64,
) -> Result<Option<CompletedOpening>> {
    opening_decision(db, attempt, false)
}

fn opening_decision(
    db: &Connection,
    attempt: i64,
    displayed: bool,
) -> Result<Option<CompletedOpening>> {
    let row = db
        .query_row(
            "SELECT c.id,c.repertoire_id,c.position_id,c.answer_version,c.color,coalesce(g.fen,c.fen),a.result
         FROM attempts a JOIN cards c ON c.id=a.card_id
         LEFT JOIN opening_line_assessment g ON g.attempt=a.id
         WHERE a.id=?1 AND a.result IS NOT NULL AND c.kind='opening'
           AND (NOT ?2 OR a.id=(SELECT active FROM study)
             OR g.run=(SELECT r.id FROM opening_line_current x
                       JOIN opening_line_run r ON r.id=x.run WHERE r.practice=0 AND r.phase='complete'))",
            rusqlite::params![attempt, displayed],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((card, repertoire, position, version, color, fen, saved)) = row else {
        return Ok(None);
    };
    let receipt = serde_json::from_str::<AnswerReceipt>(&saved)?;
    let [movement] = receipt.answers() else {
        return Ok(None);
    };
    Ok(Some(CompletedOpening {
        card,
        repertoire,
        position,
        version,
        color,
        fen,
        movement: movement.clone(),
    }))
}
