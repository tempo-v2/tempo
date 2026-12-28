//! Publish or retire one addressed game finding through Tempo's catalog writer.
use crate::{
    catalog::{self, GameLineClass, GameTacticQualification},
    chess::{self, line_tactics},
    db,
    full_line::{Branch, PublishedExercise},
    game_mates, game_tactic_feedback, games, queue_store,
    scanner::VersionedCapture,
    tactic_qualification::{self, Decision, Evidence},
    tactic_worker_protocol::{
        FORK_COMPARISON_DEPTH, Failure, FindingKind, ScoredPosition, TACTIC_FOLLOWUP_LIMIT, Work,
    },
    writer::{Unavailable, bounded_transaction},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Chess;
use rusqlite::{
    Connection, OptionalExtension, Transaction, params,
};
#[cfg(test)]
use rusqlite::TransactionBehavior::Immediate;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tempo_activity_wire::QueueAdmissions;

#[path = "capture_answer_recheck.rs"]
mod answer_recheck;
mod line_qualification;
pub(crate) mod exchange;
pub(crate) mod simplest;
pub(crate) mod eligibility;
pub(crate) mod retirement;
pub(crate) use line_qualification::record as record_line;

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
    line_roots: Vec<line_tactics::Root>,
    result: Option<String>,
    retained_root: Option<String>,
    recheck: bool,
    capture_answer_recheck: bool,
    awaiting_mate: bool,
}

pub(crate) struct ForkFinding<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub detector_version: i64,
    pub position: &'a str,
    pub played: &'a str,
    pub fen: &'a str,
    pub roots: &'a [chess::forks::ForkRoot],
}

/// Record one detector finding under the caller's scan checkpoint transaction.
pub(crate) fn record_fork(tx: &Transaction<'_>, finding: ForkFinding<'_>) -> Result<usize> {
    Ok(tx.execute(
        "INSERT OR IGNORE INTO fork_findings
           (game_id,ply,detector_version,position_id,played_move,fen,roots)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            finding.game,
            finding.ply,
            finding.detector_version,
            finding.position,
            finding.played,
            finding.fen,
            serde_json::to_string(finding.roots)?,
        ],
    )?)
}

fn table(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::Capture => "capture_qualification",
        FindingKind::Fork => "fork_findings",
        FindingKind::Simple { .. } | FindingKind::Line(_) => unreachable!("Line findings have their own address"),
    }
}

fn candidate(
    db: &Connection,
    kind: FindingKind,
    game: &str,
    ply: usize,
) -> Result<Option<Candidate>> {
    candidate_at(db, kind, game, ply, true)
}

fn candidate_at(
    db: &Connection,
    kind: FindingKind,
    game: &str,
    ply: usize,
    include_rechecks: bool,
) -> Result<Option<Candidate>> {
    if let FindingKind::Line(id) = kind {
        return Ok(line_qualification::candidate(db, id)?
            .filter(|candidate| candidate.work.game == game && candidate.work.ply == ply));
    }
    let sql = match kind {
        FindingKind::Capture =>
            "SELECT m.detector_version,q.policy_version,coalesce(m.fen,a.fen),m.position_id,m.played_move,m.captures,q.outcome
             FROM capture_qualification q JOIN missed_captures m USING(game_id,ply,detector_version)
             LEFT JOIN archived_capture_positions a USING(game_id,ply,detector_version)
             WHERE q.game_id=?1 AND q.ply=?2",
        FindingKind::Fork =>
            "SELECT detector_version,1,fen,position_id,played_move,roots,outcome
             FROM fork_findings WHERE game_id=?1 AND ply=?2",
        FindingKind::Simple { .. } | FindingKind::Line(_) => unreachable!(),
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
    let retained = if include_rechecks && kind == FindingKind::Fork {
        db.query_row(
            "SELECT r.outcome,r.version,f.verified_move,r.awaiting_mate FROM fork_payoff_recheck r
             JOIN fork_findings f USING(game_id,ply) WHERE r.game_id=?1 AND r.ply=?2",
            params![game, ply],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?
    } else {
        None
    };
    let capture_recheck = if include_rechecks && kind == FindingKind::Capture {
        answer_recheck::state(db, game, ply)?
    } else {
        None
    };
    let (token, roots, forks) = match kind {
        FindingKind::Capture => (
            if capture_recheck.is_some() {
                let mut identity = identity.to_vec();
                identity.push("same-piece-capture-v1");
                chess::id(&identity)
            } else {
                chess::id(&identity)
            },
            serde_json::from_str(&payload)?,
            Vec::new(),
        ),
        FindingKind::Fork => {
            let forks: Vec<chess::forks::ForkRoot> = serde_json::from_str(&payload)?;
            let roots = forks.iter().map(|root| root.movement.clone()).collect();
            let mut identity = identity.to_vec();
            let policy =
                if db.pragma_query_value(None, "user_version", |row| row.get::<_, u8>(0))? >= 68 {
                    "scored-payoff-v2"
                } else {
                    "scored-payoff-v1"
                };
            identity.extend(["fork", policy]);
            if let Some((_, version, _, _)) = &retained {
                identity.extend(["retained", version]);
            }
            (chess::id(&identity), roots, forks)
        }
        FindingKind::Simple { .. } | FindingKind::Line(_) => unreachable!(),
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
        line_roots: Vec::new(),
        recheck: retained.is_some(),
        capture_answer_recheck: capture_recheck.is_some(),
        retained_root: retained.as_ref().map(|(_, _, root, _)| root.clone()),
        awaiting_mate: retained.as_ref().is_some_and(|(_, _, _, waiting)| *waiting),
        result: match capture_recheck {
            Some(outcome) => outcome,
            None => retained.map_or(result, |(outcome, _, _, _)| outcome),
        },
    }))
}

#[cfg(test)]
pub fn next(db: &Connection, now: i64) -> Result<Option<Work>> {
    Ok(next_candidate(db, now)?.map(|candidate| candidate.work))
}

pub(crate) fn worker_retained_offer(db: &Connection, now: i64) -> Result<Value> {
    let Some(candidate) = next_candidate(db, now)? else {
        return Ok(json!({"status":"ok", "work":null}));
    };
    let evidence = answer_recheck::saved_evidence(db, &candidate)?;
    let mut reply = json!({"status":"ok", "work":candidate.work});
    if let Some(evidence) = evidence {
        reply["evidence"] = serde_json::to_value(evidence)?;
    }
    Ok(reply)
}

/// The collection owner grants admission only for archived collection work.
#[derive(Clone, Copy)]
pub(crate) enum CollectionAdmission {
    RecentOnly,
    RecentAndArchive,
}

/// The broad diagnostic walks bounded, independently committed pages. It
/// keeps no SQLite snapshot open between turns and has no write capability.
#[derive(Default)]
pub(crate) struct SearchCensus {
    basis: Option<(i64, i64)>,
    scope_revision: Option<i64>,
    through: i64,
    searches: u64,
    unknown_findings: u64,
    last: Option<(u64, u64, i64, bool)>,
}

impl SearchCensus {
    pub(crate) fn advance(&mut self, db: &Connection, page: usize, deadline: Instant) -> Result<()> {
        ensure!(Instant::now() < deadline, Unavailable);
        let snapshot = db.unchecked_transaction()?;
        let scope_revision = crate::capture_publication::eligibility::revision(&snapshot)?;
        if self.scope_revision != Some(scope_revision) {
            *self = Self { scope_revision: Some(scope_revision), ..Self::default() };
        }
        if crate::capture_publication::eligibility::pending(&snapshot)? {
            *self = Self::default();
            return Err(Unavailable.into());
        }
        let version = snapshot.pragma_query_value(None, "data_version", |row| row.get(0))?;
        let (target, starting_version) = match self.basis {
            Some(basis) => basis,
            None => {
                let target = snapshot.query_row(
                    "SELECT coalesce(max(id),0) FROM simple_game_tactic_work",
                    [],
                    |row| row.get(0),
                )?;
                self.basis = Some((target, version));
                (target, version)
            }
        };
        let mut query = snapshot.prepare_cached(
            &crate::capture_publication::eligibility::query(&snapshot, "SELECT id,outcome IS NULL,
                    CASE WHEN outcome IS NULL THEN legal END,cursor,
                    CASE WHEN outcome IS NULL THEN exchange_progress END
             FROM simple_game_tactic_work INDEXED BY simple_tactic_census WHERE cutoff_excluded=0 AND outcome IS NULL AND id>?1 AND id<=?2 ORDER BY id LIMIT ?3")?,
        )?;
        let mut rows = query.query((self.through, target, page))?;
        let mut end = target;
        let mut count = 0;
        let mut unknown = 0;
        while let Some(row) = rows.next()? {
            ensure!(Instant::now() < deadline, Unavailable);
            end = row.get(0)?;
            if row.get::<_, bool>(1)? {
                let legal: String = row.get(2)?;
                let exchange: Option<String> = row.get(4)?;
                let (searches, unreadable) = simplest::observed_searches(
                    &legal, row.get(3)?, exchange.as_deref(),
                );
                count += searches;
                unknown += u64::from(unreadable);
            }
        }
        drop(rows);
        let after = if end >= target {
            Some(snapshot.pragma_query_value(None, "data_version", |row| row.get(0))?)
        } else {
            None
        };
        ensure!(Instant::now() < deadline, Unavailable);
        self.through = end;
        self.searches += count;
        self.unknown_findings += unknown;
        if let Some(after) = after {
            self.last = Some((self.searches, self.unknown_findings, after, starting_version == after));
            self.basis = None;
            self.through = 0;
            self.searches = 0;
            self.unknown_findings = 0;
        }
        Ok(())
    }

    fn finish_observation(
        &self,
        version: i64,
        mut backlog: tempo_activity_wire::EngineBacklog,
    ) -> tempo_activity_wire::EngineBacklog {
        if backlog.more && let Some((count, unknown, basis, unchanged)) = self.last {
            backlog.searches = count.max(backlog.searches);
            backlog.unknown_findings = unknown.max(backlog.unknown_findings);
            backlog.estimated = !unchanged || basis != version;
            backlog.more = false;
            backlog.status_partial = true;
        }
        backlog
    }
}

/// Publish a bounded read of known root and follow-up searches. Retained
/// findings that need inspection have their own count and can reuse evidence.
pub(crate) fn observe_search_backlog(
    db: &Connection,
    now: i64,
    collection: CollectionAdmission,
    census: &SearchCensus,
    deadline: Instant,
) -> Result<()> {
    let snapshot = db.unchecked_transaction()?;
    if crate::capture_publication::eligibility::pending(&snapshot)? {
        tempo_activity_wire::emit(tempo_activity_wire::Event::EngineBacklog(tempo_activity_wire::EngineBacklog {
            more: true, status_partial: true, ..Default::default()
        }));
        return Ok(());
    }
    let retained: u64 = snapshot.query_row(
        "SELECT capture_status.unresolved + fork_status.unresolved +
            (SELECT unresolved FROM capture_answer_recheck_status WHERE singleton=1)
         FROM capture_status JOIN fork_status USING(singleton) WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let (forks, lines): (u64, u64) = snapshot.query_row(
        &crate::capture_publication::eligibility::query(&snapshot, "SELECT
            (SELECT count(*) FROM (SELECT 1 FROM fork_payoff_recheck
                WHERE cutoff_excluded=0 AND outcome IS NULL AND awaiting_mate=0 LIMIT 513)),
            (SELECT count(*) FROM (SELECT 1 FROM line_tactic_findings
                WHERE cutoff_excluded=0 AND outcome IS NULL LIMIT 513))")?,
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let version = snapshot.pragma_query_value(None, "data_version", |row| row.get(0))?;
    let mut backlog = simplest::search_backlog(&snapshot, now, collection, deadline)?;
    backlog.retained = retained + forks.min(512) + lines.min(512);
    backlog.retained_more = forks > 512 || lines > 512;
    let backlog = if census.scope_revision == Some(crate::capture_publication::eligibility::revision(&snapshot)?) {
        census.finish_observation(version, backlog)
    } else { backlog };
    tempo_activity_wire::emit(tempo_activity_wire::Event::EngineBacklog(backlog));
    Ok(())
}

pub(crate) fn worker_shared_offer(
    db: &Connection,
    now: i64,
    collection: CollectionAdmission,
) -> Result<Value> {
    simplest::offer(db, now, collection)
}

fn next_candidate(db: &Connection, now: i64) -> Result<Option<Candidate>> {
    let head = |table: &str, readiness: &str| -> Result<Option<(i64, String, usize)>> {
        let head: Option<(i64,String,usize)> = db.query_row(
            &crate::capture_publication::eligibility::query(db, &format!("SELECT retry_at,game_id,ply FROM {table} WHERE cutoff_excluded=0 AND outcome IS NULL AND retry_at<=?1 {readiness}
                      ORDER BY retry_at,game_id,ply LIMIT 1"))?,
            [now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        if let Some((_,game,_)) = &head && crate::capture_publication::eligibility::excluded(db, game)? {
            return Ok(None);
        }
        Ok(head)
    };
    let Some(((_, game, ply), kind)) = [
        (head("capture_qualification", "")?, FindingKind::Capture),
        (
            if answer_recheck::available(db)? {
                head("capture_answer_recheck", "")?
            } else {
                None
            },
            FindingKind::Capture,
        ),
        (head("fork_findings", "")?, FindingKind::Fork),
        (
            head("fork_payoff_recheck", "AND awaiting_mate=0")?,
            FindingKind::Fork,
        ),
    ]
    .into_iter()
    .filter_map(|(head, kind)| head.map(|head| (head, kind)))
    .chain(line_qualification::head(db, now)?)
    .min_by(|(a, _), (b, _)| a.cmp(b)) else {
        return Ok(None);
    };
    candidate(db, kind, &game, ply)
}

#[derive(Debug)]
pub(crate) struct PendingMateAudit;
impl std::fmt::Display for PendingMateAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The mate audit still owns this occurrence")
    }
}
impl std::error::Error for PendingMateAudit {}

#[derive(Debug)]
pub struct StaleWork;
impl std::fmt::Display for StaleWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unknown or stale tactic work")
    }
}
impl std::error::Error for StaleWork {}

fn addressed(db: &Connection, work: &Work) -> Result<Candidate> {
    let mut candidate = candidate(db, work.kind, &work.game, work.ply)?.ok_or(StaleWork)?;
    if candidate.capture_answer_recheck && candidate.work.token != work.token {
        let original =
            candidate_at(db, work.kind, &work.game, work.ply, false)?.ok_or(StaleWork)?;
        ensure!(original.result.is_some(), StaleWork);
        candidate = original;
    }
    ensure!(
        !candidate.awaiting_mate
            && candidate.result.as_deref() != Some("superseded")
            && work.token == candidate.work.token
            && work.fen == candidate.work.fen
            && work.depth == candidate.work.depth,
        StaleWork
    );
    if candidate.result.is_none() {
        let excluded = match work.kind {
            FindingKind::Line(_) => crate::capture_publication::eligibility::material_excluded(db, &work.game)?,
            _ => crate::capture_publication::eligibility::excluded(db, &work.game)?,
        };
        ensure!(!excluded, StaleWork);
    }
    Ok(candidate)
}

pub fn retry(
    db: &mut Connection,
    work: &Work,
    error: Failure,
    now: i64,
    deadline: Instant,
) -> Result<()> {
    bounded_transaction(db, deadline, |tx| record_retry(tx, work, error, now))
}

fn record_retry(tx: &Transaction<'_>, work: &Work, error: Failure, now: i64) -> Result<()> {
    let candidate = addressed(tx, work)?;
    if let FindingKind::Line(id) = work.kind {
        return line_qualification::retry(tx, id, error, now);
    }
    if candidate.result.is_none() {
        tx.execute(
            &format!(
                "UPDATE {}
             SET retry_at=?3+min(3600,60*(1<<min(failures,6))),failures=failures+1,last_error=?4
             WHERE game_id=?1 AND ply=?2 AND outcome IS NULL AND retry_at<=?3",
                if candidate.capture_answer_recheck {
                    "capture_answer_recheck"
                } else if candidate.recheck {
                    "fork_payoff_recheck"
                } else {
                    table(work.kind)
                }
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

pub(crate) enum PreparedMaterial {
    Committed(String),
    UnsafeCapture,
    CaptureAnswerRecheck(answer_recheck::RecheckDecision),
    CaptureAnswers(Vec<String>, Option<games::trends::Motif>),
    MateTakesPrecedence,
    VerifiedRoot(games::trends::Motif),
    NeedPosition(String),
    NeedForkComparison(Vec<String>),
    Unproved(Option<games::trends::Motif>),
    Lesson {
        solution: PublishedExercise,
        label: &'static str,
        class: GameLineClass,
        opportunity: Option<games::trends::Motif>,
        feedback: LessonFeedback,
    },
}

pub(crate) enum LessonFeedback {
    ForkTargets([String; 2]),
    Arrows(Vec<[String; 2]>),
}

fn retained_fork_verdict(db: &Connection, work: &Work) -> Result<Option<String>> {
    const RETAINED_DEPTH: u8 = 10;
    if work.kind != FindingKind::Fork || work.depth != RETAINED_DEPTH {
        return Ok(None);
    }
    let retained = db
        .query_row(
            "SELECT dataset,detector_version,position_id,played_move,roots,outcome
             FROM retained_fork_verdicts
             WHERE game_id=?1 AND ply=?2 AND fen=?3 AND dataset=(SELECT dataset FROM metadata)",
            params![work.game, work.ply, work.fen],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((dataset, detector, position, played, roots, outcome)) = retained else {
        return Ok(None);
    };
    // This is the exact schema-63 identity. Its inputs come only from the
    // frozen receipt basis and the matching address, never from a new card.
    let token = chess::id(&[
        &dataset,
        &work.game,
        &work.ply.to_string(),
        &detector.to_string(),
        "1",
        &work.fen,
        &position,
        &played,
        &roots,
        "fork",
    ]);
    Ok((work.token == token).then_some(outcome))
}

fn pre_precedence_fork_verdict(db: &Connection, work: &Work) -> Result<Option<String>> {
    if work.kind != FindingKind::Fork
        || work.depth != tactic_qualification::DEPTH
        || db.pragma_query_value(None, "user_version", |row| row.get::<_, u8>(0))? < 68
    {
        return Ok(None);
    }
    let record = db
        .query_row(
            "SELECT dataset,detector_version,position_id,played_move,roots,recheck_version,outcome
         FROM retained_fork_precedence_verdicts
         WHERE game_id=?1 AND ply=?2 AND fen=?3 AND dataset=(SELECT dataset FROM metadata)",
            params![work.game, work.ply, work.fen],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((dataset, detector, position, played, roots, version, outcome)) = record else {
        return Ok(None);
    };
    let detector = detector.to_string();
    let ply = work.ply.to_string();
    let mut identity = vec![
        dataset.as_str(),
        &work.game,
        &ply,
        &detector,
        "1",
        &work.fen,
        &position,
        &played,
        &roots,
        "fork",
        "scored-payoff-v1",
    ];
    if let Some(version) = &version {
        identity.extend(["retained", version]);
    }
    Ok((work.token == chess::id(&identity)).then_some(outcome))
}

/// Retained independent detectors saved a unique score winner. Its
/// geometry alone is insufficient. Use the current legal payoff and
/// safety tests on that exact move, without asking for new engine work.
pub(crate) fn retained_opportunity(
    board: &Chess,
    best: &str,
    deadline: Instant,
) -> Result<Option<games::trends::Motif>> {
    use line_tactics::Family::{Discovery, Pin, Skewer};
    use tactic_qualification::material::{CandidateView, verified_root};
    let movement = chess::parse_move(board, best)?;
    let captures = [best.to_owned()];
    let fork = chess::forks::root_for_move(board, movement, deadline)?;
    let lines = line_tactics::roots_for_move(board, movement, &[Pin, Skewer, Discovery], deadline)?;
    let view = CandidateView {
        captures: if movement.is_capture() { &captures } else { &[] },
        forks: fork.as_slice(),
        lines: &lines,
    };
    let Some(choice) = verified_root(board, view, best, deadline)? else {
        return Ok(None);
    };
    if !safe_material_route(board, &choice.payoff.movements, &choice.payoff.endings, deadline)?
        || chess::mates::has_short_mate(board, deadline)?
    {
        return Ok(None);
    }
    Ok(Some(simplest::family(&choice.motif)))
}

// Supplemental analytics runs only during read-side preparation. A short
// remaining budget or unavailable proof cannot prevent teaching settlement.
fn supplemental_deadline(deadline: Instant) -> Option<Instant> {
    let now = Instant::now();
    (deadline.saturating_duration_since(now) >= Duration::from_millis(100))
        .then_some(now + Duration::from_millis(25))
}

fn optional_opportunity(board: &Chess, best: &str, deadline: Instant) -> Option<games::trends::Motif> {
    retained_opportunity(board, best, supplemental_deadline(deadline)?).ok().flatten()
}

// No capture answers can be published once Catalog has replaced this lesson.
// Checking the group and proving its best move share one supplemental budget.
fn replaced_capture(
    board: &Chess, answers: Option<&[String]>, deadline: Instant,
) -> Option<PreparedMaterial> {
    let answers = answers?;
    let deadline = supplemental_deadline(deadline)?;
    if !safe_answers(board, answers, deadline).ok()? {
        return None;
    }
    retained_opportunity(board, answers.first()?, deadline).ok().flatten().map(PreparedMaterial::VerifiedRoot)
}

pub(crate) fn prepare_submission(
    db: &Connection,
    work: &Work,
    evidence: &Evidence,
    followups: &[ScoredPosition],
    deadline: Instant,
) -> Result<Option<PreparedMaterial>> {
    ensure!(Instant::now() < deadline, Unavailable);
    if let Some(outcome) = retained_fork_verdict(db, work)? {
        return Ok(Some(PreparedMaterial::Committed(outcome)));
    }
    if let Some(outcome) = pre_precedence_fork_verdict(db, work)? {
        return Ok(Some(PreparedMaterial::Committed(outcome)));
    }
    ensure!(
        followups.len() <= TACTIC_FOLLOWUP_LIMIT,
        InvalidEvidence(anyhow::anyhow!("Too many tactic follow-up frames"))
    );
    let candidate = addressed(db, work)?;
    if let Some(outcome) = candidate.result {
        return Ok(Some(PreparedMaterial::Committed(outcome)));
    }
    if candidate.capture_answer_recheck {
        ensure!(
            followups.is_empty(),
            InvalidEvidence(anyhow::anyhow!("Unexpected capture follow-up"))
        );
        return answer_recheck::prepare(db, &candidate, evidence, deadline);
    }
    let board = checked_position(&work.fen, &candidate.position, &candidate.played)?;
    let Evidence::Evaluated { engine, lines, .. } = evidence else {
        return Err(InvalidEvidence(anyhow::anyhow!("No complete tactic evaluation")).into());
    };
    let (decision, capture_answers) = if work.kind == FindingKind::Capture {
        tactic_qualification::qualify_capture(&board, &candidate.roots, &candidate.played, evidence)
            .map_err(InvalidEvidence)?
    } else {
        let decision = tactic_qualification::qualify(&board, &candidate.roots, evidence)
            .map_err(InvalidEvidence)?;
        (decision, None)
    };
    if game_mates::scored_mate(&board, lines)
        || chess::mates::prove(&board, deadline)
            .map_err(|_| Unavailable)?
            .is_some()
    {
        return Ok(Some(PreparedMaterial::MateTakesPrecedence));
    }
    if db::Database::version(db)? >= db::GAME_MATERIAL_VERDICT_SCHEMA
        && game_mates::has_material_mate(db, &work.game, work.ply, &work.fen, &candidate.played)?
    {
        return Ok(None);
    }
    if work.kind == FindingKind::Capture {
        let grouped = if answer_recheck::available(db)? {
            capture_answers
        } else {
            None
        };
        let answers = grouped
            .or_else(|| match decision {
                Decision::Unique(best) if best != candidate.played => Some(vec![best.to_owned()]),
                _ => None,
            });
        if catalog::material_verdict_revision(db, &work.game, work.ply)? > 0 {
            return Ok(replaced_capture(&board, answers.as_deref(), deadline));
        }
        return match answers {
            Some(answers) if safe_answers(&board, &answers, deadline)? => {
                let opportunity = answers.first().and_then(|root| optional_opportunity(&board, root, deadline));
                Ok(Some(PreparedMaterial::CaptureAnswers(answers, opportunity)))
            }
            Some(_) => Ok(Some(PreparedMaterial::UnsafeCapture)),
            None => Ok(None),
        };
    }
    let Decision::Unique(best) = decision else {
        return Ok(None);
    };
    let opportunity = || {
        if candidate.recheck { None } else { optional_opportunity(&board, best, deadline) }
    };
    // A newer lesson suppresses only lesson preparation, never the root proof.
    if best == candidate.played || catalog::material_verdict_revision(db, &work.game, work.ply)? > 0 {
        return Ok(opportunity().map(PreparedMaterial::VerifiedRoot));
    }
    if allows_short_mate(&board, best, deadline)?
        || candidate
            .retained_root
            .as_deref()
            .is_some_and(|root| root != best)
    {
        return Ok(None);
    }
    let played = chess::parse_move(&board, &candidate.played)?;
    if chess::missed_captures(&board, played)
        .iter()
        .any(|capture| capture == best)
    {
        return Ok(Some(PreparedMaterial::Unproved(opportunity())));
    }
    if !candidate.recheck && !catalog::can_publish_game_line(db, &work.game, work.ply)? {
        return Ok(opportunity().map(PreparedMaterial::VerifiedRoot));
    }
    let mut prepared = if matches!(work.kind, FindingKind::Line(_)) {
        prepare_line(&board, &candidate, best, engine, followups, deadline)?
    } else {
        prepare_fork(&board, &candidate, best, engine, followups, deadline)?
    };
    if let Some(PreparedMaterial::Lesson { opportunity: slot, .. } | PreparedMaterial::Unproved(slot)) = &mut prepared {
        *slot = opportunity();
    }
    Ok(prepared)
}

fn prepare_fork(
    board: &Chess,
    candidate: &Candidate,
    best: &str,
    engine: &str,
    followups: &[ScoredPosition],
    deadline: Instant,
) -> Result<Option<PreparedMaterial>> {
    let work = &candidate.work;
    let root = candidate
        .forks
        .iter()
        .find(|root| root.movement == best)
        .ok_or_else(|| anyhow::anyhow!("Qualified fork is absent from the detector result"))?;
    let targets = chess::forks::verified_targets(board, root)?;
    let alternatives =
        chess::forks::direct_captures(board, root, deadline).map_err(|_| Unavailable)?;
    let followups =
        match compare_direct_captures(board, work, engine, best, alternatives, followups)? {
            CaptureComparison::Continue(followups) => followups,
            CaptureComparison::Decision(decision) => return Ok(Some(decision)),
        };
    let proof = scored_fork(board, root, followups, deadline)?;
    ensure!(Instant::now() < deadline, Unavailable);
    let payoff = match proof {
        ScoredFork::Need(fen) => return Ok(Some(PreparedMaterial::NeedPosition(fen))),
        ScoredFork::Unproved => return Ok(Some(PreparedMaterial::Unproved(None))),
        ScoredFork::Proved(payoff) => payoff,
    };
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    if !safe_material_route(board, &payoff.movements, &payoff.endings, deadline)? {
        return Ok(Some(PreparedMaterial::Unproved(None)));
    }
    Ok(Some(PreparedMaterial::Lesson {
        solution: material_exercise(&card, board, payoff, "4")?,
        label: root.piece.label(),
        class: GameLineClass::Fork,
        opportunity: None,
        feedback: LessonFeedback::ForkTargets(targets),
    }))
}

fn prepare_line(
    board: &Chess,
    candidate: &Candidate,
    best: &str,
    engine: &str,
    followups: &[ScoredPosition],
    deadline: Instant,
) -> Result<Option<PreparedMaterial>> {
    let work = &candidate.work;
    let mut selected: Option<(&line_tactics::Root, line_tactics::Proof)> = None;
    for root in candidate.line_roots.iter().filter(|root| root.movement == best) {
        let Some(proof) = line_tactics::prove(board, root, deadline).map_err(|_| Unavailable)? else {
            continue;
        };
        if selected.as_ref().is_none_or(|(previous_root, previous)| {
            (proof.payoff.movements.len(), &proof.payoff.movements, root.kind.route_preference())
                < (previous.payoff.movements.len(), &previous.payoff.movements, previous_root.kind.route_preference())
        }) {
            selected = Some((root, proof));
        }
    }
    let Some((root, proof)) = selected else {
        return Ok(Some(PreparedMaterial::Unproved(None)));
    };
    let followups =
        match compare_direct_captures(board, work, engine, best, proof.direct_captures, followups)? {
            CaptureComparison::Continue(followups) => followups,
            CaptureComparison::Decision(decision) => return Ok(Some(decision)),
        };
    ensure!(followups.is_empty(), InvalidEvidence(anyhow::anyhow!("Unexpected tactic follow-up")));
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    if !safe_material_route(
        board,
        &proof.payoff.movements,
        &proof.payoff.endings,
        deadline,
    )? {
        return Ok(Some(PreparedMaterial::Unproved(None)));
    }
    let moves = serde_json::to_string(&(&proof.payoff.movements, &proof.payoff.endings))?;
    let revision = chess::id(&["game-line-1", &work.token, &moves]);
    Ok(Some(PreparedMaterial::Lesson {
        solution: material_exercise(&card, board, proof.payoff, &revision)?,
        label: root.kind.label(),
        class: GameLineClass::Motif(root.kind.route_preference()),
        opportunity: None,
        feedback: LessonFeedback::Arrows(proof.arrows),
    }))
}

enum CaptureComparison<'a> {
    Continue(&'a [ScoredPosition]),
    Decision(PreparedMaterial),
}

fn compare_direct_captures<'a>(
    board: &Chess,
    work: &Work,
    engine: &str,
    best: &str,
    mut alternatives: Vec<String>,
    followups: &'a [ScoredPosition],
) -> Result<CaptureComparison<'a>> {
    if alternatives.is_empty() {
        return Ok(CaptureComparison::Continue(followups));
    }
    alternatives.insert(0, best.to_owned());
    let Some((frame, remaining)) = followups.split_first() else {
        return Ok(CaptureComparison::Decision(PreparedMaterial::NeedForkComparison(alternatives)));
    };
    let validate = || -> Result<Evidence> {
        ensure!(frame.fen == work.fen, "Capture comparison position changed");
        let evidence = serde_json::from_value(frame.evidence.clone())?;
        ensure!(
            matches!(&evidence, Evidence::Evaluated { engine: compared, .. } if compared == engine),
            "Capture comparison engine changed"
        );
        tactic_qualification::validated_roots(board, &alternatives, FORK_COMPARISON_DEPTH, &evidence)?;
        Ok(evidence)
    };
    let Evidence::Evaluated { lines, .. } = validate().map_err(InvalidEvidence)? else {
        unreachable!("A validated comparison is an evaluated frame");
    };
    if game_mates::scored_mate(board, &lines) {
        return Ok(CaptureComparison::Decision(PreparedMaterial::MateTakesPrecedence));
    }
    if !tactic_qualification::leads_by_clear_margin(&lines, best) {
        return Ok(CaptureComparison::Decision(PreparedMaterial::Unproved(None)));
    }
    Ok(CaptureComparison::Continue(remaining))
}

enum ScoredFork {
    Need(String),
    Unproved,
    Proved(chess::forks::Payoff),
}

fn scored_fork(
    board: &Chess,
    root: &chess::forks::ForkRoot,
    followups: &[ScoredPosition],
    deadline: Instant,
) -> Result<ScoredFork> {
    ensure!(
        followups.len() <= 2,
        InvalidEvidence(anyhow::anyhow!("Too many follow-up frames"))
    );
    let Some(draft) = chess::forks::payoff(board, root, deadline)? else {
        return Ok(ScoredFork::Unproved);
    };
    let prefix = &draft.movements[..2];
    let start = chess::fen(board);
    let position_at = |moves: &[String]| {
        chess::board_at(
            &chess::Route {
                fen: start.clone(),
                moves: moves.to_vec(),
            },
            moves.len(),
        )
    };
    let defended = position_at(prefix)?;
    let Some(frame) = followups.first() else {
        return Ok(ScoredFork::Need(chess::fen(&defended)));
    };
    let Some(best) = scored_choice(&defended, frame, &chess::legal(&defended))? else {
        return Ok(ScoredFork::Unproved);
    };
    let Some(mut payoff) = chess::forks::scored_capture(board, prefix, &best, deadline)? else {
        return Ok(ScoredFork::Unproved);
    };
    if payoff.movements.len() == 5 {
        let before_retake = position_at(&payoff.movements[..4])?;
        let Some(frame) = followups.get(1) else {
            return Ok(ScoredFork::Need(chess::fen(&before_retake)));
        };
        let mut proved = std::mem::take(&mut payoff.endings);
        proved.push(payoff.movements[4].clone());
        let Some(best) = scored_choice(&before_retake, frame, &proved)? else {
            return Ok(ScoredFork::Unproved);
        };
        payoff.movements[4] = best;
    } else {
        ensure!(
            followups.len() == 1,
            InvalidEvidence(anyhow::anyhow!("Unexpected retake frame"))
        );
    }
    Ok(ScoredFork::Proved(payoff))
}

fn scored_choice(
    board: &Chess,
    frame: &ScoredPosition,
    candidates: &[String],
) -> Result<Option<String>> {
    ensure!(
        frame.fen == chess::fen(board),
        InvalidEvidence(anyhow::anyhow!("Follow-up position changed"))
    );
    let evidence =
        serde_json::from_value(frame.evidence.clone()).map_err(|e| InvalidEvidence(e.into()))?;
    Ok(
        match tactic_qualification::qualify(board, candidates, &evidence)
            .map_err(InvalidEvidence)?
        {
            Decision::Unique(best) => Some(best.to_owned()),
            _ => None,
        },
    )
}

#[cfg(test)]
pub fn submit(
    db: &mut Connection,
    work: &Work,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<String> {
    let mut followups = Vec::new();
    let mut payoff_frames = 0;
    let prepared = loop {
        let prepared = prepare_submission(db, work, evidence, &followups, deadline)?;
        let fen = match prepared {
            Some(PreparedMaterial::NeedPosition(fen)) => fen,
            Some(PreparedMaterial::NeedForkComparison(roots)) => {
                let mut comparison = work.clone();
                comparison.depth = FORK_COMPARISON_DEPTH;
                let mut evidence = test_support::fixture_evidence(&comparison, &roots[0])?;
                if let Evidence::Evaluated { lines, .. } = &mut evidence {
                    lines.retain(|line| roots.contains(&line.first_move));
                }
                followups.push(ScoredPosition {
                    fen: work.fen.clone(),
                    evidence: serde_json::to_value(evidence)?,
                });
                continue;
            }
            _ => break prepared,
        };
        let candidate = addressed(db, work)?;
        let root_board = chess::position(&work.fen)?;
        let Decision::Unique(best) =
            tactic_qualification::qualify(&root_board, &candidate.roots, evidence)?
        else {
            unreachable!("No follow-up for an unqualified root");
        };
        let (_, route, _) = {
            let (lesson, label, targets) =
                fork_lesson("fixture", &root_board, &candidate.forks, best, deadline)?;
            (label, lesson.route().clone(), targets)
        };
        let best = &route.moves[2 + 2 * payoff_frames];
        let mut position = work.clone();
        position.fen = fen.clone();
        let evidence = serde_json::to_value(test_support::fixture_evidence(&position, best)?)?;
        followups.push(ScoredPosition { fen, evidence });
        payoff_frames += 1;
    };
    submit_prepared(db, work, evidence, prepared, deadline)
}

#[cfg(test)]
pub(crate) fn submit_prepared(
    db: &mut Connection,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<PreparedMaterial>,
    deadline: Instant,
) -> Result<String> {
    submit_with_permit(db, work, evidence, prepared, deadline, PublicationPermit::Granted)
}

#[cfg(test)]
fn submit_with_permit(
    db: &mut Connection,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<PreparedMaterial>,
    deadline: Instant,
    permit: PublicationPermit,
) -> Result<String> {
    let safety = prepare_material_audit_safety(db, &work.game, work.ply, deadline)?;
    bounded_transaction(db, deadline, |tx| {
        publish(tx, work, evidence, prepared.as_ref(), safety.as_ref(), permit).map(|(outcome, _)| outcome)
    })
}

#[derive(Clone, Copy)]
pub(crate) enum PublicationPermit {
    Probe,
    Granted,
}

#[derive(Debug)]
pub(crate) struct NeedsPacing;

impl std::fmt::Display for NeedsPacing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Tactic publication needs Queue pacing")
    }
}

impl std::error::Error for NeedsPacing {}

impl PublicationPermit {
    fn require(self) -> Result<()> {
        ensure!(matches!(self, Self::Granted), NeedsPacing);
        Ok(())
    }
}

fn prepared_learner_mate(prepared: Option<&PreparedMaterial>) -> bool {
    matches!(
        prepared,
        Some(PreparedMaterial::MateTakesPrecedence)
            | Some(PreparedMaterial::CaptureAnswerRecheck(
                answer_recheck::RecheckDecision::LearnerMate
            ))
    )
}

fn prepared_opportunity(prepared: Option<&PreparedMaterial>) -> Option<games::trends::Motif> {
    match prepared? {
        PreparedMaterial::VerifiedRoot(motif) => Some(*motif),
        PreparedMaterial::Lesson { opportunity, .. }
        | PreparedMaterial::Unproved(opportunity)
        | PreparedMaterial::CaptureAnswers(_, opportunity)
        | PreparedMaterial::CaptureAnswerRecheck(
            answer_recheck::RecheckDecision::Answers(_, opportunity),
        ) => *opportunity,
        _ => None,
    }
}

pub(crate) fn publish(
    tx: &Transaction<'_>,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<&PreparedMaterial>,
    audit_safety: Option<&MaterialAuditSafety>,
    permit: PublicationPermit,
) -> Result<(String, QueueAdmissions)> {
    let mut admissions = QueueAdmissions::default();
    let candidate = addressed(tx, work)?;
    if let Some(result) = candidate.result {
        return Ok((result, admissions));
    }
    let learner_mate = prepared_learner_mate(prepared);
    let material_authority = db::Database::version(tx)? >= db::GAME_MATERIAL_VERDICT_SCHEMA;
    if learner_mate && material_authority {
        game_mates::accept_material_mate(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
        crate::game_puzzles::withdraw_material(tx, &work.game, work.ply)?;
    }
    if material_authority && learner_mate {
        games::missed_tactics::withdraw_material_review(tx, &work.game, work.ply)?;
    }
    let accepted_mate = material_authority
        && game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
    // Games accepts the proved comparison regardless of Catalog's lesson state.
    // Keep this in the same transaction as settlement, including its kept paths.
    let before = tx.total_changes();
    if let Some(motif) = prepared_opportunity(prepared)
        && !accepted_mate && !game_mates::has_accepted_mate(tx, &work.game, work.ply)?
    {
        use games::trends::{Outcome, Verdict};
        let Evidence::Evaluated { lines, .. } = evidence else { return Err(StaleWork.into()) };
        let solution = lines.first().ok_or(StaleWork)?.first_move.as_str();
        let outcome = if solution == candidate.played { Outcome::Found } else { Outcome::Missed };
        games::trends::record_live(tx, &work.game, work.ply, 0, &candidate.played,
            Some(Verdict { motif, outcome, solution }))?;
    }
    let replaced = !learner_mate && catalog::material_verdict_revision(tx, &work.game, work.ply)? > 0;
    if replaced && (work.kind == FindingKind::Capture || candidate.recheck) {
        settle_replaced_material(tx, &candidate, evidence)?;
        return Ok(("kept".to_owned(), admissions));
    }
    if candidate.capture_answer_recheck {
        let Some(PreparedMaterial::CaptureAnswerRecheck(decision)) = prepared else {
            return Err(StaleWork.into());
        };
        let result = answer_recheck::apply(tx, &candidate, evidence, decision, permit)?;
        if material_authority && matches!(result.as_str(), "published" | "revised") {
            crate::game_tactic_reconcile::link_accepted_study(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
        }
        return Ok((result, admissions));
    }
    let board = checked_position(&work.fen, &candidate.position, &candidate.played)?;
    let decision = tactic_qualification::qualify(&board, &candidate.roots, evidence)
        .map_err(InvalidEvidence)?;
    let verified_move = match decision {
        Decision::Unique(best) => Some(best),
        _ => None,
    };
    let answer = verified_move.filter(|&best| best != candidate.played);
    let claim = game_mates::material_claim(tx, &work.game, work.ply)?;
    let held = claim != game_mates::MaterialClaim::Open;
    let mate_precedence = !held && (learner_mate || accepted_mate);
    if candidate.recheck {
        if material_authority && mate_precedence && catalog::active_game_material(tx, &work.game, work.ply)? {
            permit.require()?;
            catalog::withdraw_game_material_at(tx, &work.game, work.ply)?;
        }
        let prepared = if held || mate_precedence {
            None
        } else {
            prepared
        };
        let outcome = finish_fork_recheck(
            tx,
            work,
            &candidate,
            evidence,
            prepared,
            learner_mate,
            permit,
        )?;
        if material_authority && outcome == "published" {
            crate::game_tactic_reconcile::link_accepted_study(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
        }
        ensure!(
            tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
            "Fork recheck exceeds its transaction row budget"
        );
        return Ok((outcome.to_owned(), admissions));
    }
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    let capture_answers = match prepared {
        Some(PreparedMaterial::CaptureAnswers(answers, _)) => Some(answers.as_slice()),
        _ => None,
    };
    let committed_answer_set = match &prepared {
        Some(PreparedMaterial::CaptureAnswers(answers, _)) if !mate_precedence && answers.len() > 1 => {
            Some(serde_json::to_string(answers)?)
        }
        _ => None,
    };
    if work.kind == FindingKind::Capture {
        if !held && !mate_precedence {
            let changes_queue =
                match catalog::capture_queue_impact(tx, &work.game, work.ply, capture_answers)? {
                    catalog::CaptureQueueImpact::None => false,
                    catalog::CaptureQueueImpact::CancelRetired { card } => {
                        queue_store::cancel_changes_order(tx, &card)?
                    }
                    catalog::CaptureQueueImpact::ChangesCatalog => true,
                };
            if changes_queue {
                permit.require()?;
            }
        }
        catalog::finish_deferred_game_capture(
            tx,
            &card,
            !held && !mate_precedence && capture_answers.is_some(),
        )?;
    }
    // Fork and line receipts still retain their unique move for Games.
    let (outcome, removed) = if held || replaced {
        ("kept", false)
    } else if mate_precedence {
        if catalog::active_game_material(tx, &work.game, work.ply)? {
            permit.require()?;
        }
        let removed = if material_authority {
            crate::game_tactic_publication::withdraw_material(tx, &work.game, work.ply)?
        } else {
            catalog::withdraw_game_material_at(tx, &work.game, work.ply)?
        };
        ("best_outside_candidates", removed)
    } else {
        match work.kind {
            FindingKind::Fork | FindingKind::Line(_) => (
                if answer.is_some() {
                    apply_line_lesson(tx, work, &candidate.played, evidence, prepared, permit)?
                } else {
                    rejection(decision)
                },
                false,
            ),
            FindingKind::Simple { .. } => unreachable!("separate simple tactic submission"),
            FindingKind::Capture => {
                let rejected = if matches!(prepared, Some(PreparedMaterial::UnsafeCapture)) {
                    "best_outside_candidates"
                } else {
                    rejection(decision)
                };
                let result = apply_capture(tx, work, &candidate, rejected, capture_answers)?;
                if let Some(answers) = capture_answers {
                    if catalog::qualified_capture_is_current(tx, &card, answers)? {
                        publish_capture_feedback(
                            tx,
                            &card,
                            &work.fen,
                            answers,
                            &candidate.played,
                            evidence,
                        )?;
                    }
                }
                result
            }
        }
    };
    if matches!(outcome, "published" | "narrowed") {
        let day = games::archived_source_day(tx, &work.game)?;
        catalog::publish_game_puzzle_day(tx, &card, day)?;
        if material_authority {
            crate::game_tactic_reconcile::link_accepted_study(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
        }
    }
    let encoded = serde_json::to_string(evidence)?;
    if work.kind == FindingKind::Capture {
        tx.execute(
            "UPDATE capture_qualification SET outcome=?3,evidence=?4,last_error=NULL,removed_card=?5
             WHERE game_id=?1 AND ply=?2",
            params![work.game, work.ply, outcome, encoded, removed],
        )?;
        if let Some(answers) = committed_answer_set {
            tx.execute(
                "UPDATE capture_qualification SET accepted_answers=?3 WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply, answers],
            )?;
        }
        if claim == game_mates::MaterialClaim::AwaitingCapture {
            admissions.findings += settle_capture_material_audit(tx, &work.game, work.ply, None, audit_safety, permit)?;
        }
    } else if let FindingKind::Line(id) = work.kind {
        line_qualification::settle(tx, id, outcome, verified_move, learner_mate)?;
    } else {
        tx.execute(
            "UPDATE fork_findings SET outcome=?3,evidence=?4,last_error=NULL,verified_move=?5,
                                      learner_mate=?6 WHERE game_id=?1 AND ply=?2",
            params![
                work.game,
                work.ply,
                outcome,
                encoded,
                verified_move,
                learner_mate
            ],
        )?;
        let verified = verified_move.map(|movement| {
            candidate.forks.iter().find(|root| root.movement == movement)
                .map(|root| (root.piece, movement))
                .context("Verified fork does not identify a detector root")
        }).transpose()?;
        let better = better_capture(&board, &candidate.played, decision)?;
        games::missed_tactics::project_retained_fork_review(
            tx, &work.game, work.ply, verified, better, outcome == "published",
        )?;
    }
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        "Tactic qualification exceeds its transaction row budget"
    );
    Ok((outcome.to_owned(), admissions))
}

fn settle_replaced_material(tx: &Transaction<'_>, candidate: &Candidate, evidence: &Evidence) -> Result<()> {
    let work = &candidate.work;
    if candidate.capture_answer_recheck || candidate.recheck {
        let pending = if candidate.capture_answer_recheck {
            "capture_answer_recheck"
        } else {
            "fork_payoff_recheck"
        };
        tx.execute(
            &format!("UPDATE {pending} SET outcome='kept',last_error=NULL WHERE game_id=?1 AND ply=?2 AND outcome IS NULL"),
            params![work.game, work.ply],
        )?;
    } else {
        tx.execute(
            "UPDATE capture_qualification SET outcome='kept',last_error=NULL,evidence=?3
             WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
            params![work.game, work.ply, serde_json::to_string(evidence)?],
        )?;
    }
    Ok(())
}

fn apply_line_lesson(
    tx: &Transaction<'_>,
    work: &Work,
    played: &str,
    evidence: &Evidence,
    prepared: Option<&PreparedMaterial>,
    permit: PublicationPermit,
) -> Result<&'static str> {
    let (solution, label, class, feedback) = match prepared {
        Some(PreparedMaterial::Unproved(_)) => {
            return Ok("kept");
        }
        Some(PreparedMaterial::Lesson {
            solution,
            label,
            class,
            feedback,
            ..
        }) => (solution, label, *class, feedback),
        _ if !catalog::can_publish_game_line(tx, &work.game, work.ply)? => return Ok("kept"),
        _ => return Err(StaleWork.into()),
    };
    let Some(publication) = catalog::plan_game_line_publication(
        tx, &work.game, work.ply, played, solution, label, class,
    )?
    else {
        return Ok("kept");
    };
    permit.require()?;
    publication.apply()?;
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    let best = &solution.route().moves[0];
    match feedback {
        LessonFeedback::ForkTargets(targets) => game_tactic_feedback::publish(
            tx,
            &card,
            &work.fen,
            best,
            solution.version(),
            played,
            evidence,
            targets,
        )?,
        LessonFeedback::Arrows(arrows) => game_tactic_feedback::publish_with_arrows(
            tx,
            &card,
            &work.fen,
            best,
            solution.version(),
            played,
            evidence,
            arrows,
        )?,
    }
    Ok("published")
}

pub(crate) fn hold_retained_forks(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("fork_payoff_recheck.sql"))?;
    let mut order =
        tx.prepare("SELECT card FROM fork_payoff_recheck WHERE awaiting_mate=0 ORDER BY card")?;
    let mut rows = order.query([])?;
    while let Some(row) = rows.next()? {
        catalog::retire_unverified_game_tactic(tx, row.get_ref(0)?.as_str()?)?;
    }
    Ok(())
}

fn finish_fork_recheck(
    tx: &Transaction<'_>,
    work: &Work,
    candidate: &Candidate,
    evidence: &Evidence,
    prepared: Option<&PreparedMaterial>,
    learner_mate: bool,
    permit: PublicationPermit,
) -> Result<&'static str> {
    let outcome = match prepared {
        Some(PreparedMaterial::Lesson {
            solution,
            label,
            feedback: LessonFeedback::ForkTargets(targets),
            ..
        }) => {
            let (card, previous): (String, String) = tx.query_row(
                "SELECT card,version FROM fork_payoff_recheck WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if catalog::held_fork_matches(tx, &card, &previous)? {
                permit.require()?;
            }
            if catalog::release_rechecked_fork(tx, &card, &previous, solution, label)? {
                game_tactic_feedback::publish(
                    tx,
                    &card,
                    &work.fen,
                    &solution.route().moves[0],
                    solution.version(),
                    &candidate.played,
                    evidence,
                    targets,
                )?;
                let day = games::archived_source_day(tx, &work.game)?;
                catalog::publish_game_puzzle_day(tx, &card, day)?;
                "published"
            } else {
                "kept"
            }
        }
        Some(
            PreparedMaterial::Committed(_)
            | PreparedMaterial::UnsafeCapture
            | PreparedMaterial::CaptureAnswers(_, _)
            | PreparedMaterial::CaptureAnswerRecheck(_)
            | PreparedMaterial::NeedPosition(_)
            | PreparedMaterial::NeedForkComparison(_)
            | PreparedMaterial::Lesson { feedback: LessonFeedback::Arrows(_), .. },
        ) => {
            return Err(StaleWork.into());
        }
        Some(
            PreparedMaterial::Unproved(_)
            | PreparedMaterial::VerifiedRoot(_)
            | PreparedMaterial::MateTakesPrecedence,
        )
        | None => "kept",
    };
    tx.execute(
        "UPDATE fork_payoff_recheck SET outcome=?3,learner_mate=?4,last_error=NULL
         WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
        params![work.game, work.ply, outcome, learner_mate],
    )?;
    Ok(outcome)
}

#[cfg(test)]
fn fork_reports_mate(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM fork_findings WHERE game_id=?1 AND ply=?2 AND learner_mate=1)
             OR EXISTS(SELECT 1 FROM fork_payoff_recheck WHERE game_id=?1 AND ply=?2 AND learner_mate=1)",
        params![game, ply],
        |row| row.get(0),
    )?)
}

fn supersede_fork_recheck(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE fork_payoff_recheck SET awaiting_mate=0,outcome='superseded',last_error=NULL
         WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
        params![game, ply],
    )? == 1)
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
    best: &str,
    deadline: Instant,
) -> Result<(PublishedExercise, &'static str, [String; 2])> {
    let root = forks
        .iter()
        .find(|fork| fork.movement == best)
        .ok_or_else(|| anyhow::anyhow!("Qualified fork is absent from the detector result"))?;
    let targets = chess::forks::verified_targets(board, root)?;
    let payoff = chess::forks::payoff(board, root, deadline)?.ok_or(UnprovedForkPayoff)?;
    Ok((
        material_exercise(card, board, payoff, "2")?,
        root.piece.label(),
        targets,
    ))
}

/// Exact opponent mate proof vetoes a material answer even if its engine score is favorable.
pub(crate) fn allows_short_mate(board: &Chess, answer: &str, deadline: Instant) -> Result<bool> {
    crate::tactic_qualification::material::allows_short_mate(board, answer, deadline)
        .map_err(|error| if error.is::<crate::tactic_qualification::material::ProofUnavailable>() {
            Unavailable.into()
        } else { error })
}

pub(crate) fn safe_answers(board: &Chess, answers: &[String], deadline: Instant) -> Result<bool> {
    for answer in answers {
        if allows_short_mate(board, answer, deadline)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn safe_material_route(
    board: &Chess,
    moves: &[String],
    endings: &[String],
    deadline: Instant,
) -> Result<bool> {
    crate::tactic_qualification::material::safe_material_route(board, moves, endings, deadline)
        .map_err(|error| if error.is::<crate::tactic_qualification::material::ProofUnavailable>() {
            Unavailable.into()
        } else { error })
}

fn material_exercise(
    card: &str,
    board: &Chess,
    payoff: chess::forks::Payoff,
    version: &str,
) -> Result<PublishedExercise> {
    let route = chess::Route {
        fen: chess::fen(board),
        moves: payoff.movements.clone(),
    };
    PublishedExercise::from_source("exercise", card, version.to_owned(), route)?.with_branches(
        vec![Branch {
            moves: payoff.movements,
            endings: payoff.endings,
            checkmate_finish: false,
        }],
    )
}

fn retained_material_is_safe(
    material: &catalog::RetainedGameMaterial,
    line: Option<&crate::full_line_store::RetainedMaterialLine>,
    deadline: Instant,
) -> Result<bool> {
    let board = chess::position(&material.route.fen)?;
    ensure!(!material.answers.is_empty(), "Missing retained tactic answers");
    chess::validate_solver_route(material.route.clone())?;
    if !safe_answers(&board, &material.answers, deadline)?
        || !safe_material_route(&board, &material.route.moves, &[], deadline)?
    {
        return Ok(false);
    }
    if let Some(line) = line {
        ensure!(line.publication.route == material.route, "Retained material route changed");
        if let Some(branches) = &line.branches {
            let branches = serde_json::from_str(branches)?;
            let exercise = PublishedExercise::from_source(
                "exercise", &material.card, line.publication.version.clone(), material.route.clone(),
            )?.with_branches(branches)?;
            for branch in exercise.branches() {
                if !safe_material_route(&board, &branch.moves, &branch.endings, deadline)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

pub(crate) struct MaterialAuditSafety {
    material: catalog::RetainedGameMaterial,
    line: Option<crate::full_line_store::RetainedMaterialLine>,
    safe_moves: std::collections::HashSet<String>,
    safe_publication: bool,
}

/// Prepare a certificate for the held Catalog version and its exact board.
/// The writer checks identity and applies the result without Chess search.
pub(crate) fn prepare_material_audit_safety(
    db: &Connection,
    game: &str,
    ply: usize,
    deadline: Instant,
) -> Result<Option<MaterialAuditSafety>> {
    let Some(card) = game_mates::audit_card(db, game, ply)? else {
        return Ok(None);
    };
    let material = catalog::retained_game_material(db, &card.card)?;
    ensure!(material.route.fen == card.fen, "Held material position changed");
    let line = crate::full_line_store::retained_material_line(db, &card.card)?;
    let safe_publication = retained_material_is_safe(&material, line.as_ref(), deadline)?;
    let board = chess::position(&card.fen)?;
    let mut safe_moves = std::collections::HashSet::new();
    for movement in chess::legal(&board) {
        if !allows_short_mate(&board, &movement, deadline)? {
            safe_moves.insert(movement);
        }
    }
    Ok(Some(MaterialAuditSafety { material, line, safe_moves, safe_publication }))
}

/// Walk the eligible game material in one stopped snapshot.
pub(crate) fn audit_game_material(
    db: &Connection,
    unsafe_card: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    audit_game_material_before(db, Instant::now() + Duration::from_secs(100), unsafe_card)
}

fn audit_game_material_before(
    db: &Connection,
    deadline: Instant,
    mut unsafe_card: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    // Both callers own a stopped migration or a disposable read snapshot.
    db.progress_handler(500, Some(move || Instant::now() >= deadline));
    let result = (|| {
        let mut after = String::new();
        while let Some(material) = catalog::next_retained_game_material(db, &after)? {
            ensure!(Instant::now() < deadline, Unavailable);
            after.clone_from(&material.card);
            if !game_mates::is_cataloged_mate(db, &material.card)?
                && !retained_material_is_safe(
                    &material,
                    crate::full_line_store::retained_material_line(db, &material.card)?.as_ref(),
                    deadline,
                )?
            {
                unsafe_card(&material.card)?;
            }
        }
        ensure!(Instant::now() < deadline, Unavailable);
        Ok(())
    })();
    db.progress_handler(0, None::<fn() -> bool>);
    result
}

/// Stopped repair for grades and engine verdicts accepted by an older release.
pub(crate) fn retire_unsafe_material(tx: &Transaction<'_>) -> Result<()> {
    audit_game_material(tx, |card| {
        catalog::retire_unverified_game_tactic(tx, card)?;
        tx.execute("INSERT INTO game_material_mate_withdrawals VALUES (?1)", [card])?;
        Ok(())
    })
}

pub(crate) fn upgrade_game_tactic_feedback(tx: &Transaction<'_>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(100);
    let mut query = tx.prepare(
        "SELECT t.id,t.game_id,t.game_ply,t.game_discovery,c.fen,c.position_id,c.played_move,
                CASE WHEN t.game_discovery THEN f.evidence ELSE q.evidence END
         FROM tactics t JOIN cards c ON c.id=t.id
         LEFT JOIN fork_findings f ON f.game_id=t.game_id AND f.ply=t.game_ply AND f.outcome='published'
         LEFT JOIN capture_qualification q ON q.game_id=t.game_id AND q.ply=t.game_ply
         WHERE t.id>?1 AND t.game_id IS NOT NULL AND t.retired=0 AND c.quarantined=0
         ORDER BY t.id LIMIT 1",
    )?;
    let mut after = String::new();
    loop {
        ensure!(Instant::now() < deadline, Unavailable);
        let row = query
            .query_row([&after], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, usize>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .optional()?;
        let Some((card, game, ply, fork, fen, position, played, saved)) = row else {
            break;
        };
        after.clone_from(&card);
        let Some(saved) = saved else {
            // Unfinished capture work will resolve through the normal worker.
            let pending = !fork
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM capture_qualification
                 WHERE game_id=?1 AND ply=?2 AND outcome IS NULL)",
                    params![game, ply],
                    |row| row.get::<_, bool>(0),
                )?;
            if pending {
                catalog::defer_game_capture(tx, &card)?;
            }
            withdraw_from_future_study(tx, &card)?;
            continue;
        };
        let kind = if fork {
            FindingKind::Fork
        } else {
            FindingKind::Capture
        };
        let finding = candidate_at(tx, kind, &game, ply, false)?.ok_or(StaleWork)?;
        ensure!(
            finding.work.fen == fen && finding.position == position && finding.played == played,
            "Retained game tactic does not match its finding: {card}"
        );
        let board = checked_position(&fen, &position, &played)?;
        let Ok(evidence) = serde_json::from_str(&saved) else {
            withdraw_from_future_study(tx, &card)?;
            continue;
        };
        let Ok(Decision::Unique(best)) =
            tactic_qualification::qualify(&board, &finding.roots, &evidence)
        else {
            withdraw_from_future_study(tx, &card)?;
            continue;
        };
        if best == played || allows_short_mate(&board, best, deadline)? {
            withdraw_from_future_study(tx, &card)?;
            continue;
        }
        if fork {
            match fork_lesson(&card, &board, &finding.forks, best, deadline) {
                Ok((exercise, label, targets)) => {
                    catalog::revise_game_fork(tx, &card, &exercise, label)?;
                    game_tactic_feedback::publish(
                        tx,
                        &card,
                        &fen,
                        best,
                        exercise.version(),
                        &played,
                        &evidence,
                        &targets,
                    )?;
                }
                Err(error) if error.is::<UnprovedForkPayoff>() => {
                    withdraw_from_future_study(tx, &card)?
                }
                Err(error) => return Err(error),
            }
        } else {
            catalog::qualify_game_tactic(tx, &game, ply, &fen, &played, Some(&[best.to_owned()]))?;
            game_tactic_feedback::publish(tx, &card, &fen, best, "", &played, &evidence, &[])?;
        }
    }
    ensure!(Instant::now() < deadline, Unavailable);
    Ok(())
}

fn withdraw_from_future_study(db: &Connection, card: &str) -> Result<()> {
    catalog::retire_unverified_game_tactic(db, card)?;
    queue_store::cancel(db, card)
}

fn addressed_material_finding(
    db: &Connection,
    kind: FindingKind,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
    board: &Chess,
) -> Result<Option<Candidate>> {
    Ok(candidate_at(db, kind, game, ply, false)?.filter(|finding| {
        finding.work.fen == fen
            && finding.played == played
            && finding.position == chess::position_id(board)
    }))
}

// The original Tactics verdict owns its frame. The optional Study feedback
// projection has no authority over a material verdict or its dependencies.
fn saved_frame(db: &Connection, finding: &Candidate) -> Result<Option<Evidence>> {
    if finding.result.is_none() {
        return Ok(None);
    }
    let sql = match finding.work.kind {
        FindingKind::Capture => {
            "SELECT evidence FROM capture_qualification WHERE game_id=?1 AND ply=?2
             AND outcome IS NOT NULL AND octet_length(evidence)<=65536"
        }
        FindingKind::Fork => {
            "SELECT evidence FROM fork_findings WHERE game_id=?1 AND ply=?2
             AND outcome IS NOT NULL AND octet_length(evidence)<=65536"
        }
        FindingKind::Line(_) | FindingKind::Simple { .. } => return Ok(None),
    };
    let Some(encoded) = db
        .query_row(sql, params![finding.work.game, finding.work.ply], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_str(&encoded).ok())
}

// Decode predecessor evidence only during stopped migration.
fn retained_learner_mate(
    db: &Connection,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
    board: &Chess,
) -> Result<bool> {
    let position = chess::position_id(board);
    let capture = db.query_row(
        "SELECT coalesce(r.outcome='mate_precedence',0),
                CASE WHEN octet_length(q.evidence)<=65536 THEN q.evidence END
         FROM capture_qualification q JOIN missed_captures m USING(game_id,ply,detector_version)
         LEFT JOIN archived_capture_positions a USING(game_id,ply,detector_version)
         LEFT JOIN capture_answer_recheck r USING(game_id,ply)
         WHERE q.game_id=?1 AND q.ply=?2 AND q.outcome IS NOT NULL
           AND coalesce(m.fen,a.fen)=?3 AND m.played_move=?4 AND m.position_id=?5",
        params![game, ply, fen, played, position],
        |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<String>>(1)?)),
    ).optional()?;
    let fork = db.query_row(
        "SELECT f.learner_mate OR coalesce(r.learner_mate,0),
                CASE WHEN octet_length(f.evidence)<=65536 THEN f.evidence END
         FROM fork_findings f LEFT JOIN fork_payoff_recheck r USING(game_id,ply)
         WHERE f.game_id=?1 AND f.ply=?2 AND f.outcome IS NOT NULL
           AND f.fen=?3 AND f.played_move=?4 AND f.position_id=?5",
        params![game, ply, fen, played, position],
        |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<String>>(1)?)),
    ).optional()?;
    if line_qualification::reports_mate_at(db, game, ply, &position, played, fen)? {
        return Ok(true);
    }

    let legal = chess::legal(board);
    Ok([capture, fork].into_iter().flatten().any(|(accepted, saved)| {
        accepted || saved
            .and_then(|encoded| serde_json::from_str::<Evidence>(&encoded).ok())
            .is_some_and(|evidence| {
                tactic_qualification::validated_roots(
                    board, &legal, tactic_qualification::DEPTH, &evidence,
                ).is_ok_and(|lines| game_mates::scored_mate(board, lines))
            })
    }))
}

fn saved_material_answers(
    db: &Connection,
    finding: &Candidate,
    board: &Chess,
    safety: &MaterialAuditSafety,
) -> Result<Option<(Evidence, Vec<String>)>> {
    let Some(evidence) = saved_frame(db, finding)? else {
        return Ok(None);
    };
    let Ok(decision) = tactic_qualification::qualify(board, &finding.roots, &evidence) else {
        return Ok(None);
    };
    if finding.work.kind == FindingKind::Capture && answer_recheck::available(db)? {
        let encoded: Option<String> = db.query_row(
            "SELECT accepted_answers FROM capture_qualification WHERE game_id=?1 AND ply=?2",
            params![finding.work.game, finding.work.ply],
            |row| row.get(0),
        )?;
        if let Some(encoded) = encoded {
            let answers: Vec<String> = serde_json::from_str(&encoded)?;
            let answers = if answers.iter().all(|answer| safety.safe_moves.contains(answer)) {
                answers
            } else {
                Vec::new()
            };
            return Ok(Some((evidence, answers)));
        }
    }
    // Older receipts committed no answer set. Recover their original
    // singleton decision; the explicit recheck owns any later revision.
    let answers = match decision {
        Decision::Unique(best)
            if best != finding.played && safety.safe_moves.contains(best) =>
        {
            vec![best.to_owned()]
        }
        _ => Vec::new(),
    };
    Ok(Some((evidence, answers)))
}

fn scores_report_mate(board: &Chess, evidence: &Evidence) -> bool {
    matches!(evidence, Evidence::Evaluated { lines, .. } if game_mates::scored_mate(board, lines))
}

/// Wake a retained fork only after the occurrence classifier keeps the old
/// material identity. A mate, capture replacement or withdrawal closes it.
pub(crate) fn settle_fork_mate_prerequisite(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    keep_fork: bool,
) -> Result<bool> {
    if !keep_fork {
        return supersede_fork_recheck(tx, game, ply);
    }
    Ok(tx.execute(
        "UPDATE fork_payoff_recheck SET awaiting_mate=0
         WHERE game_id=?1 AND ply=?2 AND awaiting_mate=1 AND outcome IS NULL",
        params![game, ply],
    )? == 1)
}

pub(crate) fn finish_material_audit(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    observed_capture: Option<VersionedCapture<'_>>,
    safety: Option<&MaterialAuditSafety>,
) -> Result<u64> {
    settle_capture_material_audit(tx, game, ply, observed_capture, safety, PublicationPermit::Granted)
}

fn settle_capture_material_audit(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    observed_capture: Option<VersionedCapture<'_>>,
    safety: Option<&MaterialAuditSafety>,
    permit: PublicationPermit,
) -> Result<u64> {
    let Some(card) = game_mates::audit_card(tx, game, ply)? else {
        return Ok(0);
    };
    if game_mates::has_material_mate(tx, game, ply, &card.fen, &card.played)? {
        settle_fork_mate_prerequisite(tx, game, ply, false)?;
        game_mates::settle_material_audit(tx, &card.card, "withdrawn")?;
        return Ok(0);
    }
    if catalog::material_verdict_revision(tx, game, ply)? >= crate::scanner::SHARED_MATERIAL_VERSION {
        settle_fork_mate_prerequisite(tx, game, ply, false)?;
        game_mates::settle_material_audit(tx, &card.card, "replaced")?;
        return Ok(0);
    }
    let board = checked_position(&card.fen, &card.position, &card.played)?;
    let finding =
        |kind| addressed_material_finding(tx, kind, game, ply, &card.fen, &card.played, &board);
    let capture_finding = finding(FindingKind::Capture)?;
    let fork_finding = finding(FindingKind::Fork)?;
    let safety = safety.ok_or(Unavailable)?;
    ensure!(
        safety.material.route.fen == card.fen
            && safety.material == catalog::retained_game_material(tx, &card.card)?
            && safety.line == crate::full_line_store::retained_material_line(tx, &card.card)?,
        Unavailable
    );
    let saved = |finding: Option<&Candidate>| -> Result<_> {
        Ok(finding
            .map(|finding| saved_material_answers(tx, finding, &board, safety))
            .transpose()?
            .flatten())
    };
    let capture = saved(capture_finding.as_ref())?;
    let fork = saved(fork_finding.as_ref())?;
    let observed_capture = observed_capture.filter(|observed| {
        let candidate = observed.finding;
        candidate.ply == ply
            && candidate.position == card.position
            && candidate.fen == card.fen
            && candidate.played == card.played
    });
    let captures = capture_finding
        .as_ref()
        .map(|finding| finding.roots.as_slice())
        .or_else(|| observed_capture.as_ref().map(|observed| observed.finding.captures.as_slice()))
        .unwrap_or(&[]);
    if card.fork && capture.is_none() {
        if capture_finding
            .as_ref()
            .is_some_and(|finding| finding.result.is_none())
        {
            game_mates::await_capture(tx, &card.card)?;
            return Ok(0);
        }
        let fork_capture = fork
            .as_ref()
            .and_then(|(_, answers)| answers.first())
            .filter(|best| captures.contains(best));
        if let (None, Some(_), Some(observed)) =
            (&capture_finding, fork_capture, observed_capture.as_ref())
        {
            let inserted = games::record_capture(tx, game, observed.version, observed.finding)?;
            game_mates::await_capture(tx, &card.card)?;
            return Ok(inserted as u64);
        }
    }
    let hanging_piece = [&capture, &fork]
        .into_iter()
        .flatten()
        .find_map(|(evidence, answers)| {
            let best = answers.first()?;
            captures.contains(best).then_some((evidence, answers))
        });
    let outcome = if card.fork {
        if let Some((evidence, answers)) = hanging_piece {
            permit.require()?;
            catalog::replace_game_fork_with_capture(
                tx,
                &card.card,
                ply,
                card.fen.clone(),
                answers,
            )?;
            publish_capture_feedback(tx, &card.card, &card.fen, answers, &card.played, evidence)?;
            "replaced"
        } else if fork
            .as_ref()
            .is_some_and(|(_, answers)| !answers.is_empty())
        {
            "kept"
        } else {
            "withdrawn"
        }
    } else if let Some((evidence, answers)) =
        capture.as_ref().filter(|(_, answers)| !answers.is_empty())
    {
        if answers.len() > 1 {
            permit.require()?;
            let qualification = catalog::qualify_game_tactic(
                tx,
                game,
                ply,
                &card.fen,
                &card.played,
                Some(answers),
            )?;
            if matches!(qualification, GameTacticQualification::Revised) {
                publish_capture_feedback(
                    tx,
                    &card.card,
                    &card.fen,
                    answers,
                    &card.played,
                    evidence,
                )?;
            }
        }
        "kept"
    } else {
        "withdrawn"
    };
    let outcome = if outcome == "kept" && !safety.safe_publication {
        "withdrawn"
    } else {
        outcome
    };
    let keep_fork = card.fork && outcome == "kept";
    let fork_pending = settle_fork_mate_prerequisite(tx, game, ply, keep_fork)?;
    let settled = game_mates::settle_material_audit(tx, &card.card, outcome)?;
    if settled
        && outcome != "withdrawn"
        && !(keep_fork && fork_pending)
        && catalog::retired_game_tactic(tx, &card.card)?
    {
        permit.require()?;
        catalog::release_retained_game_tactic(tx, &card.card)?;
        let day = games::archived_source_day(tx, game)?;
        catalog::publish_game_puzzle_day(tx, &card.card, day)?;
    }
    if settled && db::Database::version(tx)? >= db::GAME_MATERIAL_VERDICT_SCHEMA {
        if outcome == "withdrawn" {
            crate::game_tactic_publication::withdraw_material(tx, game, ply)?;
        } else {
            crate::game_tactic_reconcile::link_accepted_study(tx, game, ply, &card.fen, &card.played)?;
        }
    }
    Ok(u64::from(keep_fork && fork_pending))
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

/// Called only during stopped migration. Accepted predecessor verdicts remain unchanged.
pub(crate) fn recover_better_captures(tx: &Transaction<'_>) -> Result<()> {
    let mut statement = tx.prepare(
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
            games::publish_better_capture(tx, &game, ply, &movement)?;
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
    rejected: &'static str,
    answers: Option<&[String]>,
) -> Result<(&'static str, bool)> {
    let qualification = catalog::qualify_game_tactic(
        tx,
        &work.game,
        work.ply,
        &work.fen,
        &candidate.played,
        answers,
    )?;
    Ok(match qualification {
        GameTacticQualification::Published => ("published", false),
        GameTacticQualification::Kept => ("kept", false),
        GameTacticQualification::Narrowed => ("narrowed", false),
        GameTacticQualification::Revised => ("kept", false),
        GameTacticQualification::ReplacedFork => {
            supersede_fork_recheck(tx, &work.game, work.ply)?;
            ("narrowed", false)
        }
        GameTacticQualification::Absent => (rejected, false),
        GameTacticQualification::Removed { card } => {
            queue_store::cancel(tx, &card)?;
            (rejected, true)
        }
    })
}

pub(crate) fn publish_capture_feedback(
    db: &Connection,
    card: &str,
    fen: &str,
    answers: &[String],
    played: &str,
    evidence: &Evidence,
) -> Result<()> {
    let best = answers.first().context("Missing capture answer")?;
    game_tactic_feedback::publish_capture(
        db,
        card,
        fen,
        best,
        &crate::card_revision::capture_feedback_version(answers)?,
        played,
        evidence,
    )
}

pub fn status(db: &Connection) -> Result<Value> {
    ensure!(!crate::capture_publication::eligibility::pending(db)?, Unavailable);
    let mut status = db.query_row(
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
    )?;
    if let Some(recheck) = answer_recheck::status(db)? {
        status["capture_answer_recheck"] = recheck;
    }
    Ok(status)
}

#[cfg(test)]
pub mod test_support {
    use super::*;
    use crate::tactic_qualification::{Root, Score};

    pub fn test_deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    pub fn fixture_evidence(work: &Work, best: &str) -> Result<Evidence> {
        use pgn_reader::shakmaty::{Color, Position};
        let board = chess::position(&work.fen)?;
        let margin = if board.turn() == Color::White {
            31
        } else {
            -31
        };
        let mut moves = chess::legal(&board);
        moves.sort_by_key(|root| root != best);
        Ok(Evidence::Evaluated {
            engine: "fixture".into(),
            depth: work.depth,
            lines: moves
                .into_iter()
                .map(|first_move| Root {
                    score: Score::Centipawns {
                        white: if first_move == best { margin } else { 0 },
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
mod tests;

/// Import accepted destination authority and mate facts without replaying a worker.
pub(crate) fn migrate_material_verdicts(tx: &Transaction<'_>, deadline: Instant) -> Result<()> {
    tx.execute_batch(include_str!("material_verdicts.sql"))?;
    tx.execute_batch(
        "INSERT INTO game_material_review_verdicts
             SELECT game_id,ply,max(revision) FROM simple_game_tactic_work
             WHERE collection_detector_revision IS NULL AND review_saved=1 GROUP BY game_id,ply;
         INSERT INTO catalog_game_material_verdicts
             SELECT game_id,ply,max(revision) FROM simple_game_tactic_work
             WHERE collection_detector_revision IS NULL AND outcome IS NOT NULL GROUP BY game_id,ply;",
    )?;
    let mut statement = tx.prepare(
        r#"SELECT m.game_id,m.ply,coalesce(m.fen,a.fen),m.played_move
         FROM capture_qualification q JOIN missed_captures m USING(game_id,ply,detector_version)
         LEFT JOIN archived_capture_positions a USING(game_id,ply,detector_version)
         LEFT JOIN capture_answer_recheck r USING(game_id,ply)
         WHERE q.outcome IS NOT NULL AND coalesce(m.fen,a.fen) IS NOT NULL
           AND (r.outcome='mate_precedence' OR instr(q.evidence,'"mate"')>0)
         UNION
         SELECT f.game_id,f.ply,f.fen,f.played_move FROM fork_findings f
         LEFT JOIN fork_payoff_recheck r USING(game_id,ply)
         WHERE f.outcome IS NOT NULL AND
           (f.learner_mate=1 OR r.learner_mate=1 OR instr(f.evidence,'"mate"')>0)
         UNION
         SELECT game_id,ply,fen,played_move FROM line_tactic_findings WHERE learner_mate=1"#,
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, "Material verdict migration expired");
        let game: String = row.get(0)?;
        let ply: usize = row.get(1)?;
        let fen: String = row.get(2)?;
        let played: String = row.get(3)?;
        let board = chess::position(&fen)?;
        if retained_learner_mate(tx, &game, ply, &fen, &played, &board)? {
            game_mates::accept_material_mate(tx, &game, ply, &fen, &played)?;
        }
    }
    let mut statement = tx.prepare(
        r#"SELECT game_id,ply,fen,played,engine,scores FROM simple_game_tactic_work
           WHERE review_saved=1 AND engine IS NOT NULL AND instr(scores,'"mate"')>0"#,
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, "Material verdict migration expired");
        let game: String = row.get(0)?;
        let ply: usize = row.get(1)?;
        let fen: String = row.get(2)?;
        let played: String = row.get(3)?;
        let board = chess::position(&fen)?;
        let frame = Evidence::Evaluated {
            depth: FORK_COMPARISON_DEPTH,
            engine: row.get(4)?,
            lines: serde_json::from_str(&row.get::<_, String>(5)?)?,
        };
        if tactic_qualification::validated_roots(
            &board, &chess::legal(&board), FORK_COMPARISON_DEPTH, &frame,
        ).is_ok_and(|lines| game_mates::scored_mate(&board, lines)) {
            game_mates::accept_material_mate(tx, &game, ply, &fen, &played)?;
        }
    }
    ensure!(Instant::now() < deadline, "Material verdict migration expired");
    Ok(())
}
