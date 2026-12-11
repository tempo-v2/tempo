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
    study::{self, Activity, AnswerAction, Conflict, OpeningFeedback, OpeningLineView, Review},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_CONTEXT_BYTES: usize = 32768;
const MAX_EXERCISE_BYTES: usize = 1048576;
const MAX_REPERTOIRE_LABEL_BYTES: usize = 4096;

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
}

pub struct Applied {
    pub reply: Value,
    pub finished: Option<(i64, bool)>,
}

/// A Study transition carries values to the transaction coordinator, never a
/// capability to invoke Learning or Queue. The coordinator accepts the
/// assessment before finalization and settles the returned work in the same transaction.
pub enum Transition {
    Replay(Value),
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
    repertoire_label: Option<String>,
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

fn bounded_label(label: &str) -> Option<&str> {
    (label.len() <= MAX_REPERTOIRE_LABEL_BYTES && !label.trim().is_empty()).then_some(label)
}

fn decode_label(value: ValueRef<'_>) -> Option<String> {
    let ValueRef::Text(bytes) = value else {
        return None;
    };
    if bytes.len() > MAX_REPERTOIRE_LABEL_BYTES {
        return None;
    }
    bounded_label(std::str::from_utf8(bytes).ok()?).map(str::to_owned)
}

/// Interpret only the already parsed, saved prefix for this addressed card.
/// There is no repertoire scan and no source-specific routing policy here.
/// The authored route and addressed assessment positions. Queue policy and
/// pending work are intentionally absent from this value.
pub(crate) struct PassContent {
    pub line: String,
    pub version: String,
    pub route: chess::Route,
    pub targets: Vec<(usize, String)>,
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
    pass: Option<&PassContent>,
) -> Result<(Exercise, Option<chess::Route>, Option<String>)> {
    let row = db
        .query_row(
            "SELECT c.color,
             CASE WHEN octet_length(c.fen)<=?3 THEN c.fen END,
             c.position_id,c.repertoire_id,c.answer_version,
             CASE WHEN octet_length(c.answers)<=?2 THEN c.answers END,
             published.epoch, EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.id), published.study_label
         FROM active_cards c
         CROSS JOIN current_opening_catalog_reply published ON published.card=c.id
         WHERE c.id=?1 AND c.kind='opening'",
            (card, MAX_EXERCISE_BYTES, MAX_CONTEXT_BYTES),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, bool>(7)?,
                    decode_label(r.get_ref(8)?),
                ))
            },
        )
        .optional()?
        .ok_or(ContextUnavailable)?;
    let (color, fen, position, repertoire, version, answers, epoch, introduced, label) = row;
    let (route, terminal_movement, context_version) = if let Some(pass) = pass {
        let mut route = pass.route.clone();
        let terminal = route.moves.pop().ok_or(ContextUnavailable)?;
        (route, Some(terminal), pass.version.clone())
    } else {
        let context = singleton_context(db, card)?
            .and_then(|context| context.text)
            .ok_or(ContextUnavailable)?;
        let route = serde_json::from_str(&context).context(ContextUnavailable)?;
        (route, None, chess::id(&[&context]))
    };
    ensure!(route.moves.len() < chess::MAX_PLIES, ContextUnavailable);
    ensure!(
        matches!(color.as_str(), "white" | "black"),
        ContextUnavailable
    );
    let fen = fen.ok_or(ContextUnavailable)?;
    let answers = answers.ok_or(ContextUnavailable)?;
    let mut answer_budget = MAX_EXERCISE_BYTES - answers.len();
    let answers: Vec<String> = serde_json::from_str(&answers).context(ContextUnavailable)?;
    ensure!(
        !answers.is_empty() && !version.is_empty(),
        ContextUnavailable
    );
    let mut board = chess::position(&route.fen).context(ContextUnavailable)?;
    let mut steps: Vec<session::Step> = Vec::new();
    let mut prefix = crate::opening_study_branches::root(&board);
    let mut prefixes = Vec::new();
    let mut content = Vec::new();
    let mut arrival = None;
    for (ply, input) in route.moves.iter().enumerate() {
        let movement = chess::parse_move(&board, input).context(ContextUnavailable)?;
        let movement_text = chess::uci(movement);
        ensure!(&movement_text == input, ContextUnavailable);
        if chess::color_name(board.turn()) == color {
            let fact = read_content(
                db,
                &repertoire,
                &color,
                &chess::position_id(&board),
                answer_budget,
            )?
            .map(|(fact, bytes)| {
                answer_budget -= bytes;
                fact
            });
            let target = pass.and_then(|pass| pass.targets.iter().find(|(index, _)| *index == ply));
            if let Some((_, target)) = target {
                ensure!(
                    fact.as_ref()
                        .is_some_and(|f| f.card == *target && f.answers.contains(&movement_text)),
                    ContextUnavailable
                );
            }
            prefixes.push(prefix.clone());
            steps.push(session::Step {
                fen: chess::fen(&board),
                movement: movement_text,
                opponent: None,
                answers: fact.as_ref().map_or_else(Vec::new, |f| f.answers.clone()),
                introduced: fact.as_ref().is_some_and(|f| f.introduced),
                target: target.is_some(),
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
        prefix = crate::opening_study_branches::extend(&prefix, input);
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
    let movement = terminal_movement.unwrap_or_else(|| answers[0].clone());
    ensure!(answers.contains(&movement), ContextUnavailable);
    steps.push(session::Step {
        fen: chess::fen(&board),
        movement,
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
    prefixes.push(prefix);
    let prompts: Vec<_> = prefixes
        .iter()
        .zip(&steps)
        .enumerate()
        .filter(|(_, (_, step))| step.introduced && step.answers.contains(&step.movement))
        .map(|(index, (prefix, step))| (index, prefix.as_str(), step.movement.as_str()))
        .collect();
    let repertoire_retries =
        crate::opening_study_branches::issued_retries(db, &repertoire, &color, &prompts);
    Ok((
        Exercise {
            color,
            repertoire,
            context_version,
            source: pass.map(|pass| (pass.line.clone(), pass.version.clone())),
            steps,
            repertoire_retries,
            content,
        },
        arrival,
        label,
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
    // Hydration is fallible before any writes. A caller rollback also abandons
    // its selection ticket; missing context never becomes a direct-card test.
    let terminal = pass
        .as_ref()
        .and_then(|p| p.targets.last())
        .map_or(card, |(_, card)| card);
    let (mut exercise, arrival, repertoire_label) = hydrate(db, terminal, pass.as_ref())?;
    if let Some((line, version)) = &exercise.source {
        ensure!(source_current(db, line, version)?, ContextUnavailable);
    }
    let mut encoded = serde_json::to_string(&exercise)?;
    if encoded.len() > MAX_EXERCISE_BYTES && !exercise.repertoire_retries.is_empty() {
        exercise.repertoire_retries.clear();
        encoded = serde_json::to_string(&exercise)?;
    }
    ensure!(encoded.len() <= MAX_EXERCISE_BYTES, ContextUnavailable);
    let day = learning::day_at(now)?;
    let state = session::State::new(&exercise.steps[0], covered(db, &exercise, 0, &day)?);
    let attempt = insert_attempt(
        db,
        exercise
            .content
            .iter()
            .flatten()
            .find(|content| content.card == card)
            .ok_or(ContextUnavailable)?,
    )?;
    db.execute(
        "INSERT INTO opening_session_run(work,target,attempt,day,exercise,state,issued_repertoire_label)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        (work, card, attempt, &day, encoded, serde_json::to_string(&state)?, &repertoire_label),
    )?;
    let id = db.last_insert_rowid();
    if pass.is_some() {
        let content = exercise
            .content
            .iter()
            .flatten()
            .find(|c| c.card == card)
            .ok_or(ContextUnavailable)?;
        remember_pass_target(db, id, 0, content)?;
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
            repertoire_label,
        },
        arrival,
        false,
    )
}

fn load(db: &Connection, include_label: bool) -> Result<Option<Run>> {
    // Current and resumed Next use the stored label in the same addressed
    // run row. Actions do not read the presentation field.
    let sql = if include_label {
        "SELECT r.id,r.work,r.target,r.attempt,r.day,r.exercise,r.state,r.assessment,r.settled,r.issued_repertoire_label
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run WHERE c.singleton=1"
    } else {
        "SELECT r.id,r.work,r.target,r.attempt,r.day,r.exercise,r.state,r.assessment,r.settled,NULL
         FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run WHERE c.singleton=1"
    };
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
                decode_label(r.get_ref(9)?),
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
            repertoire_label,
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
                repertoire_label,
            })
        },
    )
    .transpose()
}

/// Refresh presentation for the addressed current run in the accepting rename transaction.
pub(crate) fn refresh_issued_repertoire_label(
    db: &Connection,
    repertoire: &str,
    color: &str,
    name: &str,
) -> Result<()> {
    ensure!(
        !db.is_autocommit(),
        "Opening label refresh requires the accepting transaction"
    );
    if repertoire.len() > 256 || !matches!(color, "white" | "black") {
        return Ok(());
    }
    db.execute(
        "UPDATE opening_session_run SET issued_repertoire_label=?3
         WHERE id=(SELECT run FROM opening_session_current WHERE singleton=1)
           AND json_extract(exercise,'$.repertoire')=?1 AND json_extract(exercise,'$.color')=?2
           AND issued_repertoire_label IS NOT ?3",
        (repertoire, color, bounded_label(name)),
    )?;
    Ok(())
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
                repertoire_label: run.repertoire_label,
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
    let Some(run) = load(db, false)? else {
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
    let Some(run) = load(db, false)? else {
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
    let mut issued = load(db, false)?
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

pub fn current(db: &Connection) -> Result<Option<Review>> {
    current_at(db, chrono::Utc::now().timestamp())
}

pub fn current_at(db: &Connection, now: i64) -> Result<Option<Review>> {
    let Some(mut run) = load(db, true)? else {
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

fn source_current(db: &Connection, line: &str, version: &str) -> Result<bool> {
    let route = db
        .query_row(
            "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
             FROM active_opening_routes WHERE id=?1",
            (line, MAX_CONTEXT_BYTES),
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(route.is_some_and(|route| chess::id(&[&route]) == version))
}

fn content_current(db: &Connection, run: &Run, index: usize) -> Result<bool> {
    if let Some((line, version)) = &run.exercise.source {
        return Ok(source_current(db, line, version)? && step_current(db, run, index)?);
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

pub(crate) fn next_target(db: &Connection, input: &Command, now: i64) -> Result<Option<String>> {
    if input.action.get("kind").and_then(Value::as_str) != Some("advance") {
        return Ok(None);
    }
    study::check_dataset(Some(&input.dataset), &db::dataset(db)?)?;
    if replay(db, input)?.is_some() {
        return Ok(None);
    }
    let Some(run) = load(db, false)? else {
        return Ok(None);
    };
    let next = run.state.index + 1;
    if run.id != input.run
        || run.state.revision != input.revision
        || run.state.phase != Phase::Accepted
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
    if let Some(reply) = replay(db, &input)? {
        return Ok(Transition::Replay(reply));
    }
    let mut run = load(db, false)?
        .filter(|run| run.id == input.run && run.state.revision == input.revision)
        .ok_or(Conflict::Attempt)?;
    let mut action: Action =
        serde_json::from_value(input.action.clone()).map_err(|_| Conflict::Attempt)?;
    let day = learning::day_at(now)?;
    let mut finished = None;
    let mut graded_play = false;
    let mut assessment = None;
    let next = run.state.index + usize::from(matches!(action, Action::Advance));
    let valid = matches!(action, Action::Leave)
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
        let next_covered = if matches!(action, Action::Advance) {
            covered(db, &run.exercise, next, &day)?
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
