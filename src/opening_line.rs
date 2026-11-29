//! The Study transaction for a bounded authored opening exercise.
use crate::{
    chess, daily_store, db,
    learning::Rating,
    opening_review_plan::{Role, Segment, Step},
    opening_review_store, review,
    study::{self, Activity, AnswerAction, AnswerReceipt, AnswerResultV1, Conflict, Review},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const WRITE_LIMIT: u64 = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    dataset: String,
    run: i64,
    revision: i64,
    action: Action,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Play { movement: String },
    Reveal,
    Advance,
    Leave,
    Repeat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prompt,
    Accepted,
    Correction,
    Complete,
    Changed,
    Closed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Feedback {
    pub before: String,
    pub moves: Vec<String>,
    pub correct: bool,
    pub shown: Option<String>,
    pub rating: Option<Rating>,
    pub repeat: Option<study::RepeatDisposition>,
    pub review_move: Option<String>,
}

#[derive(Serialize)]
pub struct View {
    run: i64,
    revision: i64,
    phase: Phase,
    role: Option<Role>,
    index: usize,
    prompts: usize,
    reviews_remaining: usize,
    practice: bool,
    feedback: Option<Feedback>,
    assessment: Option<i64>,
}

struct Run {
    id: i64,
    segment: Segment,
    day: String,
    practice: bool,
    cursor: usize,
    revision: i64,
    phase: Phase,
    role: Option<Role>,
    feedback: Option<Feedback>,
    assessment: Option<i64>,
}

impl Run {
    fn step(&self) -> &Step {
        &self.segment.steps[self.cursor]
    }
}

fn store_value<T: Serialize>(value: &T) -> Result<String> {
    let value = serde_json::to_value(value)?;
    Ok(value
        .as_str()
        .expect("stored enum encodes as a string")
        .to_owned())
}

fn decode_value<T: serde::de::DeserializeOwned>(value: String) -> Result<T> {
    Ok(serde_json::from_value(Value::String(value))?)
}

fn load(db: &Connection) -> Result<Option<Run>> {
    let row = db.query_row(
        "SELECT r.id,r.segment,r.day,r.practice,r.cursor,r.revision,r.phase,r.role,r.feedback,r.assessment
         FROM opening_line_current c JOIN opening_line_run r ON r.id=c.run WHERE c.singleton=1",
        [], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?,
            r.get(5)?, r.get(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?, r.get(9)?)),
    ).optional()?;
    row.map(
        |(id, segment, day, practice, cursor, revision, phase, role, feedback, assessment)| {
            Ok(Run {
                id,
                segment: serde_json::from_str(&segment)?,
                day,
                practice,
                cursor,
                revision,
                phase: decode_value(phase)?,
                role: role.map(decode_value).transpose()?,
                feedback: feedback
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
                assessment,
            })
        },
    )
    .transpose()
}

fn persist(db: &Connection, run: &Run) -> Result<()> {
    db.execute(
        "UPDATE opening_line_run SET cursor=?2,revision=?3,phase=?4,role=?5,feedback=?6,assessment=?7
         WHERE id=?1",
        (run.id, run.cursor, run.revision, store_value(&run.phase)?,
         run.role.as_ref().map(store_value).transpose()?,
         run.feedback.as_ref().map(serde_json::to_string).transpose()?, run.assessment),
    )?;
    Ok(())
}

fn project(db: &Connection, run: Run) -> Result<Review> {
    let step = run.step();
    let mut board = chess::position(&step.fen)?;
    if let Some(feedback) = &run.feedback {
        board = chess::position(&feedback.before)?;
        for movement in &feedback.moves {
            let parsed = chess::parse_move(&board, movement)?;
            board.play_unchecked(parsed);
        }
    }
    let legal = if run.phase == Phase::Prompt {
        chess::legal(&board)
    } else {
        Vec::new()
    };
    let reviews_remaining = if run.practice {
        0
    } else {
        let issued = (run.phase == Phase::Prompt && run.role == Some(Role::Scheduled))
            .then_some(step.card.as_str());
        db.query_row(
            "SELECT count(*) FROM opening_review_claim g CROSS JOIN prepared_queue p ON p.card_id=g.card
             WHERE g.run=?1 AND (g.card=?2 OR
                 (p.active=1 AND p.schedule_version=g.schedule AND p.availability_version=g.availability))",
            (run.id, issued), |r| r.get(0),
        )?
    };
    Ok(Review {
        attempt: run.id,
        dataset: db::dataset(db)?,
        kind: "opening".into(),
        title: "Opening line".into(),
        color: run.segment.color,
        fen: chess::fen(&board),
        legal,
        lead_in: None,
        activity: Activity::OpeningLine {
            result: (),
            opening: View {
                run: run.id,
                revision: run.revision,
                phase: run.phase,
                role: run.role,
                index: run.cursor,
                prompts: run.segment.steps.len(),
                reviews_remaining,
                practice: run.practice,
                feedback: run.feedback,
                assessment: run.assessment,
            },
        },
    })
}

pub fn current(db: &Connection) -> Result<Option<Review>> {
    load(db)?.map(|run| project(db, run)).transpose()
}

pub fn has_current(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_line_current)",
        [],
        |r| r.get(0),
    )?)
}

pub fn unanswered_card(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(r.segment,'$.steps[' || r.cursor || '].card')
         FROM opening_line_current c JOIN opening_line_run r ON r.id=c.run
         WHERE r.phase='prompt'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

fn route_current(db: &Connection, segment: &Segment) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM openings WHERE repertoire_id=?1 AND color=?2
         AND line_key=?3 AND archived=0 AND alias_of IS NULL)",
        (&segment.repertoire, &segment.color, &segment.line),
        |r| r.get(0),
    )?)
}

fn insert_run(db: &Connection, key: &str, segment: Segment, practice: bool) -> Result<Run> {
    let id = db.query_row(
        "INSERT INTO opening_line_run(day,segment,practice) VALUES(?1,?2,?3) RETURNING id",
        (key, serde_json::to_string(&segment)?, practice),
        |r| r.get(0),
    )?;
    db.execute(
        "INSERT INTO opening_line_current VALUES(1,?1)
        ON CONFLICT(singleton) DO UPDATE SET run=excluded.run",
        [id],
    )?;
    Ok(Run {
        id,
        segment,
        day: key.to_owned(),
        practice,
        cursor: 0,
        revision: 0,
        phase: Phase::Prompt,
        role: None,
        feedback: None,
        assessment: None,
    })
}

/// Activate only when every original member remains unfenced and every setup
/// is exposure-safe in the current queue. The caller can issue the anchor as
/// the prepared direct-position singleton if its segment no longer qualifies.
pub fn start(db: &Connection, anchor: &str, generation: i64, now: i64) -> Result<bool> {
    let key = daily_store::day_at(now)?;
    let Some(segment) = opening_review_store::planned(db, &key, generation, anchor)? else {
        return Ok(false);
    };
    if segment.steps.len() < 2 || !route_current(db, &segment)? {
        return Ok(false);
    }
    let mut scheduled_prefix = std::collections::HashSet::new();
    for step in &segment.steps {
        if step.role == Role::Scheduled {
            let available: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM daily_due q CROSS JOIN prepared_queue p ON p.card_id=q.card_id
                 WHERE q.day=?1 AND q.generation=?2 AND q.card_id=?3 AND q.schedule_version=?4
                   AND p.schedule_version=q.schedule_version AND p.availability_version=?5
                   AND p.active=1 AND p.reserved=0
                   AND NOT EXISTS(SELECT 1 FROM opening_review_claim WHERE card=q.card_id)
                   AND NOT EXISTS(SELECT 1 FROM opening_review_singleton
                       WHERE day=q.day AND card=q.card_id AND schedule=q.schedule_version))",
                (&key, generation, &step.card, step.schedule, step.availability), |r| r.get(0),
            )?;
            if !available {
                return Ok(false);
            }
            scheduled_prefix.insert(step.card.as_str());
        } else if !scheduled_prefix.contains(step.card.as_str())
            && opening_review_store::original_owed(db, &key, &step.card, now)?
        {
            return Ok(false);
        }
    }
    let first = &segment.steps[0];
    if first.role != Role::Scheduled
        && memory(db, &first.card)?.is_none_or(|current| current.availability != first.availability)
    {
        return Ok(false);
    }
    let mut run = insert_run(db, &key, segment, false)?;
    for step in run
        .segment
        .steps
        .iter()
        .filter(|step| step.role == Role::Scheduled)
    {
        db.execute(
            "INSERT INTO opening_review_claim VALUES(?1,?2,?3,?4,?5)",
            (&step.card, run.id, &key, step.schedule, step.availability),
        )?;
    }
    anyhow::ensure!(
        issue_role(db, &mut run, now)?,
        "Prepared opening step changed inside activation"
    );
    db.execute("UPDATE study SET active=NULL,last_kind='opening'", [])?;
    persist(db, &run)?;
    Ok(true)
}

struct Target {
    availability: i64,
    schedule: i64,
    committed: bool,
    last: i64,
    due: i64,
}

fn memory(db: &Connection, card: &str) -> Result<Option<Target>> {
    Ok(db
        .query_row(
            "SELECT p.availability_version,p.schedule_version,p.reserved,l.last_at,l.due_at
         FROM prepared_queue p JOIN learning l ON l.card_id=p.card_id
         WHERE p.card_id=?1 AND p.active=1",
            [card],
            |r| {
                Ok(Target {
                    availability: r.get(0)?,
                    schedule: r.get(1)?,
                    committed: r.get(2)?,
                    last: r.get(3)?,
                    due: r.get(4)?,
                })
            },
        )
        .optional()?)
}

fn authored_step_current(db: &Connection, step: &Step) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1 AND active=1
         AND availability_version=?2)",
        (&step.card, step.availability),
        |r| r.get(0),
    )?)
}

fn issue_role(db: &Connection, run: &mut Run, now: i64) -> Result<bool> {
    let step = run.step();
    let key = daily_store::day_at(now)?;
    if run.practice {
        if !authored_step_current(db, step)?
            || opening_review_store::original_owed(db, &key, &step.card, now)?
        {
            return Ok(false);
        }
        run.role = Some(Role::Rehearsal);
        return Ok(true);
    }
    let Some(Target {
        availability,
        schedule,
        committed,
        last,
        due,
    }) = memory(db, &step.card)?
    else {
        return Ok(false);
    };
    if availability != step.availability {
        return Ok(false);
    }
    if step.role == Role::Scheduled {
        let held: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_review_claim WHERE card=?1 AND run=?2 AND schedule=?3)",
            (&step.card, run.id, step.schedule), |r| r.get(0),
        )?;
        if !held || schedule != step.schedule || committed {
            return Ok(false);
        }
        run.role = Some(Role::Scheduled);
        return Ok(true);
    }
    if opening_review_store::original_owed(db, &key, &step.card, now)? {
        return Ok(false);
    }
    let seen = daily_store::day_at(last)? == key
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_recall_seen WHERE day=?1 AND card=?2)",
            (&key, &step.card),
            |r| r.get::<_, bool>(0),
        )?;
    run.role = Some(
        if step.role == Role::Recall
            && !seen
            && !committed
            && due > now
            && schedule == step.schedule
        {
            Role::Recall
        } else {
            Role::Rehearsal
        },
    );
    Ok(true)
}

fn release(db: &Connection, run: &Run, now: i64) -> Result<()> {
    let key = daily_store::day_at(now)?;
    // Only the original matching versions become direct-position work.
    // A changed card or a new Again is owned by its own durable transition.
    for day in std::collections::BTreeSet::from([key.as_str(), run.day.as_str()]) {
        db.execute(
            "INSERT OR IGNORE INTO opening_review_singleton
             SELECT ?1,g.card,g.schedule FROM opening_review_claim g
             CROSS JOIN prepared_queue p ON p.card_id=g.card
             WHERE g.run=?2 AND p.active=1 AND p.schedule_version=g.schedule
                 AND p.availability_version=g.availability",
            (day, run.id),
        )?;
    }
    db.execute("DELETE FROM opening_review_claim WHERE run=?1", [run.id])?;
    Ok(())
}

fn advance(db: &Connection, run: &mut Run, now: i64) -> Result<()> {
    ensure!(
        matches!(run.phase, Phase::Accepted | Phase::Correction),
        Conflict::Attempt
    );
    // A resumed correction or displayed transition records exposure on the
    // day this command actually continues it. Current remains a passive read.
    let key = daily_store::day_at(now)?;
    opening_review_store::mark_seen(db, &key, &run.step().card)?;
    if run.phase == Phase::Correction {
        let step = run.step();
        let moves = std::iter::once(step.movement.clone())
            .chain(step.opponent.clone())
            .collect();
        run.feedback
            .as_mut()
            .expect("correction has feedback")
            .moves = moves;
        run.phase = if run.cursor + 1 == run.segment.steps.len() {
            Phase::Complete
        } else {
            Phase::Accepted
        };
        return Ok(());
    }
    if run.cursor + 1 == run.segment.steps.len() {
        run.phase = Phase::Complete;
        run.role = None;
        return Ok(());
    }
    run.cursor += 1;
    if route_current(db, &run.segment)? && issue_role(db, run, now)? {
        run.phase = Phase::Prompt;
        run.feedback = None;
        run.assessment = None;
    } else {
        run.cursor -= 1;
        run.phase = Phase::Changed;
        run.role = None;
        release(db, run, now)?;
    }
    Ok(())
}

fn answer(
    db: &Connection,
    run: &mut Run,
    action: AnswerAction,
    now: i64,
    budget: u64,
) -> Result<()> {
    ensure!(run.phase == Phase::Prompt, Conflict::Attempt);
    let step = run.step();
    let canonical = action
        .canonical(&step.fen)
        .map_err(|_| Conflict::IllegalMove)?;
    let correct = chess::answer_matches(&step.answers, canonical.played());
    let role = run.role.expect("a prompt has an issued role");
    let rating = match (role, correct) {
        (Role::Scheduled, true) => Some(Rating::Good),
        (Role::Scheduled | Role::Recall, false) => Some(Rating::Again),
        _ => None,
    };
    let key = daily_store::day_at(now)?;
    let movement = correct.then(|| canonical.played().unwrap());
    let alternate = movement.is_some_and(|played| played != step.movement);
    let mut feedback = Feedback {
        before: step.fen.clone(),
        moves: movement.into_iter().map(str::to_owned).collect(),
        correct,
        shown: (!correct).then(|| step.movement.clone()),
        rating,
        repeat: None,
        review_move: None,
    };
    if correct && !alternate {
        feedback.moves.extend(step.opponent.clone());
    }
    let mut assessment = None;
    if let Some(rating) = rating {
        if role == Role::Scheduled {
            daily_store::settle_grouped_review(db, run.id, &step.card, step.schedule, now)?;
        }
        db.execute(
            "INSERT INTO attempts(card_id,issued_answers) VALUES(?1,?2)",
            (&step.card, serde_json::to_string(&step.answers)?),
        )?;
        let attempt = db.last_insert_rowid();
        let repeat = review::record_grouped_rating(db, &step.card, attempt, rating, now, budget)?;
        let receipt = AnswerReceipt::Versioned {
            v1: AnswerResultV1 {
                action: canonical.clone(),
                rating,
                repeat,
                answers: step.answers.clone(),
            },
        };
        db.execute(
            "UPDATE attempts SET result=?2 WHERE id=?1",
            (attempt, serde_json::to_string(&receipt)?),
        )?;
        db.execute(
            "INSERT INTO opening_line_assessment VALUES(?1,?2,?3,?4)",
            (attempt, run.id, run.revision, &step.fen),
        )?;
        db.execute("INSERT INTO study_opening_setup VALUES(?1,NULL)", [attempt])?;
        assessment = Some(attempt);
        feedback.repeat = Some(repeat);
        if let [movement] = step.answers.as_slice() {
            feedback.review_move = Some(movement.clone());
        }
    }
    opening_review_store::mark_seen(db, &key, &step.card)?;
    run.assessment = assessment;
    if alternate {
        release(db, run, now)?;
        run.segment.steps.truncate(run.cursor + 1);
        let step = &mut run.segment.steps[run.cursor];
        step.movement = canonical.played().unwrap().to_owned();
        step.opponent = None;
        db.execute(
            "UPDATE opening_line_run SET segment=?2 WHERE id=?1",
            (run.id, serde_json::to_string(&run.segment)?),
        )?;
        run.phase = Phase::Complete;
    } else if !correct {
        run.phase = Phase::Correction;
    } else if run.cursor + 1 == run.segment.steps.len() {
        run.phase = Phase::Complete;
    } else {
        run.phase = Phase::Accepted;
    }
    run.role = None;
    run.feedback = Some(feedback);
    Ok(())
}

fn repeat(db: &Connection, run: &Run, now: i64) -> Result<Option<Run>> {
    ensure!(run.phase == Phase::Complete, Conflict::Attempt);
    let key = daily_store::day_at(now)?;
    if !route_current(db, &run.segment)? {
        return Ok(None);
    }
    for step in &run.segment.steps {
        if !authored_step_current(db, step)?
            || opening_review_store::original_owed(db, &key, &step.card, now)?
        {
            return Ok(None);
        }
    }
    let mut next = insert_run(db, &key, run.segment.clone(), true)?;
    next.role = Some(Role::Rehearsal);
    persist(db, &next)?;
    Ok(Some(next))
}

pub fn accept(db: &mut Connection, input: Command, now: i64) -> Result<Value> {
    let mut checks = 2_000;
    db.progress_handler(
        1_000,
        Some(move || {
            checks -= 1;
            checks == 0
        }),
    );
    let result = command(db, input, now);
    db.progress_handler(0, None::<fn() -> bool>);
    result
}

fn command(db: &mut Connection, input: Command, now: i64) -> Result<Value> {
    ensure!(input.run > 0 && input.revision >= 0, Conflict::Attempt);
    let tx = db.transaction_with_behavior(Immediate)?;
    let writes = tx.total_changes();
    study::check_dataset(Some(&input.dataset), &db::dataset(&tx)?)?;
    let action = serde_json::to_string(&input.action)?;
    if let Some((original, reply)) = tx
        .query_row(
            "SELECT action,reply FROM opening_line_receipt WHERE run=?1 AND revision=?2",
            (input.run, input.revision),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        ensure!(original == action, Conflict::Submission);
        return Ok(serde_json::from_str(&reply)?);
    }
    let mut run = load(&tx)?
        .filter(|run| run.id == input.run && run.revision == input.revision)
        .ok_or(Conflict::Attempt)?;
    run.revision += 1;
    let mut next = None;
    match input.action {
        Action::Play { movement } => answer(
            &tx,
            &mut run,
            AnswerAction::Play(movement),
            now,
            writes + WRITE_LIMIT - 12,
        )?,
        Action::Reveal => answer(
            &tx,
            &mut run,
            AnswerAction::Reveal,
            now,
            writes + WRITE_LIMIT - 12,
        )?,
        Action::Advance => advance(&tx, &mut run, now)?,
        Action::Leave => {
            if run.feedback.is_some() {
                opening_review_store::mark_seen(&tx, &daily_store::day_at(now)?, &run.step().card)?;
            }
            release(&tx, &run, now)?;
            run.phase = Phase::Closed;
            run.role = None;
            tx.execute("DELETE FROM opening_line_current WHERE run=?1", [run.id])?;
        }
        Action::Repeat => {
            next = repeat(&tx, &run, now)?;
            if run.feedback.is_some() {
                opening_review_store::mark_seen(&tx, &daily_store::day_at(now)?, &run.step().card)?;
            }
            if next.is_none() {
                run.phase = Phase::Changed;
                run.role = None;
            }
        }
    }
    persist(&tx, &run)?;
    if run.phase == Phase::Closed || next.is_some() {
        // Immutable receipts retain their existing replies. Once a run stops
        // offering practice, its copied route has no remaining consumer.
        tx.execute(
            "UPDATE opening_line_run SET segment='null',feedback=NULL WHERE id=?1",
            [run.id],
        )?;
    }
    let view = if run.phase == Phase::Closed {
        Value::Null
    } else {
        serde_json::to_value(project(&tx, next.unwrap_or(run))?)?
    };
    let reply = serde_json::json!({
        "dataset": input.dataset, "run": input.run, "revision": input.revision,
        "action": serde_json::from_str::<Value>(&action)?, "view": view,
    });
    tx.execute(
        "INSERT INTO opening_line_receipt VALUES(?1,?2,?3,?4)",
        (
            input.run,
            input.revision,
            action,
            serde_json::to_string(&reply)?,
        ),
    )?;
    ensure!(
        tx.total_changes() - writes <= WRITE_LIMIT,
        "Opening Study write limit"
    );
    tx.commit()?;
    Ok(reply)
}

#[cfg(test)]
mod tests;
