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
    CaptureAnswers(Vec<String>),
    MateTakesPrecedence,
    HangingPieceTakesPrecedence,
    NeedPosition(String),
    NeedForkComparison(Vec<String>),
    Unproved,
    Lesson {
        solution: PublishedExercise,
        label: &'static str,
        class: GameLineClass,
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
    let shared_publication = catalog::material_verdict_revision(db, &work.game, work.ply)? > 0;
    if candidate.capture_answer_recheck {
        ensure!(
            followups.is_empty(),
            InvalidEvidence(anyhow::anyhow!("Unexpected capture follow-up"))
        );
        let decision = answer_recheck::prepare(db, &candidate, evidence, deadline)?;
        return Ok((!shared_publication || prepared_learner_mate(Some(&decision))).then_some(decision));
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
    if shared_publication
        || (db::Database::version(db)? >= db::GAME_MATERIAL_VERDICT_SCHEMA
            && game_mates::has_material_mate(db, &work.game, work.ply, &work.fen, &candidate.played)?)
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
        return match answers {
            Some(answers) if safe_answers(&board, &answers, deadline)? => {
                Ok(Some(PreparedMaterial::CaptureAnswers(answers)))
            }
            Some(_) => Ok(Some(PreparedMaterial::UnsafeCapture)),
            None => Ok(None),
        };
    }
    let Decision::Unique(best) = decision else {
        return Ok(None);
    };
    if best == candidate.played
        || allows_short_mate(&board, best, deadline)?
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
        return Ok(Some(PreparedMaterial::HangingPieceTakesPrecedence));
    }
    if !candidate.recheck && !catalog::can_publish_game_line(db, &work.game, work.ply)? {
        return Ok(None);
    }
    if matches!(work.kind, FindingKind::Line(_)) {
        return prepare_line(&board, &candidate, best, engine, followups, deadline);
    }
    let root = candidate
        .forks
        .iter()
        .find(|root| root.movement == best)
        .ok_or_else(|| anyhow::anyhow!("Qualified fork is absent from the detector result"))?;
    let targets = chess::forks::verified_targets(&board, root)?;
    let alternatives =
        chess::forks::direct_captures(&board, root, deadline).map_err(|_| Unavailable)?;
    let followups =
        match compare_direct_captures(&board, work, engine, best, alternatives, followups)? {
            CaptureComparison::Continue(followups) => followups,
            CaptureComparison::Decision(decision) => return Ok(Some(decision)),
        };
    let proof = scored_fork(&board, root, followups, deadline)?;
    ensure!(Instant::now() < deadline, Unavailable);
    let payoff = match proof {
        ScoredFork::Need(fen) => return Ok(Some(PreparedMaterial::NeedPosition(fen))),
        ScoredFork::Unproved => return Ok(Some(PreparedMaterial::Unproved)),
        ScoredFork::Proved(payoff) => payoff,
    };
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    if !safe_material_route(&board, &payoff.movements, &payoff.endings, deadline)? {
        return Ok(Some(PreparedMaterial::Unproved));
    }
    Ok(Some(PreparedMaterial::Lesson {
        solution: material_exercise(&card, &board, payoff, "4")?,
        label: root.piece.label(),
        class: GameLineClass::Fork,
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
        return Ok(Some(PreparedMaterial::Unproved));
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
        return Ok(Some(PreparedMaterial::Unproved));
    }
    let moves = serde_json::to_string(&(&proof.payoff.movements, &proof.payoff.endings))?;
    let revision = chess::id(&["game-line-1", &work.token, &moves]);
    Ok(Some(PreparedMaterial::Lesson {
        solution: material_exercise(&card, board, proof.payoff, &revision)?,
        label: root.kind.label(),
        class: GameLineClass::Motif(root.kind.route_preference()),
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
        return Ok(CaptureComparison::Decision(PreparedMaterial::Unproved));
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
    if !learner_mate && catalog::material_verdict_revision(tx, &work.game, work.ply)? > 0 {
        settle_replaced_material(tx, &candidate, evidence)?;
        return Ok(("kept".to_owned(), admissions));
    }
    if material_authority && learner_mate {
        games::missed_tactics::withdraw_material_review(tx, &work.game, work.ply)?;
    }
    let accepted_mate = material_authority
        && game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &candidate.played)?;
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
    let before = tx.total_changes();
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
        Some(PreparedMaterial::CaptureAnswers(answers)) => Some(answers.as_slice()),
        _ => None,
    };
    let committed_answer_set = match &prepared {
        Some(PreparedMaterial::CaptureAnswers(answers)) if !mate_precedence && answers.len() > 1 => {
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
    let (outcome, removed) = if held {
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
    if let FindingKind::Line(id) = work.kind {
        return line_qualification::settle(tx, id, "kept", None, false);
    }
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
        let finding = table(work.kind);
        tx.execute(
            &format!("UPDATE {finding} SET outcome='kept',last_error=NULL,evidence=?3
                      WHERE game_id=?1 AND ply=?2 AND outcome IS NULL"),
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
        Some(PreparedMaterial::Unproved | PreparedMaterial::HangingPieceTakesPrecedence) => {
            return Ok("kept");
        }
        Some(PreparedMaterial::Lesson {
            solution,
            label,
            class,
            feedback,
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
            | PreparedMaterial::CaptureAnswers(_)
            | PreparedMaterial::CaptureAnswerRecheck(_)
            | PreparedMaterial::NeedPosition(_)
            | PreparedMaterial::NeedForkComparison(_)
            | PreparedMaterial::Lesson { feedback: LessonFeedback::Arrows(_), .. },
        ) => {
            return Err(StaleWork.into());
        }
        Some(
            PreparedMaterial::Unproved
            | PreparedMaterial::MateTakesPrecedence
            | PreparedMaterial::HangingPieceTakesPrecedence,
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

fn safe_answers(board: &Chess, answers: &[String], deadline: Instant) -> Result<bool> {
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
mod tests {
    use super::test_support::{fixture_evidence, test_deadline};
    use super::*;
    use crate::{
        db::Database,
        review,
        study::{AnswerAction, AnswerIntentV1, Next},
        study_store,
        tactic_qualification::Score,
    };

    #[test]
    fn qualification_ignores_runner_progress_and_fences_late_work() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let folder = tempfile::tempdir()?;
        let mut db = Database::init(&folder.path().join("independent"))?;
        games::test_puzzle_game(&db, "eligible", Some("2026.09.01"))?;
        db.execute("INSERT INTO game_tactic_cutoff_repair(game_id,target_excluded,after_job)
                    VALUES ('eligible',1,153)", [])?;
        let deny_runner = |db: &Connection| {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {table_name, ..} | AuthAction::Update {table_name, ..}
                | AuthAction::Delete {table_name} | AuthAction::Insert {table_name}
                    if matches!(table_name,"job_games"|"jobs"|"game_tactic_cutoff_repair") =>
                        Authorization::Deny,
                _ => Authorization::Allow,
            }));
        };
        deny_runner(&db);
        let finding = crate::scanner::SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&chess::position(FEN)?),
            fen: FEN.into(), played: "e1e2".into(), legal: vec![A.into(), B.into()],
            captures: vec![A.into()], forks: vec![], lines: vec![],
        };
        let tx = db.transaction()?;
        simplest::record(&tx, 1, "eligible", &finding, false)?;
        tx.commit()?;
        let admission = CollectionAdmission::RecentAndArchive;
        let offer = |db: &Connection| worker_shared_offer(db, 0, admission);
        // Negative control: route the real eligibility read through Runner's marker.
        db.execute_batch("CREATE TEMP VIEW retired_material_game AS
                          SELECT game_id FROM main.game_tactic_cutoff_repair")?;
        assert!(offer(&db).unwrap_err().to_string().contains("game_tactic_cutoff_repair"));
        db.execute_batch("DROP VIEW temp.retired_material_game")?;
        deny_runner(&db);
        let turn = offer(&db)?;
        let work: Work = serde_json::from_value(turn["work"].clone())?;
        assert_eq!(work.game, "eligible");
        status(&db)?;
        assert_eq!(simplest::search_backlog(&db, 0, admission, test_deadline())?.searches, 2);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute("DELETE FROM game_tactic_cutoff_repair", [])?;
        assert_eq!(turn, offer(&db)?);
        let tx = db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.08.31' WHERE id='eligible'", [])?;
        crate::game_pipeline::refresh_eligibility(&tx, "eligible", false)?;
        tx.commit()?;
        deny_runner(&db);
        // No projection has advanced. Membership alone must fence outstanding work.
        assert!(offer(&db)?["work"].is_null());
        assert!(simplest::prepare(&db, &work, &Evidence::Terminal, &[], test_deadline())
            .err().context("Expected late turn to be stale")?.is::<StaleWork>());
        let tx = db.transaction()?;
        assert!(simplest::retry(&tx, &work, Failure::Busy, 0).unwrap_err().is::<StaleWork>());
        eligibility::repair_qualification(&tx)?;
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn cutoff_migration_and_import_preserve_evidence_and_offer_only_eligible_work() -> Result<()> {
        use crate::capture_publication::eligibility as cutoff;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cutoff.sqlite3");
        let mut db = Database::predecessor(&path, 109)?;
        let upload = |db: &mut Connection, name: &str, date: &str| -> Result<(String, i64)> {
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')", [])?;
            let job = db.last_insert_rowid();
            let pgn = format!("[White \"Learner\"]\n[Black \"{name}\"]\n[Date \"{date}\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n1. Ke2 1/2-1/2");
            let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            crate::game_pipeline::archive_upload(db, &game, job, 50)?;
            let id: String = db.query_row("SELECT game_id FROM job_games WHERE job_id=?1", [job], |r| r.get(0))?;
            Ok((id, job))
        };
        let (old, _) = upload(&mut db, "Old", "2026.08.31")?;
        let (inclusive, _) = upload(&mut db, "Inclusive", "2026.09.01")?;
        let (later, _) = upload(&mut db, "Later", "2026.09.02")?;
        let board = chess::position(FEN)?;
        let finding = crate::scanner::SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board),
            fen: FEN.into(), played: "e1e2".into(), legal: vec![A.into(), B.into()],
            captures: vec![A.into()], forks: vec![], lines: vec![],
        };
        let tx = db.transaction()?;
        for game in [&old, &inclusive, &later] {
            simplest::record(&tx, 1, game, &finding, false)?;
        }
        tx.commit()?;
        let offer = |db: &Connection| worker_shared_offer(db, 0, CollectionAdmission::RecentAndArchive);
        let old_work: Work = serde_json::from_value(offer(&db)?["work"].clone())?;
        assert_eq!(old_work.game, old);
        let saved_scores = "[{\"saved\":true}]";
        db.execute("UPDATE simple_game_tactic_work SET cursor=1,scores=?2 WHERE game_id=?1", params![old, saved_scores])?;
        let unfinished: Work = serde_json::from_value(offer(&db)?["work"].clone())?;
        assert_eq!(unfinished.game, old);
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert!(cutoff::excluded(&db, &old)?);
        assert!(!cutoff::excluded(&db, &inclusive)?);
        assert!(!cutoff::excluded(&db, &later)?);
        assert!(db.query_row("SELECT outcome='retired' AND scores='[]' AND cursor=1
            FROM simple_game_tactic_work WHERE game_id=?1", [&old], |r| r.get::<_, bool>(0))?);
        let deadline = test_deadline();
        assert!(matches!(simplest::prepare(&db, &old_work, &Evidence::Terminal, &[], deadline)?,
            simplest::Prepared::Replay(outcome) if outcome == "kept"));
        assert!(simplest::prepare(&db, &unfinished, &Evidence::Terminal, &[], deadline)
            .err().context("Retired offer must be stale")?.is::<StaleWork>());
        assert_eq!(simplest::search_backlog(&db, 0, CollectionAdmission::RecentAndArchive, deadline)?.searches, 4);
        assert_eq!(offer(&db)?["work"]["game"], inclusive);
        let (_, older_job) = upload(&mut db, "Imported old", "2026.08.31")?;
        let (_, new_job) = upload(&mut db, "Imported new", "2026.09.01")?;
        let (unknown, unknown_job) = upload(&mut db, "Unknown date", "????.??.??")?;
        let tactics = |job| db.query_row("SELECT count(*) FROM jobs WHERE parent_id=?1 AND tactic_detector IS NOT NULL",[job], |r| r.get::<_,u64>(0));
        assert_eq!((tactics(older_job)?,tactics(new_job)?,tactics(unknown_job)?),(0,2,0));
        assert!(cutoff::excluded(&db, &unknown)?);
        // The canonical archive can enrich a previously unknown date through
        // a duplicate import. Only mate scanning may resume.
        let (enriched, enriched_job) = upload(&mut db, "Unknown date", "2026.09.02")?;
        assert_eq!(enriched, unknown);
        assert!(!cutoff::excluded(&db, &enriched)?);
        assert!(cutoff::pending(&db)?);
        assert!(status(&db).err().context("Dirty aggregate must be unavailable")?.is::<Unavailable>());
        assert_eq!(offer(&db)?["work"]["game"],inclusive);
        while cutoff::pending(&db)? { let tx = db.transaction()?; crate::game_pipeline::advance_tactic_scope(&tx)?; tx.commit()?; }
        assert_eq!(db.query_row("SELECT count(*) FROM jobs WHERE parent_id=?1 AND tactic_detector IS NOT NULL",[enriched_job], |r| r.get::<_,u64>(0))?,1);
        assert!(cutoff::material_excluded(&db, &enriched)?);
        assert!(status(&db).is_ok());
        Ok(())
    }

    #[test]
    fn stockfish_census_walks_retained_pages_without_gating_qualification() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut writer = Database::init(&path)?;
        writer.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             VALUES('fixture','White','Black','white',zeroblob(8),'fixture','*')",
            [],
        )?;
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| match context.action {
            rusqlite::hooks::AuthAction::Read { table_name: "simple_game_tactic_work", .. } => {
                rusqlite::hooks::Authorization::Deny
            }
            _ => rusqlite::hooks::Authorization::Allow,
        }));
        let budget = || Instant::now() + Duration::from_secs(5);
        let mut census = SearchCensus::default();
        assert!(census.advance(&reader, 1, budget()).is_err());

        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        writer.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Insert { table_name } | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if table_name != "simple_game_tactic_work" => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let board = chess::position(FEN)?;
        let tx = writer.transaction()?;
        for ply in 0..3 {
            assert_eq!(simplest::record(
                &tx,
                1,
                "fixture",
                &crate::scanner::SimpleFinding {
                    exchange: None,
                    ply,
                    position: chess::position_id(&board),
                    fen: FEN.into(),
                    played: "e1e2".into(),
                    legal: vec![A.into(), B.into()],
                    captures: vec![A.into()],
                    forks: vec![],
                    lines: vec![],
                },
                false,
            )?, 1);
        }
        tx.commit()?;

        let reader = Database::read(&path)?;
        let version = || reader.pragma_query_value(None, "data_version", |row| row.get(0));
        for _ in 0..2 {
            census.advance(&reader, 1, budget())?;
            assert!(census.last.is_none());
        }
        census.advance(&reader, 1, budget())?;
        let sample = tempo_activity_wire::EngineBacklog { searches: 2, more: true, ..Default::default() };
        let exact = census.finish_observation(version()?, sample);
        assert_eq!(exact.searches, 6);
        assert!(!exact.estimated);
        writer.execute("UPDATE simple_game_tactic_work SET cursor=1 WHERE ply=0", [])?;
        assert!(census.finish_observation(version()?, sample).estimated);

        writer.execute("UPDATE simple_game_tactic_work SET legal='[broken' WHERE ply=0", [])?;
        writer.execute("UPDATE simple_game_tactic_work SET exchange_progress='{broken' WHERE ply=1", [])?;
        let pending = simplest::search_backlog(&reader, 0, CollectionAdmission::RecentAndArchive, budget())?;
        assert_eq!((pending.searches, pending.unknown_findings, pending.more), (4, 2, false));

        let mut census = SearchCensus::default();
        for _ in 0..3 {
            census.advance(&reader, 1, budget())?;
        }
        let restored = census.finish_observation(version()?, sample);
        assert_eq!((restored.searches, restored.unknown_findings, restored.more), (4, 2, false));
        assert!(!restored.estimated);

        writer.execute(
            "UPDATE simple_game_tactic_work SET legal=?1,exchange_progress=?2 WHERE ply=0",
            (
                json!([42, A]).to_string(),
                json!({"checked": [], "pending": {"fen": FEN, "roots": [A], "defense": false}}).to_string(),
            ),
        )?;
        writer.execute(
            "UPDATE simple_game_tactic_work SET exchange_progress=?1 WHERE ply=1",
            [json!({"checked": [], "pending": {}}).to_string()],
        )?;
        let pending = simplest::search_backlog(&reader, 0, CollectionAdmission::RecentAndArchive, budget())?;
        assert_eq!((pending.searches, pending.unknown_findings, pending.more), (5, 2, false));

        let expired = simplest::search_backlog(
            &reader, 0, CollectionAdmission::RecentAndArchive, Instant::now(),
        )?;
        assert_eq!(expired.searches, 0);
        assert!(expired.more && expired.status_partial);
        let mut census = SearchCensus::default();
        assert!(census.advance(&reader, 1, Instant::now()).is_err());
        assert_eq!(census.through, 0);
        for _ in 0..3 {
            census.advance(&reader, 1, budget())?;
        }
        let complete = census.finish_observation(version()?, sample);
        assert_eq!((complete.searches, complete.unknown_findings, complete.more), (5, 2, false));
        assert!(!complete.estimated);
        Ok(())
    }

    #[test]
    fn replay_hints_are_written_only_by_the_games_owner() {
        let (qualification, _) = include_str!("capture_publication.rs")
            .split_once("#[cfg(test)]\nmod tests")
            .expect("qualification source ends before the tests");
        assert!(qualification.contains("games::missed_tactics::project_retained_fork_review("));
        assert!(
            !qualification.contains("game_better_captures") && !qualification.contains("game_fork_review"),
            "qualification must use the Games replay intake"
        );
    }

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

    async fn after_queue_offer<F>(mut submit: impl FnMut() -> F) -> Result<Value>
    where
        F: Future<Output = Result<Value>>,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let reply = submit().await?;
                if reply["status"] != "queue_deferred" {
                    return Ok(reply);
                }
                tokio::time::sleep(crate::maintenance_pacing::MAINTENANCE_PROBE).await;
            }
        })
        .await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_reviews_shared_games_while_predecessor_remains_deferred() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::net::UnixStream;

        let directory = tempfile::tempdir_in("/tmp")?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        existing(&db, Some(FEN))?;

        let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kf1 1/2-1/2"
        );
        let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("fixture game is new");
        };
        let board = chess::position(fen)?;
        let chosen = "b6c7";
        let tx = db.transaction()?;
        simplest::record(
            &tx,
            1,
            &game,
            &crate::scanner::SimpleFinding {
                exchange: None,
                ply: 0,
                position: chess::position_id(&board),
                fen: fen.into(),
                played: "g1f1".into(),
                legal: chess::legal(&board),
                captures: vec![chosen.into()],
                forks: vec![],
                lines: vec![],
            },
            false,
        )?;
        tx.commit()?;

        let now = chrono::Utc::now().timestamp();
        let writer = Writer::start(db, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;
        let mut reader = Database::open(&path)?;
        let request = |message| {
            let path = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(path).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let legacy: Work =
            serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
        assert_eq!(legacy.game, "game");
        let evidence = serde_json::to_value(fixture_evidence(&legacy, B)?)?;
        let submit = || {
            request(wire::Request::Submit {
                work: legacy.clone(),
                evidence: evidence.clone(),
                followups: vec![],
            })
        };
        let deferred = json!({"status":"queue_deferred"});
        assert!(matches!(
            queue_store::maintenance_order(&reader, now)?,
            queue_store::MaintenanceOrder::Preparing
        ));
        assert_eq!(submit().await?, deferred);

        let score_count = chess::legal(&board).len();
        for cursor in 0..=score_count {
            let offer = request(wire::Request::NextShared).await?;
            let work: Work = serde_json::from_value(offer["work"].clone())?;
            assert!(matches!(work.kind, FindingKind::Simple { cursor: at, .. } if at == cursor));
            assert_eq!(work.game, game);
            let evidence = if let Some(root) = offer["root"].as_str() {
                json!({
                    "status":"evaluated", "engine":"fixture", "depth":work.depth,
                    "lines":[{"first_move":root, "score":{"kind":"centipawns",
                        "white":if root == chosen { 400 } else { 0 }}}],
                })
            } else {
                offer["evidence"].clone()
            };
            let shared_submit = || request(wire::Request::Submit {
                work: work.clone(), evidence: evidence.clone(), followups: vec![],
            });
            let reply = shared_submit().await?;
            assert_eq!(reply["status"], "ok", "{reply}");
            if cursor == score_count {
                let version = || reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
                let before = version()?;
                assert_eq!(shared_submit().await?, reply);
                assert_eq!(version()?, before);
            }
        }
        assert_eq!(submit().await?, deferred);
        let dataset = db::dataset(&reader)?;
        let page = games::missed_tactics::browse(
            &mut reader,
            serde_json::from_value(json!({"dataset":dataset}))?,
        )?;
        let page = serde_json::to_value(page)?;
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["rows"][0]["movement"], chosen);

        writer
            .foreground(move |db| {
                while !queue_store::seed_batch(db)? {}
                crate::daily_store::prepare_test_day(db, now)
            })
            .await?;
        let accepted = after_queue_offer(submit).await?;
        assert_eq!(accepted["status"], "ok", "{accepted}");
        let before = reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
        assert_eq!(submit().await?, accepted);
        // Shared Study work is still available after the Games verdict, but it
        // cannot leak through the retained discovery request.
        assert!(request(wire::Request::NextRetained).await?["work"].is_null());
        assert!(request(wire::Request::NextShared).await?["work"].is_object());
        assert_eq!(
            reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
            before
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_offers_required_study_before_fork_publication_and_replays() -> Result<()>
    {
        use crate::{daily_store, maintenance_pacing::STUDY_OFFER, tactic_worker_protocol as wire};
        use tokio::net::UnixStream;

        for has_review in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let mut db = Database::init(&path)?;
            let now = chrono::Utc::now().timestamp();
            let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
            let pgn = format!(
                "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Qxd4 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            let roots = chess::forks::roots(&board, test_deadline())?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES(?1,0,1,?2,'d8d4',?3,?4)",
                params![
                    game.game.id,
                    chess::position_id(&board),
                    fen,
                    serde_json::to_string(&roots)?
                ],
            )?;
            let work = next(&db, now)?.unwrap();
            let evidence = fixture_evidence(&work, "d8h4")?;
            let Some(PreparedMaterial::NeedForkComparison(compared)) =
                prepare_submission(&db, &work, &evidence, &[], test_deadline())?
            else {
                panic!("Expected the direct capture comparison");
            };
            let mut comparison_evidence = fixture_evidence(
                &Work {
                    depth: FORK_COMPARISON_DEPTH,
                    ..work.clone()
                },
                "d8h4",
            )?;
            if let Evidence::Evaluated { lines, .. } = &mut comparison_evidence {
                lines.retain(|line| compared.contains(&line.first_move));
            }
            let comparison = ScoredPosition {
                fen: work.fen.clone(),
                evidence: serde_json::to_value(comparison_evidence)?,
            };
            let Some(PreparedMaterial::NeedPosition(fen)) = prepare_submission(
                &db,
                &work,
                &evidence,
                std::slice::from_ref(&comparison),
                test_deadline(),
            )?
            else {
                panic!("Expected the fork defense position");
            };
            let followup = fixture_evidence(
                &Work {
                    fen: fen.clone(),
                    ..work.clone()
                },
                "h4d4",
            )?;
            let followups = vec![
                comparison,
                ScoredPosition {
                    fen,
                    evidence: serde_json::to_value(&followup)?,
                },
            ];
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &followups, test_deadline())?,
                Some(PreparedMaterial::Lesson { .. })
            ));
            let evidence = serde_json::to_value(&evidence)?;
            db.execute(
                "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=1",
                [],
            )?;
            if has_review {
                for (id, due) in [("unrelated-a", now - 120), ("unrelated-b", now - 60)] {
                    db.execute(
                        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES (?1,'tactic','Review','white',?2,?1,'[\"e2e4\"]')",
                        params![id, chess::fen(&chess::position("")?)],
                    )?;
                    db.execute(
                        "INSERT INTO learning VALUES(?1,1,1,?2,?2)",
                        params![id, due],
                    )?;
                }
            }
            while !queue_store::seed_batch(&mut db)? {}
            daily_store::prepare_test_day(&mut db, now)?;
            let order = queue_store::maintenance_order(&db, now)?;
            assert!(matches!(
                (has_review, order),
                (true, queue_store::MaintenanceOrder::Offer(_))
                    | (false, queue_store::MaintenanceOrder::NoTacticOffer)
            ));
            let writer = crate::writer::Writer::start(db, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = crate::tactic_worker_socket::start(&path, writer.clone(), stop)?;
            let mut reader = Database::open(&path)?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Submit {
                    work: work.clone(),
                    evidence: evidence.clone(),
                    followups: vec![],
                },
            )
            .await?;
            let request: wire::SubmitReply = wire::read(&mut stream).await?;
            assert!(matches!(request,
                wire::SubmitReply::NeedForkComparison { roots } if roots == compared));

            let submit = || async {
                let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                wire::send(
                    &mut stream,
                    &wire::Request::Submit {
                        work: work.clone(),
                        evidence: evidence.clone(),
                        followups: followups.clone(),
                    },
                )
                .await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            };
            let deferred = json!({"status":"queue_deferred"});
            let version = |db: &Connection| -> rusqlite::Result<i64> {
                db.pragma_query_value(None, "data_version", |row| row.get(0))
            };
            if has_review {
                let before = version(&reader)?;
                assert_eq!(submit().await?, deferred);
                assert_eq!(version(&reader)?, before);
                assert_eq!(status(&reader)?["forks"]["unresolved"], 1);
                assert_eq!(
                    daily_store::counts(&reader, now)?.unwrap()["preparing"],
                    false
                );
            }
            let dataset = db::dataset(&reader)?;
            let offered = writer
                .foreground(move |db| {
                    review::next_at(
                        db,
                        Next {
                            after: None,
                            dataset: Some(dataset),
                        },
                        now,
                    )
                })
                .await?;
            let accepted = if has_review {
                assert!(
                    study_store::test_attempt_card(&reader, offered.unwrap().attempt)?
                        .starts_with("unrelated-")
                );
                writer
                    .foreground(|db| {
                        db.execute(
                            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES ('later','tactic','Later','white',?1,'later','[\"e2e4\"]')",
                            [chess::fen(&chess::position("")?)],
                        )?;
                        Ok(())
                    })
                    .await?;
                assert!(matches!(
                    queue_store::maintenance_order(&reader, now)?,
                    queue_store::MaintenanceOrder::Preparing
                ));
                tokio::time::sleep(STUDY_OFFER).await;
                let before = version(&reader)?;
                assert_eq!(submit().await?, deferred);
                assert_eq!(version(&reader)?, before);
                writer
                    .foreground(move |db| daily_store::prepare_test_day(db, now))
                    .await?;
                assert!(matches!(
                    queue_store::maintenance_order(&reader, now)?,
                    queue_store::MaintenanceOrder::Offer(_)
                ));
                assert_eq!(submit().await?, deferred);
                after_queue_offer(submit).await?
            } else {
                assert!(offered.is_none());
                // Discard delivery after sending the exact original command.
                // Observe its durable acceptance separately before replaying it.
                let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                wire::send(
                    &mut stream,
                    &wire::Request::Submit {
                        work: work.clone(),
                        evidence: evidence.clone(),
                        followups: followups.clone(),
                    },
                )
                .await?;
                drop(stream);
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if status(&reader)?["forks"]["published"] == 1 {
                            break Ok::<_, anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await??;
                submit().await?
            };
            assert_eq!(accepted, json!({"status":"ok","outcome":"published"}));
            assert_eq!(status(&reader)?["forks"]["published"], 1);
            assert!(matches!(
                queue_store::maintenance_order(&reader, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            let before = version(&reader)?;
            let lock = reader.transaction_with_behavior(Immediate)?;
            assert_eq!(submit().await?, accepted);
            lock.rollback()?;
            assert_eq!(version(&reader)?, before);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_settles_mate_evidence_while_study_is_preparing() -> Result<()> {
        use crate::tactic_worker_protocol as wire;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}};
        use tokio::net::UnixStream;

        for held in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let db = Database::init(&path)?;
            let position = chess::position_id(&chess::position(FEN)?);
            if held {
                existing(&db, Some(FEN))?;
                db.execute(
                    "INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome)
                     VALUES ('game',0,?1,1,'covered')",
                    [&position],
                )?;
            } else {
                db.execute(
                    "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
                     VALUES ('game','w','b','white',zeroblob(8),'fixture','*')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO missed_captures VALUES ('game',0,?1,'e1e2',?2,?3,1)",
                    params![position, serde_json::to_string(&[A, B])?, FEN],
                )?;
            }
            let now = chrono::Utc::now().timestamp();
            let work = next(&db, now)?.unwrap();
            let mut evidence = fixture_evidence(&work, B)?;
            if !held {
                let Evidence::Evaluated { lines, .. } = &mut evidence else {
                    unreachable!();
                };
                lines[0].score = Score::Mate {
                    winner: wire::Side::White,
                    moves: 3,
                };
            }
            assert!(matches!(
                queue_store::maintenance_order(&db, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            let pacing_reads = Arc::new(AtomicUsize::new(0));
            let denied = pacing_reads.clone();
            db.authorizer(Some(move |event: AuthContext<'_>| {
                if matches!(event.action, AuthAction::Read {
                    table_name: "prepared_queue_state",
                    column_name: "ready",
                }) && event.accessor.is_none() {
                    denied.fetch_add(1, Relaxed);
                    return Authorization::Deny;
                }
                Authorization::Allow
            }));
            let writer = crate::writer::Writer::start(db, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = crate::tactic_worker_socket::start(&path, writer, stop)?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Submit {
                    work,
                    evidence: serde_json::to_value(&evidence)?,
                    followups: vec![],
                },
            )
            .await?;
            let expected = if held {
                "kept"
            } else {
                "best_outside_candidates"
            };
            assert_eq!(
                wire::read::<Value>(&mut stream).await?,
                json!({"status":"ok","outcome":expected})
            );
            let reader = Database::open(&path)?;
            assert!(matches!(
                queue_store::maintenance_order(&reader, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            assert_eq!(status(&reader)?["unresolved"], 0);
            assert_eq!(pacing_reads.load(Relaxed), 0);
        }
        Ok(())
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
        crate::daily_store::prepare_test_day(&mut database, chrono::Utc::now().timestamp())?;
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
            followups: vec![],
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
        if matches!(
            queue_store::maintenance_order(&locker, chrono::Utc::now().timestamp())?,
            queue_store::MaintenanceOrder::Offer(_)
        ) {
            assert_eq!(request(submit()).await?, json!({"status":"queue_deferred"}));
            tokio::time::sleep(crate::maintenance_pacing::STUDY_OFFER).await;
        }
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
        let lock = locker.transaction_with_behavior(Immediate)?;
        assert_eq!(
            timeout(Duration::from_secs(1), request(submit())).await??,
            json!({"status":"ok","outcome":"narrowed"})
        );
        lock.rollback()?;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_replays_only_committed_schema_63_fork_tokens_after_cutover() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{net::UnixStream, time::timeout};

        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("db");
        let predecessor = Database::predecessor(&path, 63)?;
        let game = insert_unproved_fork(&predecessor)?;
        predecessor.execute_batch(
            "UPDATE fork_findings SET outcome='best_outside_candidates' WHERE ply=0;
             INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             SELECT game_id,1,detector_version,position_id,played_move,fen,roots
             FROM fork_findings WHERE ply=0;",
        )?;
        let dataset = db::dataset(&predecessor)?;
        let position = chess::position_id(&chess::position(UNPROVED_FEN)?);
        let roots: String = predecessor.query_row(
            "SELECT roots FROM fork_findings WHERE game_id=?1 AND ply=0",
            [&game],
            |row| row.get(0),
        )?;
        let predecessor_token = |ply: usize| Work {
            kind: FindingKind::Fork,
            game: game.clone(),
            ply,
            token: chess::id(&[
                &dataset,
                &game,
                &ply.to_string(),
                "1",
                "1",
                UNPROVED_FEN,
                &position,
                "b2b3",
                &roots,
                "fork",
            ]),
            fen: UNPROVED_FEN.into(),
            depth: 10,
        };
        let committed = predecessor_token(0);
        let unaccepted = predecessor_token(1);
        let evidence = serde_json::to_value(unproved_evidence(&committed)?)?;
        drop(predecessor);

        Database::migrate_games(&path)?;
        let writer = Writer::start(Database::init(&path)?, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer, stop)?;
        let request = |message| {
            let socket = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(socket).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let submit = |work| wire::Request::Submit {
            work,
            evidence: evidence.clone(),
            followups: vec![],
        };
        let mut reader = Database::open(&path)?;
        let version = |db: &Connection| -> rusqlite::Result<i64> {
            db.pragma_query_value(None, "data_version", |row| row.get(0))
        };
        let before = version(&reader)?;
        let lock = reader.transaction_with_behavior(Immediate)?;
        assert_eq!(
            timeout(Duration::from_secs(1), request(submit(committed.clone()))).await??,
            json!({"status":"ok","outcome":"best_outside_candidates"})
        );
        for invalid in [
            unaccepted.clone(),
            Work {
                fen: format!("{UNPROVED_FEN} "),
                ..committed.clone()
            },
            Work {
                depth: 9,
                ..committed.clone()
            },
            Work {
                token: "unrelated".into(),
                ..committed
            },
        ] {
            assert_eq!(
                request(submit(invalid)).await?,
                json!({"status":"stale_work"})
            );
        }
        lock.rollback()?;
        assert_eq!(version(&reader)?, before);

        let current: Work =
            serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
        assert_eq!(current.ply, unaccepted.ply);
        assert_ne!(current.token, unaccepted.token);
        let published = request(submit(current.clone())).await?;
        assert_eq!(published, json!({"status":"ok","outcome":"kept"}));

        let before = version(&reader)?;
        let lock = reader.transaction_with_behavior(Immediate)?;
        assert_eq!(request(submit(current)).await?, published);
        assert_eq!(
            request(submit(unaccepted)).await?,
            json!({"status":"stale_work"})
        );
        lock.rollback()?;
        assert_eq!(version(&reader)?, before);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_definite_rejection_backs_off_and_next_can_publish() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::net::UnixStream;

        for reject_before_writer in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let mut database = Database::init(&path)?;
            existing(&database, Some(FEN))?;
            database.execute_batch(
                "INSERT INTO missed_captures
                 SELECT game_id,1,position_id,played_move,captures,fen,detector_version
                 FROM missed_captures WHERE ply=0;",
            )?;
            let rejected_root = if reject_before_writer {
                let game = insert_unproved_fork(&database)?;
                database.execute(
                    "UPDATE fork_findings SET roots=?1 WHERE game_id=?2",
                    params![
                        r#"[{"movement":"e1e8","piece":"queen","targets":["a1","b1"]}]"#,
                        game
                    ],
                )?;
                database.execute(
                    "UPDATE capture_qualification SET outcome='equivalent' WHERE ply=0",
                    [],
                )?;
                UNPROVED_FIRST_MOVE
            } else {
                database.execute_batch(
                    "CREATE TRIGGER reject_first_qualification
                     BEFORE UPDATE OF outcome ON capture_qualification WHEN OLD.ply=0
                     BEGIN SELECT raise(abort,'fixture rejection at verdict write'); END;",
                )?;
                B
            };

            while !queue_store::seed_batch(&mut database)? {}
            crate::daily_store::prepare_test_day(&mut database, chrono::Utc::now().timestamp())?;
            let writer = Writer::start(database, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = tactic_worker_socket::start(&path, writer, stop)?;
            let reader = Database::open(&path)?;
            let request = |message| {
                let path = wire::socket_path(&path);
                async move {
                    let mut stream = UnixStream::connect(path).await?;
                    wire::send(&mut stream, &message).await?;
                    Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
                }
            };
            let work: Work =
                serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
            assert_eq!(work.ply, 0);
            let submit = |work: Work, best: &str| -> Result<wire::Request> {
                Ok(wire::Request::Submit {
                    evidence: serde_json::to_value(fixture_evidence(&work, best)?)?,
                    work,
                    followups: vec![],
                })
            };
            let before =
                reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
            let rejected =
                after_queue_offer(|| request(submit(work.clone(), rejected_root).unwrap())).await?;
            assert_eq!(rejected, json!({"status":"retry","error":"protocol"}));
            assert_eq!(
                reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
                before
            );
            assert_eq!(
                status(&reader)?["unresolved"].as_u64().unwrap()
                    + status(&reader)?["forks"]["unresolved"].as_u64().unwrap(),
                2
            );

            assert_eq!(
                request(wire::Request::Retry {
                    work,
                    error: Failure::Protocol
                })
                .await?,
                json!({"status":"ok"})
            );
            let successor: Work =
                serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
            assert_eq!(successor.ply, 1);
            let publish = || submit(successor.clone(), B);
            let committed = after_queue_offer(|| request(publish().unwrap())).await?;
            assert_eq!(committed, json!({"status":"ok","outcome":"published"}));
            assert_eq!(request(publish()?).await?, committed);
            assert!(request(wire::Request::NextRetained).await?["work"].is_null());
            assert_eq!(status(&reader)?["published"], 1);
        }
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
        let prepared = prepare_submission(&database, &work, &evidence, &[], deadline)?;
        let result = bounded_transaction(&mut database, deadline, |tx| {
            assert_eq!(
                publish(tx, &work, &evidence, prepared.as_ref(), None, PublicationPermit::Granted)?.0,
                "narrowed"
            );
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
    fn capture_publication_rejects_a_favorable_engine_score_for_a_back_rank_blunder() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        games::test_puzzle_game(&db, "game", None)?;
        let fen = "5rk1/2B3pp/8/6N1/p5r1/1P6/P4qPP/R2Q3K w - - 0 1";
        let board = chess::position(fen)?;
        games::record_capture(
            &db,
            "game",
            crate::scanner::CAPTURE_V1,
            &crate::scanner::CaptureFinding {
                ply: 0,
                position: chess::position_id(&board),
                fen: fen.into(),
                played: "d1g1".into(),
                captures: vec!["d1g4".into()],
            },
        )?;
        let work = next(&db, 0)?.unwrap();
        let mut scores = fixture_evidence(&work, "d1g4")?;
        let Evidence::Evaluated { lines, .. } = &mut scores else {
            unreachable!()
        };
        lines[0].score = crate::tactic_qualification::Score::Centipawns { white: 650 };

        let outcome = submit(&mut db, &work, &scores, test_deadline())?;
        assert!(catalog::tactics(&db, "")?.is_empty());
        let committed_changes = db.total_changes();
        assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
        assert_eq!(db.total_changes(), committed_changes);
        Ok(())
    }

    #[test]
    fn expired_stopped_material_audit_cannot_complete_even_without_candidates() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("db"))?;
        let error = audit_game_material_before(&db, Instant::now(), |_| {
            panic!("No retained game material")
        }).unwrap_err();
        assert!(error.is::<Unavailable>() || error.downcast_ref::<rusqlite::Error>().is_some_and(|sqlite| {
            sqlite.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
        }));
        assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
        Ok(())
    }

    #[test]
    fn schema_95_withdraws_the_unsafe_capture_and_preserves_accepted_work() -> Result<()> {
        for accepted_before in [false, true] {
            migrate_with_unsafe_capture(accepted_before)?;
        }
        Ok(())
    }

    fn migrate_with_unsafe_capture(accepted_before: bool) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::predecessor(&path, 94)?;
        let insert = |game, fen, movement: &str, played| -> Result<String> {
            games::test_puzzle_game(&db, game, None)?;
            let route = chess::Route { fen, moves: vec![movement.to_owned()] };
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Missed capture",
                route: &route,
                answers: &route.moves,
                source: Some((game, 0, played)),
            })?;
            catalog::apply_tactic(&db, &plan)
        };
        let unsafe_card = insert(
            "back-rank",
            "5rk1/2B3pp/8/6N1/p5r1/1P6/P4qPP/R2Q3K w - - 0 1".into(),
            "d1g4",
            "d1g1",
        )?;
        let safe_card = insert("safe", "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1".into(), "a1a5", "e1e2")?;
        assert!(queue_store::seed_batch(&mut db)?);
        // Borrow the current Study column only while seeding schema 94.
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        study_store::issue(&db, Some((&unsafe_card, "tactic")))?;
        let issued = study_store::current(&db)?.unwrap();
        let answer = || AnswerIntentV1 {
            attempt: issued.attempt,
            dataset: issued.dataset.clone(),
            action: AnswerAction::Play("d1g4".into()),
        };
        let prior_receipt = accepted_before
            .then(|| review::answer(&mut db, answer()))
            .transpose()?;
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        drop(db);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
        assert!(catalog::retired_game_tactic(&db, &unsafe_card)?);
        assert!(!catalog::retired_game_tactic(&db, &safe_card)?);
        assert_eq!(db.query_row("SELECT card FROM game_material_mate_withdrawals", [], |row| {
            row.get::<_, String>(0)
        })?, unsafe_card);
        let receipt = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(receipt["rating"], "Good");
        if let Some(prior) = prior_receipt {
            assert_eq!(serde_json::to_value(prior)?, receipt);
        }
        let writes = db.total_changes();
        assert_eq!(serde_json::to_value(review::answer(&mut db, answer())?)?, receipt);
        assert_eq!(db.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn immediate_mate_blocks_material_without_waiting_for_the_mate_job() -> Result<()> {
        for mate_first in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let fen = "6k1/5ppp/8/8/n7/8/8/R3R1K1 w - - 0 1";
            let pgn = format!(
                "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kf2 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let position = chess::position_id(&chess::position(fen)?);
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,'g1f2','[\"a1a4\"]',?3,1)",
                params![game.game.id, position, fen],
            )?;
            let work = next(&db, 0)?.unwrap();
            let scores = fixture_evidence(&work, "a1a4")?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Deferred predecessor capture",
                route: &chess::Route {
                    fen: fen.into(),
                    moves: vec!["a1a4".into()],
                },
                answers: &["a1a4".into()],
                source: Some((&work.game, work.ply, "g1f2")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            catalog::retire_unverified_game_tactic(&db, &card)?;
            catalog::defer_game_capture(&db, &card)?;
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','mate_audit','queued')", [])?;
            let scan = db.last_insert_rowid();
            if mate_first {
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, scan)?;
            }
            let outcome = if mate_first {
                "kept"
            } else {
                "best_outside_candidates"
            };
            assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
            let deferred = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM game_tactic_feedback_pending WHERE card=?1)",
                [&card],
                |row| row.get::<_, bool>(0),
            )?;
            assert!(!deferred);
            if !mate_first {
                assert!(catalog::tactics(&db, "")?.is_empty());
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, scan)?;
            }
            let published = catalog::tactics(&db, "")?;
            assert_eq!(published.len(), 1);
            assert_eq!(published[0].route.moves, ["e1e8"]);
            let before = db.total_changes();
            assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn saved_longer_mate_outweighs_material_in_both_submission_orders() -> Result<()> {
        for mate_first in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let seed = existing(&db, Some(FEN))?;
            db.execute("DELETE FROM tactics WHERE id=?1", [&seed])?;
            db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&seed])?;
            db.execute("DELETE FROM cards WHERE id=?1", [&seed])?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES('game',0,1,?1,'e1e2',?2,?3)",
                params![chess::position_id(&chess::position(FEN)?), FEN,
                    r#"[{"movement":"a1a5","piece":"rook","targets":["a5","d5"]}]"#],
            )?;
            let capture = candidate(&db, FindingKind::Capture, "game", 0)?
                .unwrap()
                .work;
            let fork = candidate(&db, FindingKind::Fork, "game", 0)?.unwrap().work;
            let material = fixture_evidence(&capture, B)?;
            let mut mate = fixture_evidence(&fork, A)?;
            let Evidence::Evaluated { lines, .. } = &mut mate else {
                unreachable!()
            };
            lines[0].score = Score::Mate {
                winner: crate::tactic_worker_protocol::Side::White,
                moves: 3,
            };
            let statuses = if mate_first {
                submit(&mut db, &fork, &mate, test_deadline())?;
                submit(&mut db, &capture, &material, test_deadline())?
            } else {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "published"
                );
                assert_eq!(catalog::tactics(&db, "")?.len(), 1);
                submit(&mut db, &fork, &mate, test_deadline())?
            };
            assert_eq!(statuses, "best_outside_candidates");
            assert!(catalog::tactics(&db, "")?.is_empty());
            let before = db.total_changes();
            submit(&mut db, &capture, &material, test_deadline())?;
            submit(&mut db, &fork, &mate, test_deadline())?;
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn late_capture_mate_supersedes_a_retained_fork_in_either_order() -> Result<()> {
        let fen = "r1b1k2r/1p2p1b1/p2pqp1n/3N3P/2P1PPp1/1P1QB2P/P6K/3RR1N1 w kq - 0 25";
        let played = "h3g4";
        let fork = "d5c7";
        let better = "c7e6";
        let learner_mate = Score::Mate {
            winner: crate::tactic_worker_protocol::Side::White,
            moves: 3,
        };
        for (capture_first, capture_reports_mate, fork_reports_mate) in [
            (true, true, false),
            (false, true, false),
            (true, false, false),
            (false, false, false),
            (false, false, true),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("retained.db");
            let mut db = Database::predecessor(&path, 63)?;
            let unrelated = existing(&db, Some(FEN))?;
            // This sibling must remain eligible after the predecessor migration.
            db.execute("UPDATE games SET played_on='2026.12.01' WHERE id='game'", [])?;
            let pgn = format!(
                r#"[White "Learner"]
[Date "2026.12.01"]
[Black "Opponent"]
[SetUp "1"]
[FEN "{fen}"]

25. hxg4 1/2-1/2"#
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let game = &game.game;
            let board = chess::position(fen)?;
            let position = chess::position_id(&board);
            let roots = chess::forks::roots(&board, test_deadline())?;
            let card = chess::id(&["game-puzzle-v1", &game.id, "0"]);
            let (old_exercise, label, _) =
                fork_lesson(&card, &board, &roots, fork, test_deadline())?;
            let tx = db.transaction()?;
            assert!(catalog::publish_game_line(
                &tx,
                &game.id,
                0,
                played,
                &old_exercise,
                label,
                catalog::GameLineClass::Fork,
            )?);
            tx.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
                 VALUES (?1,0,1,?2,?3,?4,?5,'published',?6)",
                params![game.id, position, played, fen, serde_json::to_string(&roots)?, fork],
            )?;
            let historical_work = candidate_at(&tx, FindingKind::Fork, &game.id, 0, false)?
                .unwrap()
                .work;
            let historical = serde_json::to_string(&fixture_evidence(&historical_work, fork)?)?;
            tx.execute(
                "UPDATE fork_findings SET evidence=?2 WHERE game_id=?1 AND ply=0",
                params![game.id, historical],
            )?;
            tx.execute(
                "INSERT INTO game_mate_audit(card,outcome) VALUES (?1,'kept')",
                [&card],
            )?;
            tx.commit()?;
            let dataset = db::dataset(&db)?;
            study_store::issue(&db, Some((&card, "tactic")))?;
            let old_play =
                crate::full_line_store::for_review(&db, study_store::state(&db)?.unwrap())?
                    .unwrap();
            let answer = |db: &mut Connection, step, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play: old_play,
                        step,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            assert_eq!(answer(&mut db, 0, fork)?.view.step, 2);
            let old_receipt = serde_json::to_value(answer(&mut db, 2, better)?)?;
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            db.execute(
                "UPDATE games SET played_on='2026.12.01' WHERE id=?1",
                [&game.id],
            )?;
            assert!(!queue_store::can_repeat(&db, &card)?);
            let fork_work = candidate(&db, FindingKind::Fork, &game.id, 0)?
                .unwrap()
                .work;
            let mut fork_evidence = fixture_evidence(&fork_work, fork)?;
            if fork_reports_mate {
                let Evidence::Evaluated { lines, .. } = &mut fork_evidence else {
                    unreachable!()
                };
                lines[0].score = learner_mate;
            }
            let initial =
                prepare_submission(&db, &fork_work, &fork_evidence, &[], test_deadline())?;
            let prepared = if fork_reports_mate {
                assert!(matches!(
                    initial,
                    Some(PreparedMaterial::MateTakesPrecedence)
                ));
                initial
            } else {
                let Some(PreparedMaterial::NeedPosition(followup_fen)) = initial else {
                    panic!("Expected the retained fork's follow-up position");
                };
                let mut position_work = fork_work.clone();
                position_work.fen = followup_fen.clone();
                let followup = ScoredPosition {
                    fen: followup_fen,
                    evidence: serde_json::to_value(fixture_evidence(&position_work, better)?)?,
                };
                let prepared = prepare_submission(
                    &db,
                    &fork_work,
                    &fork_evidence,
                    &[followup],
                    test_deadline(),
                )?;
                assert!(matches!(prepared, Some(PreparedMaterial::Lesson { .. })));
                prepared
            };

            let capture_best = "d5f6";
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?4),?5,1)",
                params![game.id, position, played, capture_best, fen],
            )?;
            let capture_work = candidate(&db, FindingKind::Capture, &game.id, 0)?
                .unwrap()
                .work;
            let mut capture_evidence = fixture_evidence(&capture_work, capture_best)?;
            if capture_reports_mate {
                let Evidence::Evaluated { lines, .. } = &mut capture_evidence else {
                    unreachable!()
                };
                lines[0].score = learner_mate;
            }

            let publish_capture =
                |db: &mut Connection| submit(db, &capture_work, &capture_evidence, test_deadline());
            let mate_wins = capture_reports_mate || fork_reports_mate;
            let expected_capture = if mate_wins {
                "best_outside_candidates"
            } else {
                "narrowed"
            };
            if capture_first {
                // Accept the sibling verdict between preparation and the fork's writer transaction.
                assert_eq!(publish_capture(&mut db)?, expected_capture);
                if !mate_wins {
                    assert_eq!(
                        next(&db, 0)?.unwrap().game,
                        "game",
                        "the obsolete fork must not remain ready"
                    );
                }
            }
            let result = submit_prepared(
                &mut db,
                &fork_work,
                &fork_evidence,
                prepared,
                test_deadline(),
            );
            let was_superseded = capture_first && !mate_wins;
            let expected_fork = if fork_reports_mate || capture_first {
                "kept"
            } else {
                "published"
            };
            if was_superseded {
                assert!(result.unwrap_err().is::<StaleWork>());
            } else {
                assert_eq!(result?, expected_fork);
            }
            if expected_fork == "published" {
                let day: Option<String> = db.query_row(
                    "SELECT game_played_day FROM prepared_queue WHERE card_id=?1",
                    [&card],
                    |row| row.get(0),
                )?;
                assert_eq!(day.as_deref(), Some("2026-12-01"));
            }
            let active_after_recheck = if capture_first {
                !mate_wins
            } else {
                !fork_reports_mate
            };
            assert_eq!(queue_store::can_repeat(&db, &card)?, active_after_recheck);
            if !capture_first {
                assert_eq!(publish_capture(&mut db)?, expected_capture);
            }
            assert_eq!(queue_store::can_repeat(&db, &card)?, !mate_wins);
            assert!(queue_store::can_repeat(&db, &unrelated)?);
            let active = catalog::tactics(&db, "")?;
            assert_eq!(active.len(), if mate_wins { 1 } else { 2 });
            if !mate_wins {
                let current = active.iter().find(|tactic| tactic.id == card).unwrap();
                assert_eq!(current.route.moves, [capture_best]);
            }
            assert_eq!(
                serde_json::to_value(answer(&mut db, 2, better)?)?,
                old_receipt
            );
            let (saved_mate, original): (bool, String) = db.query_row(
                "SELECT r.learner_mate,f.evidence FROM fork_payoff_recheck r
                 JOIN fork_findings f USING(game_id,ply) WHERE r.card=?1",
                [&card],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(saved_mate, fork_reports_mate);
            assert_eq!(original, historical);

            let before = db.total_changes();
            assert_eq!(publish_capture(&mut db)?, expected_capture);
            let replay =
                submit_prepared(&mut db, &fork_work, &fork_evidence, None, test_deadline());
            if was_superseded {
                assert!(replay.unwrap_err().is::<StaleWork>());
            } else {
                assert_eq!(replay?, expected_fork);
            }
            assert_eq!(db.total_changes(), before);
        }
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
                        | "fork_payoff_recheck"
                        | "archived_capture_positions",
                    ..
                } => Authorization::Allow,
                AuthAction::Read {
                    table_name: "capture_answer_recheck",
                    column_name: "game_id" | "ply" | "outcome" | "retry_at" | "cutoff_excluded",
                    ..
                }
                | AuthAction::Read {
                    table_name: "line_tactic_findings",
                    column_name: "retry_at" | "game_id" | "ply" | "id" | "outcome" | "cutoff_excluded",
                    ..
                }
                | AuthAction::Read {
                    table_name: "game_tactic_cutoff_exclusions",
                    column_name: "game_id",
                    ..
                } => Authorization::Allow,
                AuthAction::Read { .. }
                | AuthAction::Insert { .. }
                | AuthAction::Update { .. }
                | AuthAction::Delete { .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let offer = worker_retained_offer(&reader, 0)?;
            Ok(serde_json::from_value(offer["work"].clone())?)
        };
        let capture = read_work()?;
        assert_eq!(capture.kind, FindingKind::Capture);
        assert_eq!(capture.fen, FEN);
        db.execute(
            "UPDATE capture_qualification SET outcome='kept' WHERE game_id='game' AND ply=0",
            [],
        )?;
        db.execute(
            "INSERT INTO capture_answer_recheck(game_id,ply) VALUES ('game',0)",
            [],
        )?;
        let retained = read_work()?;
        assert_eq!(retained.kind, FindingKind::Capture);
        assert_ne!(retained.token, capture.token);
        db.execute("UPDATE capture_answer_recheck SET retry_at=60", [])?;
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
    fn game_fork_gate_prefers_the_safe_capture_played_in_the_game() -> Result<()> {
        const FEN: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let folder = tempfile::tempdir()?;
        let mut db = Database::init(&folder.path().join("db"))?;
        let pgn = format!(
            "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Qxd4 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let board = chess::position(FEN)?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,'d8d4',?3,?4)",
            params![game.game.id, chess::position_id(&board), FEN,
                serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?],
        )?;
        let work = next(&db, 0)?.expect("Saved fork finding");
        let evidence = fixture_evidence(&work, "d8h4")?;
        let before = db.total_changes();
        let Some(PreparedMaterial::NeedForkComparison(roots)) =
            prepare_submission(&db, &work, &evidence, &[], test_deadline())?
        else {
            panic!("A depth-10 lead must not publish the pictured fork");
        };
        assert_eq!(roots, ["d8h4", "d8d4"]);
        let deep = |lines: &[(&str, i32)]| -> Result<ScoredPosition> {
            Ok(ScoredPosition {
                fen: FEN.into(),
                evidence: serde_json::to_value(Evidence::Evaluated {
                    depth: FORK_COMPARISON_DEPTH,
                    engine: "fixture".into(),
                    lines: lines
                        .iter()
                        .map(|&(movement, white)| tactic_qualification::Root {
                            first_move: movement.into(),
                            score: Score::Centipawns { white },
                        })
                        .collect(),
                })?,
            })
        };
        for scores in [
            [("d8h4", 510), ("d8d4", 540)],
            [("d8d4", 556), ("d8h4", 581)],
        ] {
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &[deep(&scores)?], test_deadline())?,
                Some(PreparedMaterial::Unproved)
            ));
        }
        assert!(matches!(
            prepare_submission(
                &db,
                &work,
                &evidence,
                &[deep(&[("d8h4", 510), ("d8d4", 541)])?],
                test_deadline(),
            )?,
            Some(PreparedMaterial::NeedPosition(_))
        ));
        assert!(
            prepare_submission(
                &db,
                &work,
                &evidence,
                &[deep(&[("d8h4", 510)])?],
                test_deadline(),
            )
            .err()
            .expect("Incomplete roots must be rejected")
            .is::<InvalidEvidence>()
        );
        assert_eq!(db.total_changes(), before);
        let frame = deep(&[("d8d4", 556), ("d8h4", 581)])?;
        let prepared = prepare_submission(&db, &work, &evidence, &[frame], test_deadline())?;
        assert_eq!(
            submit_prepared(&mut db, &work, &evidence, prepared, test_deadline())?,
            "kept"
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert!(next(&db, 0)?.is_none());
        let before = db.total_changes();
        assert_eq!(
            submit_prepared(&mut db, &work, &evidence, None, test_deadline())?,
            "kept"
        );
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn fork_compares_attacked_pieces_outside_the_two_display_targets() -> Result<()> {
        let fen = "r2qr1kr/ppp2p2/6p1/8/2PN4/PQ6/1P2P1PN/R1B1KB2 b Q - 0 15";
        let folder = tempfile::tempdir()?;
        let db = Database::init(&folder.path().join("db"))?;
        let pgn = format!(
            "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Rxh2 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let board = chess::position(fen)?;
        let roots = chess::forks::roots(&board, test_deadline())?;
        let root = roots.iter().find(|root| root.movement == "d8h4").unwrap();
        assert_eq!(root.targets, ["e1", "d4"]);
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,'h8h2',?3,?4)",
            params![game.game.id, chess::position_id(&board), fen, serde_json::to_string(&roots)?],
        )?;
        let work = next(&db, 0)?.unwrap();
        let shallow = fixture_evidence(&work, "d8h4")?;
        let request = prepare_submission(&db, &work, &shallow, &[], test_deadline())?;
        assert!(matches!(
            request, Some(PreparedMaterial::NeedForkComparison(roots))
            if roots.len() == 3 && roots.contains(&"h8h2".to_owned()) && roots.contains(&"d8d4".to_owned())
        ));
        let deep = ScoredPosition {
            fen: fen.to_owned(),
            evidence: json!({
                "status":"evaluated", "engine":"fixture", "depth":FORK_COMPARISON_DEPTH,
                "lines":[
                    {"first_move":"d8h4", "score":{"kind":"centipawns","white":510}},
                    {"first_move":"h8h2", "score":{"kind":"centipawns","white":525}},
                    {"first_move":"d8d4", "score":{"kind":"centipawns","white":580}}
                ]
            }),
        };
        assert!(matches!(
            prepare_submission(&db, &work, &shallow, &[deep], test_deadline())?,
            Some(PreparedMaterial::Unproved)
        ));
        Ok(())
    }

    #[test]
    fn deep_fork_mate_blocks_material_in_either_commit_order() -> Result<()> {
        const FEN: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        for capture_first in [false, true] {
            let folder = tempfile::tempdir()?;
            let mut db = Database::init(&folder.path().join("db"))?;
            let pgn = format!(
                "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Re6 1/2-1/2"
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let board = chess::position(FEN)?;
            let game = game.game.id;
            let position = chess::position_id(&board);
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,'e8e6',json_array('d8d4'),?3,1)",
                params![game, position, FEN],
            )?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES(?1,0,1,?2,'e8e6',?3,?4)",
                params![game, position, FEN,
                    serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?],
            )?;
            let capture = candidate(&db, FindingKind::Capture, &game, 0)?
                .unwrap()
                .work;
            let fork = candidate(&db, FindingKind::Fork, &game, 0)?.unwrap().work;
            let material = fixture_evidence(&capture, "d8d4")?;
            let shallow = fixture_evidence(&fork, "d8h4")?;
            let deep = ScoredPosition {
                fen: FEN.into(),
                evidence: json!({
                    "status":"evaluated", "engine":"fixture", "depth":FORK_COMPARISON_DEPTH,
                    "lines":[
                        {"first_move":"d8h4", "score":{"kind":"mate", "winner":"black","moves":4}},
                        {"first_move":"d8d4", "score":{"kind":"centipawns","white":500}}
                    ]
                }),
            };
            let prepared = prepare_submission(&db, &fork, &shallow, &[deep], test_deadline())?;
            assert!(matches!(
                prepared,
                Some(PreparedMaterial::MateTakesPrecedence)
            ));
            if capture_first {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "published"
                );
            }
            assert_eq!(
                submit_prepared(&mut db, &fork, &shallow, prepared, test_deadline())?,
                "best_outside_candidates"
            );
            if !capture_first {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "best_outside_candidates"
                );
            }
            assert!(catalog::tactics(&db, "")?.is_empty());
            assert!(fork_reports_mate(&db, &game, 0)?);
        }
        Ok(())
    }

    #[test]
    fn pictured_forks_publish_only_the_best_root_with_its_payoff() -> Result<()> {
        for (fen, best, terminal) in [
            (
                "r4rk1/pp3ppp/4pn2/2Pp2P1/N2n4/1P3P2/1P1K3P/R4B1R b - - 0 17",
                "d4f3",
                "f3g5",
            ),
            (
                "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15",
                "d8h4",
                "h4d4",
            ),
        ] {
            let board = chess::position(fen)?;
            let deadline = test_deadline();
            let forks = chess::forks::roots(&board, deadline)?;
            let (lesson, _, targets) = fork_lesson("card", &board, &forks, best, deadline)?;
            assert_eq!(lesson.route().moves.first().unwrap(), best);
            assert_eq!(lesson.route().moves.last().unwrap(), terminal);
            assert_eq!(lesson.branches().len(), 1);
            assert_ne!(targets[0], targets[1]);
        }
        Ok(())
    }

    const UNPROVED_FEN: &str = "r1b3k1/pp3pp1/1q5p/8/8/7P/PPP2PP1/3RQ1K1 w - - 2 19";
    const UNPROVED_FIRST_MOVE: &str = "e1e8";

    fn insert_unproved_fork(db: &Connection) -> Result<String> {
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{UNPROVED_FEN}\"]\n\n19. b3 1/2-1/2"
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
        Ok(game.game.id)
    }

    fn unproved_evidence(work: &Work) -> Result<Evidence> {
        let mut evidence = fixture_evidence(&work, UNPROVED_FIRST_MOVE)?;
        if let Evidence::Evaluated { lines, .. } = &mut evidence {
            lines[0].score = Score::Centipawns { white: 300 };
        }
        Ok(evidence)
    }

    #[test]
    fn unproved_fork_commits_a_verified_game_finding_without_publication() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        insert_unproved_fork(&db)?;
        let work = next(&db, 0)?.unwrap();
        let evidence = unproved_evidence(&work)?;
        assert!(matches!(
            prepare_submission(&db, &work, &evidence, &[], test_deadline())?,
            Some(PreparedMaterial::Unproved)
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
            let game = insert_unproved_fork(&db)?;
            let evidence = unproved_evidence(&Work {
                kind: FindingKind::Fork,
                game: game.clone(),
                ply: 0,
                fen: UNPROVED_FEN.into(),
                depth: tactic_qualification::DEPTH,
                token: String::new(),
            })?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Earlier fork",
                route: &chess::Route {
                    fen: UNPROVED_FEN.into(),
                    moves: vec![UNPROVED_FIRST_MOVE.into()],
                },
                answers: &[UNPROVED_FIRST_MOVE.into()],
                source: Some((&game, 0, "b2b3")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&card])?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![
                    game,
                    0,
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
            let mut accepted = already_accepted
                .then(|| review::answer(&mut db, answer()))
                .transpose()?
                .map(serde_json::to_value)
                .transpose()?;
            if let Some(receipt) = &mut accepted {
                receipt.as_object_mut().unwrap().remove("correction");
            }
            if already_accepted {
                crate::daily_store::prepare_test_day(&mut db, now)?;
            }
            let counts = crate::daily_store::with_predecessor_queue_preferences(&mut db, review::counts)?
                .context("predecessor Study counts")?;
            assert_eq!(counts["preparing"], false);
            // The predecessor did not persist the display category.
            db.execute(
                "UPDATE attempts SET summary_bucket=NULL WHERE id=?1",
                [issued.attempt],
            )?;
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
            review::complete_test_correction(&mut db, &dataset, issued.attempt)?;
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
    fn scored_fork_payoffs_accept_both_reported_captures_and_replay_old_results() -> Result<()> {
        for (schema, fen, color, san, played, fork, reply, weaker, better) in [
            (
                62,
                "r1b2r2/pp4k1/2nb3p/3pp1pB/8/4P1B1/Pq1N1P2/3K3R b - - 3 25",
                "Black",
                "25... Rxf2",
                "f8f2",
                "b2a1",
                "d1e2",
                "a1a2",
                "a1h1",
            ),
            (
                63,
                "r1b1k2r/1p2p1b1/p2pqp1n/3N3P/2P1PPp1/1P1QB2P/P6K/3RR1N1 w kq - 0 25",
                "White",
                "25. hxg4",
                "h3g4",
                "d5c7",
                "e8d7",
                "c7a8",
                "c7e6",
            ),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, schema)?;
            let (white, black) = if color == "White" {
                ("Learner", "Opponent")
            } else {
                ("Opponent", "Learner")
            };
            let pgn = format!(
                "[White \"{white}\"]\n[Date \"2026.12.01\"]\n[Black \"{black}\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n{san} 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            let roots = chess::forks::roots(&board, test_deadline())?;
            let card = chess::id(&["game-puzzle-v1", &game.game.id, "0"]);
            let (legacy, label, _) = fork_lesson(&card, &board, &roots, fork, test_deadline())?;
            assert_eq!(&legacy.route().moves[1..3], [reply, weaker]);
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
                 VALUES (?1,0,1,?2,?3,?4,?5,'published',?6)",
                params![game.game.id,chess::position_id(&board),played,fen,serde_json::to_string(&roots)?,fork],
            )?;
            let retained = candidate_at(&db, FindingKind::Fork, &game.game.id, 0, false)?
                .unwrap()
                .work;
            let evidence = fixture_evidence(&retained, fork)?;
            db.execute(
                "UPDATE fork_findings SET evidence=?2 WHERE game_id=?1 AND ply=0",
                params![game.game.id, serde_json::to_string(&evidence)?],
            )?;
            let tx = db.transaction()?;
            assert!(catalog::publish_game_line(
                &tx,
                &game.game.id,
                0,
                played,
                &legacy,
                label,
                catalog::GameLineClass::Fork,
            )?);
            tx.commit()?;
            let dataset = db::dataset(&db)?;
            let issue = |db: &Connection| -> Result<i64> {
                study_store::issue(db, Some((&card, "tactic")))?;
                Ok(
                    crate::full_line_store::for_review(db, study_store::state(db)?.unwrap())?
                        .unwrap(),
                )
            };
            let answer = |db: &mut Connection, play, step, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play,
                        step,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            let old = issue(&db)?;
            assert_eq!(answer(&mut db, old, 0, fork)?.view.step, 2);
            let miss = answer(&mut db, old, 2, better)?;
            assert_eq!(miss.view.result.as_ref().unwrap().rating.label(), "Again");
            let receipt = serde_json::to_value(miss)?;
            if schema == 63 {
                let tx = db.transaction()?;
                catalog::retire_unverified_game_tactic(&tx, &card)?;
                tx.execute(
                    "INSERT INTO game_mate_audit(card,outcome) VALUES (?1,'awaiting_capture')",
                    [&card],
                )?;
                tx.execute(
                    "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?3),?4,1)",
                    params![game.game.id, chess::position_id(&board), played, fen],
                )?;
                tx.commit()?;
            }
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            let awaiting_mate: bool = db.query_row(
                "SELECT awaiting_mate FROM fork_payoff_recheck WHERE card=?1",
                [&card],
                |row| row.get(0),
            )?;
            assert!(awaiting_mate);
            if schema == 62 {
                assert!(next(&db, 0)?.is_none());
                let audit = db.query_row(
                    "SELECT id FROM jobs WHERE operation='mate_audit'",
                    [],
                    |row| row.get(0),
                )?;
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, audit)?;
            } else {
                let capture = next(&db, 0)?.unwrap();
                assert_eq!(capture.kind, FindingKind::Capture);
                let mut evidence = fixture_evidence(&capture, played)?;
                if let Evidence::Evaluated { lines, .. } = &mut evidence {
                    lines[0].score = Score::Centipawns { white: 0 };
                }
                assert_eq!(
                    submit(&mut db, &capture, &evidence, test_deadline())?,
                    "kept"
                );
            }
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            let work = next(&db, 0)?.unwrap();
            let evidence = fixture_evidence(&work, fork)?;
            retry(
                &mut db,
                &work,
                Failure::EngineUnavailable,
                0,
                test_deadline(),
            )?;
            assert!(next(&db, 0)?.is_none());
            let Some(PreparedMaterial::NeedPosition(fen)) =
                prepare_submission(&db, &work, &evidence, &[], test_deadline())?
            else {
                panic!("Expected a position to qualify after the defense")
            };
            let mut position = work.clone();
            position.fen = fen.clone();
            let mut followup = fixture_evidence(&position, better)?;
            let Evidence::Evaluated { lines, .. } = &mut followup else {
                unreachable!()
            };
            let best_score = lines[0].score;
            let runner_up = lines[1].score;
            lines[1].score = best_score;
            let ambiguous = ScoredPosition {
                fen: fen.clone(),
                evidence: serde_json::to_value(&followup)?,
            };
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &[ambiguous], test_deadline())?,
                Some(PreparedMaterial::Unproved)
            ));
            let Evidence::Evaluated { lines, .. } = &mut followup else {
                unreachable!()
            };
            lines[1].score = runner_up;
            let scored = ScoredPosition {
                fen,
                evidence: serde_json::to_value(followup)?,
            };
            let prepared = prepare_submission(&db, &work, &evidence, &[scored], test_deadline())?;
            assert_eq!(
                submit_prepared(&mut db, &work, &evidence, prepared, test_deadline())?,
                "published"
            );
            assert_eq!(
                submit_prepared(&mut db, &work, &evidence, None, test_deadline())?,
                "published"
            );
            let current = issue(&db)?;
            assert_eq!(answer(&mut db, current, 0, fork)?.view.step, 2);
            let correct = answer(&mut db, current, 2, better)?;
            assert_eq!(correct.view.result.unwrap().rating.label(), "Good");
            assert_eq!(
                serde_json::to_value(answer(&mut db, old, 2, better)?)?,
                receipt
            );
        }
        Ok(())
    }

    #[test]
    fn schema_62_preserves_the_issued_fork_and_updates_future_issuance() -> Result<()> {
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let best = "d8h4";
        let played = "d8d4";
        for predecessor in [None, Some(60), Some(61)] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = if let Some(version) = predecessor {
                Database::predecessor(&path, version)?
            } else {
                Database::init(&path)?
            };
            let pgn = format!(
                "[White \"Opponent\"]\n[Date \"2026.12.01\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Qxd4 1/2-1/2"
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
            let work = candidate_at(&db, FindingKind::Fork, &game.game.id, 0, false)?
                .unwrap()
                .work;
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

            if predecessor.is_none() {
                assert_eq!(
                    submit(&mut db, &work, &evidence, test_deadline())?,
                    "published"
                );
                assert_eq!(catalog::tactics(&db, "")?[0].route.moves[0], best);
                continue;
            }
            let card = chess::id(&["game-puzzle-v1", &work.game, "0"]);
            let legacy_moves = vec![played.to_owned()];
            let roots = chess::forks::roots(&board, test_deadline())?;
            let (strict, _, _) = fork_lesson(&card, &board, &roots, best, test_deadline())?;
            let legacy = PublishedExercise::from_source(
                "exercise",
                &card,
                "1".into(),
                chess::Route {
                    fen: fen.into(),
                    moves: legacy_moves.clone(),
                },
            )?
            .with_branches(vec![
                Branch {
                    moves: legacy_moves,
                    endings: vec![],
                    checkmate_finish: false,
                },
                strict.branches()[0].clone(),
            ])?;
            let tx = db.transaction()?;
            catalog::publish_game_line(
                &tx,
                &work.game,
                work.ply,
                played,
                &legacy,
                "Earlier fork",
                catalog::GameLineClass::Fork,
            )?;
            tx.commit()?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply, best, serde_json::to_string(&evidence)?],
            )?;
            let dataset = db::dataset(&db)?;
            let issue = |db: &Connection| -> Result<(i64, i64)> {
                study_store::issue(db, Some((&card, "tactic")))?;
                let attempt = study_store::state(db)?.unwrap();
                Ok((
                    attempt,
                    crate::full_line_store::for_review(db, attempt)?.unwrap(),
                ))
            };
            let (_, old_play) = issue(&db)?;
            let answer = |db: &mut Connection, play, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play,
                        step: 0,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            drop(db);
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
            let audit: i64 = db.query_row(
                "SELECT id FROM jobs WHERE operation='mate_audit'",
                [],
                |r| r.get(0),
            )?;
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "game_tactic_feedback",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            crate::game_pipeline::tests::run_mate_scan(&mut db, &work.game, audit)?;
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            let recheck = next(&db, 0)?.unwrap();
            assert_eq!(
                submit(&mut db, &recheck, &evidence, test_deadline())?,
                "published"
            );
            let old_result = answer(&mut db, old_play, played)?;
            assert_eq!(
                old_result.view.result.as_ref().unwrap().rating.label(),
                "Good"
            );
            assert!(
                study_store::settled_tactic_root(&db, study_store::state(&db)?.unwrap())?
                    .is_some_and(|root| root.tried.is_none())
            );
            let (new_attempt, new_play) = issue(&db)?;
            let miss = answer(&mut db, new_play, played)?;
            assert_eq!(miss.view.result.as_ref().unwrap().rating.label(), "Again");
            let disclosure = study_store::settled_tactic_root(&db, new_attempt)?.unwrap();
            let feedback = serde_json::to_value(game_tactic_feedback::read(
                &db,
                &disclosure.card,
                &disclosure.fen,
                &disclosure.best,
                &disclosure.version,
                disclosure.tried.as_deref(),
            )?)?;
            assert_eq!(feedback["best"], best);
            assert_eq!(feedback["game"]["first_move"], played);
            assert_eq!(feedback["targets"].as_array().unwrap().len(), 2);
            assert_eq!(
                serde_json::to_value(answer(&mut db, old_play, played)?)?,
                serde_json::to_value(old_result)?
            );
            let visible = catalog::tactics(&db, "")?;
            assert_eq!(visible[0].id, card);
            assert_eq!(visible[0].route.moves[0], best);
            assert!(crate::queue_store::can_repeat(&db, &card)?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn retained_fork_converted_to_capture_discloses_its_accepted_scores() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let played = "a7a6";
        let fork_move = "d8h4";
        let capture_move = "d8d4";
        let pgn = format!(
            "[White \"Opponent\"]\n[Date \"2026.12.01\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... a6 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let game_id = &game.game.id;
        let board = chess::position(fen)?;
        let position = chess::position_id(&board);
        let card = chess::id(&["game-puzzle-v1", game_id, "0"]);
        let roots = chess::forks::roots(&board, test_deadline())?;
        let (fork, label, targets) =
            fork_lesson(&card, &board, &roots, fork_move, test_deadline())?;
        let evidence = |best: &str, score| {
            use crate::tactic_qualification::Root;
            let mut moves = chess::legal(&board);
            moves.sort_by_key(|movement| movement != best);
            Evidence::Evaluated {
                engine: "fixture".into(),
                depth: tactic_qualification::DEPTH,
                lines: moves
                    .into_iter()
                    .map(|first_move| Root {
                        score: Score::Centipawns {
                            white: if first_move == best { score } else { 0 },
                        },
                        first_move,
                    })
                    .collect(),
            }
        };
        let fork_evidence = evidence(fork_move, -300);
        let capture_evidence = evidence(capture_move, -450);

        let mut db = Database::predecessor(&path, 62)?;
        let tx = db.transaction()?;
        crate::games::accept_game(&tx, &game)?;
        tx.execute(
            "INSERT INTO fork_findings
               (game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,evidence,verified_move)
             VALUES (?1,0,1,?2,?3,?4,?5,'published',?6,?7)",
            params![game_id, position, played, fen, serde_json::to_string(&roots)?,
                serde_json::to_string(&fork_evidence)?, fork_move],
        )?;
        catalog::publish_game_line(&tx, game_id, 0, played, &fork, label, catalog::GameLineClass::Fork)?;
        game_tactic_feedback::publish(
            &tx,
            &card,
            fen,
            fork_move,
            fork.version(),
            played,
            &fork_evidence,
            &targets,
        )?;
        tx.execute(
            "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?4),?5,1)",
            params![game_id, position, played, capture_move, fen],
        )?;
        tx.execute(
            "UPDATE capture_qualification SET outcome='kept',evidence=?2 WHERE game_id=?1 AND ply=0",
            params![game_id, serde_json::to_string(&capture_evidence)?],
        )?;
        tx.commit()?;

        let dataset = db::dataset(&db)?;
        let comparison = crate::db::interactive::tactic_feedback::query(path.clone());
        let issue = |db: &Connection| {
            study_store::issue(db, Some((&card, "tactic")))?;
            Ok::<_, anyhow::Error>(study_store::state(db)?.unwrap())
        };
        let old_attempt = issue(&db)?;
        let play = crate::full_line_store::for_review(&db, old_attempt)?.unwrap();
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let job = db.query_row(
            "SELECT id FROM jobs WHERE operation='mate_audit'",
            [],
            |row| row.get(0),
        )?;
        crate::game_pipeline::tests::run_mate_scan(&mut db, game_id, job)?;
        let outcome: String = db.query_row(
            "SELECT outcome FROM game_mate_audit WHERE card=?1",
            [&card],
            |row| row.get(0),
        )?;
        assert_eq!(outcome, "replaced");
        let old_answer = review::move_full_line(
            &mut db,
            crate::full_line::Move {
                dataset: dataset.clone(),
                play,
                step: 0,
                played: Some(played.into()),
            },
            review::FullLineSurface::Study,
        )?;
        assert_eq!(old_answer.view.result.unwrap().rating.label(), "Again");
        let old_feedback: Value =
            serde_json::from_slice(&comparison.execute((dataset.clone(), old_attempt)).await?)?;
        assert_eq!(old_feedback["best"], fork_move);
        assert_eq!(old_feedback["best_score"]["white"], -300);

        let new_attempt = issue(&db)?;
        let new_play = crate::full_line_store::for_review(&db, new_attempt)?
            .context("Converted capture uses its published exercise")?;
        let new_answer = review::move_full_line(
            &mut db,
            crate::full_line::Move {
                dataset: dataset.clone(),
                play: new_play,
                step: 0,
                played: Some(played.into()),
            },
            review::FullLineSurface::Study,
        )?;
        assert_eq!(new_answer.view.result.unwrap().rating.label(), "Again");
        let new_feedback: Value =
            serde_json::from_slice(&comparison.execute((dataset, new_attempt)).await?)?;
        assert_eq!(
            new_feedback["best"], capture_move,
            "missing converted capture score"
        );
        assert_eq!(new_feedback["best_score"]["white"], -450);
        assert_eq!(new_feedback["game"]["first_move"], played);
        assert_eq!(new_feedback["targets"], json!([]));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_capture_qualification_and_mate_audit_settle_in_either_order() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, writer::Writer};
        use tokio::net::UnixStream;

        let fen = "r3k3/2b5/8/1N6/3n4/8/7P/7K w - - 0 1";
        let played = "h1g1";
        let best = "b5c7";
        let other = "b5d4";
        let now = chrono::Utc::now().timestamp();
        let today = crate::daily_store::day_at(now)?;
        let source_day = today.replace('-', ".");
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"{source_day}\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kg1 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let game_id = &game.game.id;
        let old_day = crate::daily_store::day_at(now - 180 * 86_400)?;
        let board = chess::position(fen)?;
        let position = chess::position_id(&board);
        let hanging = chess::missed_captures(&board, chess::parse_move(&board, played)?);
        assert!(hanging.iter().any(|movement| movement == best));
        assert!(hanging.iter().any(|movement| movement == other));
        let card = chess::id(&["game-puzzle-v1", game_id, "0"]);
        let roots = chess::forks::roots(&board, test_deadline())?;
        let (fork, label, targets) = fork_lesson(&card, &board, &roots, best, test_deadline())?;

        let qualified = Score::Centipawns { white: 75 };
        let tied = Score::Centipawns { white: 0 };
        let long_mate = Score::Mate {
            winner: crate::tactic_worker_protocol::Side::White,
            moves: 3,
        };
        let cases = [
            (best, qualified, Some((best, 75))),
            (other, qualified, Some((other, 75))),
            (best, tied, Some((best, 31))),
            (best, long_mate, None),
        ];
        for ((audit_first, found_first), (capture_best, capture_score, expected)) in
            [(true, false), (true, true), (false, true)]
                .into_iter()
                .flat_map(|order| cases.map(|case| (order, case)))
        {
            let directory = tempfile::tempdir_in("/tmp")?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, 62)?;
            let tx = db.transaction()?;
            crate::games::accept_game(&tx, &game)?;
            tx.execute(
                "UPDATE games SET played_on=?2 WHERE id=?1",
                (game_id, &old_day),
            )?;
            tx.execute(
                "INSERT INTO fork_findings
                   (game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES (?1,0,1,?2,?3,?4,?5)",
                params![
                    game_id,
                    position,
                    played,
                    fen,
                    serde_json::to_string(&roots)?
                ],
            )?;
            let fork_work = candidate_at(&tx, FindingKind::Fork, game_id, 0, false)?
                .unwrap()
                .work;
            let fork_evidence = fixture_evidence(&fork_work, best)?;
            let mut capture_evidence = fixture_evidence(&fork_work, capture_best)?;
            if let Evidence::Evaluated { lines, .. } = &mut capture_evidence {
                lines[0].score = capture_score;
            }
            tx.execute(
                "UPDATE fork_findings SET outcome='published',evidence=?2,verified_move=?3
                 WHERE game_id=?1 AND ply=0",
                params![game_id, serde_json::to_string(&fork_evidence)?, best],
            )?;
            catalog::publish_game_line(&tx, game_id, 0, played, &fork, label, catalog::GameLineClass::Fork)?;
            game_tactic_feedback::publish(
                &tx,
                &card,
                fen,
                best,
                fork.version(),
                played,
                &fork_evidence,
                &targets,
            )?;
            tx.commit()?;
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            db.execute(
                "UPDATE games SET played_on=?2 WHERE id=?1",
                (game_id, &today),
            )?;
            let audit = db.query_row(
                "SELECT id FROM jobs WHERE operation='mate_audit'",
                [],
                |row| row.get(0),
            )?;
            let run_audit = |db: &mut Connection| {
                crate::game_pipeline::tests::run_mate_scan(db, game_id, audit)
            };
            let comparison = |db: &Connection, answer, version| {
                Ok::<_, anyhow::Error>(serde_json::to_value(game_tactic_feedback::read(
                    db,
                    &card,
                    fen,
                    answer,
                    version,
                    Some(played),
                )?)?)
            };
            let audit_state = |db: &Connection| {
                Ok::<_, anyhow::Error>(db.query_row(
                    "SELECT outcome FROM game_mate_audit WHERE card=?1",
                    [&card],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            };
            if found_first {
                crate::game_pipeline::tests::run_capture_scan(&mut db, game_id)?;
            }
            let mut captured_during_audit = None;
            if audit_first {
                run_audit(&mut db)?;
                if !found_first {
                    captured_during_audit = next(&db, 0)?;
                }
                let scanned = db.query_row(
                    "SELECT scanned FROM job_games WHERE job_id=?1 AND game_id=?2",
                    params![audit, game_id],
                    |row| row.get::<_, bool>(0),
                )?;
                assert!(scanned);
                if found_first {
                    assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                    assert!(catalog::tactics(&db, "")?.is_empty());
                    assert!(comparison(&db, best, "")?.is_null());
                }
                assert!(game_mates::audit_plies(&db, game_id)?.is_empty());

                // A separate scan can have sealed the same negative before
                // the first committed. Deliver that older frame after reopening.
                db.execute(
                    "INSERT INTO jobs(provider,username,operation,status)
                     VALUES ('archive','','mate_audit','running')",
                    [],
                )?;
                let overlapping = db.last_insert_rowid();
                crate::game_payload_store::create_legacy(&db, "overlap", crate::game_payload_store::Kind::Detector, 0)?;
                crate::game_pipeline::seal_detector(&mut db, overlapping, game_id, "overlap")?;
                drop(db);
                db = Database::init(&path)?;
                db.execute(
                    "UPDATE jobs SET status='running' WHERE id=?1",
                    [overlapping],
                )?;
                let observation = crate::scanner::Observation::NoShortMate {
                    ply: 0,
                    capture: None,
                };
                crate::game_pipeline::apply_detector(
                    &mut db,
                    &crate::game_pipeline::DetectorBatch {
                        job: overlapping,
                        detector: crate::scanner::Detector::Mate,
                        version: 1,
                        game: game_id.clone(),
                        file: Some("overlap".into()),
                        before: 0,
                        after: serde_json::to_vec(&observation)?.len() as u64 + 1,
                        findings: vec![observation],
                        prefixes: Default::default(),
                        finished: true,
                        cursor: None,
                    },
                )?;
                if found_first {
                    assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                } else {
                    crate::game_pipeline::tests::run_capture_scan(&mut db, game_id)?;
                }
            }
            let work = next(&db, 0)?.unwrap();
            if audit_first && found_first && expected == Some((best, 75)) {
                let before = status(&db)?;
                assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                let writer = Writer::start(Database::open(&path)?, None)?;
                let (stop, stopping) = tokio::sync::watch::channel(false);
                let handoff = crate::tactic_worker_socket::start(&path, writer.clone(), stopping)?;
                let send = || async {
                    let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                    wire::send(
                        &mut stream,
                        &wire::Request::Submit {
                            work: work.clone(),
                            evidence: serde_json::to_value(&capture_evidence)?,
                            followups: vec![],
                        },
                    )
                    .await?;
                    wire::read::<Value>(&mut stream).await
                };
                let changes = || writer.foreground(|db| Ok(db.total_changes()));
                let limit = catalog::ONLINE_WRITE_LIMIT as u64;
                let deferred_before = changes().await?;
                // This offer writes a tentative capture verdict before it discovers
                // that reactivating the audited card requires an order offer.
                assert_eq!(send().await?, json!({"status":"queue_deferred"}));
                let deferred_changes = changes().await? - deferred_before;
                assert!((1..=limit).contains(&deferred_changes), "{deferred_changes} deferred row changes");
                assert_eq!(status(&db)?, before);
                assert_eq!(next(&db, 0)?.unwrap().token, work.token);
                assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                assert!(catalog::tactics(&db, "")?.is_empty());
                writer.foreground(move |db| {
                    while !queue_store::seed_batch(db)? {}
                    crate::daily_store::prepare_test_day(db, now)
                }).await?;
                let accepted_before = changes().await?;
                assert_eq!(send().await?, json!({"status":"ok","outcome":"kept"}));
                let accepted_changes = changes().await? - accepted_before;
                assert!(
                    ((deferred_changes + 1)..=limit).contains(&accepted_changes),
                    "{accepted_changes} accepted row changes, including the speculative prefix"
                );
                eprintln!("Late-audit socket row changes: deferred {deferred_changes}, accepted {accepted_changes}");

                assert_eq!(audit_state(&db)?.as_deref(), Some("replaced"));
                stop.send_replace(true);
                handoff.join().await?;
                writer.close();
            }
            assert_eq!(
                submit(&mut db, &work, &capture_evidence, test_deadline())?,
                "kept"
            );
            if !found_first {
                assert_eq!(captured_during_audit.unwrap().token, work.token);
                let records = db.query_row(
                    "SELECT count(*) FROM missed_captures WHERE game_id=?1 AND ply=0",
                    [game_id],
                    |row| row.get::<_, usize>(0),
                )?;
                assert_eq!(records, 1);
            }
            if !audit_first {
                assert_eq!(audit_state(&db)?, None);
                assert!(catalog::tactics(&db, "")?.is_empty());
                run_audit(&mut db)?;
            }
            assert!(next(&db, 0)?.is_none(), "capture verdict is still pending");
            let before = db.total_changes();
            assert_eq!(
                submit(&mut db, &work, &capture_evidence, test_deadline())?,
                "kept"
            );
            assert_eq!(db.total_changes(), before);
            assert_eq!(
                comparison(&db, best, fork.version())?["best_score"]["white"],
                31
            );
            let visible = catalog::tactics(&db, "")?;
            if let Some((answer, score)) = expected {
                assert_eq!(audit_state(&db)?.as_deref(), Some("replaced"));
                let day: Option<String> = db.query_row(
                    "SELECT game_played_day FROM prepared_queue WHERE card_id=?1",
                    [&card],
                    |row| row.get(0),
                )?;
                assert_eq!(day.as_deref(), Some(today.as_str()));
                assert_eq!(visible[0].route.moves, [answer]);
                assert_eq!(comparison(&db, answer, "")?["best_score"]["white"], score);
            } else {
                assert_eq!(audit_state(&db)?.as_deref(), Some("withdrawn"));
                assert!(visible.is_empty());
                assert!(comparison(&db, best, "")?.is_null());
            }
            while !queue_store::seed_batch(&mut db)? {}
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let tx = db.transaction()?;
            let offered = queue_store::select_tactic(&tx, now, queue_store::TacticSource::Games)?;
            assert_eq!(
                offered.as_ref().map(|selected| selected.card.as_str()),
                expected.map(|_| card.as_str())
            );
            tx.rollback()?;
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
        db.execute_batch(
            "CREATE TEMP TRIGGER deny_fork_fact BEFORE INSERT ON game_fork_review
             BEGIN SELECT RAISE(ABORT, 'failed review intake'); END;",
        )?;
        assert!(submit(&mut db, &work, &evidence, test_deadline()).is_err());
        assert_eq!(next(&db, 0)?.unwrap().token, work.token);
        assert_eq!(db.query_row("SELECT count(*) FROM game_fork_review", [], |row| row.get::<_, u64>(0))?, 0);
        assert_eq!(db.query_row("SELECT verified_move FROM fork_findings", [], |row| row.get::<_, Option<String>>(0))?, None);
        db.execute_batch("DROP TRIGGER deny_fork_fact;")?;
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

    const QUEEN_CAPTURE_FEN: &str = "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28";
    const QUEEN_CAPTURE_BEST: &str = "f1h3";
    const QUEEN_CAPTURE_ALTERNATE: &str = "d3h3";
    const QUEEN_CAPTURE_PLAYED: &str = "d2d1";

    fn queen_capture_work(db: &Connection, day: &str) -> Result<(Work, Evidence)> {
        use crate::tactic_qualification::Root;

        let board = chess::position(QUEEN_CAPTURE_FEN)?;
        games::test_puzzle_game(db, "game", Some(day))?;
        let captures =
            chess::missed_captures(&board, chess::parse_move(&board, QUEEN_CAPTURE_PLAYED)?);
        assert_eq!(captures.len(), 2);
        games::record_capture(
            db,
            "game",
            crate::scanner::CAPTURE_V1,
            &crate::scanner::CaptureFinding {
                ply: 54,
                position: chess::position_id(&board),
                fen: QUEEN_CAPTURE_FEN.into(),
                played: QUEEN_CAPTURE_PLAYED.into(),
                captures,
            },
        )?;
        let work = next(db, 0)?.unwrap();
        let white = |root: &str| match root {
            QUEEN_CAPTURE_BEST => 652,
            QUEEN_CAPTURE_ALTERNATE => 573,
            QUEEN_CAPTURE_PLAYED => -970,
            _ => -639,
        };
        let mut lines = chess::legal(&board);
        lines.sort_by_key(|root| std::cmp::Reverse(white(root)));
        let evidence = Evidence::Evaluated {
            engine: "fixture".into(),
            depth: work.depth,
            lines: lines
                .into_iter()
                .map(|first_move| Root {
                    score: Score::Centipawns {
                        white: white(&first_move),
                    },
                    first_move,
                })
                .collect(),
        };
        Ok((work, evidence))
    }

    #[test]
    fn material_audit_uses_committed_capture_answers_and_does_not_requalify_legacy_scores()
    -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let best = QUEEN_CAPTURE_BEST;
        for freshly_prepared in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let (work, evidence) = queen_capture_work(&db, &day)?;
            let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
            let tx = db.transaction()?;
            catalog::qualify_game_tactic(
                &tx,
                &work.game,
                work.ply,
                &work.fen,
                QUEEN_CAPTURE_PLAYED,
                Some(&[best.to_owned()]),
            )?;
            tx.execute("INSERT INTO game_mate_audit(card) VALUES (?1)", [&card])?;
            tx.execute("UPDATE tactics SET retired=1 WHERE id=?1", [&card])?;
            tx.commit()?;
            if freshly_prepared {
                assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
            } else {
                db.execute("UPDATE capture_qualification SET outcome='narrowed',evidence=?1 WHERE game_id=?2 AND ply=?3",
                    params![serde_json::to_string(&evidence)?, work.game, work.ply])?;
            }
            let safety = prepare_material_audit_safety(&db, &work.game, work.ply, test_deadline())?;
            let tx = db.transaction()?;
            finish_material_audit(&tx, &work.game, work.ply, None, safety.as_ref())?;
            tx.commit()?;
            let (retired, answers): (bool, String) = db.query_row(
                "SELECT retired,answers FROM cards WHERE id=?1",
                [&card],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(!retired);
            assert_eq!(
                serde_json::from_str::<Value>(&answers)?,
                if freshly_prepared {
                    json!([best, QUEEN_CAPTURE_ALTERNATE])
                } else {
                    json!([best])
                }
            );
        }
        Ok(())
    }

    #[test]
    fn missed_queen_capture_issues_one_card_with_both_safe_answers() -> Result<()> {
        let best = QUEEN_CAPTURE_BEST;
        let alternate = QUEEN_CAPTURE_ALTERNATE;
        let played = QUEEN_CAPTURE_PLAYED;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        for (movement, rating) in [(best, "Good"), (alternate, "Good"), (played, "Again")] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let (work, evidence) = queen_capture_work(&db, &day)?;

            assert_eq!(
                submit(&mut db, &work, &evidence, test_deadline())?,
                "published"
            );
            assert_eq!(catalog::tactics(&db, "")?.len(), 1);
            while !queue_store::seed_batch(&mut db)? {}
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let view = review::next_at(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?
            .unwrap();
            let crate::study::Activity::FullLine { puzzle, .. } = view.activity else {
                anyhow::bail!("Newly issued game exercise should use the published branches");
            };
            assert!(puzzle.result.is_none() && puzzle.solution.is_none());
            assert!(study_store::settled_tactic_root(&db, view.attempt)?.is_none());
            let exercise = crate::full_line_store::game_exercise_for_card(
                &db, &study_store::test_attempt_card(&db, view.attempt)?,
            )?.context("Shared published exercise")?;
            let answers = exercise.branches().iter().map(|branch| branch.moves[0].as_str()).collect::<Vec<_>>();
            assert_eq!(answers, [best, alternate]);
            let answer = || crate::full_line::Move {
                play: puzzle.play,
                dataset: view.dataset.clone(),
                step: 0,
                played: Some(movement.into()),
            };
            let accepted = serde_json::to_value(review::move_full_line(&mut db, answer(), review::FullLineSurface::Study)?)?;
            assert_eq!(accepted["result"]["rating"], rating);
            let display = if rating == "Good" { movement } else { best };
            assert_eq!(accepted["solution"]["moves"][0], display);
            let miss = study_store::settled_tactic_root(&db, view.attempt)?;
            if rating == "Again" {
                let miss = miss.unwrap();
                let feedback = game_tactic_feedback::read(
                    &db,
                    &miss.card,
                    &miss.fen,
                    &miss.best,
                    &miss.version,
                    miss.tried.as_deref(),
                )?;
                let feedback = serde_json::to_value(feedback.unwrap())?;
                assert_eq!(feedback["best"], best);
                assert_eq!(feedback["game"]["first_move"], played);
            } else {
                assert!(miss.is_some_and(|root| root.tried.is_none()));
            }
            let writes = db.total_changes();
            assert_eq!(
                serde_json::to_value(review::move_full_line(&mut db, answer(), review::FullLineSurface::Study)?)?,
                accepted
            );
            assert_eq!(db.total_changes(), writes);
        }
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
        // Retirement blocks future issues, but the already accepted reveal still
        // requires its original on-board correction before Next can advance.
        let retained = review::next(&mut db, Next {
            after: Some(view.attempt), dataset: Some(view.dataset.clone()),
        })?.expect("pending correction must survive retirement");
        assert_eq!(retained.attempt, view.attempt);
        review::complete_test_correction(&mut db, &view.dataset, view.attempt)?;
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
