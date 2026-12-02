//! Persistence adapter for one contextual opening exercise.
//!
//! Input is a selected card and an opaque completion ticket. Hydration reads
//! only addressed authored card content and Learning facts. Progression is in
//! `opening_session`, which cannot read storage. The application transaction
//! accepts assessment intents and settles the returned ticket effect.
use crate::{
    chess, db,
    learning::{self, Rating},
    opening_session::{self as session, Action, Phase, Role},
    study::{self, Activity, AnswerAction, Conflict, Review},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_CONTEXT_BYTES: usize = 32768;
const MAX_EXERCISE_BYTES: usize = 1048576;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub dataset: String,
    pub run: i64,
    pub revision: i64,
    // An old accepted command is an opaque receipt key. Parsing supported
    // executable actions happens only after both immutable receipt lookups.
    pub action: Value,
}

#[derive(Debug)]
pub struct ContextUnavailable;

impl std::fmt::Display for ContextUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening context is unavailable. Repair this opening before studying it.")
    }
}
impl std::error::Error for ContextUnavailable {}

#[derive(Serialize)]
pub struct Feedback {
    pub before: String,
    pub moves: Vec<String>,
    pub correct: bool,
    pub shown: Option<String>,
    pub rating: Option<Rating>,
}

#[derive(Serialize)]
pub struct View {
    #[serde(skip)]
    pub(crate) repertoire: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repertoire_label: Option<String>,
    pub run: i64,
    pub revision: i64,
    pub phase: Phase,
    pub role: Option<Role>,
    pub index: usize,
    pub prompts: usize,
    pub feedback: Option<Feedback>,
    pub assessment: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_card: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival: Option<chess::Route>,
}

pub struct Assessment {
    pub attempt: i64,
    pub card: String,
    pub version: String,
    pub day: String,
    pub answers: Vec<String>,
    pub action: AnswerAction,
    pub rating: Rating,
}

pub struct Applied {
    pub reply: Value,
    pub finished: Option<(i64, bool)>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Content {
    card: String,
    version: String,
    // Migration preserves the initial incarnation of every published reply.
    #[serde(default)]
    epoch: i64,
    position: String,
    answers: Vec<String>,
    introduced: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Exercise {
    title: String,
    color: String,
    repertoire: String,
    context_version: String,
    steps: Vec<session::Step>,
    content: Vec<Option<Content>>,
}

struct Run {
    id: i64,
    work: i64,
    target: String,
    attempt: i64,
    day: String,
    exercise: Exercise,
    state: session::State,
    assessment: Option<i64>,
    settled: bool,
}

fn rating(correct: bool) -> Rating {
    if correct { Rating::Good } else { Rating::Again }
}

fn read_content(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
) -> Result<Option<Content>> {
    let row = db
        .query_row(
            "SELECT c.id,c.answer_version,c.position_id,c.answers,
             (SELECT epoch FROM current_opening_catalog_reply WHERE card=c.id),
             EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.id)
         FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)",
            (repertoire, color, position),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, String>(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    row.map(|(card, version, position, answers, epoch, introduced)| {
        Ok(Content {
            card,
            version,
            epoch,
            position,
            answers: serde_json::from_str(&answers)?,
            introduced,
        })
    })
    .transpose()
}

/// Interpret only the already parsed, saved prefix for this addressed card.
/// There is no repertoire scan and no source-specific routing policy here.
fn hydrate(db: &Connection, card: &str) -> Result<(Exercise, Option<chess::Route>)> {
    let row = db
        .query_row(
            "SELECT title,color,fen,position_id,repertoire_id,answer_version,answers,context,
             (SELECT epoch FROM current_opening_catalog_reply WHERE card=c.id),
             EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.id)
         FROM active_cards c WHERE id=?1 AND kind='opening'",
            [card],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, bool>(9)?,
                ))
            },
        )
        .optional()?
        .ok_or(ContextUnavailable)?;
    let (title, color, fen, position, repertoire, version, answers, context, epoch, introduced) =
        row;
    let context = context.ok_or(ContextUnavailable)?;
    ensure!(context.len() <= MAX_CONTEXT_BYTES, ContextUnavailable);
    let route: chess::Route = serde_json::from_str(&context).context(ContextUnavailable)?;
    ensure!(route.moves.len() < chess::MAX_PLIES, ContextUnavailable);
    ensure!(
        matches!(color.as_str(), "white" | "black"),
        ContextUnavailable
    );
    let answers: Vec<String> = serde_json::from_str(&answers).context(ContextUnavailable)?;
    ensure!(
        !answers.is_empty() && !version.is_empty(),
        ContextUnavailable
    );
    let mut board = chess::position(&route.fen).context(ContextUnavailable)?;
    let mut steps: Vec<session::Step> = Vec::new();
    let mut content = Vec::new();
    let mut arrival = None;
    for input in &route.moves {
        let movement = chess::parse_move(&board, input).context(ContextUnavailable)?;
        let movement_text = chess::uci(movement);
        ensure!(&movement_text == input, ContextUnavailable);
        if chess::color_name(board.turn()) == color {
            let fact = read_content(db, &repertoire, &color, &chess::position_id(&board))?;
            steps.push(session::Step {
                fen: chess::fen(&board),
                movement: movement_text,
                opponent: None,
                answers: fact.as_ref().map_or_else(Vec::new, |f| f.answers.clone()),
                introduced: fact.as_ref().is_some_and(|f| f.introduced),
                target: false,
            });
            content.push(fact);
        } else if let Some(previous) = steps.last_mut() {
            ensure!(previous.opponent.is_none(), ContextUnavailable);
            previous.opponent = Some(movement_text);
        } else {
            ensure!(arrival.is_none(), ContextUnavailable);
            arrival = Some(chess::Route {
                fen: chess::fen(&board),
                moves: vec![movement_text],
            });
        }
        board.play_unchecked(movement);
    }
    ensure!(
        chess::position_id(&board) == position
            && chess::position_id(&chess::position(&fen).context(ContextUnavailable)?) == position
            && chess::color_name(board.turn()) == color,
        ContextUnavailable
    );
    for answer in &answers {
        let movement = chess::parse_move(&board, answer).context(ContextUnavailable)?;
        ensure!(chess::uci(movement) == *answer, ContextUnavailable);
    }
    steps.push(session::Step {
        fen: chess::fen(&board),
        movement: answers[0].clone(),
        opponent: None,
        answers: answers.clone(),
        introduced,
        target: true,
    });
    content.push(Some(Content {
        card: card.to_owned(),
        version,
        epoch,
        position,
        answers,
        introduced,
    }));
    ensure!(steps.len() <= chess::MAX_PLIES / 2 + 1, ContextUnavailable);
    Ok((
        Exercise {
            title,
            color,
            repertoire,
            context_version: chess::id(&[&context]),
            steps,
            content,
        },
        arrival,
    ))
}

fn covered(db: &Connection, exercise: &Exercise, index: usize, day: &str) -> Result<bool> {
    let Some(content) = &exercise.content[index] else {
        return Ok(false);
    };
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_session_coverage
         WHERE day=?1 AND repertoire=?2 AND position=?3 AND version=?4 AND movement=?5)",
        (
            day,
            &exercise.repertoire,
            &content.position,
            &content.version,
            &exercise.steps[index].movement,
        ),
        |r| r.get(0),
    )?)
}

fn insert_attempt(db: &Connection, content: &Content) -> Result<i64> {
    db.execute(
        "INSERT INTO attempts(card_id,issued_answers) VALUES(?1,?2)",
        (&content.card, serde_json::to_string(&content.answers)?),
    )?;
    Ok(db.last_insert_rowid())
}

pub fn start(db: &Connection, card: &str, work: i64, now: i64) -> Result<Review> {
    ensure!(
        !db.is_autocommit(),
        "Opening start requires the application transaction"
    );
    ensure!(work > 0 && !has_current(db)?, Conflict::Attempt);
    // Hydration is fallible before any writes. A caller rollback also abandons
    // its selection ticket; missing context never becomes a direct-card test.
    let (exercise, arrival) = hydrate(db, card)?;
    let encoded = serde_json::to_string(&exercise)?;
    ensure!(encoded.len() <= MAX_EXERCISE_BYTES, ContextUnavailable);
    let day = learning::day_at(now)?;
    let state = session::State::new(&exercise.steps[0], covered(db, &exercise, 0, &day)?);
    let attempt = insert_attempt(
        db,
        exercise
            .content
            .last()
            .and_then(Option::as_ref)
            .expect("target content"),
    )?;
    db.execute(
        "INSERT INTO opening_session_run(work,target,attempt,day,exercise,state) VALUES(?1,?2,?3,?4,?5,?6)",
        (work,card,attempt,&day,encoded,serde_json::to_string(&state)?),
    )?;
    let id = db.last_insert_rowid();
    db.execute("INSERT INTO opening_session_current VALUES(1,?1)", [id])?;
    project(
        db,
        Run {
            id,
            work,
            target: card.to_owned(),
            attempt,
            day,
            exercise,
            state,
            assessment: None,
            settled: false,
        },
        arrival,
    )
}

fn load(db: &Connection) -> Result<Option<Run>> {
    let row = db.query_row(
        "SELECT r.id,r.work,r.target,r.attempt,r.day,r.exercise,r.state,r.assessment,r.settled
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run WHERE c.singleton=1",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,
            r.get::<_,String>(5)?,r.get::<_,String>(6)?,r.get(7)?,r.get(8)?)),
    ).optional()?;
    row.map(
        |(id, work, target, attempt, day, exercise, state, assessment, settled)| {
            Ok(Run {
                id,
                work,
                target,
                attempt,
                day,
                exercise: serde_json::from_str(&exercise)?,
                state: serde_json::from_str(&state)?,
                assessment,
                settled,
            })
        },
    )
    .transpose()
}

fn project(db: &Connection, run: Run, arrival: Option<chess::Route>) -> Result<Review> {
    let state = &run.state;
    let step = &run.exercise.steps[state.index];
    let mut board = chess::position(&step.fen)?;
    if let Some(feedback) = &state.feedback {
        for movement in &feedback.moves {
            let parsed = chess::parse_move(&board, movement)?;
            board.play_unchecked(parsed);
        }
    }
    let interactive = state.phase == Phase::Correction
        || state.phase == Phase::Prompt && !matches!(state.role, Some(Role::Replay | Role::Show));
    let guide = (state.phase == Phase::Correction
        || state.phase == Phase::Prompt && matches!(state.role, Some(Role::Teach | Role::Show)))
    .then(|| step.movement.clone());
    // Expose the authored reply reference only when its answer is already shown.
    let edit_card = (state.phase == Phase::Correction
        || state.phase == Phase::Prompt && state.role == Some(Role::Teach))
    .then(|| {
        run.exercise.content[state.index]
            .as_ref()
            .map(|content| content.card.clone())
    })
    .flatten();
    let feedback = state.feedback.as_ref().map(|f| Feedback {
        before: f.before.clone(),
        moves: f.moves.clone(),
        correct: f.correct,
        shown: f.shown.clone(),
        rating: f.assessment.map(rating),
    });
    Ok(Review {
        attempt: run.id,
        dataset: db::dataset(db)?,
        kind: "opening".into(),
        title: run.exercise.title,
        color: run.exercise.color,
        fen: chess::fen(&board),
        legal: if interactive {
            chess::legal(&board)
        } else {
            Vec::new()
        },
        activity: Activity::OpeningLine {
            result: (),
            opening: View {
                repertoire: run.exercise.repertoire,
                repertoire_label: None,
                run: run.id,
                revision: state.revision,
                phase: state.phase,
                role: state.role,
                index: state.index,
                prompts: run.exercise.steps.len(),
                feedback,
                assessment: run.assessment,
                guide,
                edit_card,
                arrival,
            },
        },
    })
}

#[derive(Deserialize)]
pub struct RunQuery {
    pub dataset: String,
    pub run: i64,
}

pub(crate) fn label_address(db: &Connection, query: RunQuery) -> Result<Option<(String, String)>> {
    if query.run <= 0 || query.dataset.len() > 128 || db::dataset(db)? != query.dataset {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT json_extract(r.exercise, '$.repertoire'), json_extract(r.exercise, '$.color')
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run
         WHERE c.singleton=1 AND c.run=?1",
            [query.run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

#[derive(Deserialize)]
pub struct StepQuery {
    pub dataset: String,
    pub run: i64,
    pub revision: i64,
}

pub fn disclosed_step(
    db: &Connection,
    step: StepQuery,
) -> Result<Option<(String, String, String)>> {
    if step.dataset.len() > 128 || db::dataset(db)? != step.dataset {
        return Ok(None);
    }
    let Some(run) = load(db)? else {
        return Ok(None);
    };
    let state = &run.state;
    if run.id != step.run || state.revision != step.revision {
        return Ok(None);
    }
    let visible = match state.phase {
        // Accepted includes automatic Replay/Show. Only a learner's Play
        // receipt discloses a game cue for an answered prefix, even on resume.
        Phase::Accepted => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_session_receipt
                WHERE run=?1 AND revision=?2 AND json_extract(action,'$.kind')='play')",
            (run.id, state.revision - 1),
            |r| r.get(0),
        )?,
        Phase::Prompt => state.role == Some(Role::Teach),
        Phase::Correction | Phase::Complete => true,
        _ => false,
    };
    if !visible
        || run.day != learning::day_at(chrono::Utc::now().timestamp())?
        || !content_current(db, &run, state.index)?
    {
        return Ok(None);
    }
    Ok(run.exercise.content[state.index].as_ref().map(|fact| {
        (
            fact.card.clone(),
            fact.position.clone(),
            fact.version.clone(),
        )
    }))
}

pub fn current(db: &Connection) -> Result<Option<Review>> {
    current_at(db, chrono::Utc::now().timestamp())
}

pub fn current_at(db: &Connection, now: i64) -> Result<Option<Review>> {
    let Some(mut run) = load(db)? else {
        return Ok(None);
    };
    if matches!(
        run.state.phase,
        Phase::Prompt | Phase::Accepted | Phase::Correction
    ) && (run.day != learning::day_at(now)? || !content_current(db, &run, run.state.index)?)
    {
        // A passive read cannot accept a command or release Queue work. Keep
        // the revision so Leave can close the saved exercise normally, but
        // never present an expired deep prompt as today's contextual recall.
        run.state.phase = Phase::Changed;
        run.state.role = None;
        run.state.feedback = None;
        run.assessment = None;
    }
    project(db, run, None).map(Some)
}

pub fn has_current(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_session_current)",
        [],
        |r| r.get(0),
    )?)
}

/// The selected target remains protected while its contextual exercise is open.
pub fn unanswered_card(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT r.target FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run
         WHERE r.settled=0", [], |r| r.get(0),
    ).optional()?)
}

fn content_current(db: &Connection, run: &Run, index: usize) -> Result<bool> {
    let target = run
        .exercise
        .content
        .last()
        .and_then(Option::as_ref)
        .expect("target content");
    let row = db
        .query_row(
            "SELECT c.answer_version,c.context,
                (SELECT epoch FROM current_opening_catalog_reply WHERE card=c.id)
             FROM active_cards c WHERE c.id=?1 AND c.kind='opening'",
            [&run.target],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    if !row.is_some_and(|(version, context, epoch)| {
        version == target.version
            && epoch == target.epoch
            && context.is_some_and(|context| chess::id(&[&context]) == run.exercise.context_version)
    }) {
        return Ok(false);
    }
    let Some(issued) = &run.exercise.content[index] else {
        return Ok(true);
    };
    let current = read_content(
        db,
        &run.exercise.repertoire,
        &run.exercise.color,
        &issued.position,
    )?;
    Ok(current.is_some_and(|current| {
        current.card == issued.card
            && current.version == issued.version
            && current.epoch == issued.epoch
            && current.answers == issued.answers
            && (!issued.introduced || current.introduced)
    }))
}

fn replay(db: &Connection, input: &Command) -> Result<Option<Value>> {
    let row = db.query_row(
        "SELECT action,reply FROM opening_session_receipt WHERE run=?1 AND revision=?2
         UNION ALL SELECT action,reply FROM opening_command_archive WHERE run=?1 AND revision=?2 LIMIT 1",
        (input.run,input.revision), |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)),
    ).optional()?;
    row.map(|(action, reply)| {
        ensure!(
            serde_json::from_str::<Value>(&action)? == input.action,
            Conflict::Submission
        );
        Ok(serde_json::from_str(&reply)?)
    })
    .transpose()
}

pub(crate) fn require_accepted_leave(db: &Connection, step: StepQuery) -> Result<()> {
    ensure!(step.run > 0 && step.revision >= 0, Conflict::Attempt);
    ensure!(step.dataset.len() <= 128, Conflict::Dataset);
    study::check_dataset(Some(&step.dataset), &db::dataset(db)?)?;
    let command = Command {
        dataset: step.dataset,
        run: step.run,
        revision: step.revision,
        action: serde_json::json!({"kind": "leave"}),
    };
    ensure!(
        replay(db, &command)?
            .is_some_and(|receipt| receipt.get("view").is_some_and(Value::is_null)),
        Conflict::Attempt
    );
    Ok(())
}

pub fn apply(
    db: &Connection,
    input: Command,
    now: i64,
    assess: fn(&Connection, Assessment, i64) -> Result<()>,
) -> Result<Applied> {
    ensure!(
        !db.is_autocommit(),
        "Opening command requires the application transaction"
    );
    ensure!(input.run > 0 && input.revision >= 0, Conflict::Attempt);
    study::check_dataset(Some(&input.dataset), &db::dataset(db)?)?;
    if let Some(reply) = replay(db, &input)? {
        return Ok(Applied {
            reply,
            finished: None,
        });
    }
    let mut run = load(db)?
        .filter(|run| run.id == input.run && run.state.revision == input.revision)
        .ok_or(Conflict::Attempt)?;
    let mut action: Action =
        serde_json::from_value(input.action.clone()).map_err(|_| Conflict::Attempt)?;
    let day = learning::day_at(now)?;
    let mut finished = None;
    let next = run.state.index + usize::from(matches!(action, Action::Advance));
    let valid = matches!(action, Action::Leave)
        || run.day == day && next < run.exercise.steps.len() && content_current(db, &run, next)?;
    if !valid {
        run.state.changed();
        run.assessment = None;
        if !run.settled {
            finished = Some((run.work, false));
            run.settled = true;
        }
    } else {
        let index = run.state.index;
        let step = &run.exercise.steps[index];
        if let Action::Play { movement } = &mut action {
            *movement = chess::uci(
                chess::parse_move(&chess::position(&step.fen)?, movement)
                    .map_err(|_| Conflict::IllegalMove)?,
            );
        }
        let next_covered = if matches!(action, Action::Advance) {
            covered(db, &run.exercise, next, &day)?
        } else {
            false
        };
        let effects = run
            .state
            .apply(&run.exercise.steps, &action, next_covered)
            .map_err(|error| match error {
                session::Invalid::Action => Conflict::Attempt,
                session::Invalid::Correction => Conflict::IllegalMove,
            })?;
        if matches!(action, Action::Advance | Action::Leave) {
            run.assessment = None;
        }
        if let Some(correct) = effects.assessment {
            let content = run.exercise.content[index]
                .as_ref()
                .ok_or(Conflict::Attempt)?;
            let attempt = if step.target {
                run.attempt
            } else {
                insert_attempt(db, content)?
            };
            let answer_action = match &action {
                Action::Play { movement } => AnswerAction::Play(movement.clone()),
                Action::Reveal => AnswerAction::Reveal,
                _ => unreachable!("assessment is an answer"),
            };
            assess(
                db,
                Assessment {
                    attempt,
                    card: content.card.clone(),
                    version: content.version.clone(),
                    day: run.day.clone(),
                    answers: content.answers.clone(),
                    action: answer_action,
                    rating: rating(correct),
                },
                now,
            )?;
            run.assessment = Some(attempt);
        }
        if let Some(content) = &run.exercise.content[index] {
            for movement in effects.covered {
                db.execute(
                    "INSERT OR IGNORE INTO opening_session_coverage VALUES(?1,?2,?3,?4,?5)",
                    (
                        &day,
                        &run.exercise.repertoire,
                        &content.position,
                        &content.version,
                        movement,
                    ),
                )?;
            }
        }
        if !run.settled && (effects.target_answered || matches!(action, Action::Leave)) {
            finished = Some((run.work, effects.target_answered));
            run.settled = true;
        }
    }
    db.execute(
        "UPDATE opening_session_run SET state=?2,assessment=?3,settled=?4 WHERE id=?1",
        (
            run.id,
            serde_json::to_string(&run.state)?,
            run.assessment,
            run.settled,
        ),
    )?;
    let view = if run.state.phase == Phase::Closed {
        db.execute("DELETE FROM opening_session_current WHERE run=?1", [run.id])?;
        Value::Null
    } else {
        serde_json::to_value(project(db, run, None)?)?
    };
    let reply = serde_json::json!({ "dataset":input.dataset,"run":input.run,"revision":input.revision,
        "action":input.action,"view":view });
    db.execute(
        "INSERT INTO opening_session_receipt VALUES(?1,?2,?3,?4)",
        (
            input.run,
            input.revision,
            serde_json::to_string(&input.action)?,
            serde_json::to_string(&reply)?,
        ),
    )?;
    Ok(Applied { reply, finished })
}

#[cfg(test)]
mod tests;
