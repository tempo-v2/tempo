use std::time::Instant;
use tempo_activity_wire::QueueAdmissions;
// Application orchestration. Games archives, the scanner compares, and Tactics publishes.
use crate::{
    capture_publication::{self, ForkFinding},
    catalog,
    game_feedback::{self, Admission, Pair},
    game_mates,
    games::{
        self, Acceptance, Candidate, ImportSource,
        miss_counts::{Mismatch, write_mismatch},
    },
    job_store::{
        self, FeedbackCursor, FeedbackWait, MAX_APPLY_ROWS, MAX_FINDINGS_PER_APPLY,
        feedback_cursor, save_feedback_cursor,
    },
    scanner::{self, Detector, Observation, TacticProgram},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior::Immediate};

/// The same accepted detector revision establishes coverage on either side
/// of a stopped upgrade, independent of fresh or archive job origin.
pub(crate) fn trend_lane(detector: Detector, version: i64) -> Option<bool> {
    match (detector, version) {
        (Detector::Mate, scanner::SHARED_MATE_VERSION) => Some(true),
        (Detector::Simple, scanner::SHARED_MATERIAL_VERSION) => Some(false),
        _ => None,
    }
}

pub(crate) fn advance_tactic_scope(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let before = tx.total_changes();
    capture_publication::eligibility::repair_qualification(tx)?;
    ensure!(tx.total_changes() - before <= MAX_APPLY_ROWS, "Qualification exceeded its write budget");
    Ok(())
}

pub(crate) fn advance_assignments(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let before = tx.total_changes();
    if let Some(repair) = crate::game_tactics_cutoff::next_repair(tx)? {
        let next = job_store::repair_cutoff_page(tx, &repair)?;
        crate::game_tactics_cutoff::save_runner_repair(tx, &repair, next)?;
    }
    ensure!(tx.total_changes() - before <= MAX_APPLY_ROWS, "Scope repair exceeded its write budget");
    Ok(())
}

pub(crate) fn advance_tactic_reuse(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let before = tx.total_changes();
    if let Some(repair) = crate::capture_publication::eligibility::next_reuse_repair(tx)? {
        let next = capture_publication::retirement::repair_collection(
            tx, &repair.game, repair.after_work, repair.target, repair.retired,
        )?;
        crate::capture_publication::eligibility::save_reuse_repair(tx, &repair, next)?;
    }
    ensure!(tx.total_changes() - before <= MAX_APPLY_ROWS, "Collection repair exceeded its write budget");
    Ok(())
}

pub fn archive_replayed_upload(
    db: &mut Connection,
    game: &Candidate,
    job: i64,
    offset: u64,
) -> Result<()> {
    archive_game(db, game, ImportSource::Pgn, job, |tx, rejected| {
        job_store::staged_record(tx, job, offset, rejected)
    })
}

pub fn archive_upload(db: &mut Connection, game: &Candidate, job: i64, offset: u64) -> Result<()> {
    archive_game(db, game, ImportSource::Pgn, job, |tx, rejected| {
        job_store::yield_turn(tx, job, Some(&offset.to_string()), usize::from(rejected))
    })
}

pub(crate) fn refresh_eligibility(
    tx: &rusqlite::Transaction<'_>, game: &str, added: bool,
) -> Result<(bool, bool)> {
    let day = games::archived_source_day(tx, game)?;
    games::trends::intake_date(tx, game, day)?;
    let was_excluded = !added && capture_publication::eligibility::excluded(tx, game)?;
    let eligible = capture_publication::eligibility::refresh(tx, game, day, added)?;
    if !added && was_excluded == eligible {
        crate::game_tactics_cutoff::schedule_repair(tx, game, !eligible)?;
    }
    Ok((was_excluded, eligible))
}

pub(crate) fn archive_game(
    db: &mut Connection,
    game: &Candidate,
    source: ImportSource,
    job: i64,
    checkpoint: impl FnOnce(&rusqlite::Transaction<'_>, bool) -> Result<()>,
) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let (game_id, added) = match games::accept_game(&tx, game)? {
        Acceptance::Added(id) => (id, true),
        Acceptance::Existing(id) => (id, false),
        Acceptance::ConflictingOutcome => {
            checkpoint(&tx, true)?;
            tx.commit()?;
            return Ok(());
        }
    };
    games::record_import(&tx, &game_id, game, source)?;
    let scope = refresh_eligibility(&tx, &game_id, added)?;
    let admissions = job_store::record_archive_result(&tx, job, &game_id, added, scope)?;
    checkpoint(&tx, false)?;
    tx.commit()?;
    admissions.emit();
    Ok(())
}

#[cfg(test)]
pub fn start_scan(db: &mut Connection, job: i64, cursor: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let admissions = job_store::start_archive_scan(&tx, job, cursor)?;
    tx.commit()?;
    admissions.emit();
    Ok(())
}

pub(crate) const DETECTOR_RECORD_BYTES: usize = 64 * 1024;

pub(crate) fn prepare_tactics(
    db: &Connection,
    game: &str,
    detector: Detector,
    version: i64,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let scan = scanner::tactic_program(detector, version)?;
    collect_tactics(db, game, detector, scan, deadline)
}

fn collect_tactics(
    db: &Connection,
    game: &str,
    detector: Detector,
    scan: TacticProgram,
    deadline: Instant,
) -> Result<Vec<u8>> {
    ensure!(Instant::now() < deadline, "Games turn timed out.");
    // The v1 mate format can settle a retained material audit. The
    // application supplies only the addressed audit facts to its intake.
    let audit = if detector == Detector::Mate {
        game_mates::audit_plies(db, game)?
    } else {
        Default::default()
    };
    collect_proofs(db, game, scan, audit, deadline)
}

pub(crate) fn prepare_collection_tactics(
    db: &Connection, game: &str, detector: Detector, version: i64, deadline: Instant,
) -> Result<Vec<u8>> {
    ensure!(matches!(detector, Detector::Mate | Detector::Simple), "Unsupported collection detector");
    collect_proofs(db, game, scanner::tactic_program(detector, version)?, Default::default(), deadline)
}

fn collect_proofs(
    db: &Connection, game: &str, scan: TacticProgram,
    audit: std::collections::BTreeMap<usize, bool>, deadline: Instant,
) -> Result<Vec<u8>> {
    ensure!(Instant::now() < deadline, "Games turn timed out.");
    let (mainline, learner) = games::book_game(db, game)?;
    let decisions = scanner::decisions(&mainline, learner)?;
    let mut bytes = Vec::new();
    scan(&decisions, deadline, &mut |mut finding| {
        ensure!(Instant::now() < deadline, "Games turn timed out.");
        if let Observation::NoShortMate { ply, capture } = &mut finding {
            let Some(&retained_fork) = audit.get(ply) else {
                return Ok(());
            };
            if retained_fork {
                let index = decisions
                    .binary_search_by_key(ply, |decision| decision.ply)
                    .map_err(|_| anyhow::anyhow!("Missing archived learner decision"))?;
                *capture = scanner::capture(&decisions[index]);
                ensure!(Instant::now() < deadline, "Games turn timed out.");
            }
        }
        let encoded = serde_json::to_vec(&finding)?;
        ensure!(encoded.len() < DETECTOR_RECORD_BYTES, "detector record exceeds 64 KiB");
        ensure!(
            bytes.len() + encoded.len() < crate::game_payload_store::Kind::Detector.limit(),
            "detector output exceeds 32 MiB"
        );
        bytes.extend_from_slice(&encoded);
        bytes.push(b'\n');
        Ok(())
    })?;
    Ok(bytes)
}

/// Finite recovery of a Games display projection from an already accepted mate.
pub(super) struct MateReviewRecovery {
    before: Option<String>,
    scope_revision: i64,
    last: Option<(String,usize)>,
    findings: Vec<(String, scanner::MateFinding)>,
}

pub(super) fn prepare_mate_review_recovery(
    db: &Connection,
    job: i64,
    deadline: Instant,
) -> Result<MateReviewRecovery> {
    let (before, through) = job_store::mate_recovery_window(db, job)?;
    let after = before.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    let through = serde_json::from_str(&through)?;
    let scope_revision=crate::capture_publication::eligibility::revision(db)?;
    let mut findings = Vec::new();
    let mut last=None;
    for (game, ply, position, distance) in game_mates::retained_misses(db, &after, &through)? {
        last=Some((game.clone(),ply));
        if crate::capture_publication::eligibility::excluded(db,&game)? { continue; }
        let (mainline, learner) = games::book_game(db, &game)?;
        let finding = scanner::reprove_retained_mate(&mainline, learner, ply, &position, distance, deadline)?;
        findings.push((game, finding));
    }
    Ok(MateReviewRecovery { before, scope_revision, last, findings })
}

impl MateReviewRecovery {
    pub(super) fn apply(self, tx: &rusqlite::Transaction<'_>, job: i64) -> Result<()> {
        job_store::check_mate_recovery(tx, job, self.before.as_deref())?;
        ensure!(crate::capture_publication::eligibility::revision(tx)?==self.scope_revision,crate::writer::Unavailable);
        let Some(last) = &self.last else {
            return job_store::complete_in(tx, job, "archive", "", None);
        };
        let mut restored = 0;
        for (game, finding) in &self.findings {
            restored += game_mates::publish_missed_review(tx, game, finding)?;
        }
        let next = serde_json::to_string(last)?;
        job_store::advance_mate_recovery(tx, job, &next, restored)
    }
}

pub fn seal_detector(db: &mut Connection, job: i64, game: &str, file: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    job_store::seal_detector(&tx, job, game, file)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn max_findings_per_apply(detector: Detector) -> usize {
    if detector == Detector::Mate {
        4
    } else {
        MAX_FINDINGS_PER_APPLY
    }
}

pub struct DetectorBatch {
    pub job: i64,
    pub detector: Detector,
    pub version: i64,
    pub game: String,
    pub file: Option<String>,
    pub before: u64,
    pub after: u64,
    pub findings: Vec<Observation>,
    pub prefixes: crate::games::miss_counts::Prefixes,
    pub finished: bool,
    pub cursor: Option<String>,
}

impl DetectorBatch {
    fn checkpoint(&self) -> job_store::DetectorCheckpoint<'_> {
        job_store::DetectorCheckpoint {
            job: self.job,
            detector: self.detector,
            version: self.version,
            game: &self.game,
            file: self.file.as_deref(),
            before: self.before,
            after: self.after,
            finished: self.finished,
            archive: self.cursor.is_some(),
        }
    }
}

#[cfg(test)]
use job_store::{mark_scanned as complete, stage};

pub(crate) type MaterialAudits =
    std::collections::BTreeMap<usize, crate::capture_publication::MaterialAuditSafety>;

pub(crate) fn prepare_material_audits(
    snapshot: &rusqlite::Transaction<'_>,
    batch: &DetectorBatch,
    deadline: Instant,
) -> Result<MaterialAudits> {
    ensure!(batch.findings.len() <= max_findings_per_apply(batch.detector), "scan batch exceeds row budget");
    let mut audits = MaterialAudits::new();
    if batch.detector != Detector::Mate || batch.findings.is_empty() {
        return Ok(audits);
    }
    for finding in &batch.findings {
        if let Observation::NoShortMate { ply, .. } = finding
            && let Some(safety) = crate::capture_publication::prepare_material_audit_safety(
                snapshot, &batch.game, *ply, deadline,
            )?
        {
            audits.insert(*ply, safety);
        }
    }
    Ok(audits)
}

#[cfg(test)]
pub fn apply_detector(db: &mut Connection, batch: &DetectorBatch) -> Result<()> {
    let snapshot = db.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let audits = prepare_material_audits(&snapshot, batch, Instant::now() + std::time::Duration::from_secs(5))?;
    snapshot.commit()?;
    apply_prepared_detector(db, batch, &audits).map(|admissions| admissions.emit())
}

pub(crate) fn apply_prepared_detector(
    db: &mut Connection,
    batch: &DetectorBatch,
    audits: &MaterialAudits,
) -> Result<QueueAdmissions> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let admissions = apply_detector_window(&tx, batch, audits, false)?;
    tx.commit()?;
    Ok(admissions)
}

pub(crate) fn apply_detector_in(
    tx: &rusqlite::Transaction<'_>,
    batch: &DetectorBatch,
    audits: &MaterialAudits,
) -> Result<QueueAdmissions> {
    apply_detector_window(tx, batch, audits, true)
}

fn apply_detector_window(
    tx: &rusqlite::Transaction<'_>,
    batch: &DetectorBatch,
    audits: &MaterialAudits,
    paced: bool,
) -> Result<QueueAdmissions> {
    ensure!(
        batch.findings.len() <= max_findings_per_apply(batch.detector),
        "scan batch exceeds row budget"
    );
    ensure!(
        batch.file.is_some() || (batch.finished && batch.findings.is_empty()),
        "only empty work can skip sealing"
    );
    let excluded = crate::game_tactics_cutoff::detector_excluded(tx, &batch.game, batch.detector)?;
    // Chronology can change after sizing an ordinary batch. Retry from the
    // intact seal so the runner selects the paced writer and window.
    ensure!(!excluded || paced, crate::writer::Unavailable);
    let before = tx.total_changes();
    let checkpoint = batch.checkpoint();
    job_store::advance_detector_window(tx, &checkpoint)?;
    if excluded {
        // These bytes were produced before the cutoff. Archive the sealed
        // observations without invoking publication or changing saved findings.
        for observation in &batch.findings {
            ensure!(batch.detector.accepts(batch.version, observation), "unexpected detector observation");
        }
        job_store::archive_cutoff_seal(tx,&checkpoint,&serde_json::to_string(&batch.findings)?)?;
        job_store::settle_detector_window(tx,&checkpoint,0,batch.cursor.as_deref(),true)?;
        ensure!(tx.total_changes()-before<=MAX_APPLY_ROWS,"scan apply exceeds row budget");
        return Ok(QueueAdmissions::default());
    }
    let collection_scope = job_store::collection_scan_scope(tx, batch.job)?;
    let collection_only = collection_scope.is_some();
    let day = if collection_only && batch.detector == scanner::Detector::Mate && !batch.findings.is_empty() {
        games::archived_source_day(tx, &batch.game)?
    } else {
        None
    };
    let mut found = 0;
    let mut admissions = QueueAdmissions::default();
    for observation in &batch.findings {
        ensure!(
            batch.detector.accepts(batch.version, observation),
            "unexpected detector observation"
        );
        match observation {
            Observation::Mate(finding) => {
                if crate::db::Database::version(tx)? >= crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
                    found += game_mates::publish_shared(tx, &batch.game, finding)?;
                } else if collection_only {
                    crate::game_puzzles::publish_mate(tx, &batch.game, day, finding)?;
                    continue;
                } else {
                    found += game_mates::publish(tx, &batch.game, finding)?;
                }
                crate::capture_publication::settle_fork_mate_prerequisite(
                    tx,
                    &batch.game,
                    finding.ply,
                    false,
                )?;
            }
            Observation::NoShortMate { .. } if collection_only => {}
            Observation::NoShortMate { ply, capture } => {
                admissions.findings += capture_publication::finish_material_audit(
                    tx,
                    &batch.game,
                    *ply,
                    capture.as_ref().map(|finding| scanner::VersionedCapture {
                        // The v1 mate seal embeds a v1 capture observation.
                        version: scanner::CAPTURE_V1,
                        finding,
                    }),
                    audits.get(ply),
                )?;
            }
            Observation::Repertoire {
                ply,
                position,
                repertoire,
                answer_version,
                played,
            } => {
                write_mismatch(
                    tx,
                    Mismatch {
                        game: &batch.game,
                        ply: *ply,
                        position,
                        repertoire,
                        answer_version,
                        played,
                        detector_version: batch.version,
                    },
                    &batch.prefixes,
                )?;
            }
            Observation::Fork {
                ply,
                position,
                fen,
                played,
                roots,
            } => {
                let inserted = capture_publication::record_fork(
                    tx,
                    ForkFinding {
                        game: &batch.game,
                        ply: *ply,
                        detector_version: batch.version,
                        position,
                        played,
                        fen,
                        roots,
                    },
                )?;
                found += inserted;
                admissions.findings += inserted as u64;
            }
            Observation::Capture(capture) => {
                let inserted = games::record_capture(tx, &batch.game, batch.version, capture)?;
                found += inserted;
                admissions.findings += inserted as u64;
            }
            Observation::Simple(finding) => {
                if let Some(archive) = collection_scope
                    && batch.version != scanner::SHARED_MATERIAL_VERSION
                {
                    let accepted_mate = game_mates::has_accepted_mate(tx, &batch.game, finding.ply)?;
                    let intake = capture_publication::simplest::record_collection(
                        tx, batch.version, &batch.game, finding, archive, accepted_mate,
                    )?;
                    found += intake.changed;
                    admissions.searches += intake.searches;
                } else {
                    let inserted = capture_publication::simplest::record(tx, batch.version, &batch.game, finding, collection_scope.unwrap_or(checkpoint.archive))?;
                    found += inserted;
                    admissions.searches += inserted as u64 * finding.legal.len() as u64;
                }
            }
            Observation::Material(finding) => {
                let detector = batch.detector.tactic().expect("validated material detector");
                let inserted = capture_publication::record_line(
                    tx, detector.key, batch.version, &batch.game, finding,
                )?;
                found += inserted;
                admissions.findings += inserted as u64;
            }
        }
    }
    if let Some(mates) = trend_lane(batch.detector, batch.version) {
        games::trends::scan(tx, &batch.game, mates, batch.finished,
            batch.findings.iter().filter_map(|o| match o { Observation::Simple(f) => Some(f.ply), _ => None }))?;
    }
    job_store::settle_detector_window(tx, &checkpoint, found, batch.cursor.as_deref(), false)?;
    ensure!(
        tx.total_changes() - before <= MAX_APPLY_ROWS,
        "scan apply exceeds row budget"
    );
    Ok(admissions)
}

/// One addressed feeder step. It shares the explicit comparison's durable
/// work without advancing past an accepted but unfinished comparison.
pub fn feed_feedback(
    db: &mut Connection,
    job: i64,
    game: &str,
    archive_next: Option<&str>,
) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    feed_feedback_in(&tx, job, game, archive_next)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn feed_feedback_in(
    tx: &rusqlite::Transaction<'_>,
    job: i64,
    game: &str,
    archive_next: Option<&str>,
) -> Result<()> {
    let mut cursor = feedback_cursor(tx, job)?.unwrap_or_else(|| FeedbackCursor {
        game: game.to_owned(),
        after: String::new(),
        waiting: None,
    });
    ensure!(cursor.game == game, "comparison feeder game changed");
    if let Some(waiting) = &cursor.waiting {
        let pair = Pair {
            game: game.to_owned(),
            repertoire: waiting.repertoire.clone(),
        };
        if game_feedback::feed_settled(tx, &pair, waiting.generation)? {
            cursor.after = pair.repertoire;
            cursor.waiting = None;
            save_feedback_cursor(tx, job, Some(&cursor))?;
        }
    } else if let Some(repertoire) =
        catalog::next_repertoire(tx, &games::learner_color(tx, game)?, &cursor.after)?
    {
        let pair = Pair {
            game: game.to_owned(),
            repertoire,
        };
        match game_feedback::feed(tx, &pair)? {
            Admission::Current => cursor.after = pair.repertoire,
            Admission::Wait(generation) => {
                cursor.waiting = Some(FeedbackWait {
                    repertoire: pair.repertoire,
                    generation,
                })
            }
            Admission::Full => (),
        }
        save_feedback_cursor(tx, job, Some(&cursor))?;
    } else {
        job_store::complete_scan_game(tx, job, game, archive_next.is_some())?;
        save_feedback_cursor(tx, job, None)?;
        job_store::yield_turn(tx, job, archive_next, 0)?;
        return Ok(());
    }
    job_store::yield_turn(tx, job, None, 0)?;
    Ok(())
}

/// Resolve the Runner's archive permission at composition, preserving recent
/// collection and ordinary work when optional archive control is unavailable.
pub(crate) fn collection_admission(
    db: &rusqlite::Connection,
) -> crate::capture_publication::CollectionAdmission {
    use crate::capture_publication::CollectionAdmission;
    if crate::job_store::puzzle_archive_paused(db).unwrap_or(true) {
        CollectionAdmission::RecentOnly
    } else {
        CollectionAdmission::RecentAndArchive
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TacticStatusQuery {
    dataset: String,
}

#[derive(serde::Serialize)]
pub(crate) struct TacticStatus {
    dataset: String,
    #[serde(flatten)]
    progress: job_store::TacticScanProgress,
    qualification_pending: bool,
}

pub(crate) fn tactic_scan_status(db: &mut Connection, input: TacticStatusQuery) -> Result<TacticStatus> {
    let snapshot = db.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let dataset = crate::db::dataset(&snapshot)?;
    ensure!(dataset == input.dataset, games::DatasetChanged);
    Ok(TacticStatus {
        dataset,
        progress: job_store::tactic_scan_progress(&snapshot)?,
        qualification_pending: capture_publication::simplest::review_pending(&snapshot)?,
    })
}

#[cfg(test)]
mod retained_collection_tests;
