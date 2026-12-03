//! Publish or retire one addressed game finding through Tempo's catalog writer.
use crate::{
    catalog::{self, GameTacticQualification},
    chess, db,
    full_line::{Branch, PublishedExercise},
    full_line_store, queue_store,
    tactic_qualification::{self, Decision, Evidence, Score},
    tactic_worker_protocol::{Failure, FindingKind, Side, Work},
    writer::Unavailable,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct InvalidEvidence(anyhow::Error);

impl std::fmt::Display for InvalidEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for InvalidEvidence {}

struct Candidate {
    work: Work,
    position: String,
    played: String,
    roots: Vec<String>,
    forks: Vec<chess::forks::ForkRoot>,
    result: Option<String>,
}

fn table(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::Capture => "capture_qualification",
        FindingKind::Fork => "fork_findings",
    }
}

fn candidate(
    db: &Connection,
    kind: FindingKind,
    game: &str,
    ply: usize,
) -> Result<Option<Candidate>> {
    let sql = match kind {
        FindingKind::Capture =>
            "SELECT m.detector_version,q.policy_version,coalesce(m.fen,a.fen),m.position_id,m.played_move,m.captures,q.outcome
             FROM capture_qualification q JOIN missed_captures m USING(game_id,ply,detector_version)
             LEFT JOIN archived_capture_positions a USING(game_id,ply,detector_version)
             WHERE q.game_id=?1 AND q.ply=?2",
        FindingKind::Fork =>
            "SELECT detector_version,1,fen,position_id,played_move,roots,outcome
             FROM fork_findings WHERE game_id=?1 AND ply=?2",
    };
    let row = db
        .query_row(sql, params![game, ply], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })
        .optional()?;
    let Some((version, policy, fen, position, played, payload, result)) = row else {
        return Ok(None);
    };
    let fen = fen.ok_or_else(|| anyhow::anyhow!("Missing archived tactic position"))?;
    let dataset = db::dataset(db)?;
    let version = version.to_string();
    let policy = policy.to_string();
    let ordinal = ply.to_string();
    let identity = [
        &*dataset, game, &ordinal, &version, &policy, &fen, &position, &played, &payload,
    ];
    let (token, roots, forks) = match kind {
        FindingKind::Capture => (
            chess::id(&identity),
            serde_json::from_str(&payload)?,
            Vec::new(),
        ),
        FindingKind::Fork => {
            let forks: Vec<chess::forks::ForkRoot> = serde_json::from_str(&payload)?;
            let roots = forks.iter().map(|root| root.movement.clone()).collect();
            let mut identity = identity.to_vec();
            identity.push("fork");
            (chess::id(&identity), roots, forks)
        }
    };
    Ok(Some(Candidate {
        work: Work {
            kind,
            game: game.to_owned(),
            ply,
            token,
            fen,
            depth: tactic_qualification::DEPTH,
        },
        position,
        played,
        roots,
        forks,
        result,
    }))
}

pub fn next(db: &Connection, now: i64) -> Result<Option<Work>> {
    let head = |kind| -> Result<Option<(i64, String, usize)>> {
        Ok(db
            .query_row(
                &format!(
                    "SELECT retry_at,game_id,ply FROM {} WHERE outcome IS NULL AND retry_at<=?1
             ORDER BY retry_at,game_id,ply LIMIT 1",
                    table(kind)
                ),
                [now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    };
    let capture = head(FindingKind::Capture)?;
    let fork = head(FindingKind::Fork)?;
    let (kind, key) = match (capture, fork) {
        (Some(capture), Some(fork)) if fork < capture => (FindingKind::Fork, fork),
        (Some(capture), _) => (FindingKind::Capture, capture),
        (None, Some(fork)) => (FindingKind::Fork, fork),
        (None, None) => return Ok(None),
    };
    Ok(candidate(db, kind, &key.1, key.2)?.map(|candidate| candidate.work))
}

#[derive(Debug)]
pub struct StaleWork;
impl std::fmt::Display for StaleWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unknown or stale tactic work")
    }
}
impl std::error::Error for StaleWork {}

fn addressed(db: &Connection, work: &Work) -> Result<Candidate> {
    let candidate = candidate(db, work.kind, &work.game, work.ply)?.ok_or(StaleWork)?;
    ensure!(
        work.token == candidate.work.token
            && work.fen == candidate.work.fen
            && work.depth == candidate.work.depth,
        StaleWork
    );
    Ok(candidate)
}

// Qualification applies use the service writer without its ordinary SQLite lock wait.
fn apply_before<T>(
    db: &mut Connection,
    deadline: Instant,
    apply: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    ensure!(Instant::now() < deadline, Unavailable);
    let wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    let result = (|| {
        ensure!(Instant::now() < deadline, Unavailable);
        let tx = db.transaction_with_behavior(Immediate)?;
        tx.progress_handler(100, Some(move || Instant::now() >= deadline));
        let outcome = apply(&tx);
        // Leave rollback and a started commit free to complete.
        tx.progress_handler(0, None::<fn() -> bool>);
        ensure!(Instant::now() < deadline, Unavailable);
        let outcome = outcome?;
        tx.commit()?;
        Ok(outcome)
    })();
    db.busy_timeout(Duration::from_millis(wait))?;
    result
}

pub fn retry(
    db: &mut Connection,
    work: &Work,
    error: Failure,
    now: i64,
    deadline: Instant,
) -> Result<()> {
    apply_before(db, deadline, |tx| record_retry(tx, work, error, now))
}

fn record_retry(tx: &Transaction<'_>, work: &Work, error: Failure, now: i64) -> Result<()> {
    let candidate = addressed(tx, work)?;
    if candidate.result.is_none() {
        tx.execute(
            &format!(
                "UPDATE {}
             SET retry_at=?3+min(3600,60*(1<<min(failures,6))),failures=failures+1,last_error=?4
             WHERE game_id=?1 AND ply=?2 AND outcome IS NULL AND retry_at<=?3",
                table(work.kind)
            ),
            params![
                work.game,
                work.ply,
                now,
                serde_json::to_value(error)?.as_str()
            ],
        )?;
    }
    Ok(())
}

pub(crate) enum PreparedFork {
    Unproved,
    Lesson {
        solution: PublishedExercise,
        label: &'static str,
        played_accepted: bool,
    },
}

pub(crate) fn prepare_fork_submission(
    db: &Connection,
    work: &Work,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<Option<PreparedFork>> {
    if work.kind != FindingKind::Fork {
        return Ok(None);
    }
    let candidate = addressed(db, work)?;
    if candidate.result.is_some() || catalog::occupied_game_tactic(db, &work.game, work.ply)? {
        return Ok(None);
    }
    let board = checked_position(&work.fen, &candidate.position, &candidate.played)?;
    let Decision::Unique(best) = tactic_qualification::qualify(&board, &candidate.roots, evidence)
        .map_err(InvalidEvidence)?
    else {
        return Ok(None);
    };
    if best == candidate.played {
        return Ok(None);
    }
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    let proof = fork_lesson(
        &card,
        &board,
        &candidate.forks,
        evidence,
        best,
        &candidate.played,
        deadline,
    );
    ensure!(Instant::now() < deadline, Unavailable);
    match proof {
        Ok((solution, label, played_accepted)) => Ok(Some(PreparedFork::Lesson {
            solution,
            label,
            played_accepted,
        })),
        Err(error) if error.is::<UnprovedForkPayoff>() => Ok(Some(PreparedFork::Unproved)),
        Err(error) => Err(InvalidEvidence(error).into()),
    }
}

#[cfg(test)]
pub fn submit(
    db: &mut Connection,
    work: &Work,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<String> {
    let prepared = prepare_fork_submission(db, work, evidence, deadline)?;
    submit_prepared(db, work, evidence, prepared, deadline)
}

pub(crate) fn submit_prepared(
    db: &mut Connection,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<PreparedFork>,
    deadline: Instant,
) -> Result<String> {
    apply_before(db, deadline, |tx| publish(tx, work, evidence, prepared))
}

fn publish(
    tx: &Transaction<'_>,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<PreparedFork>,
) -> Result<String> {
    let candidate = addressed(tx, work)?;
    if let Some(result) = candidate.result {
        return Ok(result);
    }
    let board = checked_position(&work.fen, &candidate.position, &candidate.played)?;
    let decision = tactic_qualification::qualify(&board, &candidate.roots, evidence)
        .map_err(InvalidEvidence)?;
    let before = tx.total_changes();
    let verified_move = match decision {
        Decision::Unique(best) => Some(best),
        _ => None,
    };
    let answer = verified_move.filter(|&best| best != candidate.played);
    let (outcome, removed) = match work.kind {
        FindingKind::Fork => (
            match answer {
                Some(_) => {
                    if catalog::occupied_game_tactic(tx, &work.game, work.ply)? {
                        "kept"
                    } else {
                        match prepared.ok_or(StaleWork)? {
                            PreparedFork::Unproved
                            | PreparedFork::Lesson {
                                played_accepted: true,
                                ..
                            } => "kept",
                            PreparedFork::Lesson {
                                solution,
                                label,
                                played_accepted: false,
                            } => {
                                if catalog::discover_game_tactic(
                                    tx,
                                    &work.game,
                                    work.ply,
                                    &candidate.played,
                                    &solution,
                                    label,
                                )? {
                                    "published"
                                } else {
                                    "kept"
                                }
                            }
                        }
                    }
                }
                None => rejection(decision),
            },
            false,
        ),
        FindingKind::Capture => apply_capture(tx, work, &candidate, decision, answer)?,
    };
    let encoded = serde_json::to_string(evidence)?;
    if work.kind == FindingKind::Capture {
        tx.execute(
            "UPDATE capture_qualification SET outcome=?3,evidence=?4,last_error=NULL,removed_card=?5
             WHERE game_id=?1 AND ply=?2",
            params![work.game, work.ply, outcome, encoded, removed],
        )?;
    } else {
        tx.execute(
            "UPDATE fork_findings SET outcome=?3,evidence=?4,last_error=NULL,verified_move=?5
             WHERE game_id=?1 AND ply=?2",
            params![work.game, work.ply, outcome, encoded, verified_move],
        )?;
        if let Some(movement) = better_capture(&board, &candidate.played, decision)? {
            store_better_capture(tx, &work.game, work.ply, movement)?;
        }
    }
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        "Tactic qualification exceeds its transaction row budget"
    );
    Ok(outcome.to_owned())
}

fn sound_alternative(best: Score, alternative: Score, side: Side) -> bool {
    match (best, alternative) {
        (Score::Centipawns { white: best }, Score::Centipawns { white: alternative }) => {
            i64::from(best).abs_diff(i64::from(alternative)) <= 150
        }
        (
            Score::Mate { winner: best, .. },
            Score::Mate {
                winner: alternative,
                ..
            },
        ) => best == side && alternative == side,
        _ => false,
    }
}

#[derive(Debug)]
struct UnprovedForkPayoff;

impl std::fmt::Display for UnprovedForkPayoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No connected material-winning or mating continuation was proved")
    }
}
impl std::error::Error for UnprovedForkPayoff {}

fn fork_lesson(
    card: &str,
    board: &Chess,
    forks: &[chess::forks::ForkRoot],
    evidence: &Evidence,
    best: &str,
    played: &str,
    deadline: Instant,
) -> Result<(PublishedExercise, &'static str, bool)> {
    let Evidence::Evaluated { lines, .. } = evidence else {
        anyhow::bail!("Fork requires complete scored roots");
    };
    let top = lines
        .first()
        .filter(|line| line.first_move == best)
        .ok_or_else(|| anyhow::anyhow!("Missing the qualified fork root"))?;
    let best_root = forks
        .iter()
        .find(|fork| fork.movement == best)
        .ok_or_else(|| anyhow::anyhow!("Qualified fork is absent from the detector result"))?;
    let baseline = chess::forks::payoff(board, best_root, deadline)?;
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    let mut solutions: Vec<_> = baseline
        .map(|payoff| (payoff, best_root.piece.label()))
        .into_iter()
        .collect();
    for line in lines
        .iter()
        .skip(1)
        .filter(|line| sound_alternative(top.score, line.score, side))
    {
        ensure!(Instant::now() < deadline, "Fork lesson timed out");
        if let Some(root) = forks.iter().find(|fork| fork.movement == line.first_move) {
            if let Some(payoff) =
                chess::forks::payoff(board, root, deadline)?.filter(|line| line.clean)
            {
                solutions.push((payoff, root.piece.label()));
            }
        }
    }
    let best_gain = solutions
        .iter()
        .map(|(line, _)| line.gain)
        .max()
        .unwrap_or(0);
    for line in lines
        .iter()
        .skip(1)
        .filter(|line| sound_alternative(top.score, line.score, side))
    {
        ensure!(Instant::now() < deadline, "Fork lesson timed out");
        if solutions
            .iter()
            .any(|(payoff, _)| payoff.movements[0] == line.first_move)
        {
            continue;
        }
        if let Some(capture) = chess::forks::clean_capture(board, &line.first_move)?
            .filter(|payoff| payoff.gain >= best_gain)
        {
            solutions.push((capture, "Winning capture"));
        }
    }
    solutions.sort_by_key(|(line, _)| {
        (
            line.movements.len(),
            !line.clean,
            std::cmp::Reverse(line.gain),
        )
    });
    let (preferred, label) = solutions.first().ok_or(UnprovedForkPayoff)?;
    let route = chess::Route {
        fen: chess::fen(board),
        moves: preferred.movements.clone(),
    };
    let label = *label;
    let played_accepted = solutions
        .iter()
        .any(|(payoff, _)| payoff.movements[0] == played);
    let branches = solutions
        .into_iter()
        .map(|(payoff, _)| Branch {
            moves: payoff.movements,
            endings: payoff.endings,
        })
        .collect();
    let exercise = PublishedExercise::from_source("exercise", card, "1".to_owned(), route)?
        .with_branches(branches)?;
    Ok((exercise, label, played_accepted))
}

/// Publish proved routes and withdraw unproved cards through Catalog's
/// availability transition. Original rows and issued reviews remain addressable.
pub(crate) fn upgrade_fork_solutions(tx: &Transaction<'_>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(100);
    let mut q = tx.prepare(
        "SELECT t.id,t.route,c.fen,c.position_id,c.played_move,
                q.fen,q.position_id,q.played_move,q.verified_move,q.roots,q.evidence
         FROM tactics t JOIN cards c ON c.id=t.id
         LEFT JOIN fork_findings q ON q.game_id=t.game_id AND q.ply=t.game_ply AND q.outcome='published'
         WHERE t.game_discovery=1 AND t.retired=0 AND c.quarantined=0 ORDER BY t.id",
    )?;
    let mut rows = q.query([])?;
    let mut retired = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, Unavailable);
        let id: String = row.get(0)?;
        let saved: chess::Route = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let fen: String = row.get(2)?;
        let position: String = row.get(3)?;
        let played: String = row.get(4)?;
        let best: String = row.get(8)?;
        ensure!(
            fen == row.get::<_, String>(5)?
                && position == row.get::<_, String>(6)?
                && played == row.get::<_, String>(7)?
                && saved.fen == fen
                && saved.moves.first() == Some(&best),
            "Saved fork does not match its qualified occurrence: {id}",
        );
        let forks: Vec<chess::forks::ForkRoot> = serde_json::from_str(&row.get::<_, String>(9)?)?;
        let evidence = serde_json::from_str(&row.get::<_, String>(10)?)?;
        let board = checked_position(&fen, &position, &played)?;
        let candidates: Vec<_> = forks.iter().map(|fork| fork.movement.clone()).collect();
        ensure!(
            tactic_qualification::qualify(&board, &candidates, &evidence)?
                == Decision::Unique(&best),
            "Retained evidence does not qualify the saved fork: {id}",
        );
        let proof = fork_lesson(&id, &board, &forks, &evidence, &best, &played, deadline);
        ensure!(Instant::now() < deadline, Unavailable);
        match proof {
            Ok((exercise, _, _)) => full_line_store::bind_existing_card(tx, &exercise, &id)?,
            Err(error) if error.is::<UnprovedForkPayoff>() => retired.push(id),
            Err(error) => return Err(error),
        }
    }
    drop(rows);
    drop(q);
    for card in retired {
        ensure!(Instant::now() < deadline, Unavailable);
        catalog::retire_game_fork(tx, &card)?;
        queue_store::cancel(tx, &card)?;
    }
    ensure!(Instant::now() < deadline, Unavailable);
    Ok(())
}

fn checked_position(fen: &str, identity: &str, played: &str) -> Result<Chess> {
    let board = chess::position(fen)?;
    ensure!(
        chess::position_id(&board) == identity,
        "Tactic position changed"
    );
    ensure!(
        chess::legal(&board).iter().any(|root| root == played),
        "Invalid played move"
    );
    Ok(board)
}

fn better_capture<'a>(
    board: &Chess,
    played: &str,
    decision: Decision<'a>,
) -> Result<Option<&'a str>> {
    match decision {
        Decision::BestOutsideCandidates(best)
            if best != played && chess::parse_move(board, best)?.is_capture() =>
        {
            Ok(Some(best))
        }
        _ => Ok(None),
    }
}

fn store_better_capture(db: &Connection, game: &str, ply: usize, movement: &str) -> Result<()> {
    db.execute(
        "INSERT INTO game_better_captures(game_id,ply,movement) VALUES (?1,?2,?3)",
        params![game, ply, movement],
    )?;
    Ok(())
}

/// Called only during stopped migration. Accepted predecessor verdicts remain unchanged.
pub(crate) fn recover_better_captures(db: &Connection) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT game_id,ply,fen,position_id,played_move,roots,evidence FROM fork_findings
         WHERE outcome='best_outside_candidates' AND verified_move IS NULL
           AND evidence IS NOT NULL AND ply BETWEEN 0 AND ?1",
    )?;
    let mut rows = statement.query([chess::MAX_PLIES - 1])?;
    while let Some(row) = rows.next()? {
        let game: String = row.get(0)?;
        let ply: usize = row.get(1)?;
        let fen: String = row.get(2)?;
        let identity: String = row.get(3)?;
        let played: String = row.get(4)?;
        let roots: String = row.get(5)?;
        let evidence: String = row.get(6)?;
        if let Ok(Some(movement)) =
            retained_better_capture(&fen, &identity, &played, &roots, &evidence)
        {
            store_better_capture(db, &game, ply, &movement)?;
        }
    }
    Ok(())
}

fn retained_better_capture(
    fen: &str,
    identity: &str,
    played: &str,
    roots: &str,
    evidence: &str,
) -> Result<Option<String>> {
    let board = checked_position(fen, identity, played)?;
    let roots: Vec<chess::forks::ForkRoot> = serde_json::from_str(roots)?;
    let moves: Vec<_> = roots.into_iter().map(|root| root.movement).collect();
    let evidence = serde_json::from_str(evidence)?;
    let decision = tactic_qualification::qualify(&board, &moves, &evidence)?;
    Ok(better_capture(&board, played, decision)?.map(str::to_owned))
}

fn rejection(decision: Decision<'_>) -> &'static str {
    match decision {
        Decision::EquivalentAlternatives => "equivalent",
        Decision::BestOutsideCandidates(_) => "best_outside_candidates",
        Decision::Unique(_) => "played_best",
    }
}

fn apply_capture(
    tx: &Transaction<'_>,
    work: &Work,
    candidate: &Candidate,
    decision: Decision<'_>,
    answer: Option<&str>,
) -> Result<(&'static str, bool)> {
    let qualification = catalog::qualify_game_tactic(
        tx,
        &work.game,
        work.ply,
        &work.fen,
        &candidate.played,
        answer,
    )?;
    Ok(match qualification {
        GameTacticQualification::Published => ("published", false),
        GameTacticQualification::Kept => ("kept", false),
        GameTacticQualification::Narrowed => ("narrowed", false),
        GameTacticQualification::Absent => (rejection(decision), false),
        GameTacticQualification::Removed { card } => {
            queue_store::cancel(tx, &card)?;
            (rejection(decision), true)
        }
    })
}

pub fn status(db: &Connection) -> Result<Value> {
    Ok(db.query_row(
        "SELECT kept,narrowed,capture_status.published,removed,rejected_unpublished,capture_status.unresolved,retrying,
           f.found,f.published,f.unresolved
         FROM capture_status JOIN fork_status f USING(singleton) WHERE singleton=1",
        [],
        |r| {
            Ok(json!({
                "kept":r.get::<_,u64>(0)?, "narrowed":r.get::<_,u64>(1)?,
                "published":r.get::<_,u64>(2)?, "removed":r.get::<_,u64>(3)?,
                "rejected_unpublished":r.get::<_,u64>(4)?, "unresolved":r.get::<_,u64>(5)?,
                "retrying":r.get::<_,u64>(6)?,
                "forks":{"found":r.get::<_,u64>(7)?, "published":r.get::<_,u64>(8)?, "unresolved":r.get::<_,u64>(9)?}
            }))
        },
    )?)
}

#[cfg(test)]
pub mod test_support {
    use super::*;
    use crate::tactic_qualification::{Root, Score};

    pub fn test_deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    pub fn fixture_evidence(work: &Work, best: &str) -> Result<Evidence> {
        let mut moves = chess::legal(&chess::position(&work.fen)?);
        moves.sort_by_key(|root| root != best);
        Ok(Evidence::Evaluated {
            engine: "fixture".into(),
            depth: work.depth,
            lines: moves
                .into_iter()
                .map(|first_move| Root {
                    score: Score::Centipawns {
                        white: if first_move == best { 31 } else { 0 },
                    },
                    first_move,
                })
                .collect(),
        })
    }

    pub fn publish_fixture(db: &mut Connection) -> Result<()> {
        let work = next(db, 0)?.unwrap();
        let best = candidate(db, work.kind, &work.game, work.ply)?
            .unwrap()
            .roots[0]
            .clone();
        let evidence = fixture_evidence(&work, &best)?;
        db.execute_batch("CREATE TRIGGER fail_publish BEFORE INSERT ON tactics BEGIN SELECT raise(abort,'fixture failure'); END;")?;
        assert!(submit(db, &work, &evidence, test_deadline()).is_err());
        assert_eq!(next(db, 0)?.unwrap().token, work.token);
        db.execute_batch("DROP TRIGGER fail_publish;")?;
        assert_eq!(submit(db, &work, &evidence, test_deadline())?, "published");
        assert_eq!(submit(db, &work, &evidence, test_deadline())?, "published");
        assert!(next(db, 0)?.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{fixture_evidence, test_deadline};
    use super::*;
    use crate::{
        db::Database,
        review,
        study::{AnswerAction, AnswerIntentV1, Next},
        study_store,
    };

    const FEN: &str = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
    const A: &str = "a1a5";
    const B: &str = "d1d5";

    fn existing(db: &Connection, fen: Option<&str>) -> Result<String> {
        db.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome) VALUES ('game','w','b','white',zeroblob(8),'fixture','*')",
            [],
        )?;
        let position = chess::position_id(&chess::position(FEN)?);
        db.execute(
            "INSERT INTO missed_captures VALUES ('game',0,?1,'e1e2',?2,?3,1)",
            params![position, serde_json::to_string(&[A, B])?, fen],
        )?;
        let plan = catalog::prepare_tactic(catalog::TacticInput {
            name: "Original name",
            route: &chess::Route {
                fen: FEN.into(),
                moves: vec![A.into()],
            },
            answers: &[A.into(), B.into()],
            source: Some(("game", 0, "e1e2")),
        })?;
        catalog::apply_tactic(db, &plan)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_lock_leaves_writes_unaccepted_and_preserves_verdict_replay() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{net::UnixStream, time::timeout};

        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("db");
        let mut database = Database::init(&path)?;
        let card = existing(&database, Some(FEN))?;
        assert!(queue_store::seed_batch(&mut database)?);
        study_store::issue(&database, Some((&card, "tactic")))?;
        let view = study_store::current(&database)?.unwrap();
        let work = next(&database, 0)?.unwrap();
        let evidence = serde_json::to_value(fixture_evidence(&work, B)?)?;
        let writer = Writer::start(database, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;

        let request = |message| {
            let socket = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(socket).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let submit = || wire::Request::Submit {
            work: work.clone(),
            evidence: evidence.clone(),
        };
        let mut locker = Database::open(&path)?;
        let lock = locker.transaction_with_behavior(Immediate)?;
        for message in [
            wire::Request::Retry {
                work: work.clone(),
                error: Failure::Timeout,
            },
            submit(),
        ] {
            let reply = timeout(Duration::from_secs(1), request(message)).await??;
            assert_eq!(reply["status"], "unavailable");
        }
        assert_eq!(status(&lock)?["unresolved"], 1);
        assert_eq!(status(&lock)?["retrying"], 0);
        assert_eq!(status(&lock)?["narrowed"], 0);
        assert_eq!(next(&lock, 0)?.unwrap().token, work.token);
        lock.rollback()?;

        // The socket reply can be lost after publication. Read the durable transition
        // and then send the original work and evidence again.
        let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
        wire::send(&mut stream, &submit()).await?;
        drop(stream);
        timeout(Duration::from_secs(2), async {
            while status(&locker)?["narrowed"] != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let before = locker.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
        assert_eq!(
            request(submit()).await?,
            json!({"status":"ok","outcome":"narrowed"})
        );
        assert_eq!(
            locker.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
            before
        );

        let accepted = writer
            .foreground(move |db| {
                let wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
                assert_eq!(wait, 2000);
                review::answer(
                    db,
                    AnswerIntentV1 {
                        attempt: view.attempt,
                        dataset: view.dataset,
                        action: AnswerAction::Play(A.into()),
                    },
                )
            })
            .await?;
        assert_eq!(serde_json::to_value(accepted)?["rating"], "Good");
        Ok(())
    }

    #[test]
    fn tactic_socket_closes_on_deadline_when_dispatch_cannot_start() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{io::AsyncReadExt, net::UnixStream, time::timeout};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let database = Database::init(&path)?;
            existing(&database, Some(FEN))?;
            let work = next(&database, 0)?.unwrap();
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff =
                tactic_worker_socket::start(&path, Writer::start(database, None)?, stop)?;
            let (started, active) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let occupied = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = blocked.recv();
            });
            active.await?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Retry {
                    work,
                    error: Failure::Timeout,
                },
            )
            .await?;
            let mut bytes = Vec::new();
            let reply = timeout(Duration::from_secs(3), stream.read_to_end(&mut bytes)).await;
            drop(release);
            occupied.await?;
            assert_eq!(reply??, 0, "An expired socket must close without a reply");
            let database = Database::open(&path)?;
            assert_eq!(status(&database)?["retrying"], 0);
            Ok(())
        })
    }

    #[test]
    fn claimed_qualification_rolls_back_if_its_deadline_expires_before_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut database = Database::init(&dir.path().join("db"))?;
        existing(&database, Some(FEN))?;
        let work = next(&database, 0)?.unwrap();
        let evidence = fixture_evidence(&work, B)?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let result = apply_before(&mut database, deadline, |tx| {
            assert_eq!(publish(tx, &work, &evidence, None)?, "narrowed");
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            Ok(())
        });
        assert!(result.unwrap_err().is::<Unavailable>());
        assert_eq!(status(&database)?["narrowed"], 0);
        assert_eq!(next(&database, 0)?.unwrap().token, work.token);
        Ok(())
    }

    #[test]
    fn exact_status_is_constant_work_and_tracks_retry_and_verdict() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        existing(&db, Some(FEN))?;
        let work = next(&db, 0)?.unwrap();
        retry(&mut db, &work, Failure::Timeout, 0, test_deadline())?;
        assert_eq!(status(&db)?["retrying"], 1);
        let evidence = fixture_evidence(&work, A)?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(status(&db)?["retrying"], 0);
        assert_eq!(status(&db)?["narrowed"], 1);
        fn measure(db: &Connection) -> Result<(Value, usize)> {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };
            let steps = Arc::new(AtomicUsize::new(0));
            let hook = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    hook.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let counts = status(db)?;
            db.progress_handler(0, None::<fn() -> bool>);
            Ok((counts, steps.load(Ordering::Relaxed)))
        }
        let (_, before) = measure(&db)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
            INSERT INTO missed_captures
            SELECT 'game',i,'fixture','e1e2','[]',NULL,1 FROM n;
            UPDATE capture_qualification SET outcome='equivalent' WHERE ply>0;",
        )?;
        let (counts, after) = measure(&db)?;
        assert_eq!(counts["rejected_unpublished"], 100000);
        assert_eq!(counts["narrowed"], 1);
        assert_eq!(counts["unresolved"], 0);
        assert!(before.abs_diff(after) <= 2, "{before} versus {after}");
        Ok(())
    }

    #[test]
    fn next_work_reads_the_finding_without_catalog_access() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let db = Database::init(&path)?;
        existing(&db, Some(FEN))?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES('game',1,1,?1,'e1e2',?2,?3)",
            params![chess::position_id(&chess::position(FEN)?), FEN,
                r#"[{"movement":"a1a5","piece":"rook","targets":["a5","d5"]}]"#],
        )?;
        let read_work = || -> Result<Work> {
            let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
            reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name:
                        "metadata"
                        | "capture_qualification"
                        | "missed_captures"
                        | "fork_findings"
                        | "archived_capture_positions",
                    ..
                } => Authorization::Allow,
                AuthAction::Read { .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            Ok(next(&reader, 0)?.expect("eligible tactic work"))
        };
        let capture = read_work()?;
        assert_eq!(capture.kind, FindingKind::Capture);
        assert_eq!(capture.fen, FEN);
        db.execute("UPDATE capture_qualification SET retry_at=60", [])?;
        let fork = read_work()?;
        assert_eq!(fork.kind, FindingKind::Fork);
        assert_eq!(fork.fen, FEN);
        Ok(())
    }

    #[test]
    fn better_capture_classifies_en_passant_and_capture_promotions() -> Result<()> {
        for (fen, capture, quiet, played) in [
            ("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 2", "e5d6", "e5e6", "e1d1"),
            ("1r2k3/P7/8/8/8/8/8/4K3 w - - 0 1", "a7b8q", "a7a8q", "e1d1"),
        ] {
            let board = chess::position(fen)?;
            assert_eq!(
                better_capture(&board, played, Decision::BestOutsideCandidates(capture))?,
                Some(capture),
            );
            assert_eq!(
                better_capture(&board, played, Decision::BestOutsideCandidates(quiet))?,
                None
            );
            assert_eq!(
                better_capture(&board, capture, Decision::BestOutsideCandidates(capture))?,
                None
            );
            assert_eq!(
                better_capture(&board, played, Decision::Unique(capture))?,
                None
            );
        }
        Ok(())
    }

    #[test]
    fn fork_alternatives_require_comparable_scores_or_the_same_solver_mate() {
        for (side, best, at_limit, outside) in [
            (Side::White, 300, 150, 149),
            (Side::Black, -300, -150, -149),
        ] {
            let score = |white| Score::Centipawns { white };
            assert!(sound_alternative(score(best), score(at_limit), side));
            assert!(!sound_alternative(score(best), score(outside), side));
            let mate = |winner, moves| Score::Mate { winner, moves };
            let other = if side == Side::White {
                Side::Black
            } else {
                Side::White
            };
            assert!(sound_alternative(mate(side, 3), mate(side, 5), side));
            assert!(!sound_alternative(mate(side, 3), mate(other, 5), side));
            assert!(!sound_alternative(mate(other, 3), mate(other, 5), side));
            assert!(!sound_alternative(score(best), mate(side, 5), side));
        }
    }

    #[test]
    fn pictured_forks_account_for_counterplay_and_prefer_a_clean_direct_capture() -> Result<()> {
        for (fen, best, alternate, score_gap, preferred, other_accepted, terminal) in [
            (
                "r4rk1/pp3ppp/4pn2/2Pp2P1/N2n4/1P3P2/1P1K3P/R4B1R b - - 0 17",
                "d4f3",
                "d4b3",
                88,
                "d4f3",
                false,
                "f3g5",
            ),
            (
                "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15",
                "d8h4",
                "d8d4",
                104,
                "d8d4",
                true,
                "d8d4",
            ),
        ] {
            let board = chess::position(fen)?;
            let deadline = test_deadline();
            let forks = chess::forks::roots(&board, deadline)?;
            let mut lines: Vec<_> = chess::legal(&board)
                .into_iter()
                .map(|first_move| {
                    let white = if first_move == best {
                        -300
                    } else if first_move == alternate {
                        -300 + score_gap
                    } else {
                        300
                    };
                    tactic_qualification::Root {
                        first_move,
                        score: Score::Centipawns { white },
                    }
                })
                .collect();
            lines.sort_by_key(|line| match line.score {
                Score::Centipawns { white } => white,
                _ => unreachable!(),
            });
            let evidence = Evidence::Evaluated {
                engine: "fixture".into(),
                depth: tactic_qualification::DEPTH,
                lines,
            };
            let (lesson, _, accepted) =
                fork_lesson("card", &board, &forks, &evidence, best, alternate, deadline)?;
            assert_eq!(lesson.route().moves.first().unwrap(), preferred);
            assert_eq!(lesson.route().moves.last().unwrap(), terminal);
            assert_eq!(accepted, other_accepted);
            if preferred != best {
                assert!(
                    lesson
                        .branches()
                        .iter()
                        .any(|branch| branch.moves[0] == best
                            && branch.moves.len() == 3
                            && branch.moves[2] == "h4d4")
                );
            }
        }
        Ok(())
    }

    const UNPROVED_FEN: &str = "r1b3k1/pp3pp1/1q5p/8/8/7P/PPP2PP1/3RQ1K1 w - - 2 19";
    const UNPROVED_FIRST_MOVE: &str = "e1e8";

    fn unproved_fork_fixture(db: &Connection) -> Result<(Work, Evidence)> {
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{UNPROVED_FEN}\"]\n\n19. b3 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        crate::games::accept_game(db, &game)?;
        let board = chess::position(UNPROVED_FEN)?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES (?1,0,1,?2,'b2b3',?3,?4)",
            params![
                game.game.id,
                chess::position_id(&board),
                UNPROVED_FEN,
                serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?,
            ],
        )?;
        let work = next(db, 0)?.unwrap();
        let mut evidence = fixture_evidence(&work, UNPROVED_FIRST_MOVE)?;
        if let Evidence::Evaluated { lines, .. } = &mut evidence {
            lines[0].score = Score::Centipawns { white: 300 };
        }
        Ok((work, evidence))
    }

    #[test]
    fn unproved_fork_commits_a_verified_game_finding_without_publication() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let (work, evidence) = unproved_fork_fixture(&db)?;
        assert!(matches!(
            prepare_fork_submission(&db, &work, &evidence, test_deadline())?,
            Some(PreparedFork::Unproved)
        ));
        assert!(
            submit(&mut db, &work, &evidence, Instant::now())
                .unwrap_err()
                .is::<Unavailable>()
        );
        assert!(
            submit(&mut db, &work, &Evidence::Terminal, test_deadline())
                .unwrap_err()
                .is::<InvalidEvidence>()
        );
        assert_eq!(next(&db, 0)?.unwrap().token, work.token);

        assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
        assert!(next(&db, 0)?.is_none());
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert_eq!(status(&db)?["forks"]["published"], 0);
        let filter = serde_json::from_value(json!({"dataset": db::dataset(&db)?}))?;
        let page = serde_json::to_value(crate::games::fork_review::browse(&mut db, filter)?)?;
        assert_eq!(page["moves"], 1);
        assert_eq!(page["rows"][0]["movement"], UNPROVED_FIRST_MOVE);
        let before = db.total_changes();
        assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn retained_unproved_fork_withdraws_only_future_study_work() -> Result<()> {
        for already_accepted in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, 56)?;
            Database::add_card_action_fixture(&db)?;
            let (work, evidence) = unproved_fork_fixture(&db)?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Earlier fork",
                route: &chess::Route {
                    fen: UNPROVED_FEN.into(),
                    moves: vec![UNPROVED_FIRST_MOVE.into()],
                },
                answers: &[UNPROVED_FIRST_MOVE.into()],
                source: Some((&work.game, work.ply, "b2b3")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&card])?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![
                    work.game,
                    work.ply,
                    UNPROVED_FIRST_MOVE,
                    serde_json::to_string(&evidence)?
                ],
            )?;
            let now = chrono::Utc::now().timestamp();
            assert!(crate::queue_store::seed_batch(&mut db)?);
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let dataset = db::dataset(&db)?;
            let current = || Next {
                after: None,
                dataset: Some(dataset.clone()),
            };
            let issued = review::next(&mut db, current())?.unwrap();
            let answer = || AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: dataset.clone(),
                action: AnswerAction::Reveal,
            };
            let accepted = already_accepted
                .then(|| review::answer(&mut db, answer()))
                .transpose()?
                .map(serde_json::to_value)
                .transpose()?;
            if already_accepted {
                crate::daily_store::prepare_test_day(&mut db, now)?;
            }
            assert_eq!(review::counts(&mut db)?.unwrap()["preparing"], false);
            let before = serde_json::to_value(review::next(&mut db, current())?)?;
            assert_eq!(
                db.query_row(
                    "SELECT (SELECT count(*) FROM queue_issued WHERE card_id=?1)
                       +(SELECT count(*) FROM queue_pending WHERE card_id=?1)",
                    [&card],
                    |r| r.get::<_, u8>(0),
                )?,
                1
            );
            Database::remove_card_action_fixture(&db)?;
            drop(db);

            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert_eq!(review::counts(&mut db)?.unwrap()["preparing"], true);
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            assert!(catalog::tactics(&db, "")?.is_empty());
            assert_eq!(
                serde_json::to_value(review::next(&mut db, current())?)?,
                before
            );
            assert_eq!(
                db.query_row(
                    "SELECT (SELECT count(*) FROM queue_issued WHERE card_id=?1)
                       +(SELECT count(*) FROM queue_pending WHERE card_id=?1)",
                    [&card],
                    |r| r.get::<_, u8>(0),
                )?,
                0
            );
            let graded = serde_json::to_value(review::answer(&mut db, answer())?)?;
            if let Some(previous) = accepted {
                assert_eq!(graded, previous);
            }
            let changes = db.total_changes();
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, answer())?)?,
                graded
            );
            assert_eq!(db.total_changes(), changes);
            crate::daily_store::prepare_test_day(&mut db, now)?;
            assert!(
                review::next(
                    &mut db,
                    Next {
                        after: Some(issued.attempt),
                        dataset: Some(dataset.clone())
                    }
                )?
                .is_none()
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM learning WHERE card_id=?1",
                    [&card],
                    |r| r.get::<_, u8>(0)
                )?,
                1
            );
        }
        Ok(())
    }

    #[test]
    fn supported_played_answer_preserves_existing_practice_card_only() -> Result<()> {
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let best = "d8h4";
        let played = "d8d4";
        for retained in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = if retained {
                let db = Database::predecessor(&path, 56)?;
                Database::add_card_action_fixture(&db)?;
                db
            } else {
                Database::init(&path)?
            };
            let pgn = format!(
                "[White \"Opponent\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Qxd4 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES (?1,0,1,?2,?3,?4,?5)",
                params![
                    game.game.id, chess::position_id(&board), played, fen,
                    serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?,
                ],
            )?;
            let work = next(&db, 0)?.unwrap();
            let mut evidence = fixture_evidence(&work, best)?;
            if let Evidence::Evaluated { lines, .. } = &mut evidence {
                for line in lines.iter_mut() {
                    line.score = Score::Centipawns {
                        white: match line.first_move.as_str() {
                            movement if movement == best => -300,
                            movement if movement == played => -196,
                            _ => 300,
                        },
                    };
                }
                lines.sort_by_key(|line| match line.score {
                    Score::Centipawns { white } => white,
                    _ => unreachable!(),
                });
            }

            if !retained {
                assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
                assert!(catalog::tactics(&db, "")?.is_empty());
                continue;
            }
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Earlier fork",
                route: &chess::Route {
                    fen: fen.into(),
                    moves: vec![best.into()],
                },
                answers: &[best.into()],
                source: Some((&work.game, work.ply, played)),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&card])?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply, best, serde_json::to_string(&evidence)?],
            )?;
            Database::remove_card_action_fixture(&db)?;
            drop(db);
            Database::migrate_games(&path)?;
            let db = Database::init(&path)?;
            let visible = catalog::tactics(&db, "")?;
            assert_eq!(visible[0].id, card);
            assert_eq!(visible[0].route.moves, [played]);
            assert!(crate::queue_store::can_repeat(&db, &card)?);
        }
        Ok(())
    }

    #[test]
    fn played_best_fork_is_verified_for_browse_without_study_publication() -> Result<()> {
        use crate::games::{self, fork_review};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let fen = "8/8/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1";
        let movement = "b5d4";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Nd4+ 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let board = chess::position(fen)?;
        let roots = chess::forks::roots(&board, test_deadline())?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,?3,?4,?5)",
            params![
                game.game.id,
                chess::position_id(&board),
                movement,
                fen,
                serde_json::to_string(&roots)?
            ],
        )?;
        let work = next(&db, 0)?.expect("ready fork qualification");
        assert_eq!(work.kind, FindingKind::Fork);
        let evidence = fixture_evidence(&work, movement)?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "played_best"
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        drop(db);

        let mut db = Database::init(&path)?;
        let before = db.total_changes();
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "played_best"
        );
        assert_eq!(db.total_changes(), before);
        assert_eq!(status(&db)?["forks"]["published"], 0);
        let filter = serde_json::from_value(json!({"dataset": db::dataset(&db)?}))?;
        let page = serde_json::to_value(fork_review::browse(&mut db, filter)?)?;
        assert_eq!(page["moves"], 1);
        assert_eq!(page["rows"][0]["movement"], movement);
        Ok(())
    }

    #[test]
    fn narrowing_retains_the_issued_answer_set_and_exact_replay() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let id = existing(&db, Some(FEN))?;
        assert!(crate::queue_store::seed_batch(&mut db)?);
        study_store::issue(&db, Some((&id, "tactic")))?;
        let view = study_store::current(&db)?.unwrap();
        let work = next(&db, 0)?.unwrap();
        assert_eq!(work.fen, FEN);
        let evidence = fixture_evidence(&work, B)?;
        db.execute("UPDATE cards SET title='Display only' WHERE id=?1", [&id])?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(catalog::tactics(&db, "")?[0].route.moves, [B]);
        let answer = || AnswerIntentV1 {
            attempt: view.attempt,
            dataset: view.dataset.clone(),
            action: AnswerAction::Play(A.into()),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(accepted["rating"], "Good");
        drop(db);
        let mut db = Database::init(&path)?;
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            accepted
        );
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(
            db.query_row("SELECT answers FROM cards WHERE id=?1", [&id], |r| r
                .get::<_, String>(0))?,
            "[\"d1d5\"]"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM learning WHERE card_id=?1",
                [&id],
                |r| r.get::<_, u32>(0)
            )?,
            1
        );
        Ok(())
    }

    #[test]
    fn qualification_publication_cannot_read_or_write_study_state_when_narrowing() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let card = existing(&db, Some(FEN))?;
        study_store::issue(&db, Some((&card, "tactic")))?;
        let work = next(&db, 0)?.unwrap();
        let evidence = fixture_evidence(&work, B)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "study" | "attempts" | "study_work",
                ..
            }
            | AuthAction::Update {
                table_name: "study" | "attempts" | "study_work",
                ..
            }
            | AuthAction::Insert {
                table_name: "study" | "attempts" | "study_work",
            }
            | AuthAction::Delete {
                table_name: "study" | "attempts" | "study_work",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        Ok(())
    }

    #[test]
    fn retire_removes_due_and_committed_work_but_keeps_the_current_receipt() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let id = existing(&db, Some(FEN))?;
        assert!(crate::queue_store::seed_batch(&mut db)?);
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        study_store::issue(&db, Some((&id, "tactic")))?;
        let view = study_store::current(&db)?.unwrap();
        let answer = || AnswerIntentV1 {
            attempt: view.attempt,
            dataset: view.dataset.clone(),
            action: AnswerAction::Reveal,
        };
        let receipt = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(receipt["rating"], "Again");
        let work = next(&db, 0)?.unwrap();
        let evidence = fixture_evidence(&work, "e1e2")?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "tactics",
                ..
            } if context.accessor == Some("capture_status_transition") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "best_outside_candidates"
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert!(!crate::queue_store::can_repeat(&db, &id)?);
        assert_eq!(db.query_row(
            "SELECT active,(SELECT count(*) FROM queue_issued),(SELECT count(*) FROM queue_pending) FROM prepared_queue WHERE card_id=?1",
            [&id], |r| Ok((r.get::<_,u8>(0)?,r.get::<_,u8>(1)?,r.get::<_,u8>(2)?)))?, (0,0,0));
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            receipt
        );
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        assert!(
            review::next(
                &mut db,
                Next {
                    after: Some(view.attempt),
                    dataset: Some(view.dataset)
                }
            )?
            .is_none()
        );
        assert_eq!(status(&db)?["removed"], 1);
        Ok(())
    }
}
