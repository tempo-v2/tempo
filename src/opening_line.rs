//! The Study transaction for a bounded authored opening exercise.
use crate::{
    chess, daily_store, db,
    learning::Rating,
    opening_review_plan::{Arrival, Role, Segment, Step},
    opening_review_store, review,
    rooted_opening::{self, Rooted},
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
    Replay,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_to_route: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    guide: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arrival: Option<Arrival>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    rooted: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    full_route: bool,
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
    rooted: Option<Rooted>,
}

impl Run {
    fn step(&self) -> &Step {
        match &self.rooted {
            Some(root) => root.final_step.as_ref().unwrap_or(&root.fact.step),
            None => &self.segment.steps[self.cursor],
        }
    }

    fn prompts(&self) -> usize {
        self.rooted
            .as_ref()
            .map_or(self.segment.steps.len(), |root| root.prompts)
    }

    fn move_to(&mut self, db: &Connection, cursor: usize) -> Result<()> {
        if self.rooted.is_some() {
            self.rooted = Some(rooted_opening::move_to(db, self.id, cursor)?);
        }
        self.cursor = cursor;
        Ok(())
    }

    fn mark_seen(&self, db: &Connection, day: &str, feedback: &Feedback) -> Result<()> {
        let movement = if feedback.return_to_route {
            &self.step().movement
        } else {
            feedback
                .shown
                .as_ref()
                .or_else(|| feedback.moves.first())
                .expect("Accepted feedback contains the presented move")
        };
        self.mark_move_seen(db, day, movement)
    }

    fn mark_move_seen(&self, db: &Connection, day: &str, movement: &str) -> Result<()> {
        let step = self.step();
        let identity = self
            .rooted
            .as_ref()
            .map_or(step.card.as_str(), |root| &root.fact.identity);
        opening_review_store::mark_presented(db, day, identity, step.availability, movement)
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
            let rooted = rooted_opening::load(db, id)?;
            let cursor = rooted.as_ref().map_or(cursor, |root| root.cursor);
            let role = match &rooted {
                Some(root) => root.role,
                None => role.map(decode_value).transpose()?,
            };
            Ok(Run {
                id,
                segment: serde_json::from_str(&segment)?,
                day,
                practice,
                cursor,
                revision,
                phase: decode_value(phase)?,
                role,
                feedback: feedback
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
                assessment,
                rooted,
            })
        },
    )
    .transpose()
}

fn persist(db: &Connection, run: &Run) -> Result<()> {
    if let Some(root) = &run.rooted {
        rooted_opening::persist(db, run.id, root, run.role)?;
    }
    db.execute(
        "UPDATE opening_line_run SET cursor=?2,revision=?3,phase=?4,role=?5,feedback=?6,assessment=?7
         WHERE id=?1",
        (run.id, if run.rooted.is_some() { 0 } else { run.cursor }, run.revision, store_value(&run.phase)?,
         run.role.filter(|_| run.rooted.is_none()).as_ref().map(store_value).transpose()?,
         run.feedback.as_ref().map(serde_json::to_string).transpose()?, run.assessment),
    )?;
    Ok(())
}

fn project(db: &Connection, run: Run) -> Result<Review> {
    let step = run.step();
    let mut board = chess::position(&step.fen)?;
    if let Some(feedback) = &run.feedback {
        board = chess::position(&feedback.before)?;
        if !feedback.return_to_route {
            for movement in &feedback.moves {
                let parsed = chess::parse_move(&board, movement)?;
                board.play_unchecked(parsed);
            }
        }
    }
    let rooted = run.rooted.is_some();
    let prompts = run.prompts();
    let guide = (run.phase == Phase::Prompt && run.role == Some(Role::Teach)
        || rooted && run.phase == Phase::Correction)
        .then(|| step.movement.clone());
    let arrival = run
        .rooted
        .as_ref()
        .and_then(|root| (run.revision == 0).then(|| root.arrival.clone()).flatten());
    let legal = if run.phase == Phase::Prompt && run.role != Some(Role::Replay)
        || rooted && run.phase == Phase::Correction
    {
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
                prompts,
                reviews_remaining,
                practice: run.practice,
                feedback: run.feedback,
                assessment: run.assessment,
                guide,
                arrival,
                rooted,
                full_route: run.rooted.as_ref().is_some_and(|root| root.full_route),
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
            "SELECT CASE WHEN rr.run IS NULL THEN json_extract(r.segment,'$.steps[' || r.cursor || '].card')
                WHEN s.matches=1 THEN s.card END
             FROM opening_line_current c JOIN opening_line_run r ON r.id=c.run
             LEFT JOIN opening_root_run rr ON rr.run=r.id
             LEFT JOIN opening_root_step s ON (s.day,s.generation,s.route,s.ordinal)
                =(rr.day,rr.generation,rr.route,rr.cursor)
             WHERE r.phase='prompt' AND (rr.role IS NULL OR rr.role<>'replay')",
            [],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?.flatten())
}

fn route_current(db: &Connection, run: &Run) -> Result<bool> {
    if run.rooted.is_some() && rooted_opening::authoring_current(db, run.id)? {
        return Ok(true);
    }
    let segment = &run.segment;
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
        rooted: None,
    })
}

/// Activate a rooted route for the ordinary Queue-selected opening anchor.
pub fn start(db: &Connection, choice: &daily_store::FreshChoice, now: i64) -> Result<bool> {
    let scope = daily_store::rooted_scope(db, choice)?;
    let introduction = choice.group == crate::daily_plan::Group::Introduction;
    let Some(prepared) = rooted_opening::select(db, &scope, &choice.card, introduction, now)?
    else {
        return Ok(false);
    };
    let mut run = insert_run(db, &scope.day, prepared.segment.clone(), false)?;
    let root = rooted_opening::insert(db, run.id, &scope, &prepared)?;
    run.cursor = root.cursor;
    run.rooted = Some(root);
    rooted_opening::reserve(db, run.id, &scope.day, run.cursor)?;
    ensure!(issue_role(db, &mut run, now)?, daily_store::Preparing);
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
            "SELECT p.availability_version,p.schedule_version,p.reserved OR EXISTS(
               SELECT 1 FROM repeat_obligation o WHERE o.card_id=p.card_id),l.last_at,l.due_at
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
    if run.rooted.is_some() {
        return issue_rooted(db, run, now);
    }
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
        || opening_review_store::predecessor_exposure(db, &key, &step.card)?
        || opening_review_store::presented(
            db,
            &key,
            &step.card,
            step.availability,
            &step.movement,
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

fn issue_rooted(db: &Connection, run: &mut Run, now: i64) -> Result<bool> {
    let root = run.rooted.as_ref().expect("Rooted exercise");
    let step = run.step();
    let key = daily_store::day_at(now)?;
    if !step.card.is_empty() && !authored_step_current(db, step)? {
        return Ok(false);
    }
    let role = if run.practice {
        if !rooted_opening::show_is_safe(db, &key, &root.fact, now)? {
            return Ok(false);
        }
        Role::Rehearsal
    } else {
        if key != run.day {
            return Ok(false);
        }
        match rooted_opening::target(db, run.id, root.cursor)? {
            Some(Role::Scheduled) => {
                rooted_opening::reserve(db, run.id, &key, root.cursor)?;
                let held = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM opening_review_claim g JOIN prepared_queue p ON p.card_id=g.card
                      WHERE g.card=?1 AND g.run=?2 AND g.schedule=p.schedule_version AND p.reserved=0)",
                    (&step.card, run.id), |r| r.get::<_, bool>(0))?;
                if !held {
                    return Ok(false);
                }
                Role::Scheduled
            }
            Some(Role::Teach) => {
                if !daily_store::issue_rooted_teach(db, &step.card, step.availability, now)? {
                    return Ok(false);
                }
                let attempt = insert_attempt(db, step)?;
                db.execute("INSERT INTO study_opening_setup(attempt,route,availability,issued_day) VALUES(?1,NULL,?2,?3)",
                    (attempt, step.availability, &run.day))?;
                db.execute(
                    "UPDATE opening_root_run SET teach_attempt=?2 WHERE run=?1",
                    (run.id, attempt),
                )?;
                opening_review_store::mark_presented(
                    db,
                    &key,
                    &root.fact.identity,
                    step.availability,
                    &step.movement,
                )?;
                Role::Teach
            }
            None => {
                if !rooted_opening::show_is_safe(db, &key, &root.fact, now)? {
                    return Ok(false);
                }
                let learned = memory(db, &step.card)?;
                if !root.full_route && learned.is_none() {
                    // Contextual recall may use only an introduced reply.
                    // Selection checks this before issuing the route; a later
                    // change closes its continuation without teaching a card.
                    return Ok(false);
                }
                if rooted_opening::seen(db, &root.fact, &key)? {
                    if root.full_route {
                        Role::Rehearsal
                    } else {
                        Role::Replay
                    }
                } else if let Some(learned) = learned
                    && !opening_review_store::predecessor_exposure(db, &key, &step.card)?
                    && !learned.committed
                    && learned.due > now
                {
                    Role::Recall
                } else if root.full_route {
                    Role::Rehearsal
                } else {
                    return Ok(false);
                }
            }
            Some(_) => unreachable!("Prepared work is a scheduled review or introduction"),
        }
    };
    run.role = Some(role);
    Ok(true)
}

fn insert_attempt(db: &Connection, step: &Step) -> Result<i64> {
    db.execute(
        "INSERT INTO attempts(card_id,issued_answers) VALUES(?1,?2)",
        (&step.card, serde_json::to_string(&step.answers)?),
    )?;
    Ok(db.last_insert_rowid())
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
    run.mark_seen(
        db,
        &key,
        run.feedback.as_ref().expect("Accepted step feedback"),
    )?;
    if run.phase == Phase::Correction {
        let step = run.step();
        let moves = std::iter::once(step.movement.clone())
            .chain(step.opponent.clone())
            .collect::<Vec<_>>();
        let feedback = run.feedback.as_mut().expect("correction has feedback");
        if feedback.return_to_route {
            feedback.return_to_route = false;
            feedback.rating = None;
            feedback.repeat = None;
            feedback.review_move = None;
            run.assessment = None;
        }
        feedback.moves = moves;
        run.phase = if run.cursor + 1 == run.prompts() {
            Phase::Complete
        } else {
            Phase::Accepted
        };
        return Ok(());
    }
    if run.cursor + 1 == run.prompts() {
        run.phase = Phase::Complete;
        run.role = None;
        return Ok(());
    }
    if !run.practice
        && run.rooted.as_ref().is_some_and(|root| root.full_route)
        && !rooted_opening::has_future_work(db, run.id, run.cursor)?
    {
        // Retained full-route commands keep their issued shape and receipts.
        // Once their selected work is accepted, use the existing continuation
        // fence instead of issuing another prompt from the unwanted tail.
        run.phase = Phase::Changed;
        run.role = None;
        release(db, run, now)?;
        return Ok(());
    }
    let previous = run.cursor;
    run.move_to(db, previous + 1)?;
    if route_current(db, run)? && issue_role(db, run, now)? {
        run.phase = Phase::Prompt;
        run.feedback = None;
        run.assessment = None;
    } else {
        run.move_to(db, previous)?;
        run.phase = Phase::Changed;
        run.role = None;
        release(db, run, now)?;
    }
    Ok(())
}

fn replay_step(db: &Connection, run: &mut Run, now: i64) -> Result<()> {
    ensure!(
        run.phase == Phase::Prompt && run.role == Some(Role::Replay),
        Conflict::Attempt
    );
    let root = run.rooted.as_ref().ok_or(Conflict::Attempt)?;
    let key = daily_store::day_at(now)?;
    if key != run.day
        || !route_current(db, run)?
        || !rooted_opening::show_is_safe(db, &key, &root.fact, now)?
        || !run.step().card.is_empty() && !authored_step_current(db, run.step())?
    {
        run.phase = Phase::Changed;
        run.role = None;
        release(db, run, now)?;
        return Ok(());
    }
    let step = run.step();
    run.feedback = Some(Feedback {
        before: step.fen.clone(),
        moves: [Some(step.movement.clone()), step.opponent.clone()]
            .into_iter()
            .flatten()
            .collect(),
        correct: true,
        shown: None,
        rating: None,
        repeat: None,
        review_move: None,
        return_to_route: false,
    });
    run.phase = if run.cursor + 1 == run.prompts() {
        Phase::Complete
    } else {
        Phase::Accepted
    };
    run.role = None;
    Ok(())
}

fn answer(
    db: &Connection,
    run: &mut Run,
    action: AnswerAction,
    now: i64,
    budget: u64,
) -> Result<()> {
    if run.rooted.is_some() && run.phase == Phase::Correction {
        let step = run.step();
        let canonical = action
            .canonical(&step.fen)
            .map_err(|_| Conflict::IllegalMove)?;
        ensure!(
            canonical.played() == Some(step.movement.as_str()),
            Conflict::IllegalMove
        );
        return advance(db, run, now);
    }
    ensure!(
        run.phase == Phase::Prompt && run.role != Some(Role::Replay),
        Conflict::Attempt
    );
    if let Some(root) = &run.rooted
        && matches!(run.role, Some(Role::Recall | Role::Rehearsal))
    {
        let key = daily_store::day_at(now)?;
        if key != run.day && !rooted_opening::show_is_safe(db, &key, &root.fact, now)? {
            run.phase = Phase::Changed;
            run.role = None;
            release(db, run, now)?;
            return Ok(());
        }
    }
    let step = run.step();
    let canonical = action
        .canonical(&step.fen)
        .map_err(|_| Conflict::IllegalMove)?;
    let correct = chess::answer_matches(&step.answers, canonical.played());
    let role = run.role.expect("a prompt has an issued role");
    let rating = match (role, correct) {
        (Role::Scheduled | Role::Teach, true) => Some(Rating::Good),
        (Role::Scheduled | Role::Recall | Role::Teach, false) => Some(Rating::Again),
        _ => None,
    };
    let key = daily_store::day_at(now)?;
    if role == Role::Teach {
        opening_review_store::mark_presented(
            db,
            &key,
            &step.card,
            step.availability,
            &step.movement,
        )?;
    }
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
        return_to_route: alternate
            && !run.practice
            && run.rooted.as_ref().is_some_and(|root| root.full_route),
    };
    if correct && !alternate {
        feedback.moves.extend(step.opponent.clone());
    }
    let mut assessment = None;
    if let Some(rating) = rating {
        if role == Role::Scheduled {
            daily_store::settle_grouped_review(db, run.id, &step.card, step.schedule, now)?;
        }
        let attempt = if role == Role::Teach {
            let attempt = db.query_row(
                "SELECT teach_attempt FROM opening_root_run WHERE run=?1",
                [run.id],
                |r| r.get(0),
            )?;
            db.execute(
                "UPDATE opening_root_run SET teach_attempt=NULL WHERE run=?1",
                [run.id],
            )?;
            attempt
        } else {
            insert_attempt(db, step)?
        };
        if role != Role::Teach {
            db.execute(
                "INSERT INTO study_opening_setup(attempt,route,availability,issued_day) VALUES(?1,NULL,?2,?3)",
                (attempt, step.availability, &run.day),
            )?;
        }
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
        assessment = Some(attempt);
        feedback.repeat = Some(repeat);
        if let [movement] = step.answers.as_slice() {
            feedback.review_move = Some(movement.clone());
        }
    }
    run.mark_seen(db, &key, &feedback)?;
    if feedback.return_to_route {
        run.mark_move_seen(db, &key, &feedback.moves[0])?;
    }
    run.assessment = assessment;
    if feedback.return_to_route {
        run.phase = Phase::Correction;
    } else if alternate {
        release(db, run, now)?;
        if let Some(root) = &mut run.rooted {
            rooted_opening::finish_with_alternate(db, run.id, root, canonical.played().unwrap())?;
        } else {
            run.segment.steps.truncate(run.cursor + 1);
            let step = &mut run.segment.steps[run.cursor];
            step.movement = canonical.played().unwrap().to_owned();
            step.opponent = None;
            db.execute(
                "UPDATE opening_line_run SET segment=?2 WHERE id=?1",
                (run.id, serde_json::to_string(&run.segment)?),
            )?;
        }
        run.phase = Phase::Complete;
    } else if !correct {
        run.phase = Phase::Correction;
    } else if run.cursor + 1 == run.prompts() {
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
    if !route_current(db, run)? {
        return Ok(None);
    }
    if let Some(root) = &run.rooted {
        if !rooted_opening::practice_safe(db, run.id, &key, now)? {
            return Ok(None);
        }
        let mut next = insert_run(db, &key, run.segment.clone(), true)?;
        next.rooted = Some(rooted_opening::practice(db, run.id, next.id)?);
        ensure!(
            next.prompts() == root.prompts && issue_role(db, &mut next, now)?,
            Conflict::Attempt
        );
        persist(db, &next)?;
        return Ok(Some(next));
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
    let was_complete = run.phase == Phase::Complete;
    run.revision += 1;
    let mut next = None;
    match input.action {
        Action::Play { movement } => answer(
            &tx,
            &mut run,
            AnswerAction::Play(movement),
            now,
            writes + WRITE_LIMIT - 24,
        )?,
        Action::Reveal => answer(
            &tx,
            &mut run,
            AnswerAction::Reveal,
            now,
            writes + WRITE_LIMIT - 24,
        )?,
        Action::Advance => {
            ensure!(
                run.rooted.is_none() || run.phase != Phase::Correction,
                Conflict::Attempt
            );
            advance(&tx, &mut run, now)?;
        }
        Action::Replay => replay_step(&tx, &mut run, now)?,
        Action::Leave => {
            if let Some(feedback) = &run.feedback {
                run.mark_seen(&tx, &daily_store::day_at(now)?, feedback)?;
            }
            release(&tx, &run, now)?;
            if run.role == Some(Role::Teach) {
                tx.execute(
                    "UPDATE study SET active=(SELECT teach_attempt FROM opening_root_run WHERE run=?1)",
                    [run.id],
                )?;
            }
            run.phase = Phase::Closed;
            run.role = None;
            tx.execute("DELETE FROM opening_line_current WHERE run=?1", [run.id])?;
        }
        Action::Repeat => {
            next = repeat(&tx, &run, now)?;
            if let Some(feedback) = &run.feedback {
                run.mark_seen(&tx, &daily_store::day_at(now)?, feedback)?;
            }
            if next.is_none() {
                run.phase = Phase::Changed;
                run.role = None;
            }
        }
    }
    if !was_complete
        && run.phase == Phase::Complete
        && !run.practice
        && run.rooted.as_ref().is_some_and(|root| root.full_route)
        && route_current(&tx, &run)?
    {
        rooted_opening::record_completion(&tx, run.id, &daily_store::day_at(now)?)?;
    }
    persist(&tx, &run)?;
    if run.phase == Phase::Closed || next.is_some() {
        // Immutable receipts retain their existing replies. Once a run stops
        // offering practice, its copied route has no remaining consumer.
        tx.execute("DELETE FROM opening_root_run WHERE run=?1", [run.id])?;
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
