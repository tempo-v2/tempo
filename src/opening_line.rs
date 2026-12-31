//! Persistence adapter for one contextual opening exercise.
//!
//! Input is a selected card and an opaque completion ticket. Hydration reads
//! only addressed authored card content and Learning facts. Progression is in
//! `opening_session`, which cannot read storage. The application transaction
//! accepts assessment intents and settles the returned ticket effect.
use crate::{
    chess, db,
    learning::{self, Rating},
    opening_catalog::study_content::{self, MAX_TARGETS, Prepared},
    opening_learning_store,
    opening_session::{self as session, Action, Phase, Role},
    study::{self, Activity, AnswerAction, Conflict, OpeningFeedback, OpeningLineView, Review},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_CONTEXT_BYTES: usize = 32768;
const MAX_EXERCISE_BYTES: usize = study_content::MAX_BYTES;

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

pub struct Assessment {
    pub attempt: i64,
    pub work: Option<i64>,
    pub card: String,
    pub version: String,
    pub day: String,
    answers: Vec<String>,
    action: AnswerAction,
    pub rating: Rating,
    pub(crate) route: Option<crate::opening_retry::Address>,
    pub(crate) checkpoint: Option<i64>,
    pub(crate) epoch: i64,
}

pub struct Applied {
    pub reply: Value,
    pub finished: Option<(i64, bool)>,
}

/// A Study transition carries values to the transaction coordinator, never a
/// capability to invoke Learning or Queue. The coordinator accepts the
/// assessment before finalization and settles the returned work in the same transaction.
pub enum Transition {
    Replay(Command),
    Pending(PendingTransition),
}

pub struct PendingTransition {
    input: Command,
    run: Run,
    action: Action,
    graded_play: bool,
    pub assessment: Option<Assessment>,
    finished: Option<(i64, bool)>,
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
    color: String,
    repertoire: String,
    context_version: String,
    #[serde(default)]
    source: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_ply: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_opponent_move: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analysis_arrival: Option<chess::Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<(usize, i64)>,
    steps: Vec<session::Step>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    repertoire_retries: std::collections::BTreeMap<usize, Vec<String>>,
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
    answer_limit: usize,
) -> Result<Option<(Content, usize)>> {
    let row = db
        .query_row(
            "SELECT c.id,c.answer_version,c.position_id,
             CASE WHEN octet_length(c.answers)<=?4 THEN c.answers END,
             (SELECT epoch FROM current_opening_catalog_reply WHERE card=c.id),
             EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.id)
         FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)",
            (repertoire, color, position, answer_limit),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    row.map(|(card, version, position, answers, epoch, introduced)| {
        let answers = answers.ok_or(ContextUnavailable)?;
        Ok((
            Content {
                card,
                version,
                epoch,
                position,
                answers: serde_json::from_str(&answers)?,
                introduced,
            },
            answers.len(),
        ))
    })
    .transpose()
}

/// The published chess facts and addressed assessment positions for one pass.
pub(crate) struct PassContent {
    pub line: String,
    pub version: String,
    pub targets: Vec<(usize, String)>,
    pub prepared: Prepared,
}

struct SingletonContext {
    answer_version: String,
    epoch: i64,
    text: Option<String>,
}

fn singleton_context(db: &Connection, card: &str) -> Result<Option<SingletonContext>> {
    // Use the published context when present, even if it exceeds the budget.
    // Applying octet_length to the view's COALESCE would materialize its input.
    db.query_row(
        "SELECT c.answer_version,m.epoch,
             CASE WHEN m.context IS NULL THEN
                       CASE WHEN octet_length(c.context)<=?2 THEN c.context END
                  WHEN octet_length(m.context)<=?2 THEN m.context END
         FROM active_cards a
         CROSS JOIN cards c ON c.id=a.id
         CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
         CROSS JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
         WHERE a.id=?1 AND a.kind='opening'",
        (card, MAX_CONTEXT_BYTES),
        |r| {
            Ok(SingletonContext {
                answer_version: r.get(0)?,
                epoch: r.get(1)?,
                text: r.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn hydrate(
    db: &Connection,
    card: &str,
    template: Prepared,
    targets: Vec<(usize, String)>,
    context_version: String,
    source: Option<(String, String)>,
) -> Result<(Exercise, Option<chess::Route>)> {
    ensure!(
        (1..=MAX_TARGETS).contains(&targets.len())
            && targets.first().is_some_and(|(_, first)| first == card)
            && targets.windows(2).all(|pair| pair[0].0 < pair[1].0)
            && targets.last().map(|target| target.0) == template.steps.last().map(|step| step.ply)
            && template.steps.len() <= chess::MAX_PLIES / 2 + 1,
        ContextUnavailable
    );
    let first_ply = template.steps.first().map(|step| step.ply);
    for (ply, card) in &targets {
        ensure!(template.contains(*ply, card), ContextUnavailable);
        let reply = template
            .step(*ply)
            .and_then(|step| step.reply.as_ref())
            .ok_or(ContextUnavailable)?;
        ensure!(study_content::current_target(db, &template, reply)?, ContextUnavailable);
    }
    let cards: Vec<_> = template.steps.iter()
        .filter_map(|step| step.reply.as_ref().map(|reply| reply.card.as_str()))
        .collect();
    let introductions = opening_learning_store::introduced(db, &cards)?;
    let mut targets = targets.into_iter().peekable();
    let mut steps = Vec::with_capacity(template.steps.len());
    let mut content = Vec::with_capacity(template.steps.len());
    let mut prefixes = Vec::with_capacity(template.steps.len());
    for step in template.steps {
        let target = targets.next_if(|(ply, _)| *ply == step.ply).is_some();
        let fact = step.reply.map(|reply| Content {
            introduced: introductions.contains(&reply.card),
            card: reply.card,
            version: reply.version,
            epoch: reply.epoch,
            position: reply.position,
            answers: reply.answers,
        });
        steps.push(session::Step {
            fen: step.fen,
            movement: step.movement,
            opponent: step.opponent,
            answers: fact
                .as_ref()
                .map_or_else(Vec::new, |fact| fact.answers.clone()),
            introduced: fact.as_ref().is_some_and(|fact| fact.introduced),
            target,
        });
        content.push(fact);
        prefixes.push(step.prefix);
    }
    let prompts: Vec<_> = prefixes
        .iter()
        .zip(&steps)
        .enumerate()
        .filter(|(_, (_, step))| step.introduced && step.answers.contains(&step.movement))
        .map(|(index, (prefix, step))| (index, prefix.as_str(), step.movement.as_str()))
        .collect();
    let repertoire_retries = crate::opening_study_branches::issued_retries(
        db,
        &template.repertoire,
        &template.color,
        &prompts,
    );
    Ok((
        Exercise {
            color: template.color,
            repertoire: template.repertoire,
            context_version,
            source,
            source_epoch: None,
            first_ply,
            analysis_arrival: template.arrival.clone(),
            initial_opponent_move: template.arrival.as_ref().and_then(|route| route.moves.last().cloned()),
            checkpoint: None,
            steps,
            repertoire_retries,
            content,
        },
        template.arrival,
    ))
}

// Predecessor fixture writers still need to create exercises with the earlier
// singleton address. The runtime only reads those previously issued exercises.
#[cfg(test)]
fn hydrate_predecessor(
    db: &Connection,
    card: &str,
) -> Result<(Exercise, Option<chess::Route>)> {
    let (repertoire, color, position): (String, String, String) = db
        .query_row(
            "SELECT repertoire_id,color,position_id FROM active_cards WHERE id=?1 AND kind='opening'",
            [card],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or(ContextUnavailable)?;
    let context = singleton_context(db, card)?
        .and_then(|context| context.text)
        .ok_or(ContextUnavailable)?;
    let mut route: chess::Route = serde_json::from_str(&context).context(ContextUnavailable)?;
    let board = chess::board_at(&route, route.moves.len()).context(ContextUnavailable)?;
    ensure!(chess::position_id(&board) == position, ContextUnavailable);
    let (reply, _) = read_content(db, &repertoire, &color, &position, MAX_CONTEXT_BYTES)?
        .ok_or(ContextUnavailable)?;
    ensure!(
        reply.card == card && !reply.answers.is_empty(),
        ContextUnavailable
    );
    for answer in &reply.answers {
        let movement = chess::parse_move(&board, answer).context(ContextUnavailable)?;
        ensure!(chess::uci(movement) == *answer, ContextUnavailable);
    }
    let ply = route.moves.len();
    route.moves.push(reply.answers[0].clone());
    let prepared =
        study_content::prepare_test(db, &repertoire, &color, &route).context(ContextUnavailable)?;
    hydrate(
        db,
        card,
        prepared,
        vec![(ply, card.to_owned())],
        chess::id(&[&context]),
        None,
    )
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

#[cfg(test)]
pub fn start(db: &Connection, card: &str, work: i64, now: i64) -> Result<Review> {
    start_pass(db, card, work, now, None)
}

pub(crate) fn start_pass(
    db: &Connection,
    card: &str,
    work: i64,
    now: i64,
    pass: Option<PassContent>,
) -> Result<Review> {
    ensure!(
        !db.is_autocommit(),
        "Opening start requires the application transaction"
    );
    ensure!(work > 0 && !has_current(db)?, Conflict::Attempt);
    // Validation is fallible before any writes. The same issue path consumes
    // each published pass, including a pass containing a single target.
    let (mut exercise, arrival) = match pass {
        Some(pass) => {
            ensure!(
                study_content::current_line(db, &pass.line, &pass.version)?,
                ContextUnavailable
            );
            let context_version = pass.version.clone();
            hydrate(
                db,
                card,
                pass.prepared,
                pass.targets,
                context_version,
                Some((pass.line, pass.version)),
            )?
        }
        #[cfg(test)]
        None => hydrate_predecessor(db, card)?,
        #[cfg(not(test))]
        None => return Err(ContextUnavailable.into()),
    };
    if let Some((line, _)) = &exercise.source {
        exercise.source_epoch = crate::opening_catalog::line_epoch(db, line)?;
        ensure!(exercise.source_epoch.is_some(), ContextUnavailable);
    }
    let target_index = exercise.steps.iter().position(|step| step.target).ok_or(ContextUnavailable)?;
    let target = exercise.content[target_index].as_ref().filter(|content| content.card == card)
        .ok_or(ContextUnavailable)?;
    if let Some((((line, version), first_ply), route_epoch)) = exercise.source.as_ref().zip(exercise.first_ply).zip(exercise.source_epoch)
        && let Some(assessment) = crate::opening_retry::issued_checkpoint(
            db,
            &crate::opening_retry::Address {
                line: line.clone(), version: version.clone(), route_epoch, ply: first_ply + 2 * target_index,
            },
            &target.card, &target.version, target.epoch,
        )?
    {
        exercise.checkpoint = Some((target_index, assessment));
    }
    let mut encoded = serde_json::to_string(&exercise)?;
    if encoded.len() > MAX_EXERCISE_BYTES && exercise.analysis_arrival.take().is_some() {
        encoded = serde_json::to_string(&exercise)?;
    }
    if encoded.len() > MAX_EXERCISE_BYTES && !exercise.repertoire_retries.is_empty() {
        exercise.repertoire_retries.clear();
        encoded = serde_json::to_string(&exercise)?;
    }
    ensure!(encoded.len() <= MAX_EXERCISE_BYTES, ContextUnavailable);
    let day = learning::day_at(now)?;
    let state = session::State::new(
        &exercise.steps[0],
        exercise.checkpoint.is_some_and(|(index, _)| index > 0) || covered(db, &exercise, 0, &day)?,
    );
    let attempt = insert_attempt(db, target)?;
    db.execute(
        "INSERT INTO opening_session_run(work,target,attempt,day,exercise,state)
         VALUES(?1,?2,?3,?4,?5,?6)",
        (work, card, attempt, &day, encoded, serde_json::to_string(&state)?),
    )?;
    let id = db.last_insert_rowid();
    if exercise.source.is_some() {
        remember_pass_target(db, id, 0, target)?;
    }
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
        false,
    )
}

fn load(db: &Connection) -> Result<Option<Run>> {
    let sql = "SELECT r.id,r.work,r.target,r.attempt,r.day,r.exercise,r.state,r.assessment,r.settled
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run WHERE c.singleton=1";
    let row = db
        .query_row(sql, [], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })
        .optional()?;
    row.map(
        |(
            id,
            work,
            target,
            attempt,
            day,
            exercise,
            state,
            assessment,
            settled,
        )| {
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

fn feedback_phase(phase: Phase) -> bool {
    matches!(phase, Phase::Accepted | Phase::Complete | Phase::Correction)
}

fn project(
    db: &Connection,
    run: Run,
    arrival: Option<chess::Route>,
    settled_feedback: bool,
) -> Result<Review> {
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
    // Presentation of an already played move from the immutable issued run.
    // An older exercise may lack its initial arrival; do not consult live repertoire.
    let last_move = if matches!(state.phase, Phase::Prompt | Phase::Correction | Phase::Changed) {
        match state.index.checked_sub(1) {
            Some(previous) => run.exercise.steps[previous].opponent.clone(),
            None => run.exercise.initial_opponent_move.clone(),
        }
    } else {
        None
    };
    let feedback = state.feedback.as_ref().map(|f| OpeningFeedback {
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
        editable: true,
        study_day: run.day,
        // The opening board uses the separately bounded repertoire label.
        title: String::new(),
        color: run.exercise.color,
        fen: chess::fen(&board),
        legal: if interactive {
            chess::legal(&board)
        } else {
            Vec::new()
        },
        activity: Activity::OpeningLine {
            result: (),
            opening: OpeningLineView {
                run: run.id,
                revision: state.revision,
                phase: state.phase,
                role: state.role,
                index: state.index,
                prompts: run.exercise.steps.len(),
                feedback,
                settled_feedback: settled_feedback.then_some(true),
                repertoire_nudge: state.repertoire_nudge.then_some(true),
                assessment: run.assessment,
                guide,
                last_move,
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

#[derive(Deserialize, Serialize)]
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

fn remember_pass_target(db: &Connection, run: i64, revision: i64, content: &Content) -> Result<()> {
    db.execute(
        "INSERT INTO opening_pass_issued VALUES(?1,?2,?3,?4)",
        (
            run,
            revision,
            &content.card,
            crate::card_revision::opening_version(content.epoch, &content.version),
        ),
    )?;
    Ok(())
}

pub(crate) fn mark_address(
    db: &Connection,
    run: i64,
    revision: i64,
) -> Result<Option<(String, String)>> {
    let grouped = db
        .query_row(
            "SELECT i.card,i.version FROM opening_pass_issued i
         WHERE i.run=?1 AND i.revision<=?2
           AND ?2<=(SELECT json_extract(state,'$.revision') FROM opening_session_run WHERE id=?1)
         ORDER BY i.revision DESC LIMIT 1",
            (run, revision),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    if grouped.is_some() {
        return Ok(grouped);
    }
    let row = db.query_row(
        "SELECT target, json_extract(exercise, '$.content[#-1].version'),
                coalesce(json_extract(exercise, '$.content[#-1].epoch'),0)
         FROM opening_session_run WHERE id=?1 AND ?2 BETWEEN 0 AND json_extract(state,'$.revision')",
        (run, revision),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
    ).optional()?;
    Ok(row
        .map(|(card, answer, epoch)| (card, crate::card_revision::opening_version(epoch, &answer))))
}

/// The final issued decision is the card being managed, even during its lead-in.
pub(crate) fn card_controls(
    db: &Connection,
    expected: Option<(i64, i64)>,
    now: i64,
) -> Result<Option<crate::study::IssuedCard>> {
    let Some(run) = load(db)? else {
        return Ok(None);
    };
    if expected.is_some_and(|address| address != (run.id, run.state.revision)) {
        return Err(Conflict::Attempt.into());
    }
    let target = run
        .exercise
        .content
        .iter()
        .flatten()
        .find(|content| content.card == run.target)
        .ok_or(Conflict::Attempt)?;
    let shown = run.exercise.steps[run.state.index].target
        && run.exercise.content[run.state.index]
            .as_ref()
            .is_some_and(|c| c.card == run.target)
        && (matches!(
            run.state.phase,
            Phase::Correction | Phase::Accepted | Phase::Complete
        ) || run.state.phase == Phase::Prompt && run.state.role == Some(Role::Teach))
        && run.day == learning::day_at(now)?;
    Ok(Some(crate::study::IssuedCard {
        address: crate::study::ActivityAddress::Opening {
            run: run.id,
            revision: run.state.revision,
        },
        card: target.card.clone(),
        version: crate::card_revision::opening_version(target.epoch, &target.version),
        kind: "opening",
        shown,
        work: (!run.settled).then_some(run.work),
        opening_day: Some(run.day),
    }))
}

/// Positions whose replies are still hidden in the addressed issued exercise.
pub(crate) fn blind_positions(
    db: &Connection,
    now: i64,
) -> Result<Option<(crate::study::ActivityAddress, Vec<String>)>> {
    let mut current = db.prepare(
        "SELECT r.id, json_extract(r.state,'$.revision'), json_extract(r.state,'$.index'),
                json_quote(json_extract(r.state,'$.phase')), json_quote(json_extract(r.state,'$.role'))
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run
         WHERE c.singleton=1 AND r.day=?1",
    )?;
    let mut current = current.query([learning::day_at(now)?])?;
    let Some(row) = current.next()? else { return Ok(None) };
    let phase: Phase = serde_json::from_str(row.get_ref(3)?.as_str()?).context(ContextUnavailable)?;
    if matches!(phase, Phase::Changed | Phase::Closed | Phase::Complete) {
        return Ok(None);
    }
    let id: i64 = row.get(0)?;
    let revision: i64 = row.get(1).context(ContextUnavailable)?;
    let index: usize = row.get(2).context(ContextUnavailable)?;
    let role: Option<Role> =
        serde_json::from_str(row.get_ref(4)?.as_str()?).context(ContextUnavailable)?;
    let current_shown = matches!(phase, Phase::Correction | Phase::Accepted)
        || phase == Phase::Prompt && role == Some(Role::Teach);
    let prefix_recall = phase == Phase::Prompt && role == Some(Role::Recall);

    // Keep the current-row cursor open so both statements share its snapshot.
    // Only the target bit and the addressed position of a hidden reply are
    // exported from the bounded issued exercise.
    let mut issued = db.prepare(
        "WITH issued(payload) AS MATERIALIZED (
             SELECT CASE WHEN octet_length(exercise)<=?2 THEN exercise END
             FROM opening_session_run WHERE id=?1
         ), steps AS (
             SELECT s.key AS ply, CASE WHEN s.type='object' THEN json_type(s.value,'$.target') END AS target,
                    issued.payload
             FROM issued CROSS JOIN json_each(issued.payload,'$.steps') s
             WHERE json_type(issued.payload,'$.steps')='array'
               AND json_type(issued.payload,'$.content')='array'
               AND json_array_length(issued.payload,'$.steps') BETWEEN 1 AND ?6
               AND json_array_length(issued.payload,'$.steps')=json_array_length(issued.payload,'$.content')
               AND s.key>=?3
         )
         SELECT ply, target,
                CASE WHEN (ply=?3 AND ?4) OR (target='true' AND (ply<>?3 OR NOT ?5))
                     THEN json_extract(payload,'$.content[' || ply || '].position') END
         FROM steps ORDER BY ply",
    )?;
    let mut issued = issued.query((id, MAX_EXERCISE_BYTES, index, prefix_recall,
        current_shown, chess::MAX_PLIES / 2 + 1))?;
    let mut positions = Vec::new();
    let mut prefix = None;
    let mut next = index;
    while let Some(row) = issued.next()? {
        let ply: usize = row.get(0)?;
        ensure!(ply == next, ContextUnavailable);
        next += 1;
        let target = match row.get_ref(1)?.as_str() {
            Ok("true") => true,
            Ok("false") => false,
            _ => return Err(ContextUnavailable.into()),
        };
        let hidden_target = target && (ply != index || !current_shown);
        let hidden_prefix = ply == index && prefix_recall;
        if hidden_target || hidden_prefix {
            let position: String = row.get(2).context(ContextUnavailable)?;
            ensure!(position.len() == 64, ContextUnavailable);
            if hidden_prefix {
                prefix = Some(position.clone());
            }
            if hidden_target {
                positions.push(position);
            }
        }
    }
    ensure!(next > index, ContextUnavailable);
    positions.extend(prefix);
    Ok((!positions.is_empty()).then_some((
        crate::study::ActivityAddress::Opening { run: id, revision },
        positions,
    )))
}

pub(crate) fn close_card_controls(db: &Connection, run: i64) -> Result<()> {
    let mut issued = load(db)?
        .filter(|issued| issued.id == run)
        .ok_or(Conflict::Attempt)?;
    issued
        .state
        .apply(&issued.exercise.steps, &Action::Leave, false)
        .map_err(|_| Conflict::Attempt)?;
    db.execute(
        "UPDATE opening_session_run SET state=?2,settled=1 WHERE id=?1",
        (run, serde_json::to_string(&issued.state)?),
    )?;
    db.execute("DELETE FROM opening_session_current WHERE run=?1", [run])?;
    Ok(())
}

/// Recover the authored address for the single retained schema-99 run.
pub(crate) fn migrate_current_first_ply(db: &Connection) -> Result<()> {
    let Some((run, encoded)) = db.query_row(
        "SELECT r.id,r.exercise FROM opening_session_current c
         CROSS JOIN opening_session_run r ON r.id=c.run WHERE c.singleton=1",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    ).optional()? else { return Ok(()); };
    let exercise: Exercise = serde_json::from_str(&encoded)?;
    let Some((line, version)) = exercise.source else { return Ok(()); };
    let raw = db.query_row(
        "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
         FROM active_opening_routes WHERE id=?1",
        (&line, crate::catalog::MAX_PUBLISHED_ROUTE_BYTES),
        |row| row.get::<_, Option<String>>(0),
    ).optional()?.flatten();
    let Some(raw) = raw.filter(|raw| chess::id(&[raw]) == version) else { return Ok(()); };
    let route: chess::Route = serde_json::from_str(&raw)?;
    let first_ply = usize::from(chess::color_name(chess::position(&route.fen)?.turn()) != exercise.color);
    if exercise.steps.first().is_some_and(|first|
        chess::board_at(&route, first_ply).is_ok_and(|board| chess::fen(&board) == first.fen)
    ) {
        let epoch = crate::opening_catalog::line_epoch(db, &line)?.ok_or(ContextUnavailable)?;
        db.execute("INSERT INTO retained_opening_first_ply VALUES(?1,?2,?3)", (run,first_ply,epoch))?;
    }
    Ok(())
}

fn assessment_route(db: &Connection, run: &Run) -> Result<Option<crate::opening_retry::Address>> {
    let Some((line, version)) = &run.exercise.source else { return Ok(None); };
    let address = match run.exercise.first_ply.zip(run.exercise.source_epoch) {
        Some(address) => Some(address),
        None => db.query_row(
            "SELECT ply,route_epoch FROM retained_opening_first_ply WHERE run=?1",
            [run.id], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?,
    };
    Ok(address.map(|(ply, route_epoch)| crate::opening_retry::Address {
        line: line.clone(),
        version: version.clone(),
        route_epoch,
        ply: ply + 2 * run.state.index,
    }))
}

fn accepted_miss_feedback(state: &session::State) -> bool {
    matches!(state.phase, Phase::Correction | Phase::Accepted)
        && state.feedback.as_ref().is_some_and(|feedback| !feedback.correct)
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
    ) && !accepted_miss_feedback(&run.state)
        && (run.day != learning::day_at(now)? || !content_current(db, &run, run.state.index)?)
    {
        // A passive read cannot accept a command or release Queue work. Keep
        // the revision so Leave can close the saved exercise normally, but
        // never present an expired deep prompt as today's contextual recall.
        run.state.phase = Phase::Changed;
        run.state.role = None;
        run.state.feedback = None;
        run.assessment = None;
    }
    // An accepted automatic Replay/Show can look like an ungraded Play.
    // Current restores only this addressed action fact, never glyph evidence.
    let settled_feedback = feedback_phase(run.state.phase)
        && db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM opening_session_receipt
                 WHERE run=?1 AND revision=?2 AND json_extract(action,'$.kind') IN ('play','reveal'))",
                (run.id, run.state.revision - 1),
                |row| row.get(0),
            )
            .unwrap_or(false);
    project(db, run, None, settled_feedback).map(Some)
}

pub fn has_current(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_session_current)",
        [],
        |r| r.get(0),
    )?)
}

/// The selected target remains protected while its contextual exercise is open.
#[cfg(test)]
pub fn unanswered_card(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT r.target FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run
         WHERE r.settled=0", [], |r| r.get(0),
    ).optional()?)
}

fn content_current(db: &Connection, run: &Run, index: usize) -> Result<bool> {
    if let Some((line, version)) = &run.exercise.source {
        let issued = if let Some(epoch) = run.exercise.source_epoch {
            Some(epoch)
        } else {
            db.query_row(
                "SELECT route_epoch FROM retained_opening_first_ply WHERE run=?1", [run.id], |row| row.get(0),
            ).optional()?
        };
        let Some(issued) = issued else { return Ok(false); };
        if crate::opening_catalog::line_epoch(db, line)? != Some(issued) {
            return Ok(false);
        }
        return Ok(study_content::current_line(db, line, version)? && step_current(db, run, index)?);
    }
    let target = run
        .exercise
        .content
        .last()
        .and_then(Option::as_ref)
        .expect("target content");
    if !singleton_context(db, &run.target)?.is_some_and(|context| {
        context.answer_version == target.version
            && context.epoch == target.epoch
            && context
                .text
                .is_some_and(|text| chess::id(&[&text]) == run.exercise.context_version)
    }) {
        return Ok(false);
    }
    step_current(db, run, index)
}

fn step_current(db: &Connection, run: &Run, index: usize) -> Result<bool> {
    let Some(issued) = &run.exercise.content[index] else {
        return Ok(true);
    };
    let current = match read_content(
        db,
        &run.exercise.repertoire,
        &run.exercise.color,
        &issued.position,
        MAX_EXERCISE_BYTES,
    ) {
        Ok(current) => current,
        Err(error) if error.is::<ContextUnavailable>() => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(current.is_some_and(|(current, _)| {
        current.card == issued.card
            && current.version == issued.version
            && current.epoch == issued.epoch
            && current.answers == issued.answers
            && (!issued.introduced || current.introduced)
    }))
}

// Both opening_reviews.sql and opening_session.sql limit the full receipt
// (including the action) to 32 KiB. The migration archive has no CHECK.
// Guard each branch before SQLite returns text, preserving current-row
// precedence even when its payload is damaged.
const MAX_RECEIPT_BYTES: usize = 32 * 1024;

fn accepted_action(db: &Connection, input: &Command) -> Result<bool> {
    let action = db.query_row(
        "SELECT CASE WHEN octet_length(action)<=?3 THEN action END
         FROM opening_session_receipt WHERE run=?1 AND revision=?2
         UNION ALL SELECT CASE WHEN octet_length(action)<=?3 THEN action END
         FROM opening_command_archive WHERE run=?1 AND revision=?2 LIMIT 1",
        (input.run, input.revision, MAX_RECEIPT_BYTES),
        |row| row.get::<_, Option<String>>(0),
    ).optional()?;
    let Some(action) = action else { return Ok(false) };
    let action = action.ok_or(ContextUnavailable)?;
    ensure!(serde_json::from_str::<Value>(&action)? == input.action, Conflict::Submission);
    Ok(true)
}

/// Recheck identity in the reader snapshot. A lost or replaced receipt
/// cannot authorize a different projection after the writer returns.
pub(crate) fn retained_reply(db: &Connection, input: &Command) -> Result<Value> {
    study::check_dataset(Some(&input.dataset), &db::dataset(db)?)?;
    ensure!(accepted_action(db, input)?, Conflict::Attempt);
    let reply: Option<String> = db.query_row(
        "SELECT CASE WHEN octet_length(reply)<=?3 THEN reply END
         FROM opening_session_receipt WHERE run=?1 AND revision=?2
         UNION ALL SELECT CASE WHEN octet_length(reply)<=?3 THEN reply END
         FROM opening_command_archive WHERE run=?1 AND revision=?2 LIMIT 1",
        (input.run, input.revision, MAX_RECEIPT_BYTES),
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&reply.ok_or(ContextUnavailable)?)?)
}

pub(crate) fn require_accepted_leave(db: &Connection, step: StepQuery) -> Result<()> {
    ensure!(step.run > 0 && step.revision >= 0, Conflict::Attempt);
    ensure!(step.dataset.len() <= 128, Conflict::Dataset);
    let command = Command {
        dataset: step.dataset,
        run: step.run,
        revision: step.revision,
        action: serde_json::json!({"kind": "leave"}),
    };
    // A handoff proves acceptance, never permission to show a retained board.
    study::check_dataset(Some(&command.dataset), &db::dataset(db)?)?;
    ensure!(accepted_action(db, &command)?, Conflict::Attempt);
    Ok(())
}

pub(crate) fn next_target(db: &Connection, input: &Command, now: i64) -> Result<Option<String>> {
    if input.action.get("kind").and_then(Value::as_str) != Some("advance") {
        return Ok(None);
    }
    study::check_dataset(Some(&input.dataset), &db::dataset(db)?)?;
    if accepted_action(db, input)? {
        return Ok(None);
    }
    let Some(run) = load(db)? else {
        return Ok(None);
    };
    let next = run.state.index + 1;
    if run.id != input.run
        || run.state.revision != input.revision
        || run.state.phase != Phase::Accepted
        || run.state.feedback.as_ref().is_some_and(|feedback| !feedback.correct)
        || !run.settled
        || run.exercise.source.is_none()
        || run.day != learning::day_at(now)?
        || !run.exercise.steps.get(next).is_some_and(|step| step.target)
        || !content_current(db, &run, next)?
    {
        return Ok(None);
    }
    Ok(run.exercise.content[next]
        .as_ref()
        .map(|content| content.card.clone()))
}

pub fn apply(
    db: &Connection,
    input: Command,
    now: i64,
    next_work: Option<Option<i64>>,
) -> Result<Transition> {
    ensure!(
        !db.is_autocommit(),
        "Opening command requires the application transaction"
    );
    ensure!(input.run > 0 && input.revision >= 0, Conflict::Attempt);
    study::check_dataset(Some(&input.dataset), &db::dataset(db)?)?;
    if accepted_action(db, &input)? {
        return Ok(Transition::Replay(input));
    }
    let mut run = load(db)?
        .filter(|run| run.id == input.run && run.state.revision == input.revision)
        .ok_or(Conflict::Attempt)?;
    let mut action: Action =
        serde_json::from_value(input.action.clone()).map_err(|_| Conflict::Attempt)?;
    let missed_feedback = accepted_miss_feedback(&run.state);
    let correct_accepted_miss = run.state.phase == Phase::Correction && missed_feedback;
    ensure!(
        !correct_accepted_miss || matches!(action, Action::Play { .. }),
        Conflict::Attempt
    );
    let day = learning::day_at(now)?;
    let mut finished = None;
    let mut graded_play = false;
    let mut assessment = None;
    let close_missed = matches!(action, Action::Advance)
        && run.state.phase == Phase::Accepted && missed_feedback;
    let next = run.state.index + usize::from(matches!(action, Action::Advance) && !close_missed);
    let valid = matches!(action, Action::Leave) || close_missed || correct_accepted_miss
        || run.day == day
            && next < run.exercise.steps.len()
            && content_current(db, &run, next)?
            && !matches!(next_work, Some(None));
    if !valid {
        run.state.changed();
        run.assessment = None;
        if !run.settled {
            finished = Some((run.work, false));
            run.settled = true;
        }
    } else {
        if let Some(Some(work)) = next_work {
            let content = run.exercise.content[next]
                .as_ref()
                .ok_or(Conflict::Attempt)?;
            run.work = work;
            run.attempt = insert_attempt(db, content)?;
            run.target.clone_from(&content.card);
            remember_pass_target(db, run.id, run.state.revision + 1, content)?;
            run.settled = false;
        }
        let index = run.state.index;
        let step = &run.exercise.steps[index];
        if let Action::Play { movement, .. } = &mut action {
            *movement = chess::uci(
                chess::parse_move(&chess::position(&step.fen)?, movement)
                    .map_err(|_| Conflict::IllegalMove)?,
            );
        }
        let next_covered = if matches!(action, Action::Advance) && !close_missed {
            run.exercise.checkpoint.is_some_and(|(index, _)| next < index) || covered(db, &run.exercise, next, &day)?
        } else {
            false
        };
        let nudge = matches!(&action, Action::Play { movement, repertoire_retry: true }
            if !step.answers.contains(movement)
                && run.exercise.repertoire_retries.get(&index)
                    .is_some_and(|moves| moves.contains(movement)))
            && run.state.nudge();
        let effects = if nudge {
            session::Effects::default()
        } else {
            run.state
                .apply(&run.exercise.steps, &action, next_covered)
                .map_err(|error| match error {
                    session::Invalid::Action => Conflict::Attempt,
                    session::Invalid::Correction => Conflict::IllegalMove,
                })?
        };
        if matches!(action, Action::Leave) || matches!(action, Action::Advance) && !close_missed {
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
                Action::Play { movement, .. } => AnswerAction::Play(movement.clone()),
                Action::Reveal => AnswerAction::Reveal,
                _ => unreachable!("assessment is an answer"),
            };
            assessment = Some(Assessment {
                attempt,
                work: step.target.then_some(run.work),
                card: content.card.clone(),
                version: content.version.clone(),
                day: run.day.clone(),
                answers: content.answers.clone(),
                action: answer_action,
                rating: rating(correct),
                epoch: content.epoch,
                checkpoint: run.exercise.checkpoint.filter(|(missed, _)| *missed == index).map(|(_, assessment)| assessment),
                route: assessment_route(db, &run)?,
            });
            run.assessment = Some(attempt);
            graded_play = matches!(action, Action::Play { .. });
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
    Ok(Transition::Pending(PendingTransition {
        input,
        run,
        action,
        graded_play,
        assessment,
        finished,
    }))
}

/// Complete the Study projection and immutable receipt in the same transaction
/// as the coordinator's accepted Learning and Queue effects.
pub fn finalize(
    db: &Connection,
    pending: PendingTransition,
    repeat: Option<study::RepeatDisposition>,
) -> Result<Applied> {
    ensure!(
        !db.is_autocommit(),
        "Opening finalization requires the application transaction"
    );
    let PendingTransition {
        input,
        run,
        action,
        graded_play,
        assessment,
        finished,
    } = pending;
    match (assessment, repeat) {
        (Some(assessment), Some(repeat)) => {
            let receipt = study::AnswerReceipt::Versioned {
                v1: study::AnswerResultV1 {
                    feedback_title: None,
                    action: assessment.action,
                    rating: assessment.rating,
                    repeat,
                    answers: assessment.answers,
                },
            };
            ensure!(
                db.execute(
                    "UPDATE attempts SET result=?2 WHERE id=?1 AND result IS NULL",
                    (assessment.attempt, serde_json::to_string(&receipt)?),
                )? == 1,
                Conflict::Attempt
            );
        }
        (None, None) => {}
        _ => anyhow::bail!("Opening transition requires an outcome for its assessment"),
    }
    db.execute(
        "UPDATE opening_session_run SET state=?2,assessment=?3,settled=?4,
            work=?5,attempt=?6,target=?7 WHERE id=?1",
        (
            run.id,
            serde_json::to_string(&run.state)?,
            run.assessment,
            run.settled,
            run.work,
            run.attempt,
            &run.target,
        ),
    )?;
    let play_repertoire = graded_play.then(|| run.exercise.repertoire.clone());
    let play_color = graded_play.then(|| run.exercise.color.clone());
    let view = if run.state.phase == Phase::Closed {
        db.execute("DELETE FROM opening_session_current WHERE run=?1", [run.id])?;
        Value::Null
    } else {
        let settled_feedback = feedback_phase(run.state.phase)
            && matches!(action, Action::Play { .. } | Action::Reveal);
        serde_json::to_value(project(db, run, None, settled_feedback)?)?
    };
    let reply = serde_json::json!({ "dataset":input.dataset,"run":input.run,"revision":input.revision,
        "action":input.action,"view":view });
    db.execute(
        "INSERT INTO opening_session_receipt(run,revision,action,reply,play_repertoire,play_color)
         VALUES(?1,?2,?3,?4,?5,?6)",
        (
            input.run,
            input.revision,
            serde_json::to_string(&input.action)?,
            serde_json::to_string(&reply)?,
            play_repertoire,
            play_color,
        ),
    )?;
    Ok(Applied { reply, finished })
}

#[cfg(test)]
mod tests;

/// Opening Study owns the interpretation of accepted command receipts. This
/// cursor reads retained, immutable plays and never consults current answers.
pub(crate) struct PatternPlay {
    pub(crate) day: String,
    pub(crate) position: String,
    pub(crate) fen: String,
    pub(crate) version: String,
    pub(crate) answers: Vec<String>,
    pub(crate) played: String,
    pub(crate) wrong: bool,
}

pub(crate) fn pattern_high_water(db: &Connection, repertoire: &str, color: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT max(legacy_through, coalesce((SELECT rowid FROM opening_session_receipt
             WHERE play_repertoire=?1 AND play_color=?2 ORDER BY rowid DESC LIMIT 1),0))
         FROM opening_study_play_boundary WHERE singleton=1",
        (repertoire, color),
        |r| r.get(0),
    )?)
}

pub(crate) fn pattern_page(
    db: &Connection,
    after: i64,
    through: i64,
    floor: &str,
    repertoire: &str,
    color: &str,
) -> Result<(i64, Vec<(i64, PatternPlay)>)> {
    let legacy_through: i64 = db.query_row(
        "SELECT legacy_through FROM opening_study_play_boundary WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    // Take a bounded raw page inside the legacy boundary. Past it the same
    // verification reads only receipts indexed to the addressed scope.
    let (page_end, scope_filter) = if after < legacy_through {
        (through.min(legacy_through), "")
    } else {
        (through, "AND play_repertoire=?4 AND play_color=?5")
    };
    let mut statement = db.prepare(&format!(
        "SELECT q.rowid, a.id, s.day, q.action, a.result, a.card_id,
                json_extract(s.exercise,'$.content[' || json_extract(q.reply,'$.view.opening.index') || ']'),
                json_extract(s.exercise,'$.steps[' || json_extract(q.reply,'$.view.opening.index') || '].fen')
         FROM (SELECT rowid,run,action,reply FROM opening_session_receipt
               WHERE rowid>?1 AND rowid<=?2 {scope_filter} ORDER BY rowid LIMIT 16) q
         LEFT JOIN opening_session_run s ON s.id=q.run AND s.day>=?3
                         AND json_extract(s.exercise,'$.repertoire')=?4
                         AND json_extract(s.exercise,'$.color')=?5
         LEFT JOIN attempts a ON a.id=json_extract(q.reply,'$.view.opening.assessment')
                         AND s.id IS NOT NULL AND a.assessment_kind='review' AND a.result IS NOT NULL
         ORDER BY q.rowid",
    ))?;
    let mut rows = statement.query(rusqlite::params![after, page_end, floor, repertoire, color])?;
    let mut end = page_end;
    let mut output = Vec::new();
    while let Some(row) = rows.next()? {
        end = row.get(0)?;
        let Some(attempt) = row.get::<_, Option<i64>>(1)? else {
            continue;
        };
        let result = (|| -> Result<Option<PatternPlay>> {
            let Action::Play { movement, .. } = serde_json::from_str(&row.get::<_, String>(3)?)?
            else {
                return Ok(None);
            };
            let Ok(study::AnswerReceipt::Versioned { v1 }) =
                serde_json::from_str(&row.get::<_, String>(4)?)
            else {
                return Ok(None);
            };
            let AnswerAction::Play(accepted) = v1.action else {
                return Ok(None);
            };
            let (Some(content), Some(fen)) = (
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ) else {
                return Ok(None);
            };
            let issued: Content = serde_json::from_str(&content)?;
            let board = chess::position(&fen)?;
            let played = chess::uci(chess::parse_move(&board, &movement)?);
            if played != accepted
                || issued.card != row.get::<_, String>(5)?
                || chess::position_id(&board) != issued.position
                || issued.version.is_empty()
            {
                return Ok(None);
            }
            Ok(Some(PatternPlay {
                day: row.get(2)?,
                position: issued.position,
                fen,
                version: issued.version,
                answers: issued.answers,
                played,
                wrong: matches!(v1.rating, Rating::Again),
            }))
        })()?;
        if let Some(play) = result {
            output.push((attempt, play));
        }
    }
    Ok((end, output))
}

/// Read only the accepted decision at this revision. An automatic replay
/// shares the Accepted phase but has no learner or reveal action.
pub(crate) fn glyph_move(
    db: &Connection,
    run: i64,
    revision: i64,
) -> Result<Option<crate::chess::MoveContext>> {
    let Some(prior) = revision.checked_sub(1).filter(|value| *value >= 0) else {
        return Ok(None);
    };
    let row = db
        .query_row(
            "SELECT json_extract(reply,'$.view.opening.feedback'),action
         FROM opening_session_receipt WHERE run=?1 AND revision=?2
         AND json_extract(reply,'$.view.opening.phase') IN ('accepted','complete','correction')
         AND json_extract(action,'$.kind') IN ('play','reveal')",
            (run, prior),
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((Some(feedback), action)) = row else {
        return Ok(None);
    };
    #[derive(Deserialize)]
    struct SavedFeedback {
        before: String,
        moves: Vec<String>,
        shown: Option<String>,
    }
    let feedback: SavedFeedback = serde_json::from_str(&feedback)?;
    let played = match serde_json::from_str(&action)? {
        Action::Play { movement, .. } => Some(movement),
        _ => None,
    };
    Ok(feedback
        .moves
        .into_iter()
        .next()
        .or(feedback.shown)
        .map(|movement| crate::chess::MoveContext {
            fen: feedback.before,
            movement,
            played,
        }))
}

pub(crate) fn mistake_address(db: &Connection, step: &StepQuery) -> Result<Option<([String; 4], String)>> {
    let Some(run) = load(db)? else { return Ok(None) };
    let state = &run.state;
    if step.dataset != db::dataset(db)? || step.run != run.id || step.revision != state.revision
        || state.phase != Phase::Correction || !state.feedback.as_ref().is_some_and(|f| !f.correct) {
        return Ok(None);
    }
    // An accepted correction survives day and route changes. Its receipt
    // identifies the miss; the note owner checks the current published reply.
    let action: String = db.query_row(
        "SELECT action FROM opening_session_receipt WHERE run=?1 AND revision=?2",
        (run.id, state.revision - 1), |row| row.get(0))?;
    let Action::Play { movement, .. } = serde_json::from_str(&action)? else { return Ok(None) };
    let issued = &run.exercise.steps[state.index];
    let board = chess::position(&issued.fen)?;
    let movement = chess::uci(chess::parse_move(&board, &movement)?);
    if issued.answers.contains(&movement) { return Ok(None) }
    Ok(Some(([run.exercise.repertoire, run.exercise.color, chess::position_id(&board), movement], issued.fen.clone())))
}

/// The first accepted blind Play for a decision, including the ungraded
/// repertoire nudge. Read only the immutable issued content and receipts.
/// A second Play after nudge, Reveal, or guided correction never qualifies.
pub(crate) struct FirstGuess {
    pub occurrence: i64,
    pub day: String,
    pub repertoire: String,
    pub position: String,
    pub version: String,
    pub epoch: i64,
    pub expected: String,
    pub played: String,
}

pub(crate) fn guess_high_water(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(rowid),0) FROM opening_session_receipt",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn first_guesses(
    db: &Connection,
    after: i64,
    through: i64,
    floor: &str,
) -> Result<(i64, Vec<FirstGuess>)> {
    // A Play command can be receipted as Changed without ever being
    // validated or applied. Only the resulting nudge or settled feedback
    // proves that this first blind decision was actually played. Correct
    // contextual recalls settle without an assessment.
    let mut query = db.prepare_cached(
        "WITH page AS MATERIALIZED (
             SELECT rowid AS occurrence,run,revision,action,
                    CASE WHEN json_valid(reply) THEN reply END AS reply
             FROM opening_session_receipt
             WHERE rowid>?1 AND rowid<=?2 ORDER BY rowid LIMIT 16
         )
         SELECT q.occurrence,q.action,s.day,
            CASE WHEN json_valid(s.exercise) THEN json_extract(s.exercise,'$.repertoire') END,
            CASE WHEN json_valid(s.exercise) THEN json_extract(s.exercise,'$.content[' || q.idx || ']') END,
            CASE WHEN json_valid(s.exercise) THEN json_extract(s.exercise,'$.steps[' || q.idx || '].fen') END
         FROM (SELECT occurrence,run,revision,action,reply,
                   CASE WHEN typeof(json_extract(reply,'$.view.opening.index'))='integer'
                       AND json_extract(reply,'$.view.opening.index') BETWEEN 0 AND ?4
                     THEN json_extract(reply,'$.view.opening.index') END AS idx
               FROM page) q
         LEFT JOIN opening_session_receipt p ON p.run=q.run AND p.revision=q.revision-1
         LEFT JOIN opening_session_run s ON s.id=q.run AND s.day>=?3
           AND json_extract(CASE WHEN json_valid(q.action) THEN q.action END,'$.kind')='play'
           AND json_extract(q.reply,'$.view.opening.run')=q.run
           AND json_extract(q.reply,'$.view.opening.revision')=q.revision+1
           AND ((json_extract(q.reply,'$.view.opening.phase')='prompt'
             AND json_extract(q.reply,'$.view.opening.role') IN ('scheduled','recall')
             AND json_type(q.reply,'$.view.opening.repertoire_nudge')='true')
             OR (json_extract(q.reply,'$.view.opening.phase') IN ('accepted','complete','correction')
             AND json_type(q.reply,'$.view.opening.feedback.correct') IN ('true','false')
             AND json_extract(q.reply,'$.view.opening.feedback.before')=
                CASE WHEN json_valid(s.exercise) THEN json_extract(s.exercise,'$.steps[' || q.idx || '].fen') END))
           AND ((q.revision=0 AND q.idx=0)
              OR (json_extract(CASE WHEN json_valid(p.action) THEN p.action END,'$.kind')='advance'
              AND json_extract(CASE WHEN json_valid(p.reply) THEN p.reply END,'$.view.opening.phase')='prompt'
              AND json_extract(CASE WHEN json_valid(p.reply) THEN p.reply END,'$.view.opening.index')=q.idx
              AND json_extract(CASE WHEN json_valid(p.reply) THEN p.reply END,'$.view.opening.role') IN ('scheduled','recall')))
         ORDER BY q.occurrence")?;
    let mut rows = query.query((after, through, floor, chess::MAX_PLIES))?;
    let mut end = through;
    let mut guesses = Vec::new();
    while let Some(row) = rows.next()? {
        end = row.get(0)?;
        let (Ok(action), Ok(day), Ok(repertoire), Ok(content), Ok(fen)) = (
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3),
            row.get::<_, String>(4),
            row.get::<_, String>(5),
        ) else {
            continue;
        };
        let Ok(issued) = serde_json::from_str::<Content>(&content) else {
            continue;
        };
        let [expected] = issued.answers.as_slice() else {
            continue;
        };
        let Ok(Action::Play { movement, .. }) = serde_json::from_str(&action)
        else {
            continue;
        };
        let Ok(board) = chess::strict_position(&fen) else {
            continue;
        };
        let Ok(played) = chess::parse_move(&board, &movement) else {
            continue;
        };
        if !issued.introduced
            || issued.position != chess::position_id(&board)
            || issued.version.is_empty()
        {
            continue;
        }
        guesses.push(FirstGuess {
            occurrence: end,
            day,
            repertoire,
            position: issued.position,
            version: issued.version,
            epoch: issued.epoch,
            expected: expected.clone(),
            played: chess::uci(played),
        });
    }
    Ok((end, guesses))
}

pub(crate) fn analysis_decision(
    db: &Connection,
    id: i64,
    revision: i64,
) -> Result<study::AnalysisDecision> {
    // A receipt proves disclosure even after Leave has closed the run.
    let saved: Option<usize> = db
        .query_row(
            "SELECT json_extract(reply,'$.view.opening.index') FROM opening_session_receipt
         WHERE run=?1 AND revision=?2 AND json_extract(reply,'$.view.opening.phase')
         IN ('accepted','complete','correction')",
            (id, revision - 1),
            |r| r.get(0),
        )
        .optional()?;
    let index = match saved {
        Some(index) => index,
        // Teach discloses the current move before any receipt exists. Match the
        // exact prompt before reading its bounded exercise, including on resume.
        None => db
            .query_row(
                "SELECT json_extract(r.state,'$.index')
                 FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run
                 WHERE c.singleton=1 AND r.id=?1
                   AND json_extract(r.state,'$.revision')=?2
                   AND json_extract(r.state,'$.phase')='prompt'
                   AND json_extract(r.state,'$.role')='teach'",
                (id, revision),
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Conflict::Attempt)?,
    };
    let encoded: String = db.query_row(
        "SELECT exercise FROM opening_session_run WHERE id=?1 AND octet_length(exercise)<=?2",
        (id, MAX_EXERCISE_BYTES),
        |r| r.get(0),
    )?;
    let exercise: Exercise = serde_json::from_str(&encoded)?;
    let step = exercise.steps.get(index).ok_or(Conflict::Attempt)?;
    let mut route = exercise.analysis_arrival.unwrap_or_else(|| chess::Route {
        fen: exercise.steps[0].fen.clone(),
        moves: vec![],
    });
    for prior in &exercise.steps[..index] {
        route.moves.push(prior.movement.clone());
        route.moves.extend(prior.opponent.iter().cloned());
    }
    let ply = route.moves.len();
    ensure!(
        chess::fen(&chess::board_at(&route, ply)?) == step.fen,
        Conflict::Attempt
    );
    route.moves.push(step.movement.clone());
    let target = exercise
        .content
        .get(index)
        .and_then(Option::as_ref)
        .map(|c| {
            (
                c.card.clone(),
                crate::card_revision::opening_version(c.epoch, &c.version),
            )
        });
    Ok(study::AnalysisDecision {
        route,
        ply,
        color: exercise.color,
        target,
        repertoire: Some(exercise.repertoire),
    })
}

/// Inspect only the moves actually disclosed by this saved reply. A final
/// position alone is safe. The receipt and the issued run are immutable.
pub(crate) fn receipt_overlaps(
    db: &Connection,
    run: i64,
    reply: &Value,
    hidden: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<bool> {
    if hidden.is_empty() {
        return Ok(false);
    }
    let check = || {
        ensure!(!stopped(), ContextUnavailable);
        Ok(())
    };
    let protected = |fen: &Value| -> Result<bool> {
        check()?;
        let board = chess::position(fen.as_str().ok_or(ContextUnavailable)?)?;
        Ok(hidden.contains(&chess::position_id(&board)))
    };
    let view = &reply["view"];
    let line = &view["opening"];
    ensure!(line.is_object(), ContextUnavailable);
    let feedback = &line["feedback"];
    if !feedback.is_null() {
        // Includes Reveal, review_move and submitted Play, even when the
        // correction has no playback. Check the opponent reply separately.
        if protected(&feedback["before"])? {
            return Ok(true);
        }
        let moves: Vec<String> = serde_json::from_value(feedback["moves"].clone())?;
        ensure!(moves.len() <= 2, ContextUnavailable);
        let route = chess::Route {
            fen: feedback["before"]
                .as_str()
                .ok_or(ContextUnavailable)?
                .to_owned(),
            moves,
        };
        if chess::route_crosses_positions(&route, hidden, &check)? {
            return Ok(true);
        }
    }
    if (!line["guide"].is_null() || feedback.is_null() && !reply["action"]["movement"].is_null())
        && protected(&view["fen"])?
    {
        return Ok(true);
    }
    // Predecessor arrival used a single movement instead of a one-ply route.
    if !line["arrival"].is_null() && protected(&line["arrival"]["fen"])? {
        return Ok(true);
    }
    if !line["last_move"].is_null() {
        // Only the UCI arrow was saved on the reply. Recover its source
        // board from the addressed issued step, never from today's catalog.
        check()?;
        let index = line["index"].as_u64().ok_or(ContextUnavailable)?;
        let (fen, first): (String, Option<String>) = db.query_row(
            "SELECT CASE WHEN ?2=0 THEN json_extract(exercise,'$.analysis_arrival.fen')
                         ELSE json_extract(exercise,'$.steps[' || (?2-1) || '].fen') END,
                    CASE WHEN ?2>0 THEN json_extract(exercise,'$.steps[' || (?2-1) || '].movement') END
             FROM opening_session_run WHERE id=?1",
            (run, index),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut board = chess::position(&fen)?;
        if let Some(first) = first {
            check()?;
            let movement = chess::parse_move(&board, &first)?;
            board.play_unchecked(movement);
        }
        return Ok(hidden.contains(&chess::position_id(&board)));
    }
    Ok(false)
}
