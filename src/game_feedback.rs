//! Games' addressed feedback read and command, and the worker's sealed report.
use crate::{
    catalog::{self, REPERTOIRE_PAGE, Repertoire},
    chess, db,
    games::{
        self,
        miss_counts::{Mismatch, write_mismatch},
    },
    job_store::{self, Admission as RunnerAdmission, MAX_APPLY_ROWS},
    scanner::{self, REPERTOIRE_VERSION, RepertoireDecision, RepertoireOutcome},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub const MAX_REPORT_BYTES: usize = 256 * 1024;
const COMPARISON_APPLY_DECISIONS: usize = 4;
const MAX_DECISIONS: usize = chess::MAX_PLIES / 2;

#[derive(Debug)]
pub struct QueueFull;
impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The game comparison queue is full. Try again shortly.")
    }
}
impl std::error::Error for QueueFull {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Pair {
    pub game: String,
    pub repertoire: String,
}

#[derive(Deserialize)]
pub struct ChoicesQuery {
    pub dataset: String,
    #[serde(default)]
    pub after: String,
    pub selected: Option<String>,
}

#[derive(Serialize)]
pub struct Choices {
    game: String,
    learner_color: String,
    choices: Vec<Repertoire>,
    selected: Option<Repertoire>,
    more: bool,
}

pub fn choices(db: &mut Connection, game: String, input: ChoicesQuery) -> Result<Choices> {
    ensure!(
        input.after.len() <= 128 && input.selected.as_ref().is_none_or(|id| id.len() <= 128),
        "invalid repertoire cursor"
    );
    let snapshot = db.transaction()?;
    db::check_dataset(&snapshot, &input.dataset)?;
    let learner_color = games::learner_color(&snapshot, &game)?;
    let mut choices = catalog::repertoires_for_color(&snapshot, &learner_color, &input.after)?;
    let more = choices.len() > REPERTOIRE_PAGE;
    choices.truncate(REPERTOIRE_PAGE);
    let selected = input
        .selected
        .map(|id| catalog::repertoire(&snapshot, &id, &learner_color))
        .transpose()?
        .flatten();
    Ok(Choices {
        game,
        learner_color,
        choices,
        selected,
        more,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    NotCompared,
    Queued,
    Running,
    Failed,
    Complete,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct CompletedBasis {
    generation: i64,
    repertoire_revision: i64,
    comparator_version: i64,
}

#[derive(Serialize)]
pub struct Status {
    #[serde(flatten)]
    pair: Pair,
    learner_color: String,
    revision: i64,
    generation: Option<i64>,
    state: State,
    error: Option<String>,
    completed: Option<CompletedBasis>,
    current: bool,
    legacy_only: bool,
}

struct Work {
    job: i64,
    generation: i64,
    state: State,
    error: Option<String>,
    completed: Option<CompletedBasis>,
}

impl Work {
    fn active(&self) -> bool {
        matches!(self.state, State::Queued | State::Running)
    }

    fn current(&self, revision: i64) -> bool {
        self.completed.as_ref().is_some_and(|basis| {
            basis.repertoire_revision == revision && basis.comparator_version == REPERTOIRE_VERSION
        })
    }
}

fn work(db: &Connection, pair: &Pair) -> Result<Option<Work>> {
    let row = db
        .query_row(
            "SELECT job_id,generation,completed_generation,repertoire_revision,comparator_version
             FROM repertoire_feedback WHERE game_id=?1 AND repertoire_id=?2",
            (&pair.game, &pair.repertoire),
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(job, generation, completed, repertoire_revision, comparator_version)| {
            use job_store::ComparisonState;
            let (state, error) = job_store::comparison_state(db, job)?;
            let state = match state {
                ComparisonState::Queued => State::Queued,
                ComparisonState::Running => State::Running,
                ComparisonState::Failed => State::Failed,
                ComparisonState::Complete => State::Complete,
            };
            let completed = match (completed, repertoire_revision, comparator_version) {
                (Some(generation), Some(repertoire_revision), Some(comparator_version)) => {
                    Some(CompletedBasis {
                        generation,
                        repertoire_revision,
                        comparator_version,
                    })
                }
                (None, None, None) => None,
                _ => anyhow::bail!("incomplete comparison basis"),
            };
            Ok(Work {
                job,
                generation,
                state,
                error,
                completed,
            })
        },
    )
    .transpose()
}

fn status(
    db: &Connection,
    pair: Pair,
    color: String,
    revision: i64,
    work: Option<Work>,
) -> Result<Status> {
    let current = work.as_ref().is_some_and(|work| work.current(revision));
    let (generation, state, error, completed) = work
        .map_or((None, State::NotCompared, None, None), |w| {
            (Some(w.generation), w.state, w.error, w.completed)
        });
    let legacy_only = completed.is_none()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM mismatches
         WHERE game_id=?1 AND repertoire_id=?2 AND detector_version=1)",
            (&pair.game, &pair.repertoire),
            |row| row.get(0),
        )?;
    Ok(Status {
        pair,
        learner_color: color,
        revision,
        generation,
        state,
        error,
        completed,
        current,
        legacy_only,
    })
}

fn scope(db: &Connection, pair: &Pair) -> Result<(String, i64)> {
    let color = games::learner_color(db, &pair.game)?;
    catalog::existing_repertoire(db, &pair.repertoire, &color)?;
    Ok((
        color,
        catalog::authored_reply_revision(db, &pair.repertoire)?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub dataset: String,
    pub revision: i64,
    pub generation: Option<i64>,
}

pub fn request(
    db: &mut Connection,
    pair: Pair,
    request: Request,
    admission: &RunnerAdmission,
) -> Result<Status> {
    let tx = db.transaction_with_behavior(Immediate)?;
    db::check_dataset(&tx, &request.dataset)?;
    let (color, revision) = scope(&tx, &pair)?;
    let mut saved = work(&tx, &pair)?;
    if request.revision == revision
        && request.generation == saved.as_ref().map(|work| work.generation)
        && !saved
            .as_ref()
            .is_some_and(|work| work.active() || work.current(revision))
    {
        admission.check()?;
        enqueue(&tx, &pair, saved.as_ref())?.context(QueueFull)?;
        saved = work(&tx, &pair)?;
    }
    let view = status(&tx, pair, color, revision, saved)?;
    tx.commit()?;
    Ok(view)
}

fn enqueue(tx: &Transaction<'_>, pair: &Pair, saved: Option<&Work>) -> Result<Option<i64>> {
    if !job_store::comparison_capacity(tx)? {
        return Ok(None);
    }
    let generation = match saved {
        Some(saved) => {
            let resumes = saved.state == State::Failed && !tx.query_row(
                "SELECT checkpoint_damaged FROM repertoire_feedback WHERE job_id=?1",
                [saved.job],
                |row| row.get::<_, bool>(0),
            )?;
            // Resuming keeps the admitted revision, even when there is no seal yet.
            let new_version = (!resumes).then_some(REPERTOIRE_VERSION);
            if !job_store::retry_comparison(tx, saved.job, new_version)? {
                return Ok(None);
            }
            if resumes {
                return Ok(Some(saved.generation));
            }
            tx.query_row(
                "UPDATE repertoire_feedback SET generation=generation+1,checkpoint_damaged=0
                 WHERE job_id=?1 RETURNING generation",
                [saved.job],
                |row| row.get(0),
            )?
        }
        None => {
            let Some(job) = job_store::enqueue_comparison(tx, REPERTOIRE_VERSION)? else {
                return Ok(None);
            };
            tx.execute(
                "INSERT INTO repertoire_feedback(game_id,repertoire_id,job_id,generation)
                 VALUES (?1,?2,?3,1)",
                params![pair.game, pair.repertoire, job],
            )?;
            1
        }
    };
    Ok(Some(generation))
}

/// A feeder can join exact durable work or cheaply reuse a current result.
pub enum Admission {
    Current,
    Wait(i64),
    Full,
}

pub fn feed(tx: &Transaction<'_>, pair: &Pair) -> Result<Admission> {
    let (_, revision) = scope(tx, pair)?;
    let saved = work(tx, pair)?;
    if let Some(saved) = &saved {
        if saved.current(revision) {
            return Ok(Admission::Current);
        }
        if saved.active() {
            return Ok(Admission::Wait(saved.generation));
        }
    }
    Ok(match enqueue(tx, pair, saved.as_ref())? {
        Some(generation) => Admission::Wait(generation),
        None => Admission::Full,
    })
}

pub fn feed_settled(db: &Transaction<'_>, pair: &Pair, generation: i64) -> Result<bool> {
    let saved = work(db, pair)?.context("missing accepted comparison")?;
    if saved
        .completed
        .as_ref()
        .is_some_and(|basis| basis.generation >= generation)
    {
        return Ok(true);
    }
    ensure!(
        saved.state != State::Failed,
        "Repertoire comparison failed: {}",
        saved.error.as_deref().unwrap_or("retry the comparison.")
    );
    ensure!(saved.active(), "comparison completed without a report");
    Ok(false)
}

#[derive(Deserialize)]
pub struct ReadQuery {
    pub dataset: String,
    pub known_result: Option<i64>,
}

#[derive(Serialize)]
pub struct View {
    #[serde(flatten)]
    status: Status,
    report: Option<Report>,
}

pub fn read(
    snapshot: &Transaction<'_>,
    withheld: &[String],
    pair: Pair,
    input: ReadQuery,
) -> Result<View> {
    db::check_dataset(snapshot, &input.dataset)?;
    let (color, revision) = scope(snapshot, &pair)?;
    let saved = work(snapshot, &pair)?;
    let status = status(snapshot, pair, color, revision, saved)?;
    let known = status.completed.as_ref().is_some_and(|basis| input.known_result == Some(basis.generation));
    let report = status
        .completed
        .as_ref()
        .filter(|_| !known || !withheld.is_empty())
        .map(|_| -> Result<Report> {
            let bytes: Vec<u8> = snapshot.query_row(
                "SELECT report FROM repertoire_feedback WHERE game_id=?1 AND repertoire_id=?2",
                (&status.pair.game, &status.pair.repertoire),
                |row| row.get(0),
            )?;
            Ok(serde_json::from_slice(&bytes)?)
        })
        .transpose()?;
    if let Some(report) = &report {
        ensure!(
            !report.decisions.iter().any(|decision| {
                !matches!(decision.outcome, RepertoireOutcome::Unassessed { .. })
                    && withheld.contains(&decision.position)
            }),
            crate::opening_disclosure::OpeningAnswerWithheld
        );
    }
    Ok(View { status, report: report.filter(|_| !known) })
}

#[derive(Serialize, Deserialize)]
pub struct Report {
    #[serde(flatten)]
    pair: Pair,
    learner_color: String,
    repertoire_revision: i64,
    comparator_version: i64,
    followed: usize,
    differed: usize,
    unassessed: usize,
    decisions: Vec<RepertoireDecision>,
}

pub(crate) fn supports_report_version(version: i64) -> bool {
    version == scanner::REPERTOIRE_V2
}

pub fn prepare(db: &Connection, pair: Pair, version: i64, deadline: Instant) -> Result<Vec<u8>> {
    ensure!(
        supports_report_version(version),
        "unsupported repertoire comparator version"
    );
    let snapshot = db.unchecked_transaction()?;
    let (learner_color, repertoire_revision) = scope(&snapshot, &pair)?;
    let game = games::read(&snapshot, &pair.game)?;
    let mut report = Report {
        pair,
        learner_color,
        repertoire_revision,
        comparator_version: version,
        followed: 0,
        differed: 0,
        unassessed: 0,
        decisions: Vec::new(),
    };
    for decision in scanner::decisions(&game.mainline, game.learner)? {
        ensure!(Instant::now() < deadline, "Games turn timed out.");
        let reply = catalog::comparison_reply_at(
            &snapshot,
            &decision.position,
            &report.pair.repertoire,
            &report.learner_color,
        )?;
        let comparison = scanner::compare(&decision, reply);
        match comparison.outcome {
            RepertoireOutcome::Followed { .. } => report.followed += 1,
            RepertoireOutcome::Differed { .. } => report.differed += 1,
            RepertoireOutcome::Unassessed { .. } => report.unassessed += 1,
        }
        report.decisions.push(comparison);
    }
    snapshot.commit()?;
    let bytes = serde_json::to_vec(&report)?;
    ensure!(
        report.decisions.len() <= MAX_DECISIONS && bytes.len() <= MAX_REPORT_BYTES,
        "repertoire comparison exceeds its report limit"
    );
    Ok(bytes)
}

pub struct Claim {
    pub pair: Pair,
    pub generation: i64,
}

pub fn claim(db: &Connection, job: i64) -> Result<Claim> {
    Ok(db.query_row(
        "SELECT game_id,repertoire_id,generation FROM repertoire_feedback WHERE job_id=?1",
        [job],
        |row| {
            Ok(Claim {
                pair: Pair {
                    game: row.get(0)?,
                    repertoire: row.get(1)?,
                },
                generation: row.get(2)?,
            })
        },
    )?)
}

pub struct Batch {
    claim: Claim,
    job: i64,
    file: String,
    before: usize,
    through: usize,
    bytes: Vec<u8>,
    report: Report,
    prefixes: games::miss_counts::Prefixes,
}

#[derive(Debug)]
pub(crate) struct DamagedCheckpoint(anyhow::Error);

impl std::fmt::Display for DamagedCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for DamagedCheckpoint {}

fn validate_report(bytes: &[u8], claim: &Claim, version: i64, before: usize) -> Result<Report> {
    ensure!(bytes.len() <= MAX_REPORT_BYTES, "invalid comparison file size");
    let report: Report = serde_json::from_slice(bytes).context("invalid saved comparison")?;
    ensure!(
        supports_report_version(version)
            && report.comparator_version == version
            && report.pair.game == claim.pair.game
            && report.pair.repertoire == claim.pair.repertoire
            && report.decisions.len() <= MAX_DECISIONS
            && before <= report.decisions.len()
            && report.decisions.iter().all(|row| row.ply < chess::MAX_PLIES)
            && report.decisions.windows(2).all(|pair| pair[0].ply < pair[1].ply),
        "invalid saved comparison basis"
    );
    let (mut followed, mut differed, mut unassessed) = (0, 0, 0);
    for decision in &report.decisions {
        match decision.outcome {
            RepertoireOutcome::Followed { .. } => followed += 1,
            RepertoireOutcome::Differed { .. } => differed += 1,
            RepertoireOutcome::Unassessed { .. } => unassessed += 1,
        }
    }
    ensure!(
        (followed, differed, unassessed) == (report.followed, report.differed, report.unassessed),
        "invalid saved comparison counts"
    );
    Ok(report)
}

impl Batch {
    pub fn decode(
        db: &Connection,
        job: i64,
        claim: Claim,
        version: i64,
        file: String,
        before: usize,
        bytes: Vec<u8>,
    ) -> Result<Self> {
        let report = validate_report(&bytes, &claim, version, before).map_err(DamagedCheckpoint)?;
        let through = (before + COMPARISON_APPLY_DECISIONS).min(report.decisions.len());
        let prefixes = games::miss_counts::prefixes(
            db,
            &claim.pair.game,
            report.comparator_version,
            report.decisions[before..through].iter().filter_map(|d| {
                matches!(d.outcome, RepertoireOutcome::Differed { .. }).then_some(d.ply)
            }),
        )?;
        Ok(Batch {
            prefixes,
            job,
            claim,
            file,
            before,
            through,
            bytes,
            report,
        })
    }

    pub fn finished(&self) -> bool {
        self.through == self.report.decisions.len()
    }
}

#[cfg(test)]
pub fn apply(db: &mut Connection, batch: &Batch) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    apply_in(&tx, batch)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn apply_in(tx: &Transaction<'_>, batch: &Batch) -> Result<()> {
    let before = tx.total_changes();
    let finished = batch.finished();
    let version = batch.report.comparator_version;
    let generation: i64 = tx.query_row(
        "SELECT generation FROM repertoire_feedback WHERE job_id=?1",
        [batch.job],
        |row| row.get(0),
    )?;
    ensure!(generation == batch.claim.generation, "comparison checkpoint changed");
    job_store::advance_comparison(
        tx,
        job_store::ComparisonCheckpoint {
            job: batch.job,
            game: &batch.claim.pair.game,
            file: &batch.file,
            before: batch.before,
            next: (!finished).then_some(batch.through),
            version,
        },
    )?;
    for decision in &batch.report.decisions[batch.before..batch.through] {
        if let RepertoireOutcome::Differed { answer_version, .. } = &decision.outcome {
            write_mismatch(
                tx,
                Mismatch {
                    game: &batch.claim.pair.game,
                    ply: decision.ply,
                    position: &decision.position,
                    repertoire: &batch.claim.pair.repertoire,
                    answer_version,
                    played: &decision.played.uci,
                    detector_version: version,
                },
                &batch.prefixes,
            )?;
        }
    }
    if finished {
        let changed = tx.execute(
            "UPDATE repertoire_feedback SET completed_generation=?2,repertoire_revision=?3,
                    comparator_version=?4,report=?5
             WHERE job_id=?1 AND generation=?2",
            params![
                batch.job,
                batch.claim.generation,
                batch.report.repertoire_revision,
                version,
                batch.bytes
            ],
        )?;
        ensure!(changed == 1, "comparison work changed");
    } else {
        job_store::yield_turn(tx, batch.job, None, 0)?;
    }
    ensure!(
        tx.total_changes() - before <= MAX_APPLY_ROWS,
        "comparison apply exceeds row budget"
    );
    Ok(())
}

/// Settle the damaged generation before a retry can start a replacement.
/// Prior completed reports and accepted mismatch observations remain available.
pub(crate) fn fail_damaged_checkpoint(tx: &Transaction<'_>, job: i64, generation: i64, file: &str) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE repertoire_feedback SET checkpoint_damaged=1 WHERE job_id=?1 AND generation=?2",
            (job, generation),
        )? == 1,
        "comparison generation changed"
    );
    job_store::fail_damaged_comparison(tx, job, file)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;

/// Completed comparison identity and the exact learner scope for external assessment.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MissBasis {
    pub report_generation: i64,
    pub comparator_version: i64,
    pub repertoire_revision: i64,
}

#[derive(Serialize)]
pub struct MissDecision {
    pub position: String,
    pub expected_uci: String,
    pub answer_version: String,
    pub occurrences: Vec<MissOccurrence>,
}

#[derive(Serialize)]
pub struct MissOccurrence {
    pub ply: usize,
    pub played_uci: String,
}

#[derive(Debug)]
pub enum MissError {
    InvalidScope,
    StaleReport,
    InvalidDecision,
}

impl std::fmt::Display for MissError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidScope => "The game or selected same-color repertoire is unavailable.",
            Self::StaleReport => {
                "Prepare with the current completed comparison for this game and repertoire."
            }
            Self::InvalidDecision => {
                "Select a differing learner decision and all its occurrences at that position."
            }
        })
    }
}
impl std::error::Error for MissError {}

pub fn check_miss_basis(db: &Connection, pair: &Pair, expected: MissBasis) -> Result<String> {
    let color = games::archived_learner_color(db, &pair.game)?.ok_or(MissError::InvalidScope)?;
    if let Err(error) = catalog::existing_repertoire(db, &pair.repertoire, &color) {
        if error.is::<catalog::MissingRepertoire>() {
            return Err(MissError::InvalidScope.into());
        }
        return Err(error);
    }
    let revision = catalog::authored_reply_revision(db, &pair.repertoire)?;
    let current = db
        .query_row(
            "SELECT completed_generation,repertoire_revision,comparator_version
         FROM repertoire_feedback WHERE game_id=?1 AND repertoire_id=?2
         AND completed_generation IS NOT NULL",
            (&pair.game, &pair.repertoire),
            |r| {
                Ok(MissBasis {
                    report_generation: r.get(0)?,
                    repertoire_revision: r.get(1)?,
                    comparator_version: r.get(2)?,
                })
            },
        )
        .optional()?;
    ensure!(
        current == Some(expected)
            && expected.repertoire_revision == revision
            && expected.comparator_version == REPERTOIRE_VERSION,
        MissError::StaleReport
    );
    Ok(color)
}

pub fn miss_decision(
    db: &Connection,
    pair: &Pair,
    basis: MissBasis,
    position: &str,
    plies: &[usize],
) -> Result<(String, MissDecision)> {
    let color = check_miss_basis(db, pair, basis)?;
    let bytes: Vec<u8> = db
        .query_row(
            "SELECT report FROM repertoire_feedback WHERE game_id=?1 AND repertoire_id=?2
         AND length(CAST(report AS BLOB))<=?3",
            params![pair.game, pair.repertoire, MAX_REPORT_BYTES],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(MissError::StaleReport)?;
    let report: Report = serde_json::from_slice(&bytes)?;
    ensure!(
        report.pair.game == pair.game
            && report.pair.repertoire == pair.repertoire
            && report.learner_color == color
            && report.repertoire_revision == basis.repertoire_revision
            && report.comparator_version == basis.comparator_version
            && report.decisions.len() <= MAX_DECISIONS,
        MissError::StaleReport
    );
    let mut reply: Option<(String, String)> = None;
    let mut occurrences = Vec::new();
    for decision in report
        .decisions
        .into_iter()
        .filter(|d| d.position == position)
    {
        if let RepertoireOutcome::Differed {
            expected,
            answer_version,
        } = decision.outcome
        {
            let current = (expected.uci, answer_version);
            ensure!(
                reply.as_ref().is_none_or(|original| original == &current),
                MissError::InvalidDecision
            );
            reply = Some(current);
            occurrences.push(MissOccurrence {
                ply: decision.ply,
                played_uci: decision.played.uci,
            });
        }
    }
    let (expected_uci, answer_version) = reply.ok_or(MissError::InvalidDecision)?;
    occurrences.sort_by_key(|entry| entry.ply);
    ensure!(
        occurrences
            .iter()
            .map(|entry| entry.ply)
            .eq(plies.iter().copied()),
        MissError::InvalidDecision
    );
    Ok((
        color,
        MissDecision {
            position: position.to_owned(),
            expected_uci,
            answer_version,
            occurrences,
        },
    ))
}
